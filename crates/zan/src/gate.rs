//! The build gate: zan does not let `lake build` compile the modules of a
//! dependency that should come from the cache (spec 10.2).
//!
//! A cached module is a module of a Git dependency whose root is in the
//! Mathlib cache (`zan_cache_mathlib::hash::is_cached`), in a workspace
//! that has Mathlib. If the plan says that Lake builds a cached module,
//! the gate stops with Z0201, and Lake does not start. A module that only
//! may build, that zan does not know, or whose custom target does not
//! match never stops the build.
//!
//! `zan build` always has the gate. The `lake` proxy has it only with
//! `ZAN_BUILD_GATE=1`, and only for `lake build` with flags that the gate
//! knows. For other flags, or a lakefile with no saved probe output, Lake
//! runs as it runs with no gate. A checkout that is not at the commit of
//! the manifest has its own rules (see `moved`). When these cannot tell,
//! zan lets the real Lake check out the commits with
//! `lake build --no-build TARGETS`, plans again and checks that plan (see
//! [`again`]).
//!
//! `zan build --allow-build[=PKG,...]` and `ZAN_ALLOW_BUILD=all|PKG,...`
//! let Lake compile the modules of these packages, with one Z0211 warning
//! for each package.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use zan_cli::args::GlobalArgs;
use zan_errors::{Code, Diagnostic};
use zan_imports::Name;
use zan_manifest::{Manifest, Source};
use zan_output::format;
use zan_trace::{Action, Class, Report};

use crate::Output;
use crate::explain::Facts;
use crate::plan::{Lakefiles, Project};

mod moved;

pub(crate) use moved::{Git2, Moved, Mover, OVERRIDES, by_hand, decide as moved, movers};

/// The variable that turns on the gate of the `lake` proxy.
const GATE_VAR: &str = "ZAN_BUILD_GATE";

/// The variable that lets Lake compile cached packages.
const ALLOW_VAR: &str = "ZAN_ALLOW_BUILD";

/// The record of the last `zan cache get` for Mathlib, in the project.
/// Version 1 came from a zan that took generation 5 of the cache names for
/// each Mathlib, so its count of missing files can be wrong.
const RECORD: &str = ".lake/zan/cache-get-v2.json";

/// The directory of the packages when the manifest does not name one.
const PACKAGES_DIR: &str = ".lake/packages";

/// The flags of `lake build` with no value that the gate knows.
const KNOWN_FLAGS: &[&str] = &[
    "-q",
    "--quiet",
    "-v",
    "--verbose",
    "--wfail",
    "--iofail",
    "--ansi",
    "--no-ansi",
];

/// The flags of Lake with a value that the gate does not check, such as
/// `-K` and `-f`.
const SKIP_WITH_VALUE: &[&str] = &["-K", "-f", "--file", "--fail-level"];

/// The packages that Lake can compile, and what lets it.
#[derive(Debug, Default)]
pub(crate) struct Allow {
    /// All packages, and the option or the variable that lets Lake compile
    /// them.
    all: Option<&'static str>,
    /// Some packages, and the option or the variable for each.
    packages: Vec<(String, &'static str)>,
}

impl Allow {
    /// The packages of `--allow-build` and of `ZAN_ALLOW_BUILD`.
    /// `--allow-build` with no value, `all` and (in the variable) `1` mean
    /// all packages. An empty variable means none.
    pub(crate) fn new(flag: Option<&[String]>, var: Option<&str>) -> Self {
        let mut allow = Allow::default();
        if let Some(names) = flag {
            if names.is_empty() {
                allow.all = Some("--allow-build");
            }
            allow.add(names.iter().map(String::as_str), "--allow-build");
        }
        if let Some(var) = var {
            if var.trim() == "1" {
                allow.all.get_or_insert(ALLOW_VAR);
            } else {
                allow.add(var.split(','), ALLOW_VAR);
            }
        }
        allow
    }

    /// The packages of `--allow-build` and of the environment.
    pub(crate) fn from_env(flag: Option<&[String]>) -> Self {
        Self::new(flag, std::env::var(ALLOW_VAR).ok().as_deref())
    }

    fn add<'a>(&mut self, names: impl Iterator<Item = &'a str>, by: &'static str) {
        for name in names.map(str::trim).filter(|n| !n.is_empty()) {
            if name == "all" {
                self.all.get_or_insert(by);
            } else if !self.packages.iter().any(|(n, _)| n == name) {
                self.packages.push((name.to_owned(), by));
            }
        }
    }

    /// The option or the variable that lets Lake compile the package
    /// `name`, if one does.
    fn by(&self, name: &str) -> Option<&'static str> {
        self.packages
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, by)| *by)
            .or(self.all)
    }
}

/// The command that the gate checks. The hints give it again.
#[derive(Debug)]
pub(crate) enum Command<'a> {
    /// `zan build` with these targets.
    Zan(&'a [String]),
    /// `lake` with these arguments.
    Lake(&'a [String]),
}

impl Command<'_> {
    /// The command again, with the build of `packages` allowed.
    fn allowed(&self, packages: &str) -> String {
        let (mut line, words) = match self {
            Command::Zan(targets) => (format!("zan build --allow-build={packages}"), *targets),
            Command::Lake(args) => (format!("{ALLOW_VAR}={packages} lake"), *args),
        };
        for word in words {
            line.push(' ');
            line.push_str(&quote(word));
        }
        line
    }
}

/// A word for a shell, in quotes if it needs them.
fn quote(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-/:=+@,".contains(&b));
    if plain {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// What the gate says.
#[derive(Debug)]
pub(crate) enum Verdict {
    /// Lake can run.
    Go {
        /// One Z0211 warning for each allowed package that compiles.
        allowed: Vec<Diagnostic>,
        /// The warning for the cached modules that zan cannot check.
        unsure: Option<String>,
    },
    /// Lake must not run.
    Stop(Diagnostic),
}

/// The cached modules of one package that Lake compiles.
#[derive(Debug)]
struct Group {
    package: Name,
    /// The modules that Lake builds, in the order of the plan.
    builds: Vec<Name>,
    /// The number of modules that Lake may build.
    may_build: usize,
}

/// The Mathlib of a workspace.
#[derive(Debug)]
struct Mathlib {
    /// The commit in the manifest. `None` if the workspace is Mathlib, or
    /// if Mathlib is a path dependency.
    rev: Option<String>,
    /// The directory of Mathlib.
    dir: PathBuf,
}

/// The Mathlib of the workspace `ws`, if it has one.
fn mathlib(ws: &zan_workspace::Workspace) -> Option<Mathlib> {
    let manifest = ws.manifest.as_ref()?;
    if is_mathlib(&manifest.name) {
        return Some(Mathlib {
            rev: None,
            dir: ws.dir.clone(),
        });
    }
    let package = ws.packages.iter().find(|p| is_mathlib(&p.entry.name))?;
    Some(Mathlib {
        rev: mathlib_rev(manifest),
        dir: ws.dir.join(&package.rel_dir),
    })
}

fn is_mathlib(name: &Name) -> bool {
    name.to_string_unescaped() == "mathlib"
}

/// Whether the manifest is the manifest of Mathlib or names it.
pub(crate) fn has_mathlib(manifest: &Manifest) -> bool {
    is_mathlib(&manifest.name) || manifest.packages.iter().any(|p| is_mathlib(&p.name))
}

/// The commit of the Git package `mathlib` in the manifest.
pub(crate) fn mathlib_rev(manifest: &Manifest) -> Option<String> {
    manifest.packages.iter().find_map(|p| match &p.source {
        Source::Git { rev, .. } if is_mathlib(&p.name) => Some(rev.clone()),
        _ => None,
    })
}

/// The packages whose modules can be cached: the Git dependencies of a
/// workspace that has Mathlib.
fn cached_packages(ws: &zan_workspace::Workspace) -> HashSet<Name> {
    let Some(manifest) = ws.manifest.as_ref().filter(|m| has_mathlib(m)) else {
        return HashSet::new();
    };
    manifest
        .packages
        .iter()
        .filter(|p| matches!(p.source, Source::Git { .. }))
        .map(|p| p.name.clone())
        .collect()
}

/// Check the plan of the targets of `command` in `project`, with the
/// reports of the trace that the plan comes from. `moving` has the clones
/// that are not at the commits of the manifest.
pub(crate) fn check(
    project: &Project,
    (plan, reports): (&zan_plan::Plan, &[Report]),
    allow: &Allow,
    command: &Command<'_>,
    moving: (&[Mover], &GlobalArgs),
) -> Verdict {
    let cached = cached_packages(&project.ws);
    let mut groups: Vec<Group> = Vec::new();
    for entry in &plan.builds {
        let Some(package) = cached_package(&cached, entry) else {
            continue;
        };
        match groups.iter_mut().find(|g| &g.package == package) {
            Some(group) => group.builds.push(entry.module.clone()),
            None => groups.push(Group {
                package: package.clone(),
                builds: vec![entry.module.clone()],
                may_build: 0,
            }),
        }
    }
    let mut unsure = 0;
    for entry in &plan.may_build {
        let Some(package) = cached_package(&cached, entry) else {
            continue;
        };
        match groups.iter_mut().find(|g| &g.package == package) {
            Some(group) => group.may_build += 1,
            None if allow.by(&package.to_string_unescaped()).is_none() => unsure += 1,
            None => {}
        }
    }
    for entry in plan.unknown.iter().chain(&plan.mismatch) {
        if let Some(package) = cached_package(&cached, entry)
            && !groups.iter().any(|g| &g.package == package)
            && allow.by(&package.to_string_unescaped()).is_none()
        {
            unsure += 1;
        }
    }
    let (allowed, refused): (Vec<Group>, Vec<Group>) = groups
        .into_iter()
        .partition(|g| allow.by(&g.package.to_string_unescaped()).is_some());
    if refused.is_empty() {
        let allowed = allowed
            .iter()
            .map(|g| {
                let by = allow.by(&g.package.to_string_unescaped()).unwrap_or(ALLOW_VAR);
                Diagnostic::new(
                    Code::BuildAllowed,
                    format!(
                        "Lake compiles {} of `{}` that should come from the cache, because `{by}` allows it",
                        modules(g.builds.len()),
                        g.package
                    ),
                )
            })
            .collect();
        let unsure = (unsure > 0).then(|| {
            format!(
                "zan cannot tell if Lake compiles {} of dependencies that should come from the cache. Run `zan plan` to see them",
                modules(unsure)
            )
        });
        return Verdict::Go { allowed, unsure };
    }
    Verdict::Stop(refuse((project, reports), &refused, command, moving))
}

/// The package of `entry`, if the module is a cached module.
fn cached_package<'e>(cached: &HashSet<Name>, entry: &'e zan_plan::Entry) -> Option<&'e Name> {
    entry
        .package
        .as_ref()
        .filter(|p| cached.contains(*p) && zan_cache_mathlib::hash::is_cached(&entry.module))
}

/// A count of modules, such as "1,204 modules".
fn modules(n: usize) -> String {
    format::count(n as u64, "module", "modules")
}

/// The error for the refused groups.
fn refuse(
    (project, reports): (&Project, &[Report]),
    refused: &[Group],
    command: &Command<'_>,
    (movers, global): (&[Mover], &GlobalArgs),
) -> Diagnostic {
    let total: usize = refused.iter().map(|g| g.builds.len()).sum();
    let message = match refused {
        [one] => format!(
            "Refusing to compile {} of `{}` that should come from the cache",
            modules(total),
            one.package
        ),
        _ => format!(
            "Refusing to compile {} of {} packages that should come from the cache",
            modules(total),
            refused.len()
        ),
    };
    let mut diagnostic = Diagnostic::new(Code::RefuseBuild, message);
    for group in refused {
        let more = format::thousands(group.may_build as u64);
        let line = match (refused.len(), group.may_build) {
            (1, 0) => continue,
            (1, _) => format!(
                "Lake can also compile up to {more} more modules of `{}` that import them",
                group.package
            ),
            (_, 0) => format!("`{}`: {}", group.package, modules(group.builds.len())),
            (_, _) => format!(
                "`{}`: {}, and up to {more} more",
                group.package,
                modules(group.builds.len())
            ),
        };
        diagnostic = diagnostic.detail(line);
    }

    if let Some(first) = refused.first().and_then(|g| g.builds.first()) {
        let facts = Facts::new(&project.loaded, reports, &project.root);
        if let Some(line) = facts.explain(first).line() {
            diagnostic = diagnostic.cause(line);
        }
    }
    let names: HashSet<&Name> = refused.iter().flat_map(|g| &g.builds).collect();
    let no_files = reports
        .iter()
        .filter(|r| names.contains(&r.module) && has_no_files(r))
        .count();
    let packages: Vec<String> = refused
        .iter()
        .map(|g| g.package.to_string_unescaped())
        .collect();
    let allow_hint = format!(
        "Run `{}` to compile them",
        command.allowed(&packages.join(","))
    );
    // The plan is for the checkouts on the disk. `zan cache get` does not
    // move a clone, and the `lean-toolchain` of Mathlib is not the one of
    // the commit that Lake checks out.
    if !movers.is_empty() {
        return moved::moved_hint(diagnostic, movers, global).hint(allow_hint);
    }
    let mathlib = mathlib(&project.ws);
    let toolchain = mathlib
        .as_ref()
        .and_then(|m| other_toolchain(&m.dir, &project.toolchain));
    if let Some(wanted) = toolchain {
        return diagnostic
            .cause(format!(
                "the toolchain is {}, but mathlib uses {wanted}, and the cache has build files only for {wanted}",
                project.toolchain
            ))
            .hint(format!(
                "Run `zan toolchain pin {wanted}` to use the toolchain of mathlib"
            ))
            .hint(allow_hint);
    }
    let rev = mathlib.as_ref().and_then(|m| m.rev.as_deref());
    let record = read_record(&project.root);
    if let Some((cause, get)) = files_cause(record.as_ref(), rev, &project.toolchain, no_files) {
        diagnostic = diagnostic.cause(cause);
        if get {
            diagnostic = diagnostic.hint("Run `zan cache get` to get the build files of mathlib");
        }
    }
    diagnostic.hint(allow_hint)
}

/// Lake builds the module of `report` because its build files are not
/// there: it has no trace, or the trace is the same and an artifact is
/// missing.
fn has_no_files(report: &Report) -> bool {
    matches!(report.action, Action::Builds(_))
        && matches!(
            report.class,
            Class::NoTrace | Class::SameTree | Class::SameDepHash
        )
}

/// The toolchain in `lean-toolchain` of Mathlib in `dir`, if it is not
/// the release of `active`.
fn other_toolchain(dir: &Path, active: &str) -> Option<String> {
    let text = fs::read_to_string(dir.join("lean-toolchain")).ok()?;
    let wanted = text.lines().next()?.trim();
    let release = |name: &str| name.rsplit_once(':').map_or(name, |(_, r)| r).to_owned();
    (!wanted.is_empty() && release(wanted) != release(active)).then(|| wanted.to_owned())
}

/// The cause about the build files of Mathlib, and whether `zan cache get`
/// can help. `no_files` is the number of refused modules with no build
/// files, and `record` is the record of the last `zan cache get`.
fn files_cause(
    record: Option<&Record>,
    rev: Option<&str>,
    toolchain: &str,
    no_files: usize,
) -> Option<(String, bool)> {
    let at = rev.map_or_else(
        || "this mathlib".to_owned(),
        |rev| format!("mathlib {}", short(rev)),
    );
    let got = record.filter(|r| r.rev.as_deref() == rev && r.toolchain == toolchain);
    let count = modules(no_files);
    let cause = match got {
        Some(r) if no_files > 0 && r.missing > 0 && no_files <= r.missing => {
            let cause = format!(
                "the Mathlib cache has no files for {count}: `zan cache get` ran for {at}, and the server did not have them"
            );
            return Some((cause, false));
        }
        Some(r) if no_files > 0 && r.needed => format!(
            "{count} have no build files, because `zan cache get --needed` got only the modules that the project imports"
        ),
        Some(_) if no_files > 0 => format!(
            "{count} have no build files, but `zan cache get` got them for {at}: a command removed them"
        ),
        Some(_) => return None,
        None if no_files > 0 => format!(
            "{count} have no build files, and `zan cache get` did not run for {at} with {toolchain}"
        ),
        None => format!("`zan cache get` did not run for {at} with {toolchain}"),
    };
    Some((cause, true))
}

/// The first 7 characters of a commit.
pub(crate) fn short(rev: &str) -> &str {
    rev.get(..7).unwrap_or(rev)
}

/// The record of a `zan cache get` for Mathlib.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Record {
    /// The commit of Mathlib in the manifest. `None` if the project is
    /// Mathlib, or if Mathlib is a path dependency.
    pub(crate) rev: Option<String>,
    /// The name of the toolchain.
    pub(crate) toolchain: String,
    /// The files that the cache server did not have.
    pub(crate) missing: usize,
    /// The get was for the modules that the project needs.
    pub(crate) needed: bool,
}

impl Record {
    fn to_json(&self) -> Value {
        json!({
            "rev": self.rev,
            "toolchain": self.toolchain,
            "missing": self.missing,
            "needed": self.needed,
        })
    }

    fn from_json(value: &Value) -> Option<Self> {
        Some(Record {
            rev: value["rev"].as_str().map(str::to_owned),
            toolchain: value["toolchain"].as_str()?.to_owned(),
            missing: usize::try_from(value["missing"].as_u64()?).ok()?,
            needed: value["needed"].as_bool()?,
        })
    }

    /// This record after `old`, the record of an earlier get. A get of
    /// the needed modules after a full get of the same commit and
    /// toolchain does not make the files of the full get go away, so the
    /// record stays a full get, with the larger count of missing files.
    fn after(self, old: Option<&Record>) -> Record {
        match old {
            Some(old)
                if self.needed
                    && !old.needed
                    && old.rev == self.rev
                    && old.toolchain == self.toolchain =>
            {
                Record {
                    needed: false,
                    missing: self.missing.max(old.missing),
                    ..self
                }
            }
            _ => self,
        }
    }
}

/// Write the record of a `zan cache get` for Mathlib in the project in
/// `root`, after the record that is there.
pub(crate) fn save_record(root: &Path, record: &Record) -> Result<(), zan_fs::Error> {
    let record = record.clone().after(read_record(root).as_ref());
    let path = root.join(RECORD);
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let mut text = record.to_json().to_string();
    text.push('\n');
    zan_fs::write_atomic(&path, text.as_bytes())
}

/// The record of the last `zan cache get` for Mathlib in the project in
/// `root`, if there is a valid one.
fn read_record(root: &Path) -> Option<Record> {
    let bytes = fs::read(root.join(RECORD)).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    Record::from_json(&value)
}

/// The arguments of `lake`, as the gate of the proxy sees them.
#[derive(Debug, PartialEq, Eq)]
enum LakeArgs {
    /// Not `lake build`.
    Other,
    /// `lake build` with flags that the gate knows.
    Build {
        targets: Vec<String>,
        /// The directory of `-d`.
        dir: Option<PathBuf>,
    },
    /// `lake build` with this flag, which the gate does not check.
    Skip(String),
}

/// Read the arguments of `lake` after the program.
fn lake_args(words: &[String]) -> LakeArgs {
    let mut command = None;
    let mut targets = Vec::new();
    let mut dir = None;
    let mut skip = None;
    let mut words = words.iter();
    while let Some(word) = words.next() {
        let w = word.as_str();
        let flag = w.split('=').next().unwrap_or(w);
        if let Some(d) = w.strip_prefix("--dir=") {
            dir = Some(PathBuf::from(d));
            continue;
        }
        match w {
            "--" => {
                skip.get_or_insert_with(|| w.to_owned());
                break;
            }
            "-d" | "--dir" => match words.next() {
                Some(d) => dir = Some(PathBuf::from(d)),
                None => {
                    skip.get_or_insert_with(|| w.to_owned());
                }
            },
            "--log-level" => {
                words.next();
            }
            _ if w.starts_with("--log-level=") || KNOWN_FLAGS.contains(&w) => {}
            _ if SKIP_WITH_VALUE.contains(&w) => {
                skip.get_or_insert_with(|| w.to_owned());
                words.next();
            }
            _ if w.starts_with("--") => {
                skip.get_or_insert_with(|| flag.to_owned());
            }
            // A group of short flags, such as `-qv`.
            _ if w.len() > 1 && w.starts_with('-') => {
                if !w[1..].chars().all(|c| c == 'q' || c == 'v') {
                    skip.get_or_insert_with(|| flag.to_owned());
                }
            }
            _ if command.is_none() => command = Some(w),
            _ => targets.push(word.clone()),
        }
    }
    match (command, skip) {
        (Some("build"), Some(flag)) => LakeArgs::Skip(flag),
        (Some("build"), None) => LakeArgs::Build { targets, dir },
        _ => LakeArgs::Other,
    }
}

/// Whether the arguments of `lake` ask for more output (`-v`).
fn is_verbose(words: &[String]) -> bool {
    let short = |w: &str| w.starts_with('-') && !w.starts_with("--") && w.contains('v');
    words
        .iter()
        .take_while(|w| *w != "--")
        .any(|w| w == "--verbose" || short(w))
}

/// What the gate of the proxy does.
#[derive(Debug)]
enum Proxy {
    /// The gate has nothing to check.
    Silent,
    /// The gate cannot check the build, for this reason.
    Skip(String),
    /// The gate checked the build.
    Checked {
        verdict: Verdict,
        /// The warnings about moved packages.
        warnings: Vec<String>,
        /// The notes for `-v`.
        notes: Vec<String>,
    },
}

/// The gate of the `lake` proxy. `args[0]` is the program, and Lake runs
/// in `cwd`. An error stops the build, and Lake does not start. With no
/// `ZAN_BUILD_GATE=1`, or when the gate cannot check the command, Lake
/// runs as it runs with no gate.
pub(crate) fn lake(args: &[OsString], cwd: &Path, global: &GlobalArgs) -> Result<(), Diagnostic> {
    if std::env::var(GATE_VAR).ok().as_deref() != Some("1") {
        return Ok(());
    }
    let Some(words) = args
        .get(1..)
        .unwrap_or_default()
        .iter()
        .map(|w| w.to_str().map(str::to_owned))
        .collect::<Option<Vec<String>>>()
    else {
        return Ok(());
    };
    let verbose = is_verbose(&words);
    let out = Output::new(global);
    let proxy = match lake_args(&words) {
        LakeArgs::Other => Proxy::Silent,
        LakeArgs::Skip(flag) => Proxy::Skip(format!("`lake build` has `{flag}`")),
        LakeArgs::Build { targets, dir } => {
            let root = dir.map_or_else(|| cwd.to_path_buf(), |d| cwd.join(d));
            lake_build(&root, &targets, &words, global, &out)
        }
    };
    match proxy {
        Proxy::Silent => Ok(()),
        Proxy::Skip(why) => {
            if verbose {
                out.note(&format!(
                    "the build gate of zan does not check this build: {why}"
                ));
            }
            Ok(())
        }
        Proxy::Checked {
            verdict: Verdict::Go { allowed, .. },
            warnings,
            notes,
        } => {
            for diagnostic in &allowed {
                out.warn_diagnostic(diagnostic);
            }
            for warning in &warnings {
                out.warn(warning);
            }
            if verbose {
                for note in &notes {
                    out.note(note);
                }
            }
            Ok(())
        }
        Proxy::Checked {
            verdict: Verdict::Stop(diagnostic),
            ..
        } => Err(diagnostic),
    }
}

/// What the gate does after the moved check could not tell.
pub(crate) enum Again {
    /// The project and the plan after Lake checked out the commits of the
    /// manifest. The gate checks this plan as usual.
    Plan(Box<Planned>),
    /// Lake runs with no check, after this warning if there is one.
    Run(Option<String>),
}

/// A project, its plan, and the reports of the trace for the plan.
pub(crate) struct Planned {
    pub(crate) project: Project,
    pub(crate) plan: zan_plan::Plan,
    pub(crate) reports: Vec<Report>,
}

/// Lake's exit code for `--no-build` when a target needs a build.
const NO_BUILD_CODE: i32 = 3;

/// After the moved check gave `why` and could not tell, let the real Lake
/// make the state exact: `lake build --no-build TARGETS` loads the project
/// and checks out the commits of `moving`, as `lake build` does first, and
/// compiles nothing. Then zan loads the project again, with the probe for
/// a changed lakefile, and plans `targets`.
///
/// The output of Lake stays hidden. zan decides from the state after
/// Lake, not from its exit code: Lake also ends with 1 when it loaded the
/// project and checked out the commits, but a job failed, such as an
/// import that does not exist. If the clones are then at the commits of
/// the manifest and zan can plan, the gate checks that plan. With a
/// failed job and a module that needs a build, Lake ends with 1 or 3 as
/// its jobs end, and the gate gives the same stop for both. Else Lake
/// runs with no gate: after exit code 0 or 3 with the warning `why`, and
/// after another exit code with the output of Lake, because the real build
/// gives the same error. If a signal stopped Lake, zan stops with the same
/// signal. With `show`, zan says what it does when Lake takes more than
/// one second, or at once when Lake must fetch.
pub(crate) fn again(
    (root, moving): (&Path, &[Mover]),
    targets: &[String],
    vars: &[(&str, &str)],
    global: &GlobalArgs,
    (why, show): (String, bool),
) -> Again {
    let mut args = vec!["build", "--no-build"];
    args.extend(targets.iter().map(String::as_str));
    let toolchain = global.toolchain.as_deref();
    let line = show.then(|| moved::checkout_line(moving));
    let at_once = show && moved::lake_fetches(moving, global);
    let output = with_line(line, at_once, || {
        crate::proxy::lake_output_in(root, toolchain, &args, vars, global)
    });
    let Ok(output) = output else {
        return Again::Run(Some(why));
    };
    let end = after(output.status);
    match end {
        After::Signal => crate::proxy::stop_like(output.status),
        // Lake changed `lean-toolchain` and would start again with another
        // toolchain. zan does not plan that, and the real build starts
        // again.
        After::Restart => return Again::Run(Some(why)),
        After::Loaded | After::Failed => {}
    }
    let planned = plan_again(root, targets, global);
    match (next(&end, planned.is_some()), planned) {
        (Next::Plan, Some(planned)) => Again::Plan(Box::new(planned)),
        (Next::Show, _) => {
            let mut err = std::io::stderr().lock();
            let _ = err.write_all(&output.stdout);
            let _ = err.write_all(&output.stderr);
            Again::Run(None)
        }
        _ => Again::Run(Some(why)),
    }
}

/// Load the project in `root` again, with the probe for a changed
/// lakefile, and plan `targets`, if the clones are at the commits of the
/// manifest.
fn plan_again(root: &Path, targets: &[String], global: &GlobalArgs) -> Option<Planned> {
    let global = GlobalArgs {
        directory: Some(root.to_path_buf()),
        project: None,
        ..global.clone()
    };
    let mut project = crate::plan::load_with(&global, "the build", Lakefiles::Probe).ok()?;
    let moved = project
        .ws
        .manifest
        .as_ref()
        .is_some_and(|manifest| !movers(&project.root, manifest).is_empty());
    if moved {
        return None;
    }
    let (plan, reports) = zan_plan::plan_with_reports(&mut project.loaded, targets).ok()?;
    Some(Planned {
        project,
        plan,
        reports,
    })
}

/// What zan does after `lake build --no-build`.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    /// Check the new plan.
    Plan,
    /// Let Lake run with the warning of the moved check.
    Warn,
    /// Show the output of Lake, and let Lake run, which gives the same
    /// error.
    Show,
}

/// What zan does after `lake build --no-build` ended as `end`, when zan
/// could plan the state after it or not. The exit code does not count
/// when zan can plan: with a failed job and an out-of-date module, Lake
/// ends with 1 or 3, whichever job ends first.
fn next(end: &After, planned: bool) -> Next {
    match end {
        After::Loaded | After::Failed if planned => Next::Plan,
        After::Failed => Next::Show,
        _ => Next::Warn,
    }
}

/// How `lake build --no-build` ended.
#[derive(Debug, PartialEq, Eq)]
enum After {
    /// A signal stopped it.
    Signal,
    /// Lake changed `lean-toolchain` and must start again.
    Restart,
    /// Exit code 0, or 3 for "a target needs a build".
    Loaded,
    /// Another exit code: Lake may have loaded the project, and a job
    /// failed, or the load failed.
    Failed,
}

fn after(status: std::process::ExitStatus) -> After {
    match status.code() {
        None => After::Signal,
        Some(crate::proxy::LAKE_RESTART) => After::Restart,
        Some(0 | NO_BUILD_CODE) => After::Loaded,
        Some(_) => After::Failed,
    }
}

/// Run `work`, and write `line` to stderr if `work` takes more than one
/// second, or at once with `at_once`.
fn with_line<T>(line: Option<String>, at_once: bool, work: impl FnOnce() -> T) -> T {
    let Some(line) = line else {
        return work();
    };
    if at_once {
        let _ = writeln!(std::io::stderr(), "{line}");
        return work();
    }
    let (done, wait) = std::sync::mpsc::channel::<()>();
    let timer = std::thread::spawn(move || {
        if wait.recv_timeout(std::time::Duration::from_secs(1))
            == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        {
            let _ = writeln!(std::io::stderr(), "{line}");
        }
    });
    let result = work();
    drop(done);
    let _ = timer.join();
    result
}

/// After the moved check gave `why` and could not tell, the plan from
/// [`again`], or what the proxy does when there is no plan to check.
fn planned(
    moving: (&Path, &[Mover]),
    targets: &[String],
    global: &GlobalArgs,
    (why, show): (String, bool),
) -> Result<Box<Planned>, Box<Proxy>> {
    match again(moving, targets, &[], global, (why, show)) {
        Again::Plan(again) => match again.plan.not_planned.first() {
            Some(part) => Err(Box::new(Proxy::Skip(format!("zan does not plan {part}")))),
            None => Ok(again),
        },
        Again::Run(warning) => Err(Box::new(Proxy::Checked {
            verdict: Verdict::Go {
                allowed: Vec::new(),
                unsure: None,
            },
            warnings: warning.into_iter().collect(),
            notes: Vec::new(),
        })),
    }
}

/// The gate for `lake build TARGETS` in `root`. `words` are the
/// arguments of `lake`.
fn lake_build(
    root: &Path,
    targets: &[String],
    words: &[String],
    global: &GlobalArgs,
    out: &Output,
) -> Proxy {
    // A project with no Mathlib costs one read of the manifest.
    let Ok(bytes) = fs::read(root.join("lake-manifest.json")) else {
        return Proxy::Silent;
    };
    let Ok(manifest) = zan_manifest::parse(&bytes) else {
        return Proxy::Skip("zan cannot read lake-manifest.json".to_owned());
    };
    if !has_mathlib(&manifest) {
        return Proxy::Silent;
    }
    let mut movers = movers(root, &manifest);
    let global = GlobalArgs {
        directory: Some(root.to_path_buf()),
        project: None,
        ..global.clone()
    };
    let mut project = match crate::plan::load_with(&global, "the build", Lakefiles::Saved) {
        Ok(project) => project,
        Err(d) => return Proxy::Skip(d.message().to_owned()),
    };
    // Lake takes the directory as the root. zan looks up from it.
    if fs::canonicalize(&project.root).ok() != fs::canonicalize(root).ok() {
        return Proxy::Skip(format!("{} is not the root of a workspace", root.display()));
    }
    let (mut plan, mut reports) = match zan_plan::plan_with_reports(&mut project.loaded, targets) {
        Ok(planned) => planned,
        Err(e) => return Proxy::Skip(e.to_string()),
    };
    if let Some(part) = plan.not_planned.first() {
        return Proxy::Skip(format!("zan does not plan {part}"));
    }
    let allow = Allow::from_env(None);
    let command = Command::Lake(words);
    let mut notes = Vec::new();
    if !movers.is_empty() {
        match moved(
            (&project, &reports),
            &movers,
            &allow,
            &command,
            &global,
            out,
        ) {
            Moved::Skip(why) => return Proxy::Skip(why),
            Moved::Stop(diagnostic) => {
                return Proxy::Checked {
                    verdict: Verdict::Stop(diagnostic),
                    warnings: Vec::new(),
                    notes: Vec::new(),
                };
            }
            Moved::Unsure(why) => {
                let verbose = is_verbose(words);
                match planned((root, &movers), targets, &global, (why, verbose)) {
                    Ok(again) => {
                        Planned {
                            project,
                            plan,
                            reports,
                        } = *again;
                        // Lake checked out the commits of the manifest.
                        movers.clear();
                    }
                    Err(proxy) => return *proxy,
                }
            }
            Moved::Usual(more, ignore) => {
                notes = more;
                ignore.apply(&mut plan);
            }
        }
    }
    let verdict = check(
        &project,
        (&plan, &reports),
        &allow,
        &command,
        (&movers, &global),
    );
    if let Verdict::Go {
        unsure: Some(unsure),
        ..
    } = &verdict
    {
        notes.push(unsure.clone());
    }
    Proxy::Checked {
        verdict,
        warnings: Vec::new(),
        notes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn the_end_of_lake_build_no_build() {
        use std::os::unix::process::ExitStatusExt as _;
        use std::process::ExitStatus;
        // A wait status: the exit code in the second byte, or the signal.
        assert_eq!(after(ExitStatus::from_raw(0)), After::Loaded);
        assert_eq!(after(ExitStatus::from_raw(3 << 8)), After::Loaded);
        assert_eq!(after(ExitStatus::from_raw(4 << 8)), After::Restart);
        assert_eq!(after(ExitStatus::from_raw(1 << 8)), After::Failed);
        assert_eq!(after(ExitStatus::from_raw(2)), After::Signal);
        assert_eq!(after(ExitStatus::from_raw(9)), After::Signal);
    }

    #[test]
    fn the_step_after_lake_build_no_build() {
        // A missing import and an out-of-date module: Lake ends with 1 or
        // with 3, as its jobs end. The state is the same, so is the step.
        assert_eq!(next(&After::Failed, true), Next::Plan);
        assert_eq!(next(&After::Loaded, true), Next::Plan);
        // zan cannot plan: the output of a failed Lake gives the error.
        assert_eq!(next(&After::Failed, false), Next::Show);
        assert_eq!(next(&After::Loaded, false), Next::Warn);
        assert_eq!(next(&After::Restart, true), Next::Warn);
    }

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn the_packages_that_can_compile() {
        let none = Allow::new(None, None);
        assert_eq!(none.by("mathlib"), None);
        let all = Allow::new(Some(&[]), None);
        assert_eq!(all.by("mathlib"), Some("--allow-build"));
        let some = Allow::new(Some(&["batteries".to_owned()]), Some("mathlib, aesop"));
        assert_eq!(some.by("batteries"), Some("--allow-build"));
        assert_eq!(some.by("aesop"), Some(ALLOW_VAR));
        assert_eq!(some.by("qq"), None);
        for value in ["1", "all", " all "] {
            assert_eq!(
                Allow::new(None, Some(value)).by("qq"),
                Some(ALLOW_VAR),
                "{value}"
            );
        }
        assert_eq!(Allow::new(None, Some("")).by("qq"), None);
        assert_eq!(Allow::new(None, Some("0")).by("qq"), None);
    }

    #[test]
    fn a_command_again_with_the_build_allowed() {
        let targets = words("Demo Mathlib.Order.Basic");
        assert_eq!(
            Command::Zan(&targets).allowed("mathlib"),
            "zan build --allow-build=mathlib Demo Mathlib.Order.Basic"
        );
        let args = vec!["build".to_owned(), "a b".to_owned(), "it's".to_owned()];
        assert_eq!(
            Command::Lake(&args).allowed("mathlib,aesop"),
            "ZAN_ALLOW_BUILD=mathlib,aesop lake build 'a b' 'it'\\''s'"
        );
    }

    #[test]
    fn the_arguments_of_lake() {
        let build = |targets: &[&str], dir: Option<&str>| LakeArgs::Build {
            targets: targets.iter().map(|t| (*t).to_owned()).collect(),
            dir: dir.map(PathBuf::from),
        };
        assert_eq!(lake_args(&words("build")), build(&[], None));
        assert_eq!(
            lake_args(&words("-d sub build -q A B --log-level info --wfail")),
            build(&["A", "B"], Some("sub"))
        );
        assert_eq!(
            lake_args(&words("build --dir=sub -qv --no-ansi --log-level=warning")),
            build(&[], Some("sub"))
        );
        assert_eq!(lake_args(&words("env lean")), LakeArgs::Other);
        assert_eq!(lake_args(&words("exe cache get")), LakeArgs::Other);
        assert_eq!(lake_args(&words("-K x=1 env")), LakeArgs::Other);
        assert_eq!(lake_args(&words("")), LakeArgs::Other);
    }

    // Case 13 of the suite: each of these flags turns the gate off.
    #[test]
    fn each_flag_that_the_gate_does_not_check() {
        for (line, flag) in [
            ("build -K x=1", "-K"),
            ("build -R", "-R"),
            ("build --reconfigure", "--reconfigure"),
            ("build --old", "--old"),
            ("build -H", "-H"),
            ("build --rehash", "--rehash"),
            ("build --no-build", "--no-build"),
            ("build --no-cache", "--no-cache"),
            ("build --try-cache", "--try-cache"),
            ("-f other.lean build", "-f"),
            ("build --file=other.lean", "--file"),
            ("build -U", "-U"),
            ("build -qK", "-qK"),
            ("build --help", "--help"),
            ("build --fail-level error", "--fail-level"),
            ("build -- A", "--"),
            ("build -d", "-d"),
        ] {
            assert_eq!(
                lake_args(&words(line)),
                LakeArgs::Skip(flag.to_owned()),
                "{line}"
            );
        }
    }

    #[test]
    fn verbose_lake() {
        assert!(is_verbose(&words("build -v")));
        assert!(is_verbose(&words("build --verbose")));
        assert!(is_verbose(&words("-qv build")));
        assert!(!is_verbose(&words("build -q")));
        assert!(!is_verbose(&words("build -- -v")));
        assert!(!is_verbose(&words("build --no-ansi")));
    }

    fn record(rev: &str, missing: usize, needed: bool) -> Record {
        Record {
            rev: Some(rev.to_owned()),
            toolchain: "leanprover/lean4:v4.36.0".to_owned(),
            missing,
            needed,
        }
    }

    const REV: &str = "3f2a91c0000000000000000000000000000000ff";
    const TOOLCHAIN: &str = "leanprover/lean4:v4.36.0";

    #[test]
    fn no_record_asks_for_cache_get() {
        let (cause, get) = files_cause(None, Some(REV), TOOLCHAIN, 20).unwrap();
        assert!(get);
        assert_eq!(
            cause,
            "20 modules have no build files, and `zan cache get` did not run for mathlib 3f2a91c with leanprover/lean4:v4.36.0"
        );
        let (cause, get) = files_cause(None, Some(REV), TOOLCHAIN, 0).unwrap();
        assert!(get);
        assert!(cause.starts_with("`zan cache get` did not run for mathlib 3f2a91c"));
    }

    #[test]
    fn a_record_of_another_commit_or_toolchain_asks_for_cache_get() {
        let old = record("0000000", 0, false);
        let (_, get) = files_cause(Some(&old), Some(REV), TOOLCHAIN, 3).unwrap();
        assert!(get);
        let other = Record {
            toolchain: "leanprover/lean4:v4.37.0".to_owned(),
            ..record(REV, 0, false)
        };
        let (_, get) = files_cause(Some(&other), Some(REV), TOOLCHAIN, 0).unwrap();
        assert!(get);
    }

    // `zan cache get` ran for this commit, and the server has no files,
    // as for a fork: the hint must not ask for `zan cache get` again.
    #[test]
    fn a_cache_with_no_files_does_not_ask_for_cache_get() {
        let got = record(REV, 9_117, false);
        let (cause, get) = files_cause(Some(&got), Some(REV), TOOLCHAIN, 1_204).unwrap();
        assert!(!get);
        assert_eq!(
            cause,
            "the Mathlib cache has no files for 1,204 modules: `zan cache get` ran for mathlib 3f2a91c, and the server did not have them"
        );
    }

    #[test]
    fn a_get_of_the_needed_modules() {
        let got = record(REV, 0, true);
        let (cause, get) = files_cause(Some(&got), Some(REV), TOOLCHAIN, 5).unwrap();
        assert!(get);
        assert!(cause.contains("--needed"), "{cause}");
    }

    #[test]
    fn removed_files_ask_for_cache_get() {
        // More modules have no files than the server did not have.
        let got = record(REV, 2, false);
        let (cause, get) = files_cause(Some(&got), Some(REV), TOOLCHAIN, 5).unwrap();
        assert!(get);
        assert!(cause.contains("a command removed them"), "{cause}");
    }

    #[test]
    fn an_edit_has_no_cause_about_files() {
        let got = record(REV, 0, false);
        assert_eq!(files_cause(Some(&got), Some(REV), TOOLCHAIN, 0), None);
    }

    #[test]
    fn the_record_on_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_record(dir.path()), None);
        let got = record(REV, 4, true);
        save_record(dir.path(), &got).unwrap();
        assert_eq!(read_record(dir.path()), Some(got));
        let mathlib = Record {
            rev: None,
            ..record(REV, 0, false)
        };
        save_record(dir.path(), &mathlib).unwrap();
        assert_eq!(read_record(dir.path()), Some(mathlib));
    }

    // A full get and then `zan cache get --needed` for the same commit:
    // the cause must not say that only the imported modules came.
    #[test]
    fn a_needed_get_after_a_full_get_stays_full() {
        let dir = tempfile::tempdir().unwrap();
        save_record(dir.path(), &record(REV, 7, false)).unwrap();
        save_record(dir.path(), &record(REV, 2, true)).unwrap();
        assert_eq!(read_record(dir.path()), Some(record(REV, 7, false)));
        // A needed get for another commit or toolchain replaces it.
        save_record(dir.path(), &record("0000000", 2, true)).unwrap();
        assert_eq!(read_record(dir.path()), Some(record("0000000", 2, true)));
        let other = Record {
            toolchain: "leanprover/lean4:v4.37.0".to_owned(),
            ..record("0000000", 0, true)
        };
        save_record(dir.path(), &record("0000000", 0, false)).unwrap();
        save_record(dir.path(), &other).unwrap();
        assert_eq!(read_record(dir.path()), Some(other));
        // A full get after a needed get is a full get.
        save_record(dir.path(), &record(REV, 0, true)).unwrap();
        save_record(dir.path(), &record(REV, 1, false)).unwrap();
        assert_eq!(read_record(dir.path()), Some(record(REV, 1, false)));
    }

    #[test]
    fn the_toolchain_of_mathlib() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(other_toolchain(dir.path(), TOOLCHAIN), None);
        fs::write(
            dir.path().join("lean-toolchain"),
            "leanprover/lean4:v4.36.0\n",
        )
        .unwrap();
        assert_eq!(other_toolchain(dir.path(), TOOLCHAIN), None);
        assert_eq!(other_toolchain(dir.path(), "v4.36.0"), None);
        assert_eq!(
            other_toolchain(dir.path(), "leanprover/lean4:v4.37.0").as_deref(),
            Some("leanprover/lean4:v4.36.0")
        );
    }

    #[test]
    fn a_short_commit() {
        assert_eq!(short(REV), "3f2a91c");
        assert_eq!(short("abc"), "abc");
    }
}
