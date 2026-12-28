//! What Lake does with the packages before it builds.
//!
//! `lake build` first loads the workspace, and that can change the files
//! that zan reads for a plan. Lake checks out the commit of the manifest in
//! each clone with another commit at `HEAD`. A plan of the files on the
//! disk then does not say what Lake builds, so zan cannot tell for the
//! modules of these packages and for their importers. [`changes`] finds the
//! packages, and [`mark`] tells the plan about them.
//!
//! These are the rules of `Workspace.materializeDeps` and
//! `materializeGitRepo` in `src/lake/Lake/Load` (Lake v4.37.1):
//!
//! 1. With `require`s and no manifest, Lake updates as `lake update` does,
//!    so zan does not know the packages. With a manifest that has no
//!    package, Lake stops with an error. Both are an error of zan (see
//!    [`needs_manifest`]).
//! 2. An entry of `.lake/package-overrides.json` replaces the entry of the
//!    manifest with the same name. An entry with no package in the manifest
//!    has no effect. If Lake cannot read the file, it stops.
//! 3. If `HEAD` is the commit of the entry as text, Lake keeps the files,
//!    also when the user changed some. It only warns.
//! 4. If the commit is not 40 hex digits, such as a tag or a short hash,
//!    Lake asks the remote which commit it is.
//! 5. In all other cases Lake checks out the commit, or makes the clone.
//! 6. Lake changes nothing in the directory of a path dependency.
//!
//! The gate of `zan build` and of the `lake` proxy does not use [`mark`]:
//! it compares the files of the two commits, which tells more (see
//! `gate::moved`).

use std::borrow::Cow;

use zan_cli::args::GlobalArgs;
use zan_errors::{Code, Diagnostic};
use zan_imports::Name;
use zan_manifest::{Manifest, OVERRIDES_FILE};
use zan_workspace::Workspace;

use crate::gate::{Git2, Mover, by_hand, has_mathlib, movers, short};
use crate::sync::and_list;

/// A package whose files Lake changes before it builds.
#[derive(Debug)]
pub(crate) struct Change {
    pub(crate) name: Name,
    /// What Lake does with the package, for the plan and for the error.
    pub(crate) why: String,
    /// The clone, if a checkout of the commit of the manifest makes the
    /// plan exact.
    mover: Option<Mover>,
}

/// The packages of `ws` whose files Lake changes before it builds. The
/// list is empty when each clone is at its commit, and zan then ran no git.
pub(crate) fn changes(ws: &Workspace, global: &GlobalArgs) -> Vec<Change> {
    let (Some(manifest), Some(locked)) = (ws.built_manifest(), &ws.manifest) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    // Lake takes the packages directory of the lakefile.
    let mut manifest = Cow::Borrowed(manifest);
    if manifest.packages_dir.as_ref() != Some(&ws.packages_dir) {
        manifest.to_mut().packages_dir = Some(ws.packages_dir.clone());
    }
    let mut git = None;
    for mover in movers(&ws.dir, &manifest) {
        let source = |m: &Manifest| {
            let entry = m.packages.iter().find(|e| e.name == mover.name);
            entry.map(|e| e.source.clone())
        };
        let from = if source(locked) == source(&manifest) {
            ws.manifest_file.as_str()
        } else {
            OVERRIDES_FILE
        };
        let git = git.get_or_insert_with(|| Git2::new(global));
        if let Some(change) = change(mover, from, git.as_ref().ok()) {
            found.push(change);
        }
    }
    found
}

/// What Lake does with the clone of `mover`, whose `HEAD` is not its commit
/// or is not known. `None` if git says that `HEAD` is the commit.
fn change(mut mover: Mover, from: &str, git: Option<&Git2>) -> Option<Change> {
    let name = mover.name.clone();
    let found = |why: String, mover: Option<Mover>| {
        Some(Change {
            name: name.clone(),
            why,
            mover,
        })
    };
    // `clone_head` does not read each kind of clone, such as a worktree.
    if mover.head.is_none() {
        if !mover.clone.join(".git").exists() {
            let why = format!("`{name}` has no Git clone, so Lake makes one before it builds");
            return found(why, None);
        }
        mover.head = git
            .and_then(|git| git.git.clone_state(&mover.clone).ok().flatten())
            .and_then(|state| state.head)
            .map(|head| head.as_str().to_owned());
        if mover.head.as_ref() == Some(&mover.rev) {
            return None;
        }
    }
    let full = mover.rev.len() == 40 && mover.rev.bytes().all(|b| b.is_ascii_hexdigit());
    if !full {
        let why = format!(
            "{from} has `{}` for `{name}`, which is not a full commit, so Lake asks the remote for the commit before it builds",
            mover.rev
        );
        return found(why, None);
    }
    let to = short(&mover.rev);
    let Some(head) = &mover.head else {
        let why = format!(
            "zan cannot read the commit of the clone of `{name}`, and Lake checks out {to} if it is another one"
        );
        return found(why, None);
    };
    let why = format!(
        "the clone of `{name}` is at {}, and Lake checks out {to} of {from} before it builds",
        short(head)
    );
    found(why, Some(mover))
}

/// Tell the plan which packages Lake changes first: their modules, and the
/// modules that import them, are unknown.
pub(crate) fn mark(loaded: &mut zan_plan::Loaded, changes: &[Change]) {
    for change in changes {
        for package in &mut loaded.workspace.packages {
            if package.name != change.name {
                continue;
            }
            let exes = package.exes.iter_mut().map(|e| &mut e.lib);
            for lib in package.libs.iter_mut().chain(exes) {
                lib.checkout = Some(change.why.clone());
            }
        }
    }
}

/// The error of a command whose answer needs the files of a package that
/// Lake changes first. `names` are the packages of the modules that zan
/// cannot tell. The error names all packages of `changes` if none of them
/// is in `names`: a module can import one that is in no package now.
pub(crate) fn error(
    ws: &Workspace,
    changes: &[Change],
    names: &[&Name],
    global: &GlobalArgs,
) -> Diagnostic {
    let in_plan = |c: &&Change| names.contains(&&c.name);
    let any = changes.iter().any(|c| in_plan(&c));
    let changes: Vec<&Change> = changes.iter().filter(|c| !any || in_plan(c)).collect();
    let packages: Vec<String> = changes.iter().map(|c| format!("`{}`", c.name)).collect();
    let mut diagnostic = Diagnostic::new(
        Code::PackagesChange,
        format!(
            "zan cannot tell what Lake builds, because Lake first changes the files of {}",
            and_list(&packages)
        ),
    );
    for change in &changes {
        diagnostic = diagnostic.cause(change.why.clone());
    }
    diagnostic.hint(hint(ws, &changes, global))
}

/// The command that gives the packages the files that Lake builds.
fn hint(ws: &Workspace, changes: &[&Change], global: &GlobalArgs) -> String {
    let movers: Vec<&Mover> = changes.iter().filter_map(|c| c.mover.as_ref()).collect();
    if movers.len() != changes.len() {
        return "Run `lake build`, which gets the packages first".to_owned();
    }
    let (checkouts, sync) = match Git2::new(global) {
        Ok(git) => by_hand(&movers, &git),
        Err(_) => (Vec::new(), true),
    };
    let sync = if sync {
        "`zan sync` to check out the commits of the manifest"
    } else if ws.built_manifest().is_some_and(has_mathlib) {
        "`zan cache get`"
    } else {
        ""
    };
    match (checkouts.is_empty(), sync) {
        (true, sync) => format!("Run {sync}"),
        (false, "") => format!("Run {}", checkouts.join(", ")),
        (false, sync) => format!("Run {} and then {sync}", checkouts.join(", ")),
    }
}

/// The error for a root with `require`s and no package in its manifest.
///
/// # Errors
///
/// zan does not know the packages, so it cannot plan the build.
pub(crate) fn needs_manifest(ws: &Workspace) -> Result<(), Diagnostic> {
    let packages = ws.manifest.as_ref().map(|m| m.packages.len());
    if ws.config.requires.is_empty() || packages.is_some_and(|n| n > 0) {
        return Ok(());
    }
    let file = &ws.manifest_file;
    let why = if ws.dir.join(file).exists() {
        format!("{file} has no package, and Lake stops with an error")
    } else {
        format!("there is no {file}, and Lake chooses the packages first, as `lake update` does")
    };
    Err(Diagnostic::new(
        Code::PackagesChange,
        format!(
            "zan cannot tell what Lake builds: {} has dependencies, but {why}",
            ws.config_file
        ),
    )
    .hint("Run `zan sync` to write the manifest and check out the packages"))
}
