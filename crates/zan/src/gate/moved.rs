//! The gate when the clone of a package is not at the commit of the
//! manifest (spec 10.2, the stale manifest).
//!
//! In each Lake from v4.30.0 to v4.38.0-rc2, a load with a manifest checks
//! out the commit of the manifest in each clone whose `HEAD` is another
//! commit. If the clone does not have the commit, Lake fetches it first.
//! `.lake/package-overrides.json` and `--packages` can give another
//! commit, so with them the gate does not check the build. In such a load,
//! Lake reads the manifest and the toolchain of the root only, and never
//! the ones of a dependency, so a change of these files in a dependency
//! does not count.
//!
//! zan compares the commit at `HEAD` with the commit of the manifest. It
//! looks for the commit in the clone, then in its Git store, and fetches
//! it into the clone only if neither has it. The fetch adds objects and
//! nothing else.
//!
//! The gate stops when Lake compiles a cached module after the checkout.
//! That is a module of the build whose `.lean` file has other text in the
//! new commit, whose build files fit the file on the disk or are not
//! there, and that the build still imports in the new commit. The git ids
//! of the two files tell if the bytes differ. Lake reads CRLF as LF, so
//! zan reads the two files to see if only line ends change. A partial
//! clone can have the trees of a commit but not its files: then zan
//! fetches nothing, and the different ids count as a change, as the stop
//! says. A changed `.lean` file that no module of the build imports in the
//! new commit does not count.
//!
//! If zan cannot compare the two commits, for example offline when the
//! clone does not have the commit, it stops, because Lake can compile any
//! module of the package after the checkout. zan cannot tell in the other
//! cases with a difference: a changed lakefile, a new `.lean` file, a file
//! that is not a `.lean` file, or build files that can be for the new
//! commit. It also cannot tell if the clone has changes of its own: git
//! keeps them in the checkout, or refuses the checkout, and then Lake
//! compiles nothing. In these cases the gate lets the real Lake check out
//! the commits with `lake build --no-build`, which compiles nothing, and
//! checks the new plan (see `gate::again`).
//!
//! What `lake build --no-build` writes (Lake v4.36.0): Lake runs each
//! compile step of a module, a C file, a library, an executable and a
//! custom target such as the widget JavaScript of ProofWidgets through
//! `buildAction`, which stops with `--no-build` before it runs. It still
//! does what a load does: it clones, fetches and checks out the packages,
//! runs `git clean -xf` in a clone that it checks out, and elaborates a
//! changed `lakefile.lean` into `.lake/lakefile.olean`. In the build, it
//! writes `.hash` files, a `.trace.nobuild` file next to the trace of each
//! target that needs a build, takes modules from its artifact cache or
//! from an `.ltar` archive, and can download the build of a package that
//! has no build directory. A custom target that runs a program outside of
//! `buildAction` runs also with `--no-build`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Component, Path, PathBuf};

use zan_cli::args::GlobalArgs;
use zan_errors::{Code, Diagnostic};
use zan_git::{Change, Git, GitStore, Origin, RemoteUrl, Rev};
use zan_imports::{Name, Part};
use zan_manifest::{Manifest, Source};
use zan_trace::{Action, Class, Input, InputValue, Report, Target, TraceFile};

use super::{
    Allow, Command, PACKAGES_DIR, is_mathlib, mathlib, mathlib_rev, modules, read_record, short,
};
use crate::Output;
use crate::plan::Project;

/// The file of Lake that changes the commits of the manifest.
pub(crate) const OVERRIDES: &str = ".lake/package-overrides.json";

/// A Git package whose clone is not at the commit of the manifest.
#[derive(Debug, Clone)]
pub(crate) struct Mover {
    pub(crate) name: Name,
    /// The clone: the packages directory, then the name.
    pub(crate) clone: PathBuf,
    /// The clone, relative to the root, for the hints.
    rel_clone: String,
    /// The commit at `HEAD`, or `None` if zan cannot read it.
    pub(crate) head: Option<String>,
    /// The commit of the manifest.
    pub(crate) rev: String,
    /// The URL of the manifest.
    url: String,
    /// The directory of the package in the clone (`subDir`), with a `/` at
    /// the end, or empty.
    sub_dir: String,
}

/// The Git packages of the manifest whose clone is not at the commit of
/// the manifest. It reads `.git/HEAD` of each clone and runs no git, so
/// it costs nothing in a project where no package moved.
pub(crate) fn movers(root: &Path, manifest: &Manifest) -> Vec<Mover> {
    let packages = manifest.packages_dir.as_deref().unwrap_or(PACKAGES_DIR);
    manifest
        .packages
        .iter()
        .filter_map(|p| {
            let Source::Git {
                url, rev, sub_dir, ..
            } = &p.source
            else {
                return None;
            };
            let name = p.name.to_string_unescaped();
            let clone = root.join(packages).join(&name);
            let head = crate::lock::clone_head(&clone);
            let sub_dir = sub_dir
                .as_deref()
                .map(|d| d.trim_matches('/'))
                .filter(|d| !d.is_empty() && *d != ".")
                .map_or_else(String::new, |d| format!("{d}/"));
            (head.as_deref() != Some(rev.as_str())).then(|| Mover {
                name: p.name.clone(),
                clone,
                rel_clone: format!("{}/{name}", packages.trim_end_matches('/')),
                head,
                rev: rev.clone(),
                url: url.clone(),
                sub_dir,
            })
        })
        .collect()
}

/// The line that zan shows while the real Lake checks out the commits of
/// `movers`, such as "Checking out mathlib b19a33d to see what this build
/// needs". `movers` must not be empty.
pub(crate) fn checkout_line(movers: &[Mover]) -> String {
    let first = &movers[0];
    let more = match movers.len() - 1 {
        0 => String::new(),
        1 => " and 1 more package".to_owned(),
        n => format!(" and {n} more packages"),
    };
    format!(
        "Checking out {} {}{more} to see what this build needs",
        first.name,
        short(&first.rev)
    )
}

/// Whether Lake must fetch to check out the commits of `movers`: a clone
/// does not have its commit, or zan cannot tell.
pub(crate) fn lake_fetches(movers: &[Mover], global: &GlobalArgs) -> bool {
    let Ok(git) = Git2::new(global) else {
        return true;
    };
    movers.iter().any(|m| {
        Rev::parse(&m.rev).ok().is_none_or(|rev| {
            !git.git
                .has_commit_at(&m.clone.join(".git"), &rev)
                .unwrap_or(false)
        })
    })
}

/// What the gate does when packages moved.
#[derive(Debug)]
pub(crate) enum Moved {
    /// Check the plan as usual, without the modules that the plan cannot
    /// know. The notes are for `-v`.
    Usual(Vec<String>, Ignore),
    /// zan cannot tell, for the reason in this warning. The gate lets
    /// Lake check out the commits and plans again.
    Unsure(String),
    /// Do not check the build, for this reason.
    Skip(String),
    /// Lake must not run.
    Stop(Diagnostic),
}

/// The modules whose plan does not count, because the plan reads their
/// files at the old commit.
#[derive(Debug, Clone, Default)]
pub(crate) struct Ignore {
    /// These modules.
    modules: HashSet<Name>,
}

impl Ignore {
    /// Remove the modules from the lists of `plan` that the gate checks.
    pub(crate) fn apply(&self, plan: &mut zan_plan::Plan) {
        let keep = |e: &zan_plan::Entry| !self.modules.contains(&e.module);
        for list in [
            &mut plan.builds,
            &mut plan.may_build,
            &mut plan.mismatch,
            &mut plan.unknown,
        ] {
            list.retain(keep);
        }
    }
}

/// What zan found in one moved package of the cache set.
#[derive(Debug, Default)]
struct Found {
    /// The clone has changes of its own.
    own: bool,
    /// The modules of the build whose file changes, with their reports.
    changed: Vec<usize>,
    /// The lakefile changes.
    lakefile: bool,
    /// The `.lean` files that change or go, and that are not modules of
    /// the build.
    outside: Vec<String>,
    /// Other files that change, such as JavaScript or a new `.lean` file.
    other: Vec<String>,
    /// The modules in `changed` whose files git does not have, so zan
    /// compared only their git ids.
    unread: Vec<usize>,
}

/// Decide what the gate does for the packages in `movers`, after the plan
/// of the targets loaded `project` and traced it into `reports`. `movers`
/// must not be empty.
pub(crate) fn decide(
    (project, reports): (&Project, &[Report]),
    movers: &[Mover],
    allow: &Allow,
    command: &Command<'_>,
    global: &GlobalArgs,
    out: &Output,
) -> Moved {
    if let Some(m) = movers.iter().find(|m| m.head.is_none()) {
        return Moved::Skip(format!(
            "zan cannot read the commit of the clone of `{}`",
            m.name
        ));
    }
    if project.root.join(OVERRIDES).exists() {
        return Moved::Skip(format!(
            "the checkout of `{}` is not at the commit of the manifest, and {OVERRIDES} can change that commit",
            movers[0].name
        ));
    }
    let cached = cache_set(project);
    let mut notes = Vec::new();
    let mut inside = Vec::new();
    for m in movers {
        if cached.contains(&m.name) && allow.by(&m.name.to_string_unescaped()).is_none() {
            inside.push(m);
        } else {
            notes.push(format!(
                "the plan uses the files of `{}` at {}, but Lake checks out {} first",
                m.name,
                short(m.head.as_deref().unwrap_or_default()),
                short(&m.rev)
            ));
        }
    }
    let Some(first) = inside.first() else {
        return Moved::Usual(notes, Ignore::default());
    };
    let warning = |m: &Mover, why: &str| {
        format!(
            "zan cannot tell if Lake compiles modules of `{}` that should come from the cache: Lake checks out {} first, and {why}",
            m.name,
            short(&m.rev)
        )
    };
    let unsure = |m: &Mover, why: &str| Moved::Unsure(warning(m, why));

    // The checks with no git come first.
    let manifest_rev = project.ws.manifest.as_ref().and_then(mathlib_rev);
    let record = read_record(&project.root);
    if record
        .as_ref()
        .is_some_and(|r| r.rev == manifest_rev && r.toolchain == project.toolchain)
    {
        return unsure(
            first,
            "`zan cache get` ran for the commits of the manifest, so the build files can be for them",
        );
    }
    let ws = &project.loaded.workspace;
    for m in &inside {
        let readable = ws.packages.iter().any(|p| p.name == m.name && p.cache_read);
        if readable
            && zan_trace::cache_may_have_outputs(&ws.lake_cache, &m.name.to_string_unescaped())
        {
            return unsure(m, "Lake can take its modules from its artifact cache");
        }
    }

    let git = match Git2::new(global) {
        Ok(git) => git,
        Err(why) => return unsure(first, &why),
    };
    let paths = module_paths(project, reports);
    let mut found = Vec::new();
    for m in &inside {
        match compare(m, &git, reports, &paths, project, global, out) {
            Ok(f) => found.push((*m, f)),
            // Lake would check out the commit and can compile any module
            // of the package, so zan stops.
            Err(why) => {
                let diagnostic = cannot_compare((m, &inside), &why, command, &git, &project.root);
                return Moved::Stop(diagnostic);
            }
        }
    }

    // The modules of the build in the new commits: follow the imports from
    // the targets, through the modules whose file does not change.
    let changed: HashSet<usize> = found.iter().flat_map(|(_, f)| f.changed.clone()).collect();
    let (reached, complete) = reach(project, reports, &paths, &changed);
    let got = record.as_ref().and_then(|r| r.rev.as_deref());
    let (stops, why) = judge(&found, (reports, &paths), (&reached, complete), got);
    if !stops.is_empty() {
        let manifest_rev = manifest_rev.as_deref();
        return Moved::Stop(refuse(
            project,
            &stops,
            (&found, reports),
            record.as_ref(),
            manifest_rev,
            command,
            &git,
        ));
    }
    match why {
        Some((m, why)) => Moved::Unsure(warning(m, &why)),
        None => Moved::Usual(
            notes,
            Ignore {
                modules: changed.iter().map(|&i| reports[i].module.clone()).collect(),
            },
        ),
    }
}

/// The packages whose changed modules Lake surely compiles, with those
/// modules.
type Stops<'a> = Vec<(&'a Mover, Vec<&'a Name>)>;

/// Sort the changed files of `found`: the modules that make a stop, and
/// else the first reason why zan cannot tell. `reached` and `complete`
/// come from [`reach`]. `got` is the Mathlib commit of the last
/// `zan cache get`.
fn judge<'a>(
    found: &[(&'a Mover, Found)],
    (reports, paths): (&'a [Report], &[Option<PathBuf>]),
    (reached, complete): (&HashSet<usize>, bool),
    got: Option<&str>,
) -> (Stops<'a>, Option<(&'a Mover, String)>) {
    let mut stops: Stops<'a> = Vec::new();
    let mut why: Option<(&'a Mover, String)> = None;
    for (m, f) in found {
        if f.own {
            why.get_or_insert((*m, "the clone has changes of its own".to_owned()));
            continue;
        }
        let ours = got.is_some() && is_mathlib(&m.name) && m.head.as_deref() == got;
        let mut sure = Vec::new();
        for &i in &f.changed {
            let report = &reports[i];
            // If zan read the imports of each module that the build still
            // has, no module of the build imports this one.
            if complete && !reached.contains(&i) {
                continue;
            }
            let fits = matches!(report.class, Class::SameTree | Class::SameDepHash)
                || (matches!(report.class, Class::NoTrace)
                    && matches!(report.action, Action::Builds(_)))
                || old_file(report, paths.get(i).and_then(Option::as_deref), ours);
            if fits && reached.contains(&i) && zan_cache_mathlib::hash::is_cached(&report.module) {
                sure.push(&report.module);
            } else if why.is_none() {
                why = Some((
                    *m,
                    format!(
                        "the file of `{}` changes, but zan cannot tell if Lake compiles it",
                        report.module
                    ),
                ));
            }
        }
        if !sure.is_empty() {
            stops.push((*m, sure));
        } else if why.is_none() && f.lakefile {
            why = Some((*m, "its lakefile changes".to_owned()));
        } else if why.is_none()
            && let Some(path) = f
                .other
                .first()
                .or_else(|| f.outside.first().filter(|_| !complete))
        {
            let count = if complete {
                f.other.len()
            } else {
                f.other.len() + f.outside.len()
            };
            let files = match count {
                1 => format!("`{path}` changes, and a module can depend on it"),
                n => format!(
                    "`{path}` and {} more change, and a module can depend on them",
                    format_count(n - 1)
                ),
            };
            why = Some((*m, files));
        }
    }
    (stops, why)
}

/// Whether the trace on the disk of `report` is for the file of the
/// checkout at `path`, so that a new file surely gives another trace.
/// `ours` tells that the last `zan cache get` was for the commit of the
/// checkout.
///
/// A trace with no inputs comes from the cache. With `ours`, it is for the
/// files of the checkout, whatever zan computes for the module: with a new
/// toolchain, the `depHash` differs, and a module whose imports compile
/// again has no known trace. A trace with inputs names the hash of the
/// source file that Lake compiled.
fn old_file(report: &Report, path: Option<&Path>, ours: bool) -> bool {
    if matches!(report.class, Class::NoTrace) {
        return false;
    }
    let Some(trace) = report
        .trace
        .as_ref()
        .and_then(|trace| fs::read(trace).ok())
        .and_then(|bytes| TraceFile::parse(&bytes).ok())
    else {
        return false;
    };
    if trace.inputs.is_empty() {
        return ours;
    }
    let tail = report
        .module
        .parts()
        .iter()
        .map(|part| {
            let (Part::Str(text) | Part::Num(text)) = part;
            text.as_str()
        })
        .collect::<Vec<_>>()
        .join("/")
        + ".lean";
    let Some(recorded) = source_hash(&trace.inputs, &tail) else {
        return false;
    };
    path.and_then(|path| fs::read(path).ok())
        .is_some_and(|bytes| zan_hash::Hash::of_text(&bytes) == recorded)
}

/// The hash of the input of the source file in `inputs`, whose caption
/// is a path that ends with `tail`.
fn source_hash(inputs: &[Input], tail: &str) -> Option<zan_hash::Hash> {
    inputs.iter().find_map(|input| match &input.value {
        InputValue::Hash(hash) => {
            let caption = input.caption.replace('\\', "/");
            (caption == tail || caption.ends_with(&format!("/{tail}"))).then_some(*hash)
        }
        InputValue::Inputs(more) => source_hash(more, tail),
        InputValue::Other(_) => None,
    })
}

/// A count of files, such as "2 files".
fn format_count(n: usize) -> String {
    zan_output::format::count(n as u64, "file", "files")
}

/// The packages whose modules come from the Mathlib cache: Mathlib and the
/// packages in its manifest.
fn cache_set(project: &Project) -> HashSet<Name> {
    let mut set = HashSet::new();
    let Some(mathlib) = mathlib(&project.ws) else {
        return set;
    };
    let manifest = if project
        .ws
        .manifest
        .as_ref()
        .is_some_and(|m| is_mathlib(&m.name))
    {
        project.ws.manifest.clone()
    } else {
        set.insert(Name::from_strs(["mathlib"]));
        fs::read(mathlib.dir.join("lake-manifest.json"))
            .ok()
            .and_then(|bytes| zan_manifest::parse(&bytes).ok())
    };
    if let Some(manifest) = manifest {
        set.extend(manifest.packages.iter().map(|p| p.name.clone()));
    }
    set
}

/// git, and the Git store of zan.
pub(crate) struct Git2 {
    pub(crate) git: Git,
    store: Option<GitStore>,
}

impl Git2 {
    pub(crate) fn new(global: &GlobalArgs) -> Result<Self, String> {
        let mirrors = crate::mirror::mirrors(global).map_err(|d| d.message().to_owned())?;
        let git = crate::update::find_git(&mirrors)
            .map_err(|e| format!("zan cannot run git: {e}"))?
            .offline(global.offline);
        let store = crate::toolchain::Context::new(global)
            .ok()
            .and_then(|cx| zan_store::Store::open(&cx.dirs.cache).ok())
            .map(|store| GitStore::new(&store, git.clone()));
        Ok(Git2 { git, store })
    }
}

/// The path of the `.lean` file of each report, relative to the root of
/// the clone or of the package, if zan knows its library.
fn module_paths(project: &Project, reports: &[Report]) -> Vec<Option<PathBuf>> {
    reports
        .iter()
        .map(|r| {
            let package = project
                .loaded
                .workspace
                .packages
                .iter()
                .find(|p| Some(&p.name) == r.package.as_ref())?;
            let lib = package
                .libs
                .iter()
                .chain(package.exes.iter().map(|e| &e.lib))
                .find(|l| Some(&l.name) == r.library.as_ref())?;
            let mut path = lib.src_dir.clone();
            let parts = r.module.parts();
            for (i, part) in parts.iter().enumerate() {
                let (Part::Str(text) | Part::Num(text)) = part;
                if i + 1 == parts.len() {
                    path.push(format!("{text}.lean"));
                } else {
                    path.push(text);
                }
            }
            Some(path)
        })
        .collect()
}

/// The path of `path` in `dir`, with `/`, if it is in `dir`.
fn relative(dir: &Path, path: &Path) -> Option<String> {
    let rest = path.strip_prefix(dir).ok()?;
    let mut parts = Vec::new();
    for c in rest.components() {
        match c {
            Component::Normal(p) => parts.push(p.to_str()?),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

/// Compare the commit at `HEAD` of the clone of `m` with the commit of
/// the manifest. An error is the reason why zan cannot tell.
fn compare(
    m: &Mover,
    git: &Git2,
    reports: &[Report],
    paths: &[Option<PathBuf>],
    project: &Project,
    global: &GlobalArgs,
    out: &Output,
) -> Result<Found, String> {
    let head = m
        .head
        .as_deref()
        .and_then(|h| Rev::parse(h).ok())
        .ok_or("zan cannot read the commit of the clone")?;
    let rev =
        Rev::parse(&m.rev).map_err(|_| "the manifest has no commit hash for it".to_owned())?;
    let own = git
        .git
        .clone_changed(&m.clone)
        .map_err(|e| format!("zan cannot read the clone: {e}"))?;
    let place = objects(m, &head, &rev, git, project, global, out)?;
    let changed = git
        .git
        .changed_paths(&place, &head, &rev)
        .map_err(|e| format!("zan cannot compare the two commits: {e}"))?;

    // The modules of this package in the build, by their path in the clone.
    let clone = fs::canonicalize(&m.clone).unwrap_or_else(|_| m.clone.clone());
    let mut by_path: HashMap<String, usize> = HashMap::new();
    for (i, r) in reports.iter().enumerate() {
        if r.package.as_ref() != Some(&m.name) {
            continue;
        }
        let Some(path) = &paths[i] else { continue };
        let path = path
            .parent()
            .and_then(|dir| fs::canonicalize(dir).ok())
            .zip(path.file_name())
            .map_or_else(|| path.clone(), |(dir, file)| dir.join(file));
        if let Some(rel) = relative(&clone, &path) {
            by_path.insert(rel, i);
        }
    }
    let lakefiles = [
        format!("{}lakefile.lean", m.sub_dir),
        format!("{}lakefile.toml", m.sub_dir),
    ];
    // Lake reads the manifest and the toolchain of the root only.
    let no_effect = [
        format!("{}lake-manifest.json", m.sub_dir),
        format!("{}lean-toolchain", m.sub_dir),
    ];
    let mut found = Found {
        own,
        ..Found::default()
    };
    // The modules whose file changes: compare the two blobs of each, with
    // one git process for all of them.
    let mut pairs: Vec<(usize, String, String)> = Vec::new();
    for zan_git::ChangedPath {
        path,
        change,
        old,
        new,
    } in changed
    {
        if let Some(&i) = by_path.get(&path) {
            match (old, new) {
                (Some(old), Some(new)) => pairs.push((i, old, new)),
                _ => found.other.push(path),
            }
        } else if lakefiles.contains(&path) {
            found.lakefile = true;
        } else if Path::new(&path).extension().is_some_and(|e| e == "lean")
            && change != Change::Added
        {
            found.outside.push(path);
        } else if !no_effect.contains(&path) {
            found.other.push(path);
        }
    }
    // A partial clone can have the two commits and their trees, but not
    // their files. The git ids of the two files differ, so their bytes
    // differ. Lake's hash of the text can be the same only if the change is
    // one of line ends, and zan reads the files to see that. If git does
    // not have them, zan fetches nothing and counts the module as changed.
    for k in changed_blobs(git, &place, &pairs, &mut found.changed)? {
        found.changed.push(pairs[k].0);
        found.unread.push(pairs[k].0);
    }
    Ok(found)
}

/// Reads the old and the new blob of each pair in `git_dir`, with one git
/// process, and adds the module of each pair whose file changes to
/// `changed`. CRLF and LF count as the same. Gives the index of each pair
/// whose blobs git does not have.
fn changed_blobs(
    git: &Git2,
    git_dir: &Path,
    pairs: &[(usize, String, String)],
    changed: &mut Vec<usize>,
) -> Result<Vec<usize>, String> {
    let ids: Vec<&str> = pairs
        .iter()
        .flat_map(|(_, old, new)| [old.as_str(), new.as_str()])
        .collect();
    // The blobs come in the order of `ids`: the old one, then the new one.
    let mut old_blob: Option<Vec<u8>> = None;
    let mut missing: Vec<usize> = Vec::new();
    git.git
        .read_blobs(git_dir, &ids, |k, blob| {
            let Some(blob) = blob else {
                if k % 2 == 0 {
                    old_blob = None;
                }
                if missing.last() != Some(&(k / 2)) {
                    missing.push(k / 2);
                }
                return;
            };
            if k % 2 == 0 {
                old_blob = Some(blob);
            } else if let Some(old) = old_blob.take()
                && zan_hash::crlf_to_lf(&old) != zan_hash::crlf_to_lf(&blob)
            {
                changed.push(pairs[k / 2].0);
            }
        })
        .map_err(|e| format!("zan cannot read the files of the two commits: {e}"))?;
    Ok(missing)
}

/// The git directory that has both commits: the clone, the Git store of
/// zan, or the clone after a fetch of `rev`.
fn objects(
    m: &Mover,
    head: &Rev,
    rev: &Rev,
    git: &Git2,
    project: &Project,
    global: &GlobalArgs,
    out: &Output,
) -> Result<PathBuf, String> {
    let git_dir = m.clone.join(".git");
    if !git_dir.is_dir() {
        return Err("zan cannot read the clone".to_owned());
    }
    let has = |dir: &Path, r: &Rev| git.git.has_commit_at(dir, r).unwrap_or(false);
    if has(&git_dir, rev) {
        return Ok(git_dir);
    }
    let url = RemoteUrl::parse(&m.url, Origin::Dependency)
        .map_err(|e| format!("zan cannot read its URL: {e}"))?;
    if let Some(store) = &git.store
        && let Ok(repo) = store.open(&url)
        && repo.path().is_dir()
        && has(repo.path(), rev)
        && has(repo.path(), head)
        && git.git.changed_paths(repo.path(), head, rev).is_ok()
    {
        return Ok(repo.path().to_path_buf());
    }
    if global.offline || global.frozen {
        return Err(
            "the clone does not have that commit, and zan does not fetch it offline".to_owned(),
        );
    }
    let _lock =
        crate::update::lock_workspace(&project.root, out).map_err(|d| d.message().to_owned())?;
    let note = || {
        out.note(&format!(
            "zan fetches {} of `{}` to compare it with the checkout",
            short(&m.rev),
            m.name
        ));
    };
    match git.git.fetch_into_clone(&m.clone, rev, &url, note) {
        Ok(true) if has(&git_dir, rev) => Ok(git_dir),
        Ok(true) => Err("the fetch did not give that commit".to_owned()),
        Ok(false) => Err("git is older than 2.29, so zan does not fetch that commit".to_owned()),
        Err(e) => Err(format!("zan cannot fetch that commit: {e}")),
    }
}

/// The reports that the build still has after the checkout: the targets,
/// and the imports of each reached module whose file does not change.
/// zan reads the imports from the files on the disk, which are the files
/// of the new commit for a module that does not change. The second value
/// is `false` if zan could not read the imports of a reached module, or if
/// Lake also builds modules that nothing imports, such as for a precompiled
/// library.
fn reach(
    project: &Project,
    reports: &[Report],
    paths: &[Option<PathBuf>],
    changed: &HashSet<usize>,
) -> (HashSet<usize>, bool) {
    let index: HashMap<&Name, usize> = reports
        .iter()
        .enumerate()
        .map(|(i, r)| (&r.module, i))
        .collect();
    let ws = &project.loaded.workspace;
    let is_target = |r: &Report| {
        let in_lib = |p: usize, l: usize| {
            let package = &ws.packages[p];
            let lib = &package.libs[l];
            r.package.as_ref() == Some(&package.name)
                && r.library.as_ref() == Some(&lib.name)
                && lib.globs.iter().any(|g| g.matches(&r.module))
        };
        match &ws.targets {
            Some(targets) => targets.iter().any(|t| match t {
                Target::Library(p, l) | Target::Shared(p, l) => in_lib(*p, *l),
                Target::Module(name) => name == &r.module,
                Target::Executable(p, e) => {
                    let package = &ws.packages[*p];
                    r.package.as_ref() == Some(&package.name) && package.exes[*e].root == r.module
                }
            }),
            None => ws
                .packages
                .iter()
                .enumerate()
                .any(|(p, package)| (0..package.libs.len()).any(|l| in_lib(p, l))),
        }
    };
    let mut reached: HashSet<usize> = HashSet::new();
    let mut complete = !ws
        .packages
        .iter()
        .filter(|p| reports.iter().any(|r| r.package.as_ref() == Some(&p.name)))
        .any(zan_trace::Package::brings_modules);
    let mut queue: VecDeque<usize> = VecDeque::new();
    for (i, r) in reports.iter().enumerate() {
        if is_target(r) && reached.insert(i) {
            queue.push_back(i);
        }
    }
    while let Some(i) = queue.pop_front() {
        if changed.contains(&i) {
            continue;
        }
        let Some(text) = paths[i].as_ref().and_then(|p| fs::read_to_string(p).ok()) else {
            complete = false;
            continue;
        };
        let Ok(header) = zan_imports::parse(&text) else {
            complete = false;
            continue;
        };
        for import in header.imports {
            if let Some(&j) = index.get(&import.module)
                && reached.insert(j)
            {
                queue.push_back(j);
            }
        }
    }
    (reached, complete)
}

/// The error for the moved packages in `stops`, with the modules of each
/// that Lake compiles after the checkout.
fn refuse(
    project: &Project,
    stops: &[(&Mover, Vec<&Name>)],
    (found, reports): (&[(&Mover, Found)], &[Report]),
    record: Option<&super::Record>,
    manifest_rev: Option<&str>,
    command: &Command<'_>,
    git: &Git2,
) -> Diagnostic {
    let message = match stops {
        [(m, _)] => format!(
            "Refusing to compile `{}`: Lake checks out the commit in lake-manifest.json first",
            m.name
        ),
        _ => format!(
            "Refusing to compile {} packages: Lake checks out the commits in lake-manifest.json first",
            stops.len()
        ),
    };
    let mut diagnostic = Diagnostic::new(Code::RefuseBuild, message);
    let unread: HashSet<&Name> = found
        .iter()
        .flat_map(|(_, f)| f.unread.iter().map(|&i| &reports[i].module))
        .collect();
    for (m, sure) in stops {
        let example = sure
            .first()
            .map_or_else(String::new, |n| format!(", for example `{n}`"));
        diagnostic = diagnostic.cause(format!(
            "Lake compiles {} of `{}` whose file is not the same in {}{example}",
            modules(sure.len()),
            m.name,
            short(&m.rev)
        ));
        let ids = sure.iter().filter(|n| unread.contains(*n)).count();
        if ids > 0 {
            diagnostic = diagnostic.cause(format!(
                "git does not have the files of {} of them in the clone, so zan compared their git ids: a change of line ends only counts too",
                modules(ids)
            ));
        }
    }
    if let Some(rev) = manifest_rev
        && record.is_none_or(|r| r.rev.as_deref() != Some(rev) || r.toolchain != project.toolchain)
    {
        diagnostic = diagnostic.cause(format!(
            "`zan cache get` did not run for mathlib {} with {}",
            short(rev),
            project.toolchain
        ));
    }
    // Each clone must move, so that the build files fit the checkouts.
    let movers: Vec<&Mover> = found.iter().map(|(m, _)| *m).collect();
    let names: Vec<&Mover> = stops.iter().map(|(m, _)| *m).collect();
    ways_out(
        diagnostic,
        (&movers, &names),
        command,
        (git, &project.root),
        "to compile them",
    )
}

/// The stop when zan cannot compare the checkout of `m` with the commit
/// that Lake checks out, for the reason `why`. The hint moves each clone
/// of `all`.
fn cannot_compare(
    (m, all): (&Mover, &[&Mover]),
    why: &str,
    command: &Command<'_>,
    git: &Git2,
    root: &Path,
) -> Diagnostic {
    let diagnostic = Diagnostic::new(
        Code::RefuseBuild,
        format!(
            "Refusing to run Lake: it checks out {} of `{}` first, and zan cannot compare that commit with the checkout",
            short(&m.rev),
            m.name
        ),
    )
    .cause(why.to_owned());
    ways_out(
        diagnostic,
        (all, &[m]),
        command,
        (git, root),
        "to let Lake check out the commit and compile what it must",
    )
}

/// The causes of a stop for the clones `movers`, and the hints: how to
/// check out the commits of the manifest, how to let Lake compile the
/// packages `allowed` (`allow` says what that does) in this run and in
/// each build of the project in `root`, and how to turn the gate off.
fn ways_out(
    diagnostic: Diagnostic,
    (movers, allowed): (&[&Mover], &[&Mover]),
    command: &Command<'_>,
    (git, root): (&Git2, &Path),
    allow: &str,
) -> Diagnostic {
    let names: Vec<String> = allowed
        .iter()
        .map(|m| m.name.to_string_unescaped())
        .collect();
    let diagnostic = move_hint(diagnostic, movers, git).hint(format!(
        "Run `{}` {allow}",
        command.allowed(&names.join(","))
    ));
    super::lasting_hint(diagnostic, root, &names)
}

/// The causes for the clones of `movers`, and the hint that moves them to
/// the commits of the manifest and gets their build files. `zan cache get`
/// does not move a clone.
pub(crate) fn moved_hint(
    diagnostic: Diagnostic,
    movers: &[Mover],
    global: &GlobalArgs,
) -> Diagnostic {
    let movers: Vec<&Mover> = movers.iter().collect();
    match Git2::new(global) {
        Ok(git) => move_hint(diagnostic, &movers, &git),
        Err(_) => causes(diagnostic, &movers).hint(SYNC_HINT),
    }
}

/// The hint when `zan sync` can move each clone.
const SYNC_HINT: &str =
    "Run `zan sync` to check out the commits of the manifest and get their build files";

/// A cause for each clone of `movers`.
fn causes(mut diagnostic: Diagnostic, movers: &[&Mover]) -> Diagnostic {
    for m in movers {
        diagnostic = diagnostic.cause(format!(
            "the checkout of `{}` is at {}, but lake-manifest.json has {}",
            m.name,
            short(m.head.as_deref().unwrap_or_default()),
            short(&m.rev)
        ));
    }
    diagnostic
}

/// The causes for the clones of `movers`, and the hint that moves them.
fn move_hint(diagnostic: Diagnostic, movers: &[&Mover], git: &Git2) -> Diagnostic {
    let diagnostic = causes(diagnostic, movers);
    let (checkouts, other) = by_hand(movers, git);
    if checkouts.is_empty() {
        return diagnostic.hint(SYNC_HINT);
    }
    let then = if other {
        "`zan sync`"
    } else {
        "`zan cache get`"
    };
    diagnostic.hint(format!("Run {} and then {then}", checkouts.join(", ")))
}

/// The git commands that move the clones that `zan sync` leaves as they
/// are, and whether `zan sync` moves another clone of `movers`.
pub(crate) fn by_hand(movers: &[&Mover], git: &Git2) -> (Vec<String>, bool) {
    // `zan sync` moves a clone only if no file changed, and if a remote
    // branch or the Git store has the commits of the clone. git moves the
    // others.
    let (local, other): (Vec<&Mover>, Vec<&Mover>) = movers.iter().copied().partition(|m| {
        !git.git
            .clone_local_tips(&m.clone, &[])
            .is_ok_and(|t| t.is_empty())
            || git.git.clone_changed(&m.clone).unwrap_or(true)
    });
    let checkouts: Vec<String> = local
        .iter()
        .map(|m| format!("`git -C {} checkout --detach {}`", m.rel_clone, m.rev))
        .collect();
    (checkouts, !other.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_in_a_directory() {
        let dir = Path::new("/p/.lake/packages/mathlib");
        assert_eq!(
            relative(dir, &dir.join("./Mathlib/Order/Basic.lean")).as_deref(),
            Some("Mathlib/Order/Basic.lean")
        );
        assert_eq!(relative(dir, Path::new("/p/Other.lean")), None);
    }

    #[test]
    fn the_packages_that_moved() {
        let dir = std::env::temp_dir().join(format!("zan-moved-{}", std::process::id()));
        let rev = "0123456789abcdef0123456789abcdef01234567";
        let other = "89abcdef0123456789abcdef0123456789abcdef";
        for (name, head) in [("mathlib", other), ("batteries", rev)] {
            let git = dir.join(".lake/packages").join(name).join(".git");
            fs::create_dir_all(&git).unwrap();
            fs::write(git.join("HEAD"), format!("{head}\n")).unwrap();
        }
        let manifest = zan_manifest::parse(
            format!(
                r#"{{"version": "1.1.0", "packagesDir": ".lake/packages", "name": "demo", "lakeDir": ".lake",
                "packages": [
                  {{"type": "git", "name": "mathlib", "url": "https://example.com/m", "rev": "{rev}", "scope": "", "inherited": false, "subDir": "."}},
                  {{"type": "git", "name": "batteries", "url": "https://example.com/b", "rev": "{rev}", "scope": "", "inherited": true}},
                  {{"type": "git", "name": "qq", "url": "https://example.com/q", "rev": "{rev}", "scope": "", "inherited": true}}
                ]}}"#
            )
            .as_bytes(),
        )
        .unwrap();
        let moved = movers(&dir, &manifest);
        let names: Vec<String> = moved.iter().map(|m| m.name.to_string_unescaped()).collect();
        assert_eq!(names, ["mathlib", "qq"]);
        assert_eq!(moved[0].head.as_deref(), Some(other));
        assert_eq!(moved[0].sub_dir, "");
        assert_eq!(moved[0].rel_clone, ".lake/packages/mathlib");
        assert_eq!(moved[1].head, None);
        let _ = zan_fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_changed_file_with_another_trace() {
        let head = "0123456789abcdef0123456789abcdef01234567";
        let mover = Mover {
            name: Name::from_strs(["mathlib"]),
            clone: PathBuf::from(".lake/packages/mathlib"),
            rel_clone: ".lake/packages/mathlib".to_owned(),
            head: Some(head.to_owned()),
            rev: "89abcdef0123456789abcdef0123456789abcdef".to_owned(),
            url: "https://example.com/m".to_owned(),
            sub_dir: String::new(),
        };
        // The toolchain changed, so the `depHash` of the trace from the
        // cache differs.
        let dir = std::env::temp_dir().join(format!("zan-judge-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let trace = dir.join("Basic.trace");
        fs::write(&trace, "12345").unwrap();
        let source = dir.join("Basic.lean");
        let paths = [Some(source.clone())];
        let reports = [Report {
            module: Name::from_strs(["Mathlib", "Order", "Basic"]),
            package: Some(mover.name.clone()),
            library: None,
            trace: Some(trace),
            class: Class::Differs(zan_trace::Difference {
                path: vec!["depHash".to_owned()],
                ours: "1".to_owned(),
                disk: "2".to_owned(),
            }),
            action: Action::Builds("the trace differs".to_owned()),
            shows_log: false,
            warnings: Vec::new(),
        }];
        let found = [(
            &mover,
            Found {
                changed: vec![0],
                ..Found::default()
            },
        )];
        let reached = HashSet::from([0]);
        // The build files can be for the new file, so zan cannot tell.
        let (stops, why) = judge(&found, (&reports, &paths), (&reached, true), None);
        assert!(stops.is_empty());
        assert!(why.is_some());
        let rev = Some(mover.rev.as_str());
        let (stops, _) = judge(&found, (&reports, &paths), (&reached, true), rev);
        assert!(stops.is_empty());
        // `zan cache get` ran for an older commit, and then `lake update`
        // moved the checkout and `lake exe cache get` got other build
        // files: the record is old, so zan cannot tell.
        let older = "fedcba9876543210fedcba9876543210fedcba98";
        let (stops, why) = judge(&found, (&reports, &paths), (&reached, true), Some(older));
        assert!(stops.is_empty());
        assert!(why.is_some());
        // `zan cache get` ran for the checkout: the build files are for
        // the old file, and Lake compiles the module.
        let (stops, why) = judge(&found, (&reports, &paths), (&reached, true), Some(head));
        assert_eq!(stops.len(), 1);
        assert_eq!(stops[0].1, [&reports[0].module]);
        assert!(why.is_none());
        // A difference in the file of a trace from the cache: zan computes
        // only the hash, and the record says the trace is for the
        // checkout.
        let mut other = reports.clone();
        other[0].class = Class::Differs(zan_trace::Difference {
            path: vec!["Mathlib/Order/Basic.lean".to_owned()],
            ours: "1".to_owned(),
            disk: "2".to_owned(),
        });
        let (stops, _) = judge(&found, (&other, &paths), (&reached, true), Some(head));
        assert_eq!(stops.len(), 1, "a trace from the cache is for the checkout");
        // The imports compile again, so zan cannot compute the trace: a
        // trace from the cache is still for the file of the checkout.
        other[0].class = Class::Unknown(zan_trace::Unknown::Import("Batteries".to_owned()));
        other[0].action = Action::MayBuild(vec![Name::from_strs(["Batteries"])]);
        let (stops, _) = judge(&found, (&other, &paths), (&reached, true), Some(head));
        assert_eq!(stops.len(), 1);
        let (stops, _) = judge(&found, (&other, &paths), (&reached, true), None);
        assert!(stops.is_empty());
        // Lake wrote the trace, and the file of the checkout differs from
        // its source input: the build files can be for the new file, so
        // zan cannot tell.
        let text = b"theorem a : True := trivial\n";
        fs::write(&source, text).unwrap();
        let lake = |hash| {
            zan_trace::TraceFile::new(
                zan_hash::Hash::NIL,
                vec![zan_trace::Input::leaf(
                    "/work/.lake/packages/mathlib/Mathlib/Order/Basic.lean",
                    hash,
                )],
                None,
                serde_json::json!([]),
            )
            .write()
        };
        fs::write(other[0].trace.as_ref().unwrap(), lake(zan_hash::Hash::NIL)).unwrap();
        let (stops, why) = judge(&found, (&other, &paths), (&reached, true), Some(head));
        assert!(stops.is_empty());
        assert!(why.is_some());
        // The source input of the trace by Lake is the file of the
        // checkout: Lake compiles the new file, whatever the record says.
        fs::write(
            other[0].trace.as_ref().unwrap(),
            lake(zan_hash::Hash::of_text(text)),
        )
        .unwrap();
        let (stops, _) = judge(&found, (&other, &paths), (&reached, true), None);
        assert_eq!(stops.len(), 1, "the imports compile again");
        let (stops, _) = judge(&found, (&reports, &paths), (&reached, true), None);
        assert_eq!(stops.len(), 1, "only the depHash differs");
        // With no file of the checkout, zan cannot tell.
        let (stops, why) = judge(&found, (&reports, &[None]), (&reached, true), None);
        assert!(stops.is_empty());
        assert!(why.is_some());
        let _ = zan_fs::remove_dir_all(&dir);
    }

    // git can refuse the checkout in a clone with changes of its own, and
    // then Lake compiles nothing, so zan cannot tell, whatever changes.
    #[test]
    fn a_clone_with_its_own_changes() {
        let mover = Mover {
            name: Name::from_strs(["mathlib"]),
            clone: PathBuf::from(".lake/packages/mathlib"),
            rel_clone: ".lake/packages/mathlib".to_owned(),
            head: None,
            rev: "89abcdef0123456789abcdef0123456789abcdef".to_owned(),
            url: "https://example.com/m".to_owned(),
            sub_dir: String::new(),
        };
        let found = [(
            &mover,
            Found {
                own: true,
                changed: vec![0],
                ..Found::default()
            },
        )];
        let reached = HashSet::from([0]);
        let (stops, why) = judge(&found, (&[], &[]), (&reached, true), None);
        assert!(stops.is_empty());
        assert!(why.is_some_and(|(_, why)| why.contains("changes of its own")));
    }

    #[test]
    fn the_line_of_the_checkout() {
        let mover = |name: &str| Mover {
            name: Name::from_strs([name]),
            clone: PathBuf::from(".lake/packages").join(name),
            rel_clone: format!(".lake/packages/{name}"),
            head: None,
            rev: "b19a33db3379b26e9dd8e640ee93c4f0548fca0a".to_owned(),
            url: "https://example.com/m".to_owned(),
            sub_dir: String::new(),
        };
        let one = [mover("mathlib")];
        assert_eq!(
            checkout_line(&one),
            "Checking out mathlib b19a33d to see what this build needs"
        );
        let three = [mover("mathlib"), mover("batteries"), mover("Qq")];
        assert_eq!(
            checkout_line(&three),
            "Checking out mathlib b19a33d and 2 more packages to see what this build needs"
        );
    }
}
