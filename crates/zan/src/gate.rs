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
//! If the project has no clone of Mathlib yet, zan gets Mathlib and its
//! build files before the gate plans the build (see [`crate::fetch`]).
//!
//! `zan build` always has the gate. The `lake` proxy has it only for
//! `lake build`. The proxy reads the lakefiles as `zan build` does, but it
//! runs the probe only if the probe is built, and a part that zan does not
//! plan only makes the check less sure (see `sort`). When Lake changes the
//! toolchain and runs again, the gate checks the second run with the new
//! toolchain. Lake runs as it runs with no gate in these cases, which the
//! gate does not check:
//!
//! - the flags `-K`, `-f` and `--file`, `--`, and flags that the gate does
//!   not know (see `KNOWN_FLAGS` and `KNOWN_WITH_VALUE`),
//! - `-d` or `--dir` with no value, and a directory that is not the root of
//!   a workspace,
//! - a lakefile with no saved probe output when the probe is not built, a
//!   probe or a load that fails, and a plan that zan cannot make.
//!
//! A checkout that is not at the commit of the manifest has its own rules
//! (see `moved`). When these cannot tell, zan lets the real Lake check out
//! the commits with `lake build --no-build TARGETS`, plans again and
//! checks that plan (see [`again`]).
//!
//! `zan build --allow-build[=PKG,...]` and `ZAN_ALLOW_BUILD=all|PKG,...`
//! let Lake compile the modules of these packages, with one Z0211 warning
//! for each package. When neither is set, `allow-build = ["PKG", ...]` in
//! the `zan.toml` of the project does the same, else the one in
//! `$ZAN_CONFIG_DIR`. `ZAN_BUILD_GATE=0` turns the gate off for `zan build`
//! and for the proxy, whatever the other settings say. Lake then compiles
//! what it must, which for all of Mathlib takes hours. Each stop names
//! these ways out, so that no one must read the docs to go on.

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
use zan_toolchain::ZanToml;
use zan_trace::{Action, Class, Report};

use crate::Output;
use crate::explain::Facts;
use crate::plan::{Lakefiles, Project};

mod moved;

pub(crate) use moved::{Git2, Moved, Mover, by_hand, decide as moved, movers};

/// The variable that turns off the gate of `zan build` and of the `lake`
/// proxy with `0`.
const GATE_VAR: &str = "ZAN_BUILD_GATE";

/// The key of `zan.toml` with the packages that Lake can compile.
const ALLOW_KEY: &str = "allow-build";

/// Whether `ZAN_BUILD_GATE=0` turns the build gate off.
pub(crate) fn is_off() -> bool {
    std::env::var(GATE_VAR).is_ok_and(|v| v.trim() == "0")
}

/// The variable that lets Lake compile cached packages.
const ALLOW_VAR: &str = "ZAN_ALLOW_BUILD";

/// The record of the last `zan cache get` for Mathlib, in the project.
/// Version 1 came from a zan that took generation 5 of the cache names for
/// each Mathlib, so its count of missing files can be wrong.
const RECORD: &str = ".lake/zan/cache-get-v2.json";

/// The directory of the packages when the manifest does not name one.
const PACKAGES_DIR: &str = ".lake/packages";

/// The flags of `lake build` with no value that the gate knows.
pub(crate) const KNOWN_FLAGS: &[&str] = &[
    "-q",
    "--quiet",
    "-v",
    "--verbose",
    "--wfail",
    "--iofail",
    "--ansi",
    "--no-ansi",
];

/// The flags of `lake build` with a value that the gate knows. They
/// change the output and the exit code of Lake, not what it builds.
///
/// `--fail-level` sets the same `failLv` as `--wfail` and `--iofail`
/// (`src/lake/Lake/CLI/Main.lean`: `| "--fail-level" => do let failLv ←
/// takeOptArg' ...; modifyThe LakeOptions ({· with failLv})`). The build
/// reads it only when it reports a job that has ended (`reportJob` in
/// `src/lake/Lake/Build/Run.lean`: `let failed := strictAnd
/// log.hasEntries (maxLv ≥ failLv)`). A job that is up to date replays
/// its saved log into its log (`SavedTrace.replayIfUpToDate'` in
/// `src/lake/Lake/Build/Common.lean`), so the level can fail that job, but
/// Lake does not build it again. Each tag of the epoch table, v4.32.0 to
/// v4.38.0-rc2, has these lines.
pub(crate) const KNOWN_WITH_VALUE: &[&str] = &["--log-level", "--fail-level"];

/// The flags of Lake with a value that the gate does not check, such as
/// `-K` and `-f`.
const SKIP_WITH_VALUE: &[&str] = &["-K", "-f", "--file"];

/// What lets Lake compile a package.
#[derive(Debug, Clone, PartialEq, Eq)]
enum By {
    /// `--allow-build`.
    Flag,
    /// `ZAN_ALLOW_BUILD`.
    Var,
    /// The cache has no files for the package. Only for the build of a tool.
    NoFiles,
    /// `allow-build` in this `zan.toml`.
    File(PathBuf),
}

impl std::fmt::Display for By {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            By::Flag => f.write_str("`--allow-build`"),
            By::Var => write!(f, "`{ALLOW_VAR}`"),
            By::NoFiles => f.write_str("the build of a tool"),
            By::File(path) => write!(f, "`{ALLOW_KEY}` in {}", path.display()),
        }
    }
}

/// The packages that Lake can compile, and what lets it.
#[derive(Debug, Default)]
pub(crate) struct Allow {
    /// All packages, and what lets Lake compile them.
    all: Option<By>,
    /// Some packages, and what lets Lake compile each.
    packages: Vec<(String, By)>,
    /// What gave `*`, which is not a package.
    star: Option<By>,
}

impl Allow {
    /// The packages of `--allow-build` and of `ZAN_ALLOW_BUILD`.
    /// `--allow-build` with no value, `all` and (in the variable) `1` mean
    /// all packages. An empty variable means none.
    pub(crate) fn new(flag: Option<&[String]>, var: Option<&str>) -> Self {
        let mut allow = Allow::default();
        if let Some(names) = flag {
            if names.is_empty() {
                allow.all = Some(By::Flag);
            }
            allow.add(names.iter().map(String::as_str), &By::Flag);
        }
        if let Some(var) = var {
            if var.trim() == "1" {
                allow.all.get_or_insert(By::Var);
            } else {
                allow.add(var.split(','), &By::Var);
            }
        }
        allow
    }

    /// The packages of `ZAN_ALLOW_BUILD` alone, for the build of a tool:
    /// the `zan.toml` of a project says nothing about a tool.
    pub(crate) fn of_var() -> Self {
        Self::new(None, std::env::var(ALLOW_VAR).ok().as_deref())
    }

    /// Let Lake compile the packages of `manifest`, but not Mathlib.
    pub(crate) fn all_but_mathlib(&mut self, manifest: &Manifest) {
        for package in manifest.packages.iter().filter(|p| !is_mathlib(&p.name)) {
            let name = package.name.to_string_unescaped();
            self.add(std::iter::once(name.as_str()), &By::NoFiles);
        }
    }

    /// Lake can compile each package.
    pub(crate) fn is_all(&self) -> bool {
        self.all.is_some()
    }

    /// The packages that Lake can compile in the workspace in `root`:
    /// those of `--allow-build` and `ZAN_ALLOW_BUILD`, or if neither is
    /// set, `allow-build` in the `zan.toml` of the project, else in the
    /// `zan.toml` of the user. A file that zan cannot read, a value that
    /// is not an array of strings, and `*` are errors.
    pub(crate) fn load(flag: Option<&[String]>, root: &Path) -> Result<Self, Diagnostic> {
        let var = std::env::var(ALLOW_VAR).ok();
        Self::load_from(flag, var.as_deref(), &allow_files(root))
    }

    /// [`Allow::load`] with the value of `ZAN_ALLOW_BUILD` and the
    /// `zan.toml` files, the first one first.
    fn load_from(
        flag: Option<&[String]>,
        var: Option<&str>,
        files: &[PathBuf],
    ) -> Result<Self, Diagnostic> {
        let allow = if flag.is_some() || var.is_some() {
            Self::new(flag, var)
        } else {
            let mut allow = Allow::default();
            for file in files {
                let names =
                    zan_toolchain::string_array(file, ALLOW_KEY).map_err(|e| e.to_diagnostic())?;
                if let Some(names) = names {
                    allow.add(names.iter().map(String::as_str), &By::File(file.clone()));
                    break;
                }
            }
            allow
        };
        match &allow.star {
            Some(by) => Err(Diagnostic::new(
                Code::SettingInvalid,
                format!("{by} names `*`, which is not a package"),
            )
            .hint("Write `all` to let Lake compile all packages")),
            None => Ok(allow),
        }
    }

    fn add<'a>(&mut self, names: impl Iterator<Item = &'a str>, by: &By) {
        for name in names.map(str::trim).filter(|n| !n.is_empty()) {
            if name == "all" {
                self.all.get_or_insert_with(|| by.clone());
            } else if name == "*" {
                self.star.get_or_insert_with(|| by.clone());
            } else if !self.packages.iter().any(|(n, _)| n == name) {
                self.packages.push((name.to_owned(), by.clone()));
            }
        }
    }

    /// Whether Lake can compile the package `name`.
    pub(crate) fn has(&self, name: &str) -> bool {
        self.by(name).is_some()
    }

    /// What lets Lake compile the package `name`, if something does.
    fn by(&self, name: &str) -> Option<&By> {
        self.packages
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, by)| by)
            .or(self.all.as_ref())
    }

    /// A warning for each name in `allow-build` of the project's
    /// `zan.toml` in `root` that is not a package of `ws`, so that a typo
    /// does not look as if it works. The file of the user is for many
    /// projects, so its names give no warning. A key that zan does not
    /// know gives a warning in both files.
    pub(crate) fn unknown(&self, ws: &zan_workspace::Workspace, root: &Path) -> Vec<String> {
        let mut names: Vec<String> = ws
            .packages
            .iter()
            .map(|p| p.entry.name.to_string_unescaped())
            .collect();
        names.extend(ws.manifest.as_ref().map(|m| m.name.to_string_unescaped()));
        let known: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut warnings = unknown_keys(&allow_files(root));
        warnings.extend(self.unknown_in(&root.join(zan_toolchain::ZAN_TOML), &known));
        warnings
    }

    /// The warnings of [`Allow::unknown`] for the project file `project`
    /// and the packages `known`.
    fn unknown_in(&self, project: &Path, known: &[&str]) -> Vec<String> {
        self.packages
            .iter()
            .filter(|(name, by)| {
                matches!(by, By::File(file) if file == project) && !known.contains(&name.as_str())
            })
            .map(|(name, by)| {
                let near = zan_lakefile::nearest(name, known).map_or_else(
                    || ". Remove it".to_owned(),
                    |n| format!(". Did you mean `{n}`?"),
                );
                format!("{by} names `{name}`, which is not a package of this workspace{near}")
            })
            .collect()
    }
}

/// A warning for each key in the `zan.toml` files of [`allow_files`] that
/// zan does not read there. It is not an error, because a newer zan can
/// know the key.
fn unknown_keys(files: &[PathBuf]) -> Vec<String> {
    let mut warnings = Vec::new();
    for (path, file) in files.iter().zip([ZanToml::Project, ZanToml::User]) {
        for key in zan_toolchain::unknown_keys(path, file) {
            let is_key = |name: &str| zan_toolchain::KEYS.iter().any(|k| k.name == name);
            let why = if key.rsplit_once('.').is_some_and(|(_, name)| is_key(name)) {
                ". Put this line before the first table, such as `[test]`".to_owned()
            } else if is_key(&key) {
                match file {
                    ZanToml::Project => ". It works only in the zan.toml of your settings folder",
                    ZanToml::User => ". It works only in the zan.toml of a project",
                }
                .to_owned()
            } else {
                let known: Vec<&str> = zan_toolchain::KEYS
                    .iter()
                    .filter(|k| k.files.contains(&file))
                    .map(|k| k.name)
                    .collect();
                zan_lakefile::nearest(&key, &known).map_or_else(
                    || ", because this zan does not know it".to_owned(),
                    |near| format!(". Did you mean `{near}`?"),
                )
            };
            warnings.push(format!("zan ignores `{key}` in {}{why}", path.display()));
        }
    }
    warnings
}

/// The `zan.toml` files that can have `allow-build` for the workspace in
/// `root`: the file of the project first, then the file of the user.
fn allow_files(root: &Path) -> Vec<PathBuf> {
    let mut files = vec![root.join(zan_toolchain::ZAN_TOML)];
    if let Ok(dirs) = zan_toolchain::Dirs::from_lookup(None, |name| std::env::var_os(name)) {
        files.push(dirs.config.join(zan_toolchain::ZAN_TOML));
    }
    files
}

/// The hint that lets Lake compile `packages` in each build of the
/// project in `root`, or that turns the gate off. It comes after the hint
/// for one run. It is one hint, because a stop can have a fix and the
/// hint for one run before it, and zan shows at most three hints.
fn lasting_hint(diagnostic: Diagnostic, root: &Path, packages: &[String]) -> Diagnostic {
    lasting_hint_in(diagnostic, &allow_files(root), packages)
}

/// [`lasting_hint`] with the `zan.toml` files of [`allow_files`]. The
/// hint is for the file of the project. If that file has `allow-build`,
/// the hint changes the line, because a second line is not valid TOML.
/// Else the hint adds a line, with the names of the user file, because
/// the line of the project replaces them.
fn lasting_hint_in(diagnostic: Diagnostic, files: &[PathBuf], packages: &[String]) -> Diagnostic {
    let Some(project) = files.first() else {
        return diagnostic;
    };
    let names = |file: &PathBuf| zan_toolchain::string_array(file, ALLOW_KEY).ok().flatten();
    let line = |list: &[String]| {
        let list: Vec<String> = list.iter().map(|p| format!("\"{p}\"")).collect();
        format!("`{ALLOW_KEY} = [{}]`", list.join(", "))
    };
    let merged = |mut list: Vec<String>| {
        for p in packages {
            if !list.contains(p) {
                list.push(p.clone());
            }
        }
        list
    };
    let edit = if let Some(old) = names(project) {
        format!(
            "Change {} in {} to {}",
            line(&old),
            project.display(),
            line(&merged(old.clone()))
        )
    } else {
        let user = files.get(1).and_then(names).unwrap_or_default();
        format!("Add {} to {}", line(&merged(user)), project.display())
    };
    diagnostic.hint(format!(
        "{edit} to allow this in each build, or set `{GATE_VAR}=0` to turn the build gate off"
    ))
}

/// The command that the gate checks. The hints give it again.
#[derive(Debug)]
pub(crate) enum Command<'a> {
    /// `zan build` with these targets.
    Zan(&'a [String]),
    /// `zan run` with these words after its options.
    Run(&'a [String]),
    /// `zan test` with these words after its options.
    Test(&'a [String]),
    /// `zan lint` with these arguments for Lake.
    Lint(&'a [String]),
    /// `zan check` with these arguments for Lake.
    Check(&'a [String]),
    /// `lake` with these arguments.
    Lake(&'a [String]),
}

impl Command<'_> {
    /// The name of the command, for a message.
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Command::Zan(_) => "zan build",
            Command::Run(_) => "zan run",
            Command::Test(_) => "zan test",
            Command::Lint(_) => "zan lint",
            Command::Check(_) => "zan check",
            Command::Lake(_) => "lake",
        }
    }

    /// The command again, with the build of `packages` allowed.
    fn allowed(&self, packages: &str) -> String {
        let mut line = match self {
            Command::Lake(_) => format!("{ALLOW_VAR}={packages} lake"),
            _ => format!("{} --allow-build={packages}", self.name()),
        };
        let (Command::Zan(words)
        | Command::Run(words)
        | Command::Test(words)
        | Command::Lint(words)
        | Command::Check(words)
        | Command::Lake(words)) = self;
        for word in *words {
            line.push(' ');
            line.push_str(&quote(word));
        }
        line
    }
}

/// A word for a shell, in quotes if it needs them.
pub(crate) fn quote(word: &str) -> String {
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
        /// What zan says of the cached modules that it cannot check.
        unsure: Option<Unsure>,
    },
    /// Lake must not run.
    Stop(Diagnostic),
}

/// What zan says of the cached modules that it cannot check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Unsure {
    /// The text for the user.
    pub(crate) text: String,
    /// Whether the text is a warning in each case. A text that is not one
    /// is a note of `-v` in the proxy.
    pub(crate) plain: bool,
    /// Why zan cannot check them, for `-v`.
    pub(crate) why: Option<String>,
}

impl Unsure {
    /// The text for `unsure` cached modules that zan cannot check. In
    /// `hidden`, Lake's `translate-config` read the lakefiles in place of
    /// the probe, and does not show all that Lake builds for these
    /// packages, for the reason next to each one.
    fn new(unsure: usize, hidden: &[(Name, String)]) -> Self {
        if hidden.is_empty() {
            return Self {
                text: format!(
                    "zan cannot tell if Lake compiles {} of dependencies that should come from the cache. Run `zan plan` to see them",
                    modules(unsure)
                ),
                plain: false,
                why: None,
            };
        }
        // One line for each reason, with the packages that it applies to.
        let mut reasons: Vec<(&str, Vec<String>)> = Vec::new();
        for (package, why) in hidden {
            let name = format!("`{package}`");
            if let Some((_, names)) = reasons.iter_mut().find(|r| r.0 == why.as_str()) {
                names.push(name);
            } else {
                reasons.push((why.as_str(), vec![name]));
            }
        }
        let reasons: Vec<String> = reasons
            .iter()
            .map(|(why, names)| format!("for {}, {why}", names.join(", ")))
            .collect();
        Self {
            text: format!(
                "zan cannot check this build: it cannot tell if Lake compiles {} that should come from the cache",
                modules(unsure)
            ),
            plain: true,
            why: Some(format!(
                "zan did not use the probe, so Lake's `translate-config` read the lakefiles. Its output does not show all that Lake builds: {}. Run `zan plan` to see them",
                reasons.join("; ")
            )),
        }
    }
}

impl Unsure {
    /// Add a hint for the `no_files` cached modules that zan cannot check
    /// and that have no trace on the disk. The hint says nothing of the
    /// plan: `zan cache get` gives the files of Mathlib's cache.
    fn with_no_files(mut self, no_files: usize) -> Self {
        if no_files > 0 {
            self.text = format!(
                "{}. No build files are on the disk for {} of these modules. Run `zan cache get` to get the build files of mathlib",
                self.text,
                format::thousands(no_files as u64)
            );
        }
        self
    }
}

/// The number of cached modules in `plan` that zan cannot check and that
/// have no trace on the disk. An allowed package does not count.
fn no_trace(
    plan: &zan_plan::Plan,
    reports: &[Report],
    cached: &HashSet<Name>,
    allow: &Allow,
) -> usize {
    let names: HashSet<&Name> = plan
        .unknown
        .iter()
        .chain(&plan.may_build)
        .filter(|e| {
            cached_package(cached, e).is_some_and(|p| allow.by(&p.to_string_unescaped()).is_none())
        })
        .map(|e| &e.module)
        .collect();
    reports
        .iter()
        .filter(|r| names.contains(&r.module) && r.class == Class::NoTrace)
        .count()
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
    /// The commit in the manifest, also of a Mathlib that `zan vendor`
    /// copied. `None` if the workspace is Mathlib, or if Mathlib is a path
    /// dependency.
    rev: Option<String>,
    /// The directory of Mathlib.
    dir: PathBuf,
}

/// The Mathlib of the workspace `ws`, if it has one.
fn mathlib(ws: &zan_workspace::Workspace) -> Option<Mathlib> {
    let manifest = crate::vendor::pinned(ws)?;
    if is_mathlib(&manifest.name) {
        return Some(Mathlib {
            rev: None,
            dir: ws.dir.clone(),
        });
    }
    let package = ws.packages.iter().find(|p| is_mathlib(&p.entry.name))?;
    Some(Mathlib {
        rev: mathlib_rev(&manifest),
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
/// workspace that has Mathlib, and their copies of `zan vendor`.
fn cached_packages(ws: &zan_workspace::Workspace) -> HashSet<Name> {
    let Some(manifest) = crate::vendor::pinned(ws).filter(|m| has_mathlib(m)) else {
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
    let (groups, unsure) = sort(plan, &cached, allow);
    let (allowed, refused): (Vec<Group>, Vec<Group>) = groups
        .into_iter()
        .partition(|g| allow.by(&g.package.to_string_unescaped()).is_some());
    if refused.is_empty() {
        let allowed = allowed
            .iter()
            .filter_map(|g| {
                let because = match allow.by(&g.package.to_string_unescaped())? {
                    By::NoFiles => "the cache does not have them".to_owned(),
                    by => format!("{by} allows it"),
                };
                Some(Diagnostic::new(
                    Code::BuildAllowed,
                    format!(
                        "Lake compiles {} of `{}` that should come from the cache, because {because}",
                        modules(g.builds.len()),
                        g.package
                    ),
                ))
            })
            .collect();
        let unsure = (unsure > 0).then(|| {
            // The packages that zan cannot check because Lake read the
            // lakefiles and does not show all of them. An allowed package
            // does not count.
            let mut hidden: Vec<(Name, String)> = Vec::new();
            for entry in plan
                .unknown
                .iter()
                .chain(&plan.mismatch)
                .chain(&plan.may_build)
            {
                if let Some(package) = cached_package(&cached, entry)
                    && let Some(why) = project.loaded.hidden(package)
                    && allow.by(&package.to_string_unescaped()).is_none()
                    && !hidden.iter().any(|(p, _)| p == package)
                {
                    hidden.push((package.clone(), why.to_owned()));
                }
            }
            Unsure::new(unsure, &hidden).with_no_files(no_trace(plan, reports, &cached, allow))
        });
        return Verdict::Go { allowed, unsure };
    }
    let packages: Vec<String> = refused
        .iter()
        .map(|g| g.package.to_string_unescaped())
        .collect();
    let diagnostic = refuse((project, reports), &refused, command, moving);
    Verdict::Stop(lasting_hint(diagnostic, &project.root, &packages))
}

/// The cached modules of `plan`, of the packages in `cached`: the groups
/// of modules that Lake builds, by package, and the number of modules that
/// zan cannot check. A module that may build, that zan does not know, or
/// whose custom target does not match counts as one that zan cannot check,
/// unless its package has a group or `allow` allows it.
///
/// The parts in `plan.not_planned` do not count: zan has no modules for
/// them. A module that zan does not know because of such a part is in
/// `plan.unknown`. A module that builds in a package of
/// `plan.half_planned` needs such a part, so zan cannot check it either.
fn sort(plan: &zan_plan::Plan, cached: &HashSet<Name>, allow: &Allow) -> (Vec<Group>, usize) {
    let allowed = |package: &Name| allow.by(&package.to_string_unescaped()).is_some();
    let mut groups: Vec<Group> = Vec::new();
    let mut unsure = 0;
    for entry in &plan.builds {
        let Some(package) = cached_package(cached, entry) else {
            continue;
        };
        if plan.half_planned.contains(package) {
            if !allowed(package) {
                unsure += 1;
            }
            continue;
        }
        match groups.iter_mut().find(|g| &g.package == package) {
            Some(group) => group.builds.push(entry.module.clone()),
            None => groups.push(Group {
                package: package.clone(),
                builds: vec![entry.module.clone()],
                may_build: 0,
            }),
        }
    }
    for entry in &plan.may_build {
        let Some(package) = cached_package(cached, entry) else {
            continue;
        };
        match groups.iter_mut().find(|g| &g.package == package) {
            Some(group) => group.may_build += 1,
            None if !allowed(package) => unsure += 1,
            None => {}
        }
    }
    for entry in plan.unknown.iter().chain(&plan.mismatch) {
        if let Some(package) = cached_package(cached, entry)
            && !groups.iter().any(|g| &g.package == package)
            && !allowed(package)
        {
            unsure += 1;
        }
    }
    (groups, unsure)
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
            _ if KNOWN_WITH_VALUE.contains(&w) => {
                words.next();
            }
            _ if KNOWN_WITH_VALUE.contains(&flag) || KNOWN_FLAGS.contains(&w) => {}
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

impl Proxy {
    /// Lake does not run, because of `diagnostic`.
    fn stop(diagnostic: Diagnostic) -> Self {
        Proxy::Checked {
            verdict: Verdict::Stop(diagnostic),
            warnings: Vec::new(),
            notes: Vec::new(),
        }
    }
}

/// The gate of the `lake` proxy. `args[0]` is the program, and Lake runs
/// in `cwd`. An error stops the build, and Lake does not start. When the
/// gate is off or cannot check the command, Lake runs as it runs with no
/// gate.
pub(crate) fn lake(args: &[OsString], cwd: &Path, global: &GlobalArgs) -> Result<(), Diagnostic> {
    if is_off() {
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
/// compiles nothing. Then zan loads the project again, reads the
/// lakefiles as `lakefiles` says, and plans `targets`. The proxy
/// gives [`Lakefiles::Built`], so it does not compile the probe here
/// either: with no built probe and no saved output, zan cannot plan, and
/// Lake runs with the warning `why`.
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
    (global, lakefiles): (&GlobalArgs, Lakefiles),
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
    let planned = plan_again(root, targets, global, lakefiles);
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

/// Load the project in `root` again, with the lakefiles read as
/// `lakefiles` says, and plan `targets`, if the clones are at the commits
/// of the manifest.
fn plan_again(
    root: &Path,
    targets: &[String],
    global: &GlobalArgs,
    lakefiles: Lakefiles,
) -> Option<Planned> {
    let global = GlobalArgs {
        directory: Some(root.to_path_buf()),
        project: None,
        ..global.clone()
    };
    let mut project = crate::plan::load_with(&global, "the build", lakefiles).ok()?;
    let moved = project
        .ws
        .built_manifest()
        .is_some_and(|manifest| !movers(&project.root, manifest).is_empty());
    if moved {
        return None;
    }
    let (plan, reports) = project.plan(targets, &global).ok()?;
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
    // As for the first load, the proxy does not compile the probe.
    match again(
        moving,
        targets,
        &[],
        (global, Lakefiles::Built),
        (why, show),
    ) {
        Again::Plan(again) => Ok(again),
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

/// The packages that Lake can compile in the build of `project` through
/// the proxy. The proxy must not fail for a fault that Lake does not have,
/// so a `zan.toml` that zan cannot read gives a warning, and the gate
/// checks as if it had no `allow-build`.
fn proxy_allow(project: &Project, out: &Output) -> Allow {
    let allow = Allow::load(None, &project.root).unwrap_or_else(|d| {
        let mut warning = format!(
            "{}, so the build gate does not use it in this run",
            d.message()
        );
        if let Some(fix) = d.hints().first() {
            warning = format!("{warning}. {fix}");
        }
        out.warn(&warning);
        Allow::default()
    });
    for warning in allow.unknown(&project.ws, &project.root) {
        out.warn(&warning);
    }
    allow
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
    let global = GlobalArgs {
        directory: Some(root.to_path_buf()),
        project: None,
        ..global.clone()
    };
    // Lake would clone Mathlib and then compile it.
    if let Err(diagnostic) = crate::fetch::before_lake(root, &global, out) {
        return Proxy::stop(diagnostic);
    }
    // The probe reads a lakefile with no saved output, as for `zan build`,
    // and saves the output for the next run. It runs only if it is built:
    // its compile takes seconds (3.5 s for a new toolchain on a GitHub
    // runner). This holds for each load of the gate, also the one after
    // `lake build --no-build` in [`planned`]. If the probe fails, Lake runs
    // and gives its own error.
    let mut project = match crate::plan::load_with(&global, "the build", Lakefiles::Built) {
        Ok(project) => project,
        Err(d) => return Proxy::Skip(d.message().to_owned()),
    };
    // Lake takes the directory as the root. zan looks up from it.
    if fs::canonicalize(&project.root).ok() != fs::canonicalize(root).ok() {
        return Proxy::Skip(format!("{} is not the root of a workspace", root.display()));
    }
    let (mut plan, mut reports) = match project.plan(targets, &global) {
        Ok(planned) => planned,
        Err(e) => return Proxy::Skip(e.to_string()),
    };
    let mut movers = project
        .ws
        .built_manifest()
        .map_or_else(Vec::new, |manifest| movers(root, manifest));
    let allow = proxy_allow(&project, out);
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
            Moved::Stop(diagnostic) => return Proxy::stop(diagnostic),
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
    // The gate checks the modules that zan plans. A part that zan does not
    // plan cannot stop the build, and a cached module that zan does not
    // know because of it is one that zan cannot check (see [`sort`]).
    if let Some(part) = plan.not_planned.first() {
        notes.push(format!(
            "zan does not plan {part}, so the build gate does not check it"
        ));
    }
    let verdict = check(
        &project,
        (&plan, &reports),
        &allow,
        &command,
        (&movers, &global),
    );
    let mut warnings = Vec::new();
    if let Verdict::Go {
        unsure: Some(unsure),
        ..
    } = &verdict
    {
        if unsure.plain {
            warnings.push(unsure.text.clone());
        } else {
            notes.push(unsure.text.clone());
        }
        notes.extend(unsure.why.clone());
    }
    Proxy::Checked {
        verdict,
        warnings,
        notes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_text_for_modules_that_zan_cannot_check_says_why_with_v() {
        let mathlib = Name::from_strs(["mathlib"]);
        let batteries = Name::from_strs(["batteries"]);
        let usual = Unsure::new(3, &[]);
        assert_eq!(
            usual.text,
            "zan cannot tell if Lake compiles 3 modules of dependencies that should come from the cache. Run `zan plan` to see them"
        );
        assert!(!usual.plain);
        assert_eq!(usual.why, None);

        let facets = "the lakefile of `mathlib` has `macro`, so it may declare facets that Lake's `translate-config` does not show".to_owned();
        let one = Unsure::new(182, &[(mathlib.clone(), facets.clone())]);
        assert_eq!(
            one.text,
            "zan cannot check this build: it cannot tell if Lake compiles 182 modules that should come from the cache"
        );
        assert!(one.plain);
        assert_eq!(
            one.why.as_deref(),
            Some(
                "zan did not use the probe, so Lake's `translate-config` read the lakefiles. Its output does not show all that Lake builds: for `mathlib`, the lakefile of `mathlib` has `macro`, so it may declare facets that Lake's `translate-config` does not show. Run `zan plan` to see them"
            )
        );

        let empty = Unsure::new(182, &[(mathlib.clone(), facets.clone())]).with_no_files(2);
        assert_eq!(
            empty.text,
            format!(
                "{}. No build files are on the disk for 2 of these modules. Run `zan cache get` to get the build files of mathlib",
                one.text
            )
        );
        assert_eq!(empty.why, one.why);
        assert_eq!(one.clone().with_no_files(0), one);

        let precompile = "it precompiles imports, and Lake's `translate-config` does not show the `extern_lib` targets".to_owned();
        let other = Unsure::new(
            1,
            &[
                (mathlib, facets.clone()),
                (batteries, facets),
                (Name::from_strs(["ffi"]), precompile),
            ],
        );
        assert_eq!(
            other.text,
            "zan cannot check this build: it cannot tell if Lake compiles 1 module that should come from the cache"
        );
        assert!(other.plain);
        assert_eq!(
            other.why.as_deref(),
            Some(
                "zan did not use the probe, so Lake's `translate-config` read the lakefiles. Its output does not show all that Lake builds: for `mathlib`, `batteries`, the lakefile of `mathlib` has `macro`, so it may declare facets that Lake's `translate-config` does not show; for `ffi`, it precompiles imports, and Lake's `translate-config` does not show the `extern_lib` targets. Run `zan plan` to see them"
            )
        );
    }

    /// An entry of a plan for the module `module` of `package`.
    fn entry(module: &str, package: &str) -> zan_plan::Entry {
        zan_plan::Entry {
            module: Name::parse(module),
            package: Some(Name::parse(package)),
            reason: "a reason".to_owned(),
            kind: None,
            job: None,
        }
    }

    fn cached() -> HashSet<Name> {
        ["mathlib", "proofwidgets"]
            .into_iter()
            .map(Name::parse)
            .collect()
    }

    #[test]
    fn a_part_that_zan_does_not_plan_never_stops() {
        let plan = zan_plan::Plan {
            not_planned: vec![
                "the facet `Mathlib:docs`".to_owned(),
                "widgetJsAll: Lake runs npm (widget/js/lake.trace does not match)".to_owned(),
            ],
            up_to_date: vec![Name::parse("Mathlib.Order.Basic")],
            ..zan_plan::Plan::default()
        };
        let (groups, unsure) = sort(&plan, &cached(), &Allow::default());
        assert!(groups.is_empty(), "{groups:?}");
        assert_eq!(unsure, 0);
        // A module that zan is sure about still stops next to such a part.
        let plan = zan_plan::Plan {
            builds: vec![entry("Mathlib.Order.Basic", "mathlib")],
            ..plan
        };
        let (groups, unsure) = sort(&plan, &cached(), &Allow::default());
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].builds, vec![Name::parse("Mathlib.Order.Basic")]);
        assert_eq!(unsure, 0);
    }

    #[test]
    fn a_module_that_zan_half_knows_is_one_it_cannot_tell() {
        // An unknown ProofWidgets lakefile: its modules stay unknown.
        let plan = zan_plan::Plan {
            unknown: vec![entry("ProofWidgets.Data.Html", "proofwidgets")],
            not_planned: vec!["the lakefile of ProofWidgets".to_owned()],
            ..zan_plan::Plan::default()
        };
        let (groups, unsure) = sort(&plan, &cached(), &Allow::default());
        assert!(groups.is_empty(), "{groups:?}");
        assert_eq!(unsure, 1);
        // Lake runs npm, so a module of ProofWidgets that builds needs the
        // job that zan does not check.
        let plan = zan_plan::Plan {
            builds: vec![
                entry("ProofWidgets.Component.Basic", "proofwidgets"),
                entry("ProofWidgets.Data.Html", "proofwidgets"),
            ],
            not_planned: vec![
                "widgetJsAll: Lake runs npm (widget/js/lake.trace does not match)".to_owned(),
            ],
            half_planned: vec![Name::parse("proofwidgets")],
            ..zan_plan::Plan::default()
        };
        let (groups, unsure) = sort(&plan, &cached(), &Allow::default());
        assert!(groups.is_empty(), "{groups:?}");
        assert_eq!(unsure, 2);
        // An allowed package gives no warning.
        let allow = Allow::new(Some(&["proofwidgets".to_owned()]), None);
        assert_eq!(sort(&plan, &cached(), &allow).1, 0);
        // The Mathlib modules that import these modules only may build
        // (`the_job_of_widget_js_all_enters_the_trace` in zan-trace), so
        // they do not stop either.
        let plan = zan_plan::Plan {
            may_build: (0..300)
                .map(|i| entry(&format!("Mathlib.Tactic.Widget.M{i}"), "mathlib"))
                .collect(),
            ..plan
        };
        let (groups, unsure) = sort(&plan, &cached(), &Allow::default());
        assert!(groups.is_empty(), "{groups:?}");
        assert_eq!(unsure, 302);
        // One of them has a changed source, so Lake compiles it whatever
        // the npm job gives. The gate stops for it and names only it as a
        // build; the others stay modules that may build.
        let mut plan = plan;
        let edited = plan.may_build.remove(0);
        plan.builds.push(edited.clone());
        let (groups, unsure) = sort(&plan, &cached(), &Allow::default());
        assert_eq!(groups.len(), 1, "{groups:?}");
        assert_eq!(groups[0].package, Name::parse("mathlib"));
        assert_eq!(groups[0].builds, [edited.module]);
        assert_eq!(groups[0].may_build, 299);
        assert_eq!(unsure, 2);
    }

    /// A library of ProofWidgets needs a target that zan does not plan, and
    /// a big part of Mathlib builds next to it: the gate stops for Mathlib.
    #[test]
    fn a_need_that_zan_does_not_plan_does_not_hide_a_real_rebuild() {
        let mut builds = vec![entry("ProofWidgets.Data.Html", "proofwidgets")];
        builds.extend((0..500).map(|i| entry(&format!("Mathlib.M{i}"), "mathlib")));
        let plan = zan_plan::Plan {
            builds,
            not_planned: vec![
                "the target gen that ProofWidgets of proofwidgets needs: a target of the kind custom"
                    .to_owned(),
            ],
            half_planned: vec![Name::parse("proofwidgets")],
            ..zan_plan::Plan::default()
        };
        let (groups, unsure) = sort(&plan, &cached(), &Allow::default());
        assert_eq!(groups.len(), 1, "{groups:?}");
        assert_eq!(groups[0].package, Name::parse("mathlib"));
        assert_eq!(groups[0].builds.len(), 500);
        assert_eq!(unsure, 1);
    }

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
        assert_eq!(all.by("mathlib"), Some(&By::Flag));
        let some = Allow::new(Some(&["batteries".to_owned()]), Some("mathlib, aesop"));
        assert_eq!(some.by("batteries"), Some(&By::Flag));
        assert_eq!(some.by("aesop"), Some(&By::Var));
        assert_eq!(some.by("qq"), None);
        for value in ["1", "all", " all "] {
            assert_eq!(
                Allow::new(None, Some(value)).by("qq"),
                Some(&By::Var),
                "{value}"
            );
        }
        let star = Allow::new(None, Some("mathlib,*"));
        assert_eq!(star.star, Some(By::Var));
        assert_eq!(star.by("qq"), None);
        assert_eq!(Allow::new(None, Some("")).by("qq"), None);
        assert_eq!(Allow::new(None, Some("0")).by("qq"), None);
    }

    #[test]
    fn allow_build_in_zan_toml() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("p/zan.toml");
        let user = tmp.path().join("u/zan.toml");
        let files = [project.clone(), user.clone()];
        fs::create_dir_all(tmp.path().join("p")).unwrap();
        fs::create_dir_all(tmp.path().join("u")).unwrap();
        fs::write(&user, "allow-build = [\"aesop\"]\n").unwrap();
        // With no project file, the file of the user counts.
        let allow = Allow::load_from(None, None, &files).unwrap();
        assert_eq!(allow.by("aesop"), Some(&By::File(user.clone())));
        // The project file replaces it.
        fs::write(
            &project,
            "allow-build = [\"mathlib\", \"mathlb\", \"xyzzyxyzzy\"]\n",
        )
        .unwrap();
        let allow = Allow::load_from(None, None, &files).unwrap();
        assert_eq!(allow.by("mathlib"), Some(&By::File(project.clone())));
        assert_eq!(allow.by("aesop"), None);
        assert_eq!(
            allow.by("mathlib").unwrap().to_string(),
            format!("`allow-build` in {}", project.display())
        );
        // A name that is no package gives a warning, with the nearest one.
        assert_eq!(
            allow.unknown_in(&project, &["mathlib", "aesop"]),
            [
                format!(
                    "`allow-build` in {} names `mathlb`, which is not a package of this workspace. Did you mean `mathlib`?",
                    project.display()
                ),
                format!(
                    "`allow-build` in {} names `xyzzyxyzzy`, which is not a package of this workspace. Remove it",
                    project.display()
                ),
            ]
        );
        // The file of the user is for many projects: no warning.
        let user_only = Allow::load_from(None, None, &files[1..]).unwrap();
        assert_eq!(user_only.by("aesop"), Some(&By::File(user.clone())));
        assert_eq!(
            user_only.unknown_in(&project, &["mathlib"]),
            Vec::<String>::new()
        );
        // The flag or the variable, even when empty, comes first.
        let allow = Allow::load_from(None, Some(""), &files).unwrap();
        assert_eq!(allow.by("mathlib"), None);
        let allow = Allow::load_from(Some(&[]), None, &files).unwrap();
        assert_eq!(allow.by("qq"), Some(&By::Flag));
        // `all` is the word for all packages, and `*` is an error.
        fs::write(&project, "allow-build = [\"all\"]\n").unwrap();
        let allow = Allow::load_from(None, None, &files).unwrap();
        assert_eq!(allow.by("qq"), Some(&By::File(project.clone())));
        fs::write(&project, "allow-build = [\"*\"]\n").unwrap();
        let e = Allow::load_from(None, None, &files).unwrap_err();
        assert_eq!(e.code(), Code::SettingInvalid);
        assert_eq!(e.hints(), ["Write `all` to let Lake compile all packages"]);
        let e = Allow::load_from(None, Some("*"), &files).unwrap_err();
        assert!(
            e.message().starts_with("`ZAN_ALLOW_BUILD` names `*`"),
            "{}",
            e.message()
        );
        // A file that is not TOML, or a key that is not a list of names.
        for bad in ["allow-build = [\n", "allow-build = \"mathlib\"\n"] {
            fs::write(&project, bad).unwrap();
            let e = Allow::load_from(None, None, &files).unwrap_err();
            assert_eq!(e.code(), Code::SettingInvalid, "{bad}");
        }
    }

    #[test]
    fn a_key_that_zan_does_not_know_gives_a_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let files = [tmp.path().join("zan.toml"), tmp.path().join("user.toml")];
        assert_eq!(unknown_keys(&files), Vec::<String>::new());
        fs::write(&files[0], "allow-builds = []\ntoolchain.default = \"x\"\n").unwrap();
        fs::write(&files[1], "colour = true\n[test]\ndrivers = []\n").unwrap();
        let (project, user) = (files[0].display(), files[1].display());
        let place = tmp.path().join("place.toml");
        fs::write(&place, "[test]\ndrivers = []\nallow-build = []\n").unwrap();
        assert_eq!(
            unknown_keys(std::slice::from_ref(&place)),
            [format!(
                "zan ignores `test.allow-build` in {}. Put this line before the first table, such as `[test]`",
                place.display()
            )]
        );
        assert_eq!(
            unknown_keys(&files),
            [
                format!("zan ignores `allow-builds` in {project}. Did you mean `allow-build`?"),
                format!(
                    "zan ignores `toolchain.default` in {project}. It works only in the zan.toml of your settings folder"
                ),
                format!("zan ignores `colour` in {user}, because this zan does not know it"),
                format!(
                    "zan ignores `test.drivers` in {user}. It works only in the zan.toml of a project"
                ),
            ]
        );
    }

    #[test]
    fn a_stop_names_the_lasting_ways_out() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("zan.toml");
        let user = tmp.path().join("user.toml");
        let files = [project.clone(), user.clone()];
        let tail =
            "to allow this in each build, or set `ZAN_BUILD_GATE=0` to turn the build gate off";
        let last = |packages: &[&str]| {
            // A fix and the hint for one run come first, and the lasting
            // ways out still fit.
            let d = Diagnostic::new(Code::RefuseBuild, "Refusing")
                .hint("Run `zan cache get`")
                .hint("Run `zan build --allow-build=mathlib`");
            let packages: Vec<String> = packages.iter().map(|p| (*p).to_owned()).collect();
            let d = lasting_hint_in(d, &files, &packages);
            assert_eq!(d.hints().len(), 3);
            d.hints()[2].clone()
        };
        // No file has the key: add a line to the project file.
        assert_eq!(
            last(&["mathlib", "aesop"]),
            format!(
                "Add `allow-build = [\"mathlib\", \"aesop\"]` to {} {tail}",
                project.display()
            )
        );
        // The project file replaces the user file, so the new line keeps
        // the names of the user file.
        fs::write(&user, "allow-build = [\"batteries\"]\n").unwrap();
        assert_eq!(
            last(&["mathlib"]),
            format!(
                "Add `allow-build = [\"batteries\", \"mathlib\"]` to {} {tail}",
                project.display()
            )
        );
        // The project file has the key: a second line is not valid TOML,
        // so the hint changes the line.
        fs::write(&project, "allow-build = [\"aesop\"]\n").unwrap();
        assert_eq!(
            last(&["mathlib"]),
            format!(
                "Change `allow-build = [\"aesop\"]` in {} to `allow-build = [\"aesop\", \"mathlib\"]` {tail}",
                project.display()
            )
        );
    }

    #[test]
    fn a_tool_can_compile_all_packages_but_mathlib() {
        let package = |name: &str| {
            format!(
                r#"{{"type": "git", "name": "{name}", "scope": "", "rev": "0", "inputRev": null,
                "url": "https://example.com/{name}", "subDir": null, "inherited": false,
                "manifestFile": "lake-manifest.json", "configFile": "lakefile.toml"}}"#
            )
        };
        let text = format!(
            r#"{{"version": "1.2.0", "packagesDir": ".lake/packages", "name": "x", "packages": [{}, {}]}}"#,
            package("mathlib"),
            package("importGraph")
        );
        let manifest = zan_manifest::parse(text.as_bytes()).unwrap();
        let mut allow = Allow::new(None, Some("aesop"));
        allow.all_but_mathlib(&manifest);
        assert_eq!(allow.by("mathlib"), None);
        assert_eq!(allow.by("importGraph"), Some(&By::NoFiles));
        assert_eq!(allow.by("aesop"), Some(&By::Var));
    }

    #[test]
    fn a_command_again_with_the_build_allowed() {
        let targets = words("Demo Mathlib.Order.Basic");
        assert_eq!(
            Command::Zan(&targets).allowed("mathlib"),
            "zan build --allow-build=mathlib Demo Mathlib.Order.Basic"
        );
        let test = words("smoke -- --fast");
        assert_eq!(
            Command::Test(&test).allowed("mathlib"),
            "zan test --allow-build=mathlib smoke -- --fast"
        );
        let run = words("serve --port 80");
        assert_eq!(
            Command::Run(&run).allowed("mathlib"),
            "zan run --allow-build=mathlib serve --port 80"
        );
        let lint = words("-- --fast");
        assert_eq!(
            Command::Lint(&lint).allowed("mathlib"),
            "zan lint --allow-build=mathlib -- --fast"
        );
        assert_eq!(
            Command::Check(&words("--paranoid")).allowed("mathlib"),
            "zan check --allow-build=mathlib --paranoid"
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
        // `--fail-level` changes the exit code, not what Lake builds.
        assert_eq!(
            lake_args(&words("build --fail-level warning A --fail-level=error")),
            build(&["A"], None)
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
