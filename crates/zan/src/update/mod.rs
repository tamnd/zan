//! `zan update`: choose the dependencies as `lake update` does, change
//! the packages directory, and write the manifest and `lean-toolchain`.
//!
//! Plain `zan update` and `zan update --lake-compat` write the same
//! manifest and check out the same commits. Plain `zan update` differs
//! from `lake update` in these ways (spec 8.5.1):
//!
//! - A name that is not a dependency is an error (Z0303) for each
//!   toolchain, also when zan runs the real `lake update`. Lake before
//!   v4.37 accepts it with no message.
//! - A named package that only a dependency pins gets a warning (Z0408):
//!   its entry comes from the manifest of the parent again, so the update
//!   has no effect. `--promote` adds a `require` for it.
//! - Two dependencies that pin a package at different commits give a
//!   warning (Z0408). Lake uses the first pin with no message.
//! - zan shows a table of the changes, and `Already up to date` when it
//!   changes nothing. A dry run shows the table.
//! - A new `lean-toolchain` keeps the newline of the old file. Lake writes
//!   no newline.
//! - `--locked` is an error (Z0308) before any network access.
//!
//! zan says `Already up to date` only after a full run of the resolver,
//! so the answer is the answer of `lake update`. zan asks each remote for
//! its refs once, and fetches no commit that the store has.
//!
//! With `--resolver pubgrub`, the [`solve`] module makes the choices in
//! place of the rules of Lake.
//!
//! `--lake-compat` turns these differences off. Then the messages are
//! the messages of Lake, and `lean-toolchain` has no newline.
//!
//! The resolver of `zan-resolver` makes the choices. This module gives it
//! the real world through [`source::RealSource`], runs the steps of the
//! result with [`steps::Runner`], and writes the files with
//! [`commit::write_files`]. The new `lean-toolchain` and the manifest are
//! written together at the end, so a failure leaves the old files or the
//! new files.
//!
//! When Lake changes the toolchain, it writes `lean-toolchain` and runs
//! again with the new toolchain. zan does the same rounds in one process:
//! it keeps the new toolchain in memory until the last round is done.
//!
//! Git questions go to the Git store of zan. `lakefile.toml` is read with
//! `zan-lakefile`, and `lakefile.lean` with the probe. zan shows the
//! warnings about the lakefile of the root only, because the user cannot
//! change the lakefile of a dependency.
//!
//! The rules come from the toolchain of the workspace. For a release
//! after the newest that zan knows, zan uses the newest rules with a
//! warning. For any other toolchain that zan does not know, such as a pull
//! request toolchain, zan runs the real `lake update` of the toolchain.
//! If a later round gets such a toolchain, zan runs the real Lake from the
//! first toolchain, because it has written no file yet.
//!
//! zan holds the lock of the workspace, [`lock_workspace`], for the whole
//! run. `--dry-run` does not take it. A second zan waits up to
//! `ZAN_LOCK_TIMEOUT`, then fails with Z0507. zan also compares the
//! manifest and `lean-toolchain` with the bytes that it read at the start:
//! if one changed while zan ran, zan does not write them (Z0903), but
//! `.lake/packages` can already have the new revisions.
//!
//! `zan new` and `zan init` get the packages of a Mathlib template with
//! [`new_project`], in place of the `lake update` that `lake new` runs.
//!
//! After an update that changed the manifest, [`hooks`] runs the
//! `post_update` hooks of the packages through Lake. `zan add` and
//! `zan remove` run them in the same way.
//!
//! The known gaps:
//!
//! - Lake before v4.35 can write a short hash. zan writes the full hash.
//! - The `lakefile.lean` of a Git dependency is read alone, so a lakefile
//!   that imports files of its own package does not load.
//! - zan does not print the Git messages of Lake, such as `cloning`.
//! - A directory in `.lake/packages` that is not a clone goes to
//!   `.lake/zan/kept`. Lake runs `git init` in it.
//! - The files that git ignores in a replaced clone (other than `.lake`)
//!   are not kept.

mod commit;
pub(crate) mod hooks;
pub(crate) mod journal;
mod plain;
mod prefetch;
mod solve;
mod source;
mod steps;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::SystemTime;

use serde_json::json;
use zan_cli::args::{GlobalArgs, ResolverArg, UpdateArgs};
use zan_errors::{Code, Diagnostic};
use zan_fs::{LockError, LockFile, LockOptions};
use zan_git::Rev;
use zan_imports::Name;
use zan_output::Event as OutEvent;
use zan_reservoir::Reservoir;
use zan_resolver::select;
use zan_resolver::{
    ConfigLang, ExistingClone, Input, InputVer, Level, Outcome, Ref, Refs, Require, RequireSource,
    Root, Step, UpdateEpoch,
};
use zan_store::Store;
use zan_toolchain::Settings;
use zan_version::lake::ToolchainVer;
use zan_workspace::{
    ConfigAt, ConfigReader, DEFAULT_PACKAGES_DIR, Lakefiles, PackageConfig, ProbeReader, lake_name,
};

use self::plain::Conflicts;
use crate::Output;
use crate::active::{self, Found as Active};
use crate::pinned::{Hold, refuse};
use crate::toolchain::Context;
use commit::native;
pub(crate) use commit::{NewFile, Snapshot, fs_error, write_files};
use hooks::MATHLIB;
pub(crate) use plain::{
    Change, cache_note, changes, check_names, mathlib_clone_pins, not_the_pin_of_mathlib, pin_of,
    show_changes,
};
use source::{EarlyRefs, RealSource};
pub(crate) use source::{
    LazyGit, Prober, find_git, git_error, remote, reservoir_error, source_diagnostic,
};
pub(crate) use steps::{Keep, Removal, Runner, changing, tidy};

/// The newest release of Lean whose `lake update` zan knows, as
/// (major, minor).
const NEWEST_KNOWN: (u64, u64) = (4, 38);

/// How many times zan runs the resolver after a change of the toolchain.
/// Lake runs again after each change, so more rounds mean a loop.
const MAX_ROUNDS: usize = 4;

/// The `lean-toolchain` file, relative to the workspace.
pub(crate) const TOOLCHAIN_FILE: &str = "lean-toolchain";

/// The Reservoir scope of Mathlib in the templates of `lake new`.
const MATHLIB_SCOPE: &str = "leanprover-community";

/// The lock of the workspace, relative to it.
const LOCK: [&str; 3] = [".lake", "zan", "lock"];

/// An error of `zan update` that is not an error of a crate below.
#[derive(Debug)]
pub(crate) enum Error {
    /// A name to update that is not a dependency of the project.
    UnknownPackage {
        /// The name.
        name: String,
        /// The nearest dependency, for a hint.
        near: Option<String>,
    },
    /// `LAKE_PKG_URL_MAP` is not a JSON object of strings.
    UrlMap {
        /// What is wrong.
        reason: String,
    },
    /// A file operation failed.
    Io {
        /// The operation, for example `rename`.
        op: &'static str,
        /// The path.
        path: PathBuf,
        /// The error of the operating system.
        source: io::Error,
    },
    /// A path of a step leaves its directory on the disk.
    Unsafe {
        /// The path.
        path: PathBuf,
        /// Why zan refuses it, as a part of a sentence.
        reason: String,
    },
    /// The journal of an earlier `zan upgrade` names a file whose real
    /// path is not inside the workspace.
    Outside {
        /// The file, relative to the workspace.
        file: String,
        /// The path that a write of the file changes.
        real: PathBuf,
        /// The copy of the old content. `None` if the file did not exist.
        copy: Option<PathBuf>,
        /// The directory of the journal.
        dir: PathBuf,
    },
    /// A Git operation failed.
    Git(zan_git::Error),
    /// The toolchain changed in each round.
    TooManyRestarts {
        /// The last toolchain.
        toolchain: String,
    },
    /// zan must run the real `lake update`, and `--dry-run` is set.
    DryRunDelegated {
        /// The toolchain.
        toolchain: String,
    },
    /// `--resolver pubgrub` with a toolchain whose `lake update` zan does
    /// not know.
    NoRules {
        /// The toolchain.
        toolchain: String,
    },
    /// The plan of an earlier `zan update` is not valid, or a file of the
    /// plan changed after the earlier run stopped.
    Plan {
        /// The plan file.
        path: PathBuf,
        /// What is wrong.
        reason: String,
    },
    /// A file that zan must write changed while zan ran.
    Changed {
        /// The file.
        path: PathBuf,
    },
    /// zan cannot take the lock of the workspace.
    Lock(LockError),
    /// The new pins of `zan lock` need another toolchain.
    NewToolchain {
        /// The toolchain.
        toolchain: String,
        /// The packages that `zan lock` updated.
        names: Vec<Name>,
    },
}

impl Error {
    /// The zan code of the error.
    pub(crate) fn code(&self) -> Code {
        match self {
            Error::UrlMap { .. } | Error::DryRunDelegated { .. } | Error::NoRules { .. } => {
                Code::SettingInvalid
            }
            Error::UnknownPackage { .. } => Code::UnknownPackage,
            Error::Io { source, .. } => Code::of_io(source),
            Error::Unsafe { .. } | Error::Outside { .. } => Code::UnsafePackagePath,
            Error::Git(e) => e.code(),
            Error::TooManyRestarts { .. } | Error::NewToolchain { .. } => Code::ToolchainConflict,
            Error::Plan { .. } | Error::Changed { .. } => Code::Invariant,
            Error::Lock(LockError::Io(e)) => Code::of_io(e.io()),
            Error::Lock(_) => Code::LockTimeout,
        }
    }

    /// Make a diagnostic for the error.
    pub(crate) fn to_diagnostic(&self) -> Diagnostic {
        match self {
            Error::Git(e) => e.to_diagnostic(),
            Error::UnknownPackage { near, .. } => {
                let d = Diagnostic::new(self.code(), self.to_string());
                match near {
                    Some(near) => d.hint(format!("Did you mean `{near}`?")),
                    None => d.hint("Run `zan tree` to see the dependencies"),
                }
            }
            Error::Io { path, source, .. } => Diagnostic::new(self.code(), self.to_string())
                .cause(source.to_string())
                .in_use_hint(path, source),
            Error::DryRunDelegated { .. } => Diagnostic::new(self.code(), self.to_string())
                .hint("Run `zan update` with no `--dry-run`"),
            Error::NoRules { .. } => Diagnostic::new(self.code(), self.to_string())
                .hint("Run `zan update` with no `--resolver pubgrub`"),
            Error::Plan { path, .. } => {
                Diagnostic::new(self.code(), self.to_string()).hint(format!(
                    "Check `lake-manifest.json` and `lean-toolchain`, then remove {}",
                    path.display()
                ))
            }
            Error::Changed { .. } => {
                Diagnostic::new(self.code(), self.to_string()).hint("Run `zan update` again")
            }
            Error::Outside {
                real, copy, dir, ..
            } => {
                let fix = match copy {
                    Some(copy) => format!("copy {} to {}", copy.display(), real.display()),
                    None => format!("remove {} if `zan upgrade` made it", real.display()),
                };
                Diagnostic::new(self.code(), self.to_string()).hint(format!(
                    "If the link is yours, {fix}. Then remove {}",
                    dir.display()
                ))
            }
            Error::NewToolchain { names, .. } => {
                let mut command = "zan update".to_owned();
                for name in names {
                    command.push(' ');
                    command.push_str(&name.to_string_unescaped());
                }
                Diagnostic::new(self.code(), self.to_string()).hint(format!(
                    "Run `{command}` to change the pins and {TOOLCHAIN_FILE} together"
                ))
            }
            Error::Lock(LockError::Io(_)) => Diagnostic::new(self.code(), self.to_string()),
            Error::Lock(_) => Diagnostic::new(self.code(), self.to_string())
                .hint("Wait for the other zan to stop, or set `ZAN_LOCK_TIMEOUT` to wait longer"),
            _ => Diagnostic::new(self.code(), self.to_string()),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::UnknownPackage { name, .. } => {
                write!(f, "`{name}` is not a dependency of this project")
            }
            Error::UrlMap { reason } => write!(f, "'LAKE_PKG_URL_MAP' has invalid JSON: {reason}"),
            Error::Io { op, path, .. } => write!(f, "cannot {op} {}", path.display()),
            Error::Unsafe { path, reason } => {
                write!(f, "zan refuses the path {}: {reason}", path.display())
            }
            Error::Outside { file, real, .. } => write!(
                f,
                "the journal of an earlier `zan upgrade` names {file}, and its real path {} is not inside the workspace, so zan changed no file",
                real.display()
            ),
            Error::Git(e) => e.fmt(f),
            Error::TooManyRestarts { toolchain } => write!(
                f,
                "the toolchain changed {MAX_ROUNDS} times; the last one is {toolchain}"
            ),
            Error::DryRunDelegated { toolchain } => write!(
                f,
                "zan cannot show the changes of `lake update` for {toolchain}: only the real `lake update` can update it"
            ),
            Error::NoRules { toolchain } => write!(
                f,
                "`--resolver pubgrub` cannot update {toolchain}: zan does not know the `lake update` of this toolchain"
            ),
            Error::Plan { path, reason } => {
                write!(f, "the plan {} is not valid: {reason}", path.display())
            }
            Error::Changed { path } => write!(
                f,
                "{} changed while zan ran, so zan did not write `lake-manifest.json` and \
                 `lean-toolchain`; `.lake/packages` can already have the new revisions",
                path.display()
            ),
            Error::Lock(e) => write!(f, "cannot lock the workspace: {e}"),
            Error::NewToolchain { toolchain, .. } => write!(
                f,
                "the new pins need the toolchain {toolchain}, and `zan lock` does not change {TOOLCHAIN_FILE}"
            ),
        }
    }
}

impl From<Error> for Diagnostic {
    fn from(e: Error) -> Diagnostic {
        e.to_diagnostic()
    }
}

/// How the rules for a toolchain come.
enum Rules {
    /// zan knows the `lake update` of the toolchain.
    Known(UpdateEpoch),
    /// The toolchain is a release after the newest one that zan knows.
    /// zan uses its newest rules.
    Newer(UpdateEpoch),
    /// zan does not know the toolchain. The real `lake update` runs.
    Unknown,
}

impl Rules {
    fn of(name: &str) -> Rules {
        let ver = ToolchainVer::parse(name);
        if let Some(epoch) = UpdateEpoch::of_toolchain(&ver) {
            return Rules::Known(epoch);
        }
        match &ver {
            ToolchainVer::Release(v) if (v.core.major, v.core.minor) > NEWEST_KNOWN => {
                Rules::Newer(UpdateEpoch::LATEST)
            }
            _ => Rules::Unknown,
        }
    }
}

/// `zan update`.
pub(crate) fn run(args: &UpdateArgs, global: &GlobalArgs, out: &Output) -> ExitCode {
    exit(update(args, global, out), out)
}

/// The exit code of `zan update`, `zan add` or `zan remove`.
pub(crate) fn exit(result: Result<Ended, Diagnostic>, out: &Output) -> ExitCode {
    match result {
        Ok(Ended::Done) => out.finish(Ok(())),
        Ok(Ended::Lake(status)) => crate::proxy::exit(status),
        Err(diagnostic) => out.finish(Err(diagnostic)),
    }
}

/// How `zan update`, `zan add` or `zan remove` ended.
#[derive(Debug)]
pub(crate) enum Ended {
    /// zan made the change.
    Done,
    /// The real `lake update` ran and gave this status: in place of zan,
    /// or for the `post_update` hooks.
    Lake(std::process::ExitStatus),
}

fn update(args: &UpdateArgs, global: &GlobalArgs, out: &Output) -> Result<Ended, Diagnostic> {
    // The check needs no network: any run of `zan update` can change the
    // manifest.
    refuse("update", "the manifest", global)?;
    if args.promote {
        return crate::deps::promote(args, global, out);
    }
    let job = Job::of(args);
    if job.solves() {
        out.warn("`--resolver pubgrub` is a preview and can change");
    }
    // A dry run changes no clone, so it needs no pack. `--offline` allows
    // no fetch. With `LAKE_PKG_URL_MAP`, the resolver fetches from other
    // URLs than the manifests name.
    if job.dry_run || global.offline || !url_map()?.is_empty() {
        return with_session(global, out, |session| update_in(session, &job, args, out));
    }
    let cx = Context::new(global)?;
    let store = Store::open(&cx.dirs.cache).map_err(|e| e.to_diagnostic())?;
    let prefetch = prefetch::Prefetch::new(&store, crate::mirror::mirrors(global)?);
    std::thread::scope(|scope| {
        let start = |url: &str, commit: &str| prefetch.start(scope, url, commit);
        let result = open_session(
            &cx,
            global,
            out,
            global.project.as_deref(),
            true,
            None,
            Some(&start),
            |session| {
                prefetch.have_clones(session.ws());
                update_in(session, &job, args, out)
            },
        );
        prefetch.stop();
        result
    })
}

/// `zan update` in a session. The caller holds no lock of the workspace.
pub(crate) fn update_in(
    session: &mut Session<'_>,
    job: &Job,
    args: &UpdateArgs,
    out: &Output,
) -> Result<Ended, Diagnostic> {
    let ws = session.ws().to_owned();
    let global = session.global;
    // A dry run writes nothing, so it does not take the lock.
    let _lock = if job.dry_run {
        None
    } else {
        let lock = lock_workspace(&ws, out)?;
        recover(&ws, global, out)?;
        Some(lock)
    };
    let mut hooks = Ended::Done;
    let mut last = |last: &Last<'_>, git: &mut LazyGit<'_>| {
        hooks = finish(last, git, job, global, out)?.ended;
        Ok(())
    };
    match session.rounds(job, None, &mut last, out)? {
        Rounds::Done => Ok(hooks),
        Rounds::Unknown { toolchain } if job.solves() => Err(Error::NoRules { toolchain }.into()),
        Rounds::Unknown { toolchain } => {
            // zan does not read a project whose Lean is too old. Lake
            // checks the names there.
            if job.plain() && zan_workspace::lake_version(Some(&toolchain)).is_ok() {
                session.check_names_for_lake(job, &toolchain)?;
            }
            if job.dry_run {
                return Err(Error::DryRunDelegated { toolchain }.into());
            }
            delegate(
                &ws,
                &toolchain,
                &args.packages,
                args.no_toolchain_update,
                &[],
                global,
                out,
            )
        }
    }
}

/// Get the packages of the project that `zan new` or `zan init` just made
/// in `dir` from a Mathlib template, as the `lake update` of `lake new`
/// does. With `update_toolchain`, `lean-toolchain` takes the toolchain of
/// the packages, as with `lake update`. Else it stays, as with
/// `lake update --keep-toolchain`.
///
/// `tag` is the Mathlib tag of the lakefile, if it names a Lean release.
/// A release tag does not move, so zan takes it from the store when the
/// store has it and its commit, and says so. A new project needs only the
/// Git URL of Mathlib from Reservoir, so zan uses a saved answer of any
/// age. With the packages in the store too, zan then uses no network.
///
/// When another thread installs the toolchain of the project, `installing`
/// says so. zan then waits for that install only when it needs the
/// toolchain, for example to read the `lakefile.lean` of Mathlib.
///
/// [`NewProject::delegated`] is `true` when zan ran the `lake update` of
/// the toolchain, because it does not know that Lake. That `lake update`
/// gets `MATHLIB_NO_CACHE_ON_UPDATE=1`, so the hook of Mathlib does not get
/// the build files. zan gets them next, as after its own update.
///
/// While the resolver waits for the toolchain or the probe, zan fetches
/// the packages that the manifest of Mathlib names (see [`prefetch`]).
/// `zan update` does the same.
pub(crate) fn new_project(
    dir: &Path,
    tag: Option<&str>,
    update_toolchain: bool,
    installing: Option<&Installing<'_>>,
    global: &GlobalArgs,
    out: &Output,
) -> Result<NewProject, Diagnostic> {
    let job = Job {
        to_update: Vec::new(),
        update_toolchain,
        dry_run: false,
        hooks: HookMode::CacheNext,
        style: Style::Edit,
        resolver: ResolverArg::Lake,
    };
    let mut cx = Context::new(global)?;
    cx.cwd = dir.to_path_buf();
    let store = Store::open(&cx.dirs.cache).map_err(|e| e.to_diagnostic())?;
    let prefetch = prefetch::Prefetch::new(&store, crate::mirror::mirrors(global)?);
    // With `LAKE_PKG_URL_MAP`, the resolver fetches from other URLs than
    // the manifest names, so a prefetch would be wasted.
    let use_prefetch = !global.offline && url_map()?.is_empty();
    std::thread::scope(|scope| {
        let start = |url: &str, commit: &str| prefetch.start(scope, url, commit);
        let start: prefetch::Start<'_> = use_prefetch.then_some(&start);
        let result = new_project_in(&cx, dir, tag, &job, installing, start, global, out);
        prefetch.stop();
        result
    })
}

/// The toolchain of Mathlib at `rev`: a branch, a tag or the full hash of
/// a commit. `zan new` in `dir` needs it before the project exists.
/// `None` if Mathlib has no `lean-toolchain` there.
///
/// The URL of Mathlib comes from `LAKE_PKG_URL_MAP`, or else from
/// Reservoir, as in [`new_project`]. zan keeps what it fetches in the
/// store, so [`new_project`] does not fetch it again.
pub(crate) fn mathlib_toolchain(
    cx: &Context,
    dir: &Path,
    rev: &str,
    global: &GlobalArgs,
    out: &Output,
) -> Result<Option<ToolchainVer>, Diagnostic> {
    let url_map = url_map()?;
    let store = Store::open(&cx.dirs.cache).map_err(|e| e.to_diagnostic())?;
    let client = crate::net::client(global)?;
    let api = zan_reservoir::api_url(|name| std::env::var(name).ok());
    let reservoir = Reservoir::new(&client, api, &store)
        .refresh(false)
        .max_age(std::time::Duration::MAX);
    let url = match url_map.get(&lake_name(MATHLIB)) {
        // This path starts at the project, and there is no project yet.
        Some(url) if url.starts_with('.') => return Ok(None),
        Some(url) => url.clone(),
        None => reservoir
            .package(MATHLIB_SCOPE, MATHLIB)
            .map_err(|e| e.to_diagnostic())?
            .and_then(|package| package.git)
            .map(|git| git.url)
            .ok_or_else(|| {
                Diagnostic::new(
                    Code::GitNotFound,
                    format!("Reservoir has no Git repository for {MATHLIB_SCOPE}/{MATHLIB}"),
                )
            })?,
    };
    let mut git = LazyGit::for_command(&store, global)?;
    let mut prober = Prober::new(&store, dir, || Err(invariant("no lakefile to read")));
    let user_urls = user_urls(&[], &url_map);
    let mut source = RealSource::new(
        dir,
        &store,
        &mut git,
        &reservoir,
        &mut prober,
        "",
        user_urls,
        None,
    );
    let wanted = select::Wanted {
        name: MATHLIB,
        url: &url,
        sub_dir: None,
        versions: &[],
        mathlib: true,
    };
    let found = select::at_rev(&wanted, rev, &mut source).map_err(|e| e.to_diagnostic())?;
    let missing = match found {
        Some(_) => None,
        None => zan_resolver::Source::missing_ref(&mut source, &url, rev),
    };
    if let Some(age) = git.age_of_refs(SystemTime::now()) {
        out.note(&format!("zan is offline: {age}"));
    }
    match (found, missing) {
        (Some(found), _) => Ok(found.toolchain),
        (None, Some(e)) => Err(source_diagnostic("", &e)),
        (None, None) => Err(Diagnostic::new(
            Code::GitNotFound,
            format!("{} has no branch or tag `{rev}`", zan_git::redact(&url)),
        )
        .hint("Give a branch, a tag or the full hash of a commit, with 40 digits")),
    }
}

/// How [`new_project`] ended.
#[derive(Debug)]
pub(crate) struct NewProject {
    /// How the update ended.
    pub(crate) ended: Ended,
    /// zan ran the `lake update` of the toolchain, because it does not
    /// know that Lake.
    pub(crate) delegated: bool,
    /// The clones with the files of their commit and no other change: the
    /// directory, relative to the project, and the commit. The cache get
    /// can then use the module hashes that the store saved for them.
    pub(crate) clean: Vec<(String, String)>,
}

/// [`new_project`] with the start of the prefetch.
#[allow(clippy::too_many_arguments)]
fn new_project_in(
    cx: &Context,
    dir: &Path,
    tag: Option<&str>,
    job: &Job,
    installing: Option<&Installing<'_>>,
    prefetch: prefetch::Start<'_>,
    global: &GlobalArgs,
    out: &Output,
) -> Result<NewProject, Diagnostic> {
    let update_toolchain = job.update_toolchain;
    open_session(
        cx,
        global,
        out,
        Some(dir),
        false,
        installing,
        prefetch,
        |session| {
            let ws = session.ws().to_owned();
            let _lock = lock_workspace(&ws, out)?;
            if let Some(tag) = tag
                && let Some(commit) = session.tag_from_store(MATHLIB_SCOPE, MATHLIB, tag)
            {
                show_stored_tag(MATHLIB, tag, &commit, out);
            }
            let mut finished = None;
            let mut last = |last: &Last<'_>, git: &mut LazyGit<'_>| {
                finished = Some(finish(last, git, job, global, out)?);
                Ok(())
            };
            match session.rounds(job, None, &mut last, out)? {
                Rounds::Done => Ok(finished.map_or_else(
                    || NewProject {
                        ended: Ended::Done,
                        delegated: false,
                        clean: Vec::new(),
                    },
                    |finished| NewProject {
                        ended: finished.ended,
                        delegated: false,
                        clean: finished.clean,
                    },
                )),
                Rounds::Unknown { toolchain } => {
                    // Lake installs no toolchain that zan installs now.
                    if let Some(installing) = installing {
                        let _ = (installing.wait)();
                    }
                    // zan gets the build files after this, so the hook of
                    // Mathlib must not get them too.
                    let vars = [hooks::NO_CACHE];
                    delegate(&ws, &toolchain, &[], !update_toolchain, &vars, global, out).map(
                        |ended| NewProject {
                            ended,
                            delegated: true,
                            clean: Vec::new(),
                        },
                    )
                }
            }
        },
    )
}

/// Say that zan took the tag `tag` of `name` from the store, and its
/// commit.
fn show_stored_tag(name: &str, tag: &str, commit: &str, out: &Output) {
    if out.mode() == zan_output::Mode::Json {
        out.event(
            &OutEvent::new("update.stored_tag", out.elapsed_ms())
                .field("package", name)
                .field("tag", tag)
                .field("commit", commit),
        );
        return;
    }
    let short = commit.get(..12).unwrap_or(commit);
    out.summary(&format!(
        "zan took the tag {tag} of {name} from the store: commit {short}. It did not ask the remote"
    ));
}

/// What `zan update`, `zan add` and `zan remove` share: the workspace,
/// the settings, the store, Reservoir and git.
pub(crate) struct Session<'a> {
    /// The directories of zan and the current directory.
    pub(crate) cx: &'a Context,
    /// The global options.
    pub(crate) global: &'a GlobalArgs,
    /// The workspace root.
    pub(crate) found: &'a zan_workspace::Found,
    settings: &'a Settings,
    /// `LAKE_PKG_URL_MAP`.
    pub(crate) url_map: &'a BTreeMap<Name, String>,
    store: &'a Store,
    reservoir: &'a Reservoir<'a>,
    /// The git of zan and the Git store.
    pub(crate) git: LazyGit<'a>,
    /// Refs that zan took from the store in place of `git ls-remote`, by
    /// URL. See [`Session::tag_from_store`].
    known_refs: BTreeMap<String, Refs>,
    /// The toolchain that another thread installs, if any.
    installing: Option<&'a Installing<'a>>,
    /// Starts a prefetch of a Git package that the resolver reads. See
    /// [`prefetch`].
    prefetch: prefetch::Start<'a>,
}

impl fmt::Debug for Session<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("ws", &self.found.dir)
            .finish_non_exhaustive()
    }
}

/// Find the workspace and open the store, Reservoir and git for `f`.
pub(crate) fn with_session<T>(
    global: &GlobalArgs,
    out: &Output,
    f: impl FnOnce(&mut Session<'_>) -> Result<T, Diagnostic>,
) -> Result<T, Diagnostic> {
    let cx = Context::new(global)?;
    open_session(
        &cx,
        global,
        out,
        global.project.as_deref(),
        true,
        None,
        None,
        f,
    )
}

/// [`with_session`] for the workspace at `cx.cwd` or `project`. With
/// `refresh`, zan asks Reservoir each time. Without it, zan uses a saved
/// answer of any age, and asks only when it has none. `installing` is a
/// toolchain that another thread installs. `prefetch` starts the prefetch
/// of a Git package.
///
/// An offline zan takes the refs of a remote from the last answer. After
/// `f`, also when it fails, zan says how old they are.
#[allow(clippy::too_many_arguments)]
fn open_session<T>(
    cx: &Context,
    global: &GlobalArgs,
    out: &Output,
    project: Option<&Path>,
    refresh: bool,
    installing: Option<&Installing<'_>>,
    prefetch: prefetch::Start<'_>,
    f: impl FnOnce(&mut Session<'_>) -> Result<T, Diagnostic>,
) -> Result<T, Diagnostic> {
    let found = zan_workspace::find_root(&cx.cwd, project).map_err(|e| e.to_diagnostic())?;
    let settings = Settings::load(&cx.dirs).map_err(|e| e.to_diagnostic())?;
    let url_map = url_map()?;
    let store = Store::open(&cx.dirs.cache).map_err(|e| e.to_diagnostic())?;
    let client = crate::net::client(global)?;
    let mut reservoir = Reservoir::new(
        &client,
        zan_reservoir::api_url(|name| std::env::var(name).ok()),
        &store,
    )
    .refresh(refresh);
    if !refresh {
        reservoir = reservoir.max_age(std::time::Duration::MAX);
    }
    let mut session = Session {
        cx,
        global,
        found: &found,
        settings: &settings,
        url_map: &url_map,
        store: &store,
        reservoir: &reservoir,
        git: LazyGit::for_command(&store, global)?,
        known_refs: BTreeMap::new(),
        installing,
        prefetch,
    };
    let result = f(&mut session);
    if let Some(age) = session.git.age_of_refs(SystemTime::now()) {
        out.note(&format!("zan is offline: {age}"));
    }
    result
}

/// A toolchain that another thread installs while `zan new` gets the
/// packages.
pub(crate) struct Installing<'a> {
    /// The toolchain, as in `lean-toolchain`.
    pub(crate) name: &'a str,
    /// Wait for the install, and give the directory of the toolchain.
    pub(crate) wait: &'a dyn Fn() -> Result<PathBuf, Diagnostic>,
}

impl fmt::Debug for Installing<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Installing")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// The directory of the toolchain `active`. zan installs it if needed, or
/// waits for `installing` if that is the same toolchain.
fn toolchain_dir(
    cx: &Context,
    global: &GlobalArgs,
    active: &Active,
    installing: Option<&Installing<'_>>,
) -> Result<PathBuf, Diagnostic> {
    if active.location.is_none()
        && let Some(installing) = installing
        && active.name.to_string() == installing.name
    {
        return (installing.wait)();
    }
    crate::proxy::toolchain_dir(cx, global, active)
}

/// What the resolver must do in [`Session::rounds`].
#[derive(Debug)]
pub(crate) struct Job {
    /// The packages to update, as for `lake update NAME...`. Empty means
    /// all.
    pub(crate) to_update: Vec<Name>,
    /// Update `lean-toolchain` from the dependencies.
    pub(crate) update_toolchain: bool,
    /// Show the steps, and change nothing.
    pub(crate) dry_run: bool,
    /// What to do with the `post_update` hooks.
    pub(crate) hooks: HookMode,
    /// Plain `zan update`, or the messages and files of Lake only.
    pub(crate) style: Style,
    /// How zan chooses the revisions.
    pub(crate) resolver: ResolverArg,
}

/// How `zan update` talks and writes `lean-toolchain`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Style {
    /// Plain `zan update`: check the names, warn about pins, show the
    /// changes, and keep the newline of `lean-toolchain`. Lake does none
    /// of this.
    Plain,
    /// `--lake-compat`: the messages of Lake only, and `lean-toolchain`
    /// as Lake writes it.
    Lake,
    /// `zan add`, `zan remove` and `zan new --mathlib`: as `Lake`, with no
    /// message about a toolchain that stays the same.
    Edit,
    /// `zan lock`: keep each pin that is not in `to_update`, and write
    /// the manifest only. A new toolchain is an error, because `zan lock`
    /// does not run the steps or change `lean-toolchain`.
    Lock,
}

/// What the update does with the `post_update` hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HookMode {
    /// Run the hooks. For the hook of Mathlib, say to run `zan cache get`.
    Run,
    /// Run the hooks. The caller gets the build files of Mathlib after the
    /// update, or says why not, so the update does not say to run
    /// `zan cache get`.
    CacheNext,
    /// Do not run the hooks (`--no-hooks`).
    Skip,
}

impl Job {
    /// Whether this is plain `zan update`.
    pub(crate) fn plain(&self) -> bool {
        self.style == Style::Plain
    }

    /// Whether the `PubGrub` solver chooses the revisions.
    pub(crate) fn solves(&self) -> bool {
        self.resolver == ResolverArg::Pubgrub
    }

    /// The job of `zan update` with these arguments.
    pub(crate) fn of(args: &UpdateArgs) -> Job {
        Job {
            to_update: args.packages.iter().map(|p| lake_name(p)).collect(),
            update_toolchain: !args.no_toolchain_update,
            dry_run: args.dry_run,
            hooks: if args.no_hooks {
                HookMode::Skip
            } else {
                HookMode::Run
            },
            style: if args.lake_compat {
                Style::Lake
            } else {
                Style::Plain
            },
            resolver: args.resolver,
        }
    }
}

/// The result of the last round, for the code that writes it.
#[derive(Debug)]
pub(crate) struct Last<'a> {
    /// Where the steps and the files go.
    pub(crate) disk: &'a Disk<'a>,
    /// The new manifest and the steps.
    pub(crate) resolution: &'a zan_resolver::Resolution,
    /// The new `lean-toolchain`, if a round changed it.
    pub(crate) toolchain_file: Option<&'a str>,
    /// The toolchain of the last round.
    pub(crate) toolchain: &'a str,
    /// The toolchain of the last round, to find its directory.
    pub(crate) active: &'a Active,
    /// The directories of zan.
    pub(crate) cx: &'a Context,
    /// The number of `post_update` hooks of each package with hooks, or
    /// `None` if zan could not count them.
    pub(crate) hooks: &'a BTreeMap<String, Option<u64>>,
    /// Whether `lake update` gives the same manifest. zan finds this out
    /// only if there are hooks to run.
    pub(crate) like_lake: bool,
}

impl<'a> Last<'a> {
    /// The steps, without the clones of the packages that the project takes
    /// from the shared directory. See [`crate::shared`].
    pub(crate) fn steps(&self, out: &Output) -> Result<Vec<Step>, Diagnostic> {
        crate::shared::steps_left(
            self.disk.ws,
            &self.resolution.manifest,
            self.toolchain,
            &self.resolution.steps,
            out,
        )
    }

    /// The files to write: `before`, then the manifest, then
    /// `lean-toolchain` if a round changed it. Each has the content at the
    /// start of the run, so [`write_files`] sees a change by another
    /// program.
    pub(crate) fn files(&self, before: &[NewFile<'a>]) -> Vec<NewFile<'a>> {
        let mut new = before.to_vec();
        new.push(
            self.disk
                .start
                .manifest
                .with(self.resolution.text.as_bytes()),
        );
        if let Some(text) = self.toolchain_file {
            new.push(self.disk.start.toolchain.with(text.as_bytes()));
        }
        new
    }
}

/// How [`Session::rounds`] ended.
#[derive(Debug)]
pub(crate) enum Rounds {
    /// The last round is done and written.
    Done,
    /// zan does not know the `lake update` of the toolchain. Nothing is
    /// written. `toolchain` is the toolchain of the first round, which the
    /// real Lake starts from.
    Unknown {
        /// The toolchain.
        toolchain: String,
    },
}

/// The configuration of the root for the toolchain of a round, in place
/// of the lakefile on the disk.
pub(crate) type RootConfig<'r> = dyn Fn(&str) -> Result<PackageConfig, Diagnostic> + 'r;

/// The code that writes the result of the last round.
pub(crate) type Finish<'f> = dyn FnMut(&Last<'_>, &mut LazyGit<'_>) -> Result<(), Diagnostic> + 'f;

/// What `zan add` and `zan remove` give to [`Session::rounds`]: the root
/// from the edited lakefile, and the files as they read them at the start.
pub(crate) struct Given<'g> {
    /// The configuration of the root.
    pub(crate) root: &'g RootConfig<'g>,
    /// The files at the start.
    pub(crate) start: Start,
    /// The toolchain of the first round, as if `lean-toolchain` named it.
    /// `zan upgrade mathlib` gives the toolchain of the new Mathlib, so
    /// that zan reads each package once, with that toolchain. `None` is
    /// the toolchain of the workspace.
    pub(crate) toolchain: Option<String>,
}

impl fmt::Debug for Given<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Given")
            .field("start", &self.start)
            .field("toolchain", &self.toolchain)
            .finish_non_exhaustive()
    }
}

impl<'a> Session<'a> {
    /// Reservoir.
    pub(crate) fn reservoir(&self) -> &'a Reservoir<'a> {
        self.reservoir
    }

    /// The workspace directory.
    pub(crate) fn ws(&self) -> &Path {
        &self.found.dir
    }

    /// The toolchain of the workspace.
    pub(crate) fn active(&self) -> Result<Active, Diagnostic> {
        active::find(self.cx, self.global.toolchain.as_deref(), self.settings)
    }

    /// Take the tag `tag` of the Reservoir package `scope/name` from the
    /// store, if the store has the tag and its commit. The resolver then
    /// does not run `git ls-remote` for the URL of the package. The URL
    /// is the one of `LAKE_PKG_URL_MAP`, or else the one of Reservoir, as
    /// the resolver takes it. Gives the commit of the tag, or `None` if
    /// zan must ask the remote.
    ///
    /// Only a tag that does not move may come from the store, such as a
    /// release tag of Mathlib. The store has the tags of the remote at
    /// its last fetch.
    pub(crate) fn tag_from_store(&mut self, scope: &str, name: &str, tag: &str) -> Option<String> {
        let url = match self.url_map.get(&lake_name(name)) {
            Some(url) => url.clone(),
            None => self.reservoir.package(scope, name).ok()??.git?.url,
        };
        let user_urls = user_urls(&[], self.url_map);
        let remote = source::remote(self.ws(), &url, &user_urls).ok()?;
        let repos = self.git.repos().ok()?;
        let repo = repos.open(&remote).ok()?;
        let found = repo.local_tag(tag).ok()??;
        let commit = found.peeled.clone().unwrap_or_else(|| found.oid.clone());
        if !repo.has(&Rev::parse(&commit).ok()?) {
            return None;
        }
        let refs = Refs {
            head: None,
            refs: vec![Ref {
                name: found.name,
                oid: found.oid,
                peeled: found.peeled,
            }],
        };
        self.known_refs.insert(url, refs);
        Some(commit)
    }

    /// The refs that zan asks the remotes for while the resolver runs:
    /// those of [`refs_wanted`] and of [`reservoir_refs_wanted`] that
    /// zan does not know yet.
    fn early_refs(
        &self,
        input: &Input,
        start: Option<&Start>,
        epoch: UpdateEpoch,
        user_urls: &BTreeSet<String>,
    ) -> EarlyRefs {
        let old = start
            .and_then(|start| start.manifest.bytes.as_deref())
            .and_then(|bytes| zan_manifest::parse(bytes).ok());
        let mut urls = refs_wanted(input);
        urls.extend(reservoir_refs_wanted(input, old.as_ref()));
        let known = epoch.fetches_revisions();
        urls.retain(|url| !(known && self.known_refs.contains_key(url)));
        EarlyRefs::new(&self.found.dir, user_urls, &urls, &self.git)
    }

    /// A source for the toolchain `active`, for `f`.
    pub(crate) fn with_source<T>(
        &mut self,
        active: &Active,
        user_urls: BTreeSet<String>,
        f: impl FnOnce(&mut RealSource<'_, '_, '_>) -> T,
    ) -> T {
        let (cx, global, installing) = (self.cx, self.global, self.installing);
        let ws = self.found.dir.clone();
        let mut prober = Prober::new(self.store, &ws, || {
            toolchain_dir(cx, global, active, installing)
        });
        let name = active.name.to_string();
        let mut source = RealSource::new(
            &ws,
            self.store,
            &mut self.git,
            self.reservoir,
            &mut prober,
            &name,
            user_urls,
            None,
        );
        f(&mut source)
    }

    /// Run the resolver as `lake update` does, in rounds: after a change of
    /// the toolchain, Lake runs again with the new one. With `given`, zan
    /// takes the root and the files at the start from it, else it reads
    /// them in the first round. `finish` writes the result of the last
    /// round.
    pub(crate) fn rounds(
        &mut self,
        job: &Job,
        given: Option<Given<'_>>,
        finish: &mut Finish<'_>,
        out: &Output,
    ) -> Result<Rounds, Diagnostic> {
        let ws = self.found.dir.clone();
        let mut active = self.active()?;
        let original = active.name.to_string();
        // The text of `lean-toolchain` after a change that zan did not
        // write yet.
        let mut toolchain_file: Option<String> = None;
        let (root, mut start) = match given {
            Some(given) => {
                if let Some(name) = given.toolchain {
                    active = active::find_with(self.cx, Some(&name), None, None, self.settings)?;
                    toolchain_file = Some(name);
                }
                (Some(given.root), Some(given.start))
            }
            None => (None, None),
        };
        for _ in 0..MAX_ROUNDS {
            let Some(epoch) = epoch_of(&active.name.to_string(), out) else {
                return Ok(Rounds::Unknown {
                    toolchain: original,
                });
            };
            let wanted = Wanted {
                job,
                root,
                active: &active,
                epoch,
                toolchain_file: toolchain_file.as_deref(),
            };
            let round = self.round(&wanted, &mut start, out)?;
            let disk = Disk {
                ws: &ws,
                root: &round.input.root,
                user_urls: &round.user_urls,
                start: start.as_ref().ok_or_else(|| invariant("no first round"))?,
            };
            match round.outcome {
                Outcome::Done(resolution) => {
                    if job.plain() {
                        let warnings = round.conflicts.warnings(&resolution, job.solves());
                        for warning in warnings {
                            out.warn_diagnostic(&warning);
                        }
                    }
                    let text = toolchain_file.as_deref();
                    let text = text.map(|name| toolchain_text(job, name, disk.start));
                    let last = Last {
                        disk: &disk,
                        resolution: &resolution,
                        toolchain_file: text.as_deref(),
                        toolchain: &active.name.to_string(),
                        active: &active,
                        cx: self.cx,
                        hooks: &round.hooks,
                        like_lake: round.like_lake,
                    };
                    finish(&last, &mut self.git)?;
                    if !job.dry_run {
                        crate::proxy::note_project(self.cx, &ws, last.toolchain);
                    }
                    return Ok(Rounds::Done);
                }
                Outcome::Restart { toolchain, steps } => {
                    let new = toolchain.to_string();
                    if job.style == Style::Lock {
                        return Err(Error::NewToolchain {
                            toolchain: new,
                            names: job.to_update.clone(),
                        }
                        .into());
                    }
                    // The solver changes nothing before the last round, so a
                    // dry run can go on.
                    if job.dry_run && !job.solves() {
                        if !job.plain() {
                            show_plan(&steps::changing(&ws, &mut self.git, &steps)?, out);
                        }
                        out.summary(&format!(
                            "would write {new} to {TOOLCHAIN_FILE}; Lake then runs again with it, so the rest is not known"
                        ));
                        return Ok(Rounds::Done);
                    }
                    run_steps(&disk, &mut self.git, &steps, out)?;
                    if matches!(Rules::of(&new), Rules::Unknown) {
                        // zan wrote no file yet, so the real Lake starts
                        // from the old toolchain.
                        return Ok(Rounds::Unknown {
                            toolchain: original,
                        });
                    }
                    out.note(&format!(
                        "the toolchain is now {new}, so zan runs the update again"
                    ));
                    active = active::find_with(self.cx, Some(&new), None, None, self.settings)?;
                    toolchain_file = Some(new);
                }
            }
        }
        Err(Error::TooManyRestarts {
            toolchain: active.name.to_string(),
        }
        .into())
    }

    /// Check the names to update before zan runs the real `lake update`
    /// of `toolchain`. zan reads the `require`s of a `lakefile.toml` root.
    /// It does not run a `lakefile.lean` for them: the user did not ask
    /// zan to run code. Then only the manifest counts.
    fn check_names_for_lake(&mut self, job: &Job, toolchain: &str) -> Result<(), Diagnostic> {
        if job.to_update.is_empty() {
            return Ok(());
        }
        let ws = self.found.dir.clone();
        let (requires, manifest_file) = match self.found.lang {
            ConfigLang::Toml => {
                let mut reader = Lakefiles::new(Some(toolchain));
                let config = reader
                    .read(&root_at(&ws, self.found))
                    .map_err(|e| e.to_diagnostic())?;
                let names: Vec<Name> = config.requires.iter().map(|r| r.name.clone()).collect();
                let file = config
                    .manifest_file
                    .unwrap_or_else(|| zan_manifest::DEFAULT_MANIFEST_FILE.to_owned());
                (Some(names), file)
            }
            ConfigLang::Lean => (None, zan_manifest::DEFAULT_MANIFEST_FILE.to_owned()),
        };
        let old = Snapshot::take(&ws, &manifest_file)?
            .bytes
            .and_then(|bytes| zan_manifest::parse(&bytes).ok());
        plain::check_names(&job.to_update, requires.as_deref(), old.as_ref())?;
        Ok(())
    }

    /// Read the root and run the resolver with the toolchain of `wanted`.
    /// The first round also reads the files at the start, and cleans the
    /// packages directory after a kill.
    fn round(
        &mut self,
        wanted: &Wanted<'_>,
        start: &mut Option<Start>,
        out: &Output,
    ) -> Result<Round, Diagnostic> {
        let ws = self.found.dir.clone();
        let name = wanted.active.name.to_string();
        let (cx, global, active) = (self.cx, self.global, wanted.active);
        let installing = self.installing;
        // One prober for the round, so zan probes the root once.
        let mut prober = Prober::new(self.store, &ws, || {
            toolchain_dir(cx, global, active, installing)
        });
        // `zan add` and `zan remove` give the root.
        if wanted.root.is_none() {
            prober = prober.for_update();
        }
        let first = start.is_none();
        let config = match wanted.root {
            Some(root) => root(&name)?,
            None => read_root(&ws, self.found, &name, &mut prober, first, out)?,
        };
        let root_hooks = config.post_update_hooks;
        let root = root_of(config, self.found);
        if first {
            let at_start = start_of(&ws, &root, wanted.job.dry_run, out)?;
            if wanted.job.plain() {
                let requires: Vec<Name> = root.requires.iter().map(|r| r.name.clone()).collect();
                let old = at_start
                    .manifest
                    .bytes
                    .as_deref()
                    .and_then(|bytes| zan_manifest::parse(bytes).ok());
                plain::check_names(&wanted.job.to_update, Some(&requires), old.as_ref())?;
            }
            *start = Some(at_start);
        }
        let user_urls = user_urls(&root.requires, self.url_map);
        let input = input_of(
            wanted.job,
            &ws,
            root,
            self.url_map,
            wanted.epoch,
            &mut self.git,
        )?;
        let mut events = Vec::new();
        let early = self.early_refs(&input, start.as_ref(), wanted.epoch, &user_urls);
        let mut source = RealSource::new(
            &ws,
            self.store,
            &mut self.git,
            self.reservoir,
            &mut prober,
            &name,
            user_urls.clone(),
            wanted.toolchain_file.map(str::to_owned),
        );
        give_known_refs(&mut source, &self.known_refs, wanted.epoch);
        if let Some(prefetch) = self.prefetch {
            source.prefetch_packages(prefetch);
        }
        source.early_refs(&early);
        let result = early.during(|| choose(wanted, &input, &mut source, &mut events, out));
        // zan shows the conflicts of pins of the last round only: each
        // round can meet them again.
        let (mut conflicts, events) = Conflicts::split(events);
        if matches!(result, Ok(Outcome::Done(_))) && wanted.job.plain() && global.verbose == 0 {
            conflicts.keep_important(&wanted.job.to_update, &input.root.requires, &mut source);
        }
        let mut hooks = std::mem::take(&mut source.hooks);
        if root_hooks != Some(0) {
            hooks.insert(input.root.name.to_string_unescaped(), root_hooks);
        }
        let like_lake = match &result {
            Ok(Outcome::Done(ours))
                if wanted.job.solves()
                    && wanted.job.hooks != HookMode::Skip
                    && hooks::any(&hooks, ours) =>
            {
                solve::like_lake(&input, wanted.epoch, &mut source, ours)
            }
            _ => true,
        };
        for event in &events {
            show_event(event, wanted.job, out);
        }
        Ok(Round {
            outcome: result?,
            input,
            user_urls,
            hooks,
            conflicts,
            like_lake,
        })
    }
}

/// An internal error: a check in zan failed.
fn invariant(what: &str) -> Diagnostic {
    Diagnostic::new(Code::Invariant, format!("zan update: {what}"))
}

/// Take the lock of the workspace `ws`, `.lake/zan/lock`. Each command
/// that writes the manifest or `lean-toolchain` holds it until it ends:
/// `zan update`, `zan add` and `zan remove`. If another zan holds it, zan
/// says so and waits, up to `ZAN_LOCK_TIMEOUT`.
pub(crate) fn lock_workspace(ws: &Path, out: &Output) -> Result<LockFile, Diagnostic> {
    let path = LOCK
        .iter()
        .fold(ws.to_path_buf(), |path, part| path.join(part));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(commit::io_error("create", dir))?;
    }
    LockOptions::exclusive()
        .lock(&path, |holder| {
            let who = holder.map_or_else(String::new, |pid| format!(" (process {pid})"));
            out.note(&format!(
                "another zan{who} changes this workspace; zan waits for it"
            ));
        })
        .map_err(|e| Error::Lock(e).into())
}

/// What one round of [`Session::rounds`] needs.
struct Wanted<'w> {
    job: &'w Job,
    root: Option<&'w RootConfig<'w>>,
    active: &'w Active,
    epoch: UpdateEpoch,
    /// The new `lean-toolchain`, if an earlier round changed it.
    toolchain_file: Option<&'w str>,
}

/// What one round gives.
struct Round {
    /// The input of the resolver.
    input: Input,
    /// The URLs that the user wrote.
    user_urls: BTreeSet<String>,
    /// The number of `post_update` hooks of each package with hooks, or
    /// `None` if zan could not count them.
    hooks: BTreeMap<String, Option<u64>>,
    /// The result of the resolver.
    outcome: Outcome,
    /// The conflicts of pins that the resolver met. In a plain run with
    /// no `-v`, only the ones that need the user.
    conflicts: Conflicts,
    /// Whether `lake update` gives the same manifest.
    like_lake: bool,
}

/// Choose the revisions of the dependencies with the resolver of the job.
fn choose(
    wanted: &Wanted<'_>,
    input: &Input,
    source: &mut dyn zan_resolver::Source,
    events: &mut Vec<zan_resolver::Event>,
    out: &Output,
) -> Result<Outcome, Diagnostic> {
    if wanted.job.solves() {
        return solve::choose(input, wanted.epoch, source, events, out);
    }
    zan_resolver::resolve(input, wanted.epoch, source, events).map_err(|e| e.to_diagnostic())
}

/// The text of `lean-toolchain` for the toolchain `name`.
fn toolchain_text(job: &Job, name: &str, start: &Start) -> String {
    if job.plain() {
        plain::toolchain_text(name, start.toolchain.bytes.as_deref())
    } else {
        name.to_owned()
    }
}

/// What zan read at the start of the run, before it changed anything.
#[derive(Debug)]
pub(crate) struct Start {
    /// The manifest of the root.
    pub(crate) manifest: Snapshot,
    /// `lean-toolchain`.
    pub(crate) toolchain: Snapshot,
}

/// Read the files at the start of the run. Without `dry_run`, also clean
/// the packages directory after a kill.
fn start_of(ws: &Path, root: &Root, dry_run: bool, out: &Output) -> Result<Start, Diagnostic> {
    if !dry_run {
        for warning in steps::tidy(ws, &root.packages_dir)? {
            out.warn_diagnostic(&warning);
        }
    }
    Ok(Start {
        manifest: Snapshot::take(ws, &root.manifest_file)?,
        toolchain: Snapshot::take(ws, TOOLCHAIN_FILE)?,
    })
}

/// The rules for the toolchain `name`. `None` if zan does not know them.
fn epoch_of(name: &str, out: &Output) -> Option<UpdateEpoch> {
    match Rules::of(name) {
        Rules::Known(epoch) => Some(epoch),
        Rules::Newer(epoch) => {
            let version = name.rsplit_once(':').map_or(name, |(_, v)| v);
            let (major, minor) = NEWEST_KNOWN;
            out.warn(&format!(
                "zan knows `lake update` up to v{major}.{minor}; it uses that behaviour for {version}"
            ));
            Some(epoch)
        }
        Rules::Unknown => None,
    }
}

/// Finish the write of the files that an earlier run of zan started.
///
/// This can change the manifest and `lean-toolchain`. So with `--locked`
/// or `--frozen` it is an error if there is such a write.
pub(crate) fn recover(ws: &Path, global: &GlobalArgs, out: &Output) -> Result<(), Diagnostic> {
    if let Some(hold) = Hold::of(global)
        && (commit::pending(ws) || journal::pending(ws)?)
    {
        return Err(hold
            .diagnostic(
                "an earlier run of zan stopped in the middle of a write, and zan must finish it",
            )
            .hint(hold.run_without("the same command")));
    }
    journal::clean_temps(ws);
    for rel in commit::recover(ws)? {
        out.note(&format!(
            "zan finished the write of {rel} that an earlier run of zan started"
        ));
    }
    let back = journal::roll_back(ws, journal::Author::Found)?;
    if !back.is_empty() {
        out.note(&format!(
            "a `zan upgrade` stopped before it was done, so zan put back the old {}",
            back.join(", ")
        ));
        out.note(
            "`.lake/packages` can have the new revisions. `lake build` checks out the revisions of the manifest",
        );
    }
    Ok(())
}

/// The input of one round. With the rules of old toolchains, zan also
/// gives the clones that are on disk.
fn input_of(
    job: &Job,
    ws: &Path,
    root: Root,
    url_map: &BTreeMap<Name, String>,
    epoch: UpdateEpoch,
    git: &mut LazyGit<'_>,
) -> Result<Input, Diagnostic> {
    let clones = if epoch.fetches_revisions() {
        BTreeMap::new()
    } else {
        existing_clones(ws, &root.packages_dir, git)?
    };
    Ok(Input {
        to_update: job.to_update.clone(),
        keep_pins: job.style == Style::Lock,
        update_toolchain: job.update_toolchain,
        url_map: url_map.clone(),
        clones,
        root,
    })
}

/// The root as the resolver takes it.
fn root_of(config: PackageConfig, found: &zan_workspace::Found) -> Root {
    Root {
        name: config.name,
        config_file: found.config_file().to_owned(),
        manifest_file: config
            .manifest_file
            .unwrap_or_else(|| zan_manifest::DEFAULT_MANIFEST_FILE.to_owned()),
        requires: config.requires,
        lake_dir: zan_manifest::DEFAULT_LAKE_DIR.to_owned(),
        packages_dir: zan_resolver::path::normalize(
            config
                .packages_dir
                .as_deref()
                .unwrap_or(DEFAULT_PACKAGES_DIR),
        ),
        fixed_toolchain: config.fixed_toolchain,
    }
}

/// Where the steps and the files of a round go.
#[derive(Debug)]
pub(crate) struct Disk<'a> {
    /// The workspace directory.
    pub(crate) ws: &'a Path,
    /// The root as the resolver took it.
    pub(crate) root: &'a Root,
    /// The URLs that the user wrote. They can be local paths.
    pub(crate) user_urls: &'a BTreeSet<String>,
    /// The files at the start of the run.
    pub(crate) start: &'a Start,
}

/// The last round of `zan update`: run the steps, then write the manifest
/// and `lean-toolchain` together, then run the `post_update` hooks. A dry
/// run only shows them.
fn finish(
    last: &Last<'_>,
    git: &mut LazyGit<'_>,
    job: &Job,
    global: &GlobalArgs,
    out: &Output,
) -> Result<Finished, Diagnostic> {
    let new = last.files(&[]);
    let rows = if job.plain() {
        for warning in
            plain::inherited_warnings(&job.to_update, &last.disk.root.requires, last.resolution)
        {
            out.warn_diagnostic(&warning);
        }
        let old = last
            .disk
            .start
            .manifest
            .bytes
            .as_deref()
            .and_then(|bytes| zan_manifest::parse(bytes).ok());
        plain::changes(
            old.as_ref(),
            &last.resolution.manifest,
            &last.resolution.origins,
        )
    } else {
        Vec::new()
    };
    if job.dry_run {
        let steps = steps::changing(last.disk.ws, git, &last.resolution.steps)?;
        let files: Vec<&str> = new
            .iter()
            .filter(|file| file.old != Some(file.bytes))
            .map(|file| file.rel)
            .collect();
        if job.plain() {
            plain::show_changes(&rows, out);
        }
        // In plain mode, the table shows the packages that move. With no
        // change of a file it is empty, but a clone can be missing or at
        // another commit.
        if !job.plain() || files.is_empty() {
            show_plan(&steps, out);
        }
        for file in &files {
            out.summary(&format!("would write {file}"));
        }
        out.data(json!({ "would_write": files, "would_change": steps.len() }));
        if files.is_empty() {
            out.summary(if job.plain() && steps.is_empty() {
                "Already up to date: zan would write no file"
            } else {
                "the manifest is up to date"
            });
        }
        hooks::show_plan(last, job, global, out);
        return Ok(Finished {
            ended: Ended::Done,
            clean: Vec::new(),
        });
    }
    hooks::check(last, job, global)?;
    let Ran { changed, clean } = run_steps(last.disk, git, &last.steps(out)?, out)?;
    let written = commit::write_files(last.disk.ws, &new)?;
    if job.plain() {
        plain::show_changes(&rows, out);
        if written.is_empty() && changed == 0 && out.mode() != zan_output::Mode::Json {
            let count = last.resolution.manifest.packages.len();
            out.summary(&format!(
                "Already up to date ({count} {} checked in {}ms)",
                if count == 1 { "package" } else { "packages" },
                out.elapsed_ms()
            ));
        } else {
            show_written(&written, changed, out);
        }
    } else {
        show_written(&written, changed, out);
    }
    let ended = hooks::run(last, job, &written, global, out)?;
    // A hook can change any file, so after one no clone is known clean.
    let clean = match ended {
        Ended::Done => clean,
        Ended::Lake(_) => Vec::new(),
    };
    Ok(Finished { ended, clean })
}

/// How [`finish`] ended.
#[derive(Debug)]
struct Finished {
    /// How the update ended.
    ended: Ended,
    /// The clones with the files of their commit and no other change, as
    /// [`Ran::clean`] has them. Empty when a hook ran.
    clean: Vec<(String, String)>,
}

/// The commit of each Git package in the old manifest, by the directory of
/// its clone in `packages_dir`.
pub(crate) fn known_revs(manifest: Option<&[u8]>, packages_dir: &str) -> BTreeMap<String, Rev> {
    let Some(manifest) = manifest.and_then(|bytes| zan_manifest::parse(bytes).ok()) else {
        return BTreeMap::new();
    };
    manifest
        .packages
        .iter()
        .filter_map(|entry| match &entry.source {
            zan_manifest::Source::Git { rev, .. } => Some((
                zan_resolver::path::join(packages_dir, &entry.name.to_string_unescaped()),
                Rev::parse(rev).ok()?,
            )),
            zan_manifest::Source::Path { .. } => None,
        })
        .collect()
}

/// Read the lakefile of the root. With `show`, zan shows the warnings
/// about it. zan shows no warning about the lakefile of a dependency:
/// the user cannot change it.
fn read_root(
    ws: &Path,
    found: &zan_workspace::Found,
    toolchain: &str,
    prober: &mut Prober<'_>,
    show: bool,
    out: &Output,
) -> Result<PackageConfig, Diagnostic> {
    let at = root_at(ws, found);
    match found.lang {
        ConfigLang::Toml => {
            let mut reader = Lakefiles::new(Some(toolchain));
            let config = reader.read(&at);
            if show {
                for warning in reader.warnings() {
                    out.warn_diagnostic(warning);
                }
            }
            config.map_err(|e| e.to_diagnostic())
        }
        ConfigLang::Lean => {
            let (probe, lean) = prober.project().map_err(|e| source_diagnostic("", &e))?;
            let mut reader = ProbeReader::new(probe, lean);
            let config = reader.read(&at);
            if show {
                for (_, messages) in reader.messages() {
                    out.summary(messages.trim_end());
                }
            }
            config.map_err(|e| e.to_diagnostic())
        }
    }
}

/// The Git URLs of the `require`s of the root whose refs the resolver
/// asks for: each one that it updates, with a revision that is not a
/// commit. `LAKE_PKG_URL_MAP` changes the URL, as in the resolver.
fn refs_wanted(input: &Input) -> Vec<String> {
    input
        .root
        .requires
        .iter()
        .filter(|r| input.to_update.is_empty() || input.to_update.contains(&r.name))
        .filter_map(|r| match &r.source {
            Some(RequireSource::Git { url, rev, .. }) => {
                let commit = rev.as_deref().is_some_and(|rev| {
                    rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit())
                });
                (!commit).then(|| input.url_map.get(&r.name).unwrap_or(url).clone())
            }
            _ => None,
        })
        .collect()
}

/// Give `source` the refs `known` that zan knows from the store.
fn give_known_refs(
    source: &mut RealSource<'_, '_, '_>,
    known: &BTreeMap<String, Refs>,
    epoch: UpdateEpoch,
) {
    // Lake before v4.35 lists all refs of a clone, so the refs of one tag
    // are not enough there.
    if epoch.fetches_revisions() {
        for (url, refs) in known {
            source.know_refs(url, refs.clone());
        }
    }
}

/// The Git URLs of the `require`s of the root with no source whose refs
/// the resolver asks for, as [`refs_wanted`] gives them. Reservoir gives
/// the URL of such a package, so zan takes the URL that the manifest
/// `old` has for it. The resolver asks Reservoir and the remote one after
/// the other, and with this guess zan asks the remote while the resolver
/// waits for Reservoir. A guess that is wrong costs one question.
fn reservoir_refs_wanted(input: &Input, old: Option<&zan_manifest::Manifest>) -> Vec<String> {
    let Some(old) = old else {
        return Vec::new();
    };
    input
        .root
        .requires
        .iter()
        .filter(|r| r.source.is_none() && !r.scope.is_empty())
        .filter(|r| input.to_update.is_empty() || input.to_update.contains(&r.name))
        .filter_map(|r| {
            // A version range gives a commit, and the resolver asks for
            // no refs then.
            let rev = match &r.version {
                InputVer::Git(rev) => Some(rev.as_str()),
                InputVer::None => None,
                InputVer::Ver(_) | InputVer::Unsupported(_) => return None,
            };
            if rev.is_some_and(|rev| rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                return None;
            }
            let entry = old
                .packages
                .iter()
                .find(|e| e.name == r.name && e.scope == r.scope)?;
            let zan_manifest::Source::Git { url, .. } = &entry.source else {
                return None;
            };
            Some(input.url_map.get(&r.name).unwrap_or(url).clone())
        })
        .collect()
}

/// Where the lakefile of the root is.
fn root_at<'w>(ws: &'w Path, found: &'w zan_workspace::Found) -> ConfigAt<'w> {
    ConfigAt {
        ws_dir: ws,
        rel_dir: ".",
        file: found.config_file(),
        lang: found.lang,
        name: None,
        idx: 0,
    }
}

/// The URLs that the user wrote: the Git `require`s of the root and the
/// values of `LAKE_PKG_URL_MAP`. Only these can be local paths.
pub(crate) fn user_urls(
    requires: &[Require],
    url_map: &BTreeMap<Name, String>,
) -> BTreeSet<String> {
    let mut urls: BTreeSet<String> = url_map.values().cloned().collect();
    for require in requires {
        if let Some(RequireSource::Git { url, .. }) = &require.source {
            urls.insert(url.clone());
        }
    }
    urls
}

/// The clones in the packages directory, for Lake before v4.35, which
/// looks at them.
fn existing_clones(
    ws: &Path,
    packages_dir: &str,
    git: &mut LazyGit<'_>,
) -> Result<BTreeMap<String, ExistingClone>, Diagnostic> {
    let dir = native(ws, packages_dir);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => {
            return Err(Error::Io {
                op: "read",
                path: dir,
                source: e,
            }
            .into());
        }
    };
    let mut clones = BTreeMap::new();
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        if name.starts_with('.') || !is_dir {
            continue;
        }
        let git = git.git().map_err(|e| e.to_diagnostic())?;
        let state = git
            .clone_state(&entry.path())
            .map_err(|e| e.to_diagnostic())?;
        // A clone with no `origin` does not match any URL, so Lake makes
        // it again. zan leaves it out, which gives the same result.
        if let Some(zan_git::CloneState {
            head,
            origin: Some(url),
        }) = state
        {
            clones.insert(
                zan_resolver::path::join(packages_dir, &name),
                ExistingClone {
                    url,
                    commit: head.map(|h| h.as_str().to_owned()),
                },
            );
        }
    }
    Ok(clones)
}

/// `LAKE_PKG_URL_MAP`: a JSON object from package names to URLs.
pub(crate) fn url_map() -> Result<BTreeMap<Name, String>, Error> {
    let Some(text) = std::env::var_os("LAKE_PKG_URL_MAP") else {
        return Ok(BTreeMap::new());
    };
    let bad = |reason: String| Error::UrlMap { reason };
    let value: serde_json::Value =
        serde_json::from_str(&text.to_string_lossy()).map_err(|e| bad(e.to_string()))?;
    let serde_json::Value::Object(map) = value else {
        return Err(bad("it is not an object".to_owned()));
    };
    map.into_iter()
        .map(|(name, url)| match url {
            serde_json::Value::String(url) => Ok((lake_name(&name), url)),
            _ => Err(bad(format!("the value of `{name}` is not a string"))),
        })
        .collect()
}

/// Clone each Git package of the manifest in `ws` that is not on disk, at
/// the commit of the manifest. Lake does this when it loads a workspace,
/// for example in `lake env` after a fresh `git clone`. zan does it with
/// its Git store, so it needs no toolchain and no Lake. A clone that is on
/// disk stays as it is, and zan writes no manifest. Gives the number of
/// clones that zan made.
///
/// With `--offline`, zan makes the clones from the store. If the store does
/// not have a commit, the error names the package, the commit and its URL.
pub(crate) fn clone_missing(
    ws: &Path,
    store: &Store,
    global: &GlobalArgs,
    out: &Output,
) -> Result<usize, Diagnostic> {
    let _lock = lock_workspace(ws, out)?;
    recover(ws, global, out)?;
    let path = ws.join(zan_manifest::DEFAULT_MANIFEST_FILE);
    let bytes = std::fs::read(&path).map_err(commit::io_error("read", &path))?;
    let manifest =
        zan_manifest::parse(&bytes).map_err(|e| e.to_diagnostic(&path.display().to_string()))?;
    let packages_dir = zan_resolver::path::normalize(
        manifest
            .packages_dir
            .as_deref()
            .unwrap_or(DEFAULT_PACKAGES_DIR),
    );
    for warning in steps::tidy(ws, &packages_dir)? {
        out.warn_diagnostic(&warning);
    }
    let known = known_revs(Some(&bytes), &packages_dir);
    // The entries that are not inherited come from the `require`s of the
    // root, so their URLs are the URLs that the user wrote.
    let user_urls: BTreeSet<String> = manifest
        .packages
        .iter()
        .filter(|entry| !entry.inherited)
        .filter_map(|entry| match &entry.source {
            zan_manifest::Source::Git { url, .. } => Some(url.clone()),
            zan_manifest::Source::Path { .. } => None,
        })
        .collect();
    let steps: Vec<Step> = manifest
        .packages
        .iter()
        .filter_map(|entry| {
            let zan_manifest::Source::Git { url, rev, .. } = &entry.source else {
                return None;
            };
            let dir = zan_resolver::path::join(&packages_dir, &entry.name.to_string_unescaped());
            if std::fs::symlink_metadata(native(ws, &dir)).is_ok() {
                return None;
            }
            Some(Step::Checkout {
                dir,
                url: url.clone(),
                commit: rev.clone(),
            })
        })
        .collect();
    let git = LazyGit::for_command(store, global)?;
    let mut runner = Runner::new(ws, &packages_dir, &git, &user_urls, &known);
    let result = runner.run_all(&steps);
    for warning in &runner.warnings {
        out.warn_diagnostic(warning);
    }
    result?;
    Ok(steps.len())
}

/// What [`run_steps`] did.
#[derive(Debug, Default)]
pub(crate) struct Ran {
    /// The number of steps that changed the disk. A clone that is at its
    /// commit does not count.
    pub(crate) changed: usize,
    /// The clones with the files of their commit and no other change, as
    /// [`Runner`] lists them: the directory, relative to the workspace,
    /// and the commit.
    pub(crate) clean: Vec<(String, String)>,
}

/// Run the steps of a round.
pub(crate) fn run_steps(
    disk: &Disk<'_>,
    git: &mut LazyGit<'_>,
    steps: &[Step],
    out: &Output,
) -> Result<Ran, Diagnostic> {
    let packages_dir = &disk.root.packages_dir;
    let known = known_revs(disk.start.manifest.bytes.as_deref(), packages_dir);
    let mut runner = Runner::new(disk.ws, packages_dir, git, disk.user_urls, &known);
    let result = runner.run_all(steps);
    for warning in &runner.warnings {
        out.warn_diagnostic(warning);
    }
    result?;
    Ok(Ran {
        changed: runner.changed,
        clean: runner.clean,
    })
}

/// Run the real `lake update` of the toolchain `toolchain`. It asks the
/// remotes, so an offline zan gives Z0101 and does not start it. Lake
/// gets the environment variables `vars` in addition to those of zan.
fn delegate(
    ws: &Path,
    toolchain: &str,
    packages: &[String],
    keep_toolchain: bool,
    vars: &[(&str, &str)],
    global: &GlobalArgs,
    out: &Output,
) -> Result<Ended, Diagnostic> {
    if global.offline {
        return Err(Diagnostic::new(
            Code::OfflineMissing,
            format!(
                "only the real `lake update` can update the packages for {toolchain}, and offline mode is on"
            ),
        )
        .detail("`lake update` asks the Git remote of each package for its refs")
        .hint("Run the same command once without --offline"));
    }
    out.note(&format!(
        "zan does not know the `lake update` of {toolchain}, so it runs the `lake update` of the toolchain"
    ));
    let mut lake_args = vec!["update"];
    lake_args.extend(packages.iter().map(String::as_str));
    if keep_toolchain {
        lake_args.push("--keep-toolchain");
    }
    let status =
        crate::proxy::lake_with_vars_in(ws, global.toolchain.as_deref(), &lake_args, vars, global)?;
    Ok(Ended::Lake(status))
}

/// Show a message of the resolver as Lake prints it, if [`shows`] says so.
fn show_event(event: &zan_resolver::Event, job: &Job, out: &Output) {
    if !shows(event, job.style, out.mode() == zan_output::Mode::Json) {
        return;
    }
    if let Some(text) = event_text(event, job) {
        show_message(event.level(), &text, out);
    }
}

/// The text of `event` for `job`: Lake's text, except for a new
/// toolchain when `job` does not write `lean-toolchain`. `zan lock` then
/// stops with an error, so it says nothing here, and a dry run says that
/// it would update the toolchain.
fn event_text(event: &zan_resolver::Event, job: &Job) -> Option<String> {
    match event {
        zan_resolver::Event::ToolchainUpdate { .. } if job.style == Style::Lock => None,
        zan_resolver::Event::ToolchainUpdate { toolchain } if job.dry_run => {
            Some(format!("would update toolchain to '{toolchain}'"))
        }
        _ => Some(event.to_string()),
    }
}

/// Whether zan shows `event`. Only plain `zan update` shows the notes of
/// zan. Only `--lake-compat` and the JSON output say that the toolchain
/// stays the same: `zan upgrade` runs the resolver after it chose the new
/// toolchain, and there "toolchain not updated" is wrong.
fn shows(event: &zan_resolver::Event, style: Style, json: bool) -> bool {
    if matches!(event, zan_resolver::Event::ToolchainUpToDate) {
        return json || style == Style::Lake;
    }
    event.from_lake() || style == Style::Plain
}

/// Show a message about the choices of the resolver.
fn show_message(level: Level, message: &str, out: &Output) {
    let name = match level {
        Level::Info => "info",
        Level::Warning => "warning",
        Level::Note => "note",
    };
    if out.mode() == zan_output::Mode::Json {
        out.event(
            &OutEvent::new("update.message", out.elapsed_ms())
                .field("level", name)
                .field("message", message),
        );
        return;
    }
    match level {
        Level::Warning => out.warn(message),
        _ => out.summary(&format!("{name}: {message}")),
    }
}

/// Show the steps that a real run would run, for a dry run.
fn show_plan(steps: &[&Step], out: &Output) {
    for step in steps {
        let line = match step {
            Step::MovePackagesDir { from, to } => format!("would rename {from} to {to}"),
            Step::Checkout { dir, url, commit } => format!(
                "would check out {commit} of {} in {dir}",
                zan_git::redact(url)
            ),
            Step::Copy { from, to } => format!("would copy {from} to {to}"),
        };
        if out.mode() == zan_output::Mode::Json {
            out.event(&OutEvent::new("update.step", out.elapsed_ms()).field("message", line));
        } else {
            out.summary(&line);
        }
    }
}

/// Show the files that zan wrote. `changed` is the number of steps that
/// changed the packages directory.
fn show_written(written: &[String], changed: usize, out: &Output) {
    if out.mode() == zan_output::Mode::Json {
        out.done_inside(
            &["update"],
            &OutEvent::new("update.done", out.elapsed_ms())
                .field("written", written.to_vec())
                .field("changed", changed),
        );
    } else if written.is_empty() {
        out.summary("the manifest is up to date");
    } else {
        out.summary(&format!("wrote {}", written.join(" and ")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_revs_come_from_the_old_manifest() {
        let rev = "0123456789abcdef0123456789abcdef01234567";
        let text = format!(
            r#"{{"version": "1.1.0", "packagesDir": ".lake/packages", "name": "app", "lakeDir": ".lake",
                "packages": [
                  {{"type": "git", "url": "https://example.invalid/a", "rev": "{rev}", "name": "«a.b»",
                    "manifestFile": "lake-manifest.json", "inputRev": "main", "inherited": false,
                    "configFile": "lakefile.toml", "scope": ""}},
                  {{"type": "path", "dir": "sub", "name": "sub", "manifestFile": "lake-manifest.json",
                    "inherited": false, "configFile": "lakefile.toml", "scope": ""}}]}}"#
        );
        let known = known_revs(Some(text.as_bytes()), ".lake/packages");
        assert_eq!(known.len(), 1);
        assert_eq!(known[".lake/packages/a.b"].as_str(), rev);
        assert!(known_revs(Some(b"not json"), ".lake/packages").is_empty());
        assert!(known_revs(None, ".lake/packages").is_empty());
    }

    #[test]
    fn only_lake_compat_and_json_say_that_the_toolchain_stays() {
        let same = zan_resolver::Event::ToolchainUpToDate;
        assert!(shows(&same, Style::Lake, false));
        for style in [Style::Plain, Style::Edit, Style::Lock] {
            assert!(!shows(&same, style, false), "{style:?}");
            assert!(shows(&same, style, true), "{style:?}");
        }
        let none = zan_resolver::Event::ToolchainNoInfo;
        assert!(shows(&none, Style::Edit, false));
    }

    #[test]
    fn only_a_job_that_writes_lean_toolchain_says_that_it_updates_it() {
        let toolchain = ToolchainVer::from_file("leanprover/lean4:v4.38.0-rc2");
        let event = zan_resolver::Event::ToolchainUpdate { toolchain };
        let job = |style, dry_run| Job {
            to_update: Vec::new(),
            update_toolchain: true,
            dry_run,
            hooks: HookMode::Run,
            style,
            resolver: ResolverArg::Lake,
        };
        let lake = "updating toolchain to 'leanprover/lean4:v4.38.0-rc2'";
        let would = "would update toolchain to 'leanprover/lean4:v4.38.0-rc2'";
        for style in [Style::Plain, Style::Lake, Style::Edit] {
            assert_eq!(
                event_text(&event, &job(style, false)).as_deref(),
                Some(lake)
            );
            assert_eq!(
                event_text(&event, &job(style, true)).as_deref(),
                Some(would)
            );
        }
        assert_eq!(event_text(&event, &job(Style::Lock, false)), None);
        assert_eq!(event_text(&event, &job(Style::Lock, true)), None);
        let same = zan_resolver::Event::ToolchainUpToDate;
        assert_eq!(
            event_text(&same, &job(Style::Lock, true)).as_deref(),
            Some("toolchain not updated; already up-to-date")
        );
    }

    #[test]
    fn the_url_of_a_reservoir_package_comes_from_the_old_manifest() {
        let url = "https://github.com/leanprover-community/mathlib4";
        let text = format!(
            r#"{{"version": "1.1.0", "packagesDir": ".lake/packages", "name": "app", "lakeDir": ".lake",
                "packages": [
                  {{"type": "git", "url": "{url}", "rev": "0123456789abcdef0123456789abcdef01234567",
                    "name": "mathlib", "manifestFile": "lake-manifest.json", "inputRev": "v4.37.0",
                    "inherited": false, "configFile": "lakefile.lean", "scope": "leanprover-community"}}]}}"#
        );
        let old = zan_manifest::parse(text.as_bytes()).unwrap();
        let require = |scope: &str, version| Require {
            name: Name::parse("mathlib"),
            scope: scope.to_owned(),
            version,
            source: None,
        };
        let mut input = Input {
            root: Root::new(Name::parse("app")),
            to_update: Vec::new(),
            keep_pins: false,
            update_toolchain: true,
            url_map: BTreeMap::new(),
            clones: BTreeMap::new(),
        };
        let none: Vec<String> = Vec::new();
        let tag = || InputVer::Git("v4.37.0".to_owned());
        let wanted = |input: &Input| reservoir_refs_wanted(input, Some(&old));
        input.root.requires = vec![require("leanprover-community", tag())];
        assert_eq!(wanted(&input), [url]);
        assert_eq!(reservoir_refs_wanted(&input, None), none);
        input.root.requires = vec![require("leanprover-community", InputVer::None)];
        assert_eq!(wanted(&input), [url]);
        // Another scope is another package.
        input.root.requires = vec![require("other", tag())];
        assert_eq!(wanted(&input), none);
        let commit = InputVer::Git("0123456789abcdef0123456789abcdef01234567".to_owned());
        input.root.requires = vec![require("leanprover-community", commit)];
        assert_eq!(wanted(&input), none);
        input.root.requires = vec![require("leanprover-community", tag())];
        let mapped = "https://example.invalid/mathlib4";
        input
            .url_map
            .insert(Name::parse("mathlib"), mapped.to_owned());
        assert_eq!(wanted(&input), [mapped]);
        input.to_update = vec![Name::parse("batteries")];
        assert_eq!(wanted(&input), none);
    }
}
