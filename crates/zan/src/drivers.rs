//! `zan test [DRIVER]... [-- ARGS]`: check the build of the test drivers,
//! then let Lake run them.
//!
//! Lake has one test driver, which `testDriver` in the lakefile or
//! `@[test_driver]` names: a script, an executable or a library. With no
//! other setting, zan loads the workspace as `zan build` does, checks the
//! build of the driver with the build gate, and runs `lake test`. The
//! output and the exit code are those of Lake.
//!
//! A project can name more drivers for zan, as `drivers` in the table
//! `[test]` of the `zan.toml` next to the lakefile. Lake and other tools
//! do not read that file, so `lake test` stays the same. zan then runs the
//! driver of Lake first with `lake test`, and each other one with
//! `lake script run`, `lake exe` or `lake build`. zan finds all drivers
//! and checks all their builds before it runs the first one. A name that
//! zan cannot find stops the command.
//!
//! zan does not know what a script driver builds, so the gate does not
//! check that. zan says so.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, ExitStatus};

use serde_json::Value;
use zan_cli::args::{GlobalArgs, TestArgs};
use zan_errors::{Code, Diagnostic, Exit};
use zan_imports::Name;
use zan_output::Mode;
use zan_probe::ProbeOutput;
use zan_resolver::ConfigLang;
use zan_workspace::{PackageState, Workspace};

use crate::Output;
use crate::gate::{Allow, Command};
use crate::plan::Project;
use crate::toolchain::Context;

/// The table and the key of the drivers in the `zan.toml` of the project.
const TABLE: &str = "test";
const KEY: &str = "drivers";

/// The exit code of a Windows program that Ctrl-C stopped
/// (`STATUS_CONTROL_C_EXIT`, 0xC000013A).
const CONTROL_C: i32 = -1_073_741_510;

/// What can be a driver in a package.
#[derive(Debug)]
pub(crate) struct Package {
    name: Name,
    /// The test driver of Lake, or an empty text.
    test_driver: String,
    lint: Lint,
    exes: Vec<Name>,
    libs: Vec<Name>,
    /// The scripts, or `None` if zan does not know them: the output of
    /// Lake's `translate-config` leaves them out.
    scripts: Option<Vec<Name>>,
    /// zan read the lakefile.
    read: bool,
    /// Lake's `translate-config` read the lakefile, not the probe.
    partial: bool,
}

/// The settings of a package for `lake lint`.
#[derive(Debug, Default)]
struct Lint {
    /// The lint driver, or an empty text.
    driver: String,
    /// `builtinLint = true`: the linters of Lake run too.
    builtin: bool,
    /// The modules of `checks`, which Lake builds for its linters.
    checks: Vec<String>,
    /// The targets for the roots of the default targets.
    roots: Vec<String>,
}

impl Lint {
    fn new(package: &Name, output: &ProbeOutput) -> Self {
        let text = |item: &Value| item.as_str().map(str::to_owned);
        let list = |value: Option<&Value>| -> Option<Vec<String>> {
            Some(value?.as_array()?.iter().filter_map(text).collect())
        };
        let mut roots = Vec::new();
        for target in output.default_targets() {
            let is_target =
                |item: &&Value| item.get("name").and_then(Value::as_str) == Some(target);
            if let Some(lib) = output.lean_libs().iter().find(is_target) {
                let modules = list(lib.get("roots")).unwrap_or_else(|| vec![target.to_owned()]);
                roots.extend(modules.iter().map(|module| format!("+{module}")));
            } else if output.lean_exes().iter().any(|exe| is_target(&exe)) {
                // The build of the executable has the build of its root.
                roots.push(format!("@{}/{}", word(package), word(&name_of(target))));
            }
        }
        let package = output.package();
        Self {
            driver: package.get("lintDriver").and_then(text).unwrap_or_default(),
            builtin: package.get("builtinLint") == Some(&Value::Bool(true)),
            checks: list(package.get("checks")).unwrap_or_default(),
            roots,
        }
    }
}

/// What zan knows of the build of `lake lint`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct LintTargets {
    /// The targets of the lint driver and of the linters of Lake.
    pub(crate) targets: Vec<String>,
    /// The lint driver if it is a script. zan does not know what it builds.
    pub(crate) script: Option<String>,
}

/// What `lake lint` builds. `builtin` turns the linters of Lake on, for
/// `modules` or, with none, for the roots of the default targets. `checks`
/// are more modules that they need. If zan does not find the lint driver,
/// Lake says so.
pub(crate) fn lint_targets(
    packages: &[Package],
    builtin: bool,
    driver: bool,
    (modules, checks): (&[String], &[String]),
) -> LintTargets {
    let lint = &packages[0].lint;
    let mut targets = Vec::new();
    if builtin || lint.builtin {
        if modules.is_empty() {
            targets.extend(lint.roots.iter().cloned());
        }
        let modules = modules.iter().chain(checks).chain(&lint.checks);
        targets.extend(modules.map(|module| format!("+{module}")));
    }
    let mut script = None;
    if driver && !lint.driver.is_empty() {
        match find(packages, &lint.driver, None) {
            Ok(found) if found.kind == Kind::Exe => targets.extend(found.target()),
            Ok(found) if found.kind == Kind::Script => script = Some(found.label),
            Err(Miss::Scripts) => script = Some(lint.driver.clone()),
            _ => {}
        }
    }
    LintTargets { targets, script }
}

/// The packages of the workspace, with the root first. `outputs` has the
/// output of the probe by the directory of the package.
pub(crate) fn packages(ws: &Workspace, outputs: &HashMap<String, ProbeOutput>) -> Vec<Package> {
    let root = Package::new(&ws.config.name, ws.lang, outputs.get("."));
    let others = ws.packages.iter().map(|p| {
        let lang = match &p.state {
            PackageState::Read { lang, .. } => *lang,
            _ => ConfigLang::Lean,
        };
        Package::new(&p.entry.name, lang, outputs.get(&p.rel_dir))
    });
    std::iter::once(root).chain(others).collect()
}

impl Package {
    fn new(name: &Name, lang: ConfigLang, output: Option<&ProbeOutput>) -> Self {
        let names = |items: &[Value]| -> Vec<Name> {
            items
                .iter()
                .filter_map(|item| item.get("name").and_then(Value::as_str))
                .map(name_of)
                .collect()
        };
        let scripts = match output {
            // Only a `lakefile.lean` can have scripts.
            _ if lang == ConfigLang::Toml => Some(Vec::new()),
            Some(output) if !output.is_partial() => Some(names(output.scripts())),
            _ => None,
        };
        Self {
            name: name.clone(),
            test_driver: output
                .and_then(|o| o.package().get("testDriver"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            lint: output.map_or_else(Lint::default, |o| Lint::new(name, o)),
            exes: output.map_or_else(Vec::new, |o| names(o.lean_exes())),
            libs: output.map_or_else(Vec::new, |o| names(o.lean_libs())),
            scripts,
            read: output.is_some(),
            partial: output.is_some_and(ProbeOutput::is_partial),
        }
    }

    /// If `list`, the output of `lake script list`, has the script `name`
    /// of this package.
    fn has_script(&self, list: &[String], name: &Name) -> bool {
        let line = format!(
            "{}/{}",
            self.name.to_string_unescaped(),
            name.to_string_unescaped()
        );
        list.contains(&line)
    }
}

/// The name in a text, as Lake reads one on its command line: a name with
/// dots if the text is one, else one part with all the text.
fn name_of(text: &str) -> Name {
    let name = Name::parse(text);
    if name.is_anonymous() {
        Name::from_strs([text])
    } else {
        name
    }
}

/// `name` for the command line of Lake, which reads it as [`name_of`]
/// does. It has escapes only if it needs them, as `«a.b»` does: on Windows,
/// Lean cannot read a `«` in an argument.
fn word(name: &Name) -> String {
    let text = name.to_string_unescaped();
    if name_of(&text) == *name {
        text
    } else {
        name.to_string()
    }
}

/// The name of a script for the command line of Lake. Before v4.12.0,
/// `lake script run` finds `run-all` only as `«run-all»`. On Windows, that
/// does not work, see [`word`].
fn script_word(name: &Name) -> String {
    if cfg!(windows) {
        word(name)
    } else {
        name.to_string()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Script,
    Exe,
    Library,
}

/// A test driver that zan found.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Driver {
    /// The place of the package in the workspace. The root is 0.
    package: usize,
    name: Name,
    kind: Kind,
    /// `PACKAGE/NAME`, as [`word`] and [`script_word`] write them.
    spec: String,
    /// The name for messages: `NAME`, or `PACKAGE/NAME` for a dependency.
    label: String,
    /// The driver is the one that `lake test` runs.
    own: bool,
}

impl Driver {
    /// The target of Lake that builds the driver. zan knows none for a
    /// script.
    fn target(&self) -> Option<String> {
        // With the `@`, Lake never takes the target as a path.
        (self.kind != Kind::Script).then(|| format!("@{}", self.spec))
    }

    /// The arguments of the `lake` that runs the driver with `args`.
    fn words<'a>(&'a self, target: &'a str, args: &'a [String]) -> Vec<&'a str> {
        if self.own {
            return test_words(args);
        }
        // Lake gives all words after the name to the driver.
        let mut words = match self.kind {
            Kind::Script => vec!["script", "run", &self.spec],
            Kind::Exe => vec!["exe", target],
            Kind::Library => vec!["build", target],
        };
        words.extend(args.iter().map(String::as_str));
        words
    }
}

/// The arguments of `lake test`, which gives `args` to its driver.
fn test_words(args: &[String]) -> Vec<&str> {
    let mut words = vec!["test"];
    if !args.is_empty() {
        words.push("--");
        words.extend(args.iter().map(String::as_str));
    }
    words
}

/// Why zan has no driver for a name.
#[derive(Debug, PartialEq, Eq)]
enum Miss {
    /// There is none: the reason, and a name that is nearly the same.
    None { why: String, near: Option<String> },
    /// The name can be a script, but zan does not know the scripts of the
    /// package.
    Scripts,
}

impl Miss {
    fn new(why: impl Into<String>) -> Self {
        Self::None {
            why: why.into(),
            near: None,
        }
    }
}

/// The package and the name in `text`, which is `NAME` or `PACKAGE/NAME`,
/// as for `testDriver`: a name with no package is in the root.
fn split(packages: &[Package], text: &str) -> Result<(usize, Name), Miss> {
    if text.is_empty() {
        return Err(Miss::new("the name is empty"));
    }
    let (package, name) = match text.split('/').collect::<Vec<_>>().as_slice() {
        [name] => (0, *name),
        [package, name] => {
            if package.is_empty() || name.is_empty() {
                return Err(Miss::new("a name must be before and after the `/`"));
            }
            let wanted = name_of(package);
            let Some(at) = packages.iter().position(|p| p.name == wanted) else {
                let known: Vec<String> = packages
                    .iter()
                    .map(|p| p.name.to_string_unescaped())
                    .collect();
                let known: Vec<&str> = known.iter().map(String::as_str).collect();
                return Err(Miss::None {
                    why: format!("the workspace has no package `{package}`"),
                    near: zan_lakefile::nearest(package, &known).map(|p| format!("{p}/{name}")),
                });
            };
            (at, *name)
        }
        _ => return Err(Miss::new("the name has more than one `/`")),
    };
    Ok((package, name_of(name)))
}

/// The driver that `text` names. As Lake does, zan looks for a script,
/// then an executable, then a library. `list` is the output of
/// `lake script list`, for a package whose scripts zan does not know.
fn find(packages: &[Package], text: &str, list: Option<&[String]>) -> Result<Driver, Miss> {
    let (at, name) = split(packages, text)?;
    let package = &packages[at];
    let package_name = package.name.to_string_unescaped();
    if !package.read {
        return Err(Miss::new(format!(
            "zan has not read the lakefile of the package `{package_name}`"
        )));
    }
    // In a lakefile, a script and a target are declarations, so they
    // cannot have the same name. An executable or a library is thus never
    // a script that zan does not know.
    let kind = if package.scripts.as_ref().is_some_and(|s| s.contains(&name)) {
        Kind::Script
    } else if package.exes.contains(&name) {
        Kind::Exe
    } else if package.libs.contains(&name) {
        Kind::Library
    } else if package.scripts.is_none() {
        match list {
            None => return Err(Miss::Scripts),
            Some(list) if package.has_script(list, &name) => Kind::Script,
            Some(_) => return Err(no_driver(package, at, &name)),
        }
    } else {
        return Err(no_driver(package, at, &name));
    };
    let short = name.to_string_unescaped();
    Ok(Driver {
        package: at,
        kind,
        spec: format!(
            "{}/{}",
            word(&package.name),
            if kind == Kind::Script {
                script_word(&name)
            } else {
                word(&name)
            }
        ),
        label: if at == 0 {
            short
        } else {
            format!("{package_name}/{short}")
        },
        name,
        own: false,
    })
}

/// The package has nothing with this name.
fn no_driver(package: &Package, at: usize, name: &Name) -> Miss {
    let known: Vec<String> = package
        .scripts
        .iter()
        .flatten()
        .chain(&package.exes)
        .chain(&package.libs)
        .map(Name::to_string_unescaped)
        .collect();
    let known: Vec<&str> = known.iter().map(String::as_str).collect();
    let package = package.name.to_string_unescaped();
    let near = zan_lakefile::nearest(&name.to_string_unescaped(), &known);
    Miss::None {
        why: format!("the package `{package}` has no script, executable or library with this name"),
        near: near.map(|n| if at == 0 { n } else { format!("{package}/{n}") }),
    }
}

/// The error for the test driver `text` that `from` names.
fn not_found(from: &str, text: &str, why: &str, near: Option<&str>) -> Diagnostic {
    let diagnostic = Diagnostic::new(
        Code::UnknownTarget,
        format!("{from} names the test driver `{text}`, but {why}"),
    );
    match near {
        Some(near) => diagnostic.hint(format!("Did you mean `{near}`?")),
        None => diagnostic,
    }
}

/// `zan test [DRIVER]... [-- ARGS]`.
pub(crate) fn run_test(args: &TestArgs, global: &GlobalArgs, out: &Output) -> ExitCode {
    let code = Test::new(args, global, out).and_then(|test| {
        let file = test.root.join(zan_toolchain::ZAN_TOML);
        let listed = zan_toolchain::table_array(&file, TABLE, KEY)
            .map_err(|e| e.to_diagnostic())?
            .unwrap_or_default();
        if args.drivers.is_empty() && listed.is_empty() {
            test.run_own()
        } else {
            test.run_selected(&file, &listed)
        }
    });
    code.unwrap_or_else(|diagnostic| out.finish(Err(diagnostic)))
}

/// One `zan test`.
struct Test<'a> {
    args: &'a TestArgs,
    global: &'a GlobalArgs,
    out: &'a Output,
    /// The directory where Lake runs.
    root: PathBuf,
    /// The packages that Lake can compile. `None` if the gate is off.
    allow: Option<Allow>,
    /// The words after the options, for the hints of the gate.
    words: Vec<String>,
}

impl<'a> Test<'a> {
    fn new(
        args: &'a TestArgs,
        global: &'a GlobalArgs,
        out: &'a Output,
    ) -> Result<Self, Diagnostic> {
        let root = crate::build::root(global)?;
        crate::build::hold(&root, global, "`zan test`")?;
        let allow = if crate::gate::is_off() {
            None
        } else {
            Some(Allow::load(args.allow_build.as_deref(), &root)?)
        };
        let mut words = args.drivers.clone();
        if !args.args.is_empty() {
            words.push("--".to_owned());
            words.extend(args.args.iter().cloned());
        }
        Ok(Self {
            args,
            global,
            out,
            root,
            allow,
            words,
        })
    }

    /// Run `lake` with `words`. `check` runs before Lake runs a second
    /// time, with a new toolchain.
    fn lake(
        &self,
        words: &[&str],
        check: &mut dyn FnMut() -> Result<(), Diagnostic>,
    ) -> Result<ExitStatus, Diagnostic> {
        // With `--json`, stdout has only the events of zan.
        let run = if self.out.mode() == Mode::Json {
            crate::proxy::lake_checked_in
        } else {
            crate::proxy::lake_through_in
        };
        let vars = crate::build::frozen_vars(self.global);
        let toolchain = self.global.toolchain.as_deref();
        run(&self.root, toolchain, words, vars, self.global, check)
    }

    /// Run `lake` with `words`, and give its exit code and what it wrote.
    fn ask(&self, words: &[&str]) -> Result<std::process::Output, Diagnostic> {
        let vars = crate::build::frozen_vars(self.global);
        let toolchain = self.global.toolchain.as_deref();
        crate::proxy::lake_output_in(&self.root, toolchain, words, vars, self.global)
    }

    /// Run `lake test` after the check of the build of its driver.
    fn run_own(&self) -> Result<ExitCode, Diagnostic> {
        self.check_own()?;
        let status = self.lake(&test_words(&self.args.args), &mut || self.check_own())?;
        Ok(crate::proxy::exit(status))
    }

    /// Check the build of the driver of Lake. If there is none, or if zan
    /// does not find it, Lake says so.
    fn check_own(&self) -> Result<(), Diagnostic> {
        let Some(project) = self.load_for_check() else {
            return Ok(());
        };
        let text = &project.drivers[0].test_driver;
        if text.is_empty() {
            return Ok(());
        }
        let target = match find(&project.drivers, text, None) {
            Ok(driver) => driver.target(),
            Err(Miss::Scripts) => None,
            Err(Miss::None { .. }) => return Ok(()),
        };
        let Some(target) = target else {
            // `zan test` must write what `lake test` writes, so this is
            // only for `-v`.
            if self.global.verbose > 0 {
                self.out.note(&script_note(text));
            }
            return Ok(());
        };
        self.check(project, &[target])
    }

    /// The project, for a check. `None` if the gate is off or if zan
    /// cannot load the project. zan then warns, and Lake runs.
    fn load_for_check(&self) -> Option<Project> {
        self.allow.as_ref()?;
        crate::plan::load(self.global, "the tests")
            .inspect_err(|d| crate::build::cannot_plan(self.out, d.message()))
            .ok()
    }

    /// Check the build of `targets` with the gate. No targets means no
    /// build. For Lake, it means the default targets.
    fn check(&self, project: Project, targets: &[String]) -> Result<(), Diagnostic> {
        let Some(allow) = self.allow.as_ref().filter(|_| !targets.is_empty()) else {
            return Ok(());
        };
        crate::build::check_project(
            project,
            targets,
            &Command::Test(&self.words),
            (self.global, self.out),
            allow,
        )
        .map(|_| ())
    }

    /// Install the toolchain if it is missing, as each `lake` of zan does.
    /// zan needs it to find the drivers.
    fn install(&self) -> Result<(), Diagnostic> {
        let cx = Context::new(self.global)?;
        let settings = zan_toolchain::Settings::load(&cx.dirs).map_err(|e| e.to_diagnostic())?;
        let found = crate::active::find(&cx, self.global.toolchain.as_deref(), &settings)?;
        crate::proxy::toolchain_dir(&cx, self.global, &found).map(|_| ())
    }

    /// Run the drivers that the command line names, or all: the driver of
    /// Lake, then `listed`, the ones of the settings in `file`.
    fn run_selected(&self, file: &Path, listed: &[String]) -> Result<ExitCode, Diagnostic> {
        self.install()?;
        let project = crate::plan::load(self.global, "the tests")?;
        let all = self.configured(&project.drivers, file, listed)?;
        let drivers = self.chosen(&project.drivers, &all, file)?;
        if !self.args.args.is_empty()
            && let Some(library) = drivers.iter().find(|d| d.kind == Kind::Library)
        {
            return Ok(self.out.error(
                &format!(
                    "the test driver `{}` is a library, and a library takes no arguments",
                    library.label
                ),
                Exit::Usage,
            ));
        }
        let targets: Vec<String> = drivers.iter().filter_map(Driver::target).collect();
        self.check(project, &targets)?;
        if self.allow.is_some() {
            for driver in drivers.iter().filter(|d| d.kind == Kind::Script) {
                self.out.note(&script_note(&driver.label));
            }
        }
        self.run_all(&drivers)
    }

    /// Run each driver. The exit code is that of the first one that failed.
    fn run_all(&self, drivers: &[Driver]) -> Result<ExitCode, Diagnostic> {
        let mut first = None;
        let mut failed: Vec<String> = Vec::new();
        for driver in drivers {
            self.out
                .summary(&format!("Running the test driver `{}`", driver.label));
            let target = driver.target().unwrap_or_default();
            let status = self.lake(&driver.words(&target, &self.args.args), &mut || {
                if driver.kind == Kind::Script {
                    return Ok(());
                }
                self.load_for_check().map_or(Ok(()), |project| {
                    self.check(project, std::slice::from_ref(&target))
                })
            })?;
            if status.success() {
                continue;
            }
            // A signal, such as the one of Ctrl-C, stops the others too.
            if matches!(status.code(), None | Some(CONTROL_C)) {
                return Ok(crate::proxy::exit(status));
            }
            failed.push(format!("`{}`", driver.label));
            first.get_or_insert(status);
        }
        if drivers.len() > 1 {
            self.out.summary(&if failed.is_empty() {
                format!("All {} test drivers passed", drivers.len())
            } else {
                format!(
                    "{} of {} test drivers failed: {}",
                    failed.len(),
                    drivers.len(),
                    failed.join(", ")
                )
            });
        }
        Ok(first.map_or(ExitCode::SUCCESS, crate::proxy::exit))
    }

    /// The test drivers of the project, each one time: the driver of Lake,
    /// then `listed`. A name that zan cannot find is an error.
    fn configured(
        &self,
        packages: &[Package],
        file: &Path,
        listed: &[String],
    ) -> Result<Vec<Driver>, Diagnostic> {
        let mut scripts = None;
        let mut drivers: Vec<Driver> = Vec::new();
        let own = &packages[0].test_driver;
        if own.is_empty() {
            self.no_hidden_driver(&packages[0])?;
        } else {
            let mut driver = self.resolve(packages, "the lakefile", own, &mut scripts)?;
            driver.own = true;
            drivers.push(driver);
        }
        let from = format!("`{TABLE}.{KEY}` in {}", file.display());
        for text in listed {
            let driver = self.resolve(packages, &from, text, &mut scripts)?;
            if !drivers
                .iter()
                .any(|d| same(d, driver.package, &driver.name))
            {
                drivers.push(driver);
            }
        }
        Ok(drivers)
    }

    /// The driver that `text` names. If zan does not know the scripts of
    /// the package, it asks Lake for them one time and keeps the answer in
    /// `scripts`.
    fn resolve(
        &self,
        packages: &[Package],
        from: &str,
        text: &str,
        scripts: &mut Option<Vec<String>>,
    ) -> Result<Driver, Diagnostic> {
        let mut found = find(packages, text, scripts.as_deref());
        if found == Err(Miss::Scripts) {
            let list = self.script_list(from, text)?;
            found = find(packages, text, Some(&list));
            *scripts = Some(list);
        }
        found.map_err(|miss| match miss {
            Miss::None { why, near } => not_found(from, text, &why, near.as_deref()),
            Miss::Scripts => not_found(from, text, "zan cannot tell what it is", None),
        })
    }

    /// The lines of `lake script list`: `PACKAGE/SCRIPT` for each script
    /// of the workspace.
    fn script_list(&self, from: &str, text: &str) -> Result<Vec<String>, Diagnostic> {
        let output = self.ask(&["script", "list"])?;
        if !output.status.success() {
            let why = "zan cannot tell if it is a script, because `lake script list` failed";
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(stderr
                .lines()
                .filter(|line| !line.trim().is_empty())
                .take(5)
                .fold(not_found(from, text, why, None), Diagnostic::detail));
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| line.trim().to_owned())
            .collect())
    }

    /// The error if Lake has a test driver that zan does not see. Lake
    /// v4.8.0 has `@[test_runner]`, and its `translate-config` leaves the
    /// name out. zan must not run only the other drivers.
    fn no_hidden_driver(&self, root: &Package) -> Result<(), Diagnostic> {
        if !root.partial || !self.ask(&["check-test"])?.status.success() {
            return Ok(());
        }
        Err(Diagnostic::new(
            Code::UnknownTarget,
            "Lake has a test driver for this project, but zan cannot tell its name",
        )
        .hint(format!(
            "Use Lean v4.9.0 or later, or remove `{TABLE}.{KEY}` from zan.toml so that `zan test` runs only the driver of Lake"
        )))
    }

    /// The drivers of `all` that the command line names, each one time, or
    /// all of them.
    fn chosen(
        &self,
        packages: &[Package],
        all: &[Driver],
        file: &Path,
    ) -> Result<Vec<Driver>, Diagnostic> {
        if self.args.drivers.is_empty() {
            return Ok(all.to_vec());
        }
        let mut chosen: Vec<Driver> = Vec::new();
        for text in &self.args.drivers {
            let found = split(packages, text)
                .ok()
                .and_then(|(at, name)| all.iter().find(|d| same(d, at, &name)));
            let Some(driver) = found else {
                return Err(not_a_driver(text, all, file));
            };
            if !chosen.contains(driver) {
                chosen.push(driver.clone());
            }
        }
        Ok(chosen)
    }
}

/// If `driver` is `name` in the package at `package`.
fn same(driver: &Driver, package: usize, name: &Name) -> bool {
    driver.package == package && driver.name == *name
}

/// The error for a name on the command line that is not in `all`.
fn not_a_driver(text: &str, all: &[Driver], file: &Path) -> Diagnostic {
    let diagnostic = Diagnostic::new(
        Code::UnknownTarget,
        format!("`{text}` is not a test driver of this project"),
    );
    let diagnostic = if all.is_empty() {
        diagnostic.detail("the project has no test driver")
    } else {
        let names: Vec<String> = all.iter().map(|d| format!("`{}`", d.label)).collect();
        diagnostic.detail(format!("the test drivers are {}", names.join(", ")))
    };
    diagnostic.hint(format!(
        "To add it, put it in `{KEY}` of the table `[{TABLE}]` in {}",
        file.display()
    ))
}

/// What zan says of a script driver.
pub(crate) fn script_note(name: &str) -> String {
    format!(
        "zan does not know what the script `{name}` builds, so it does not check if that compiles modules that should come from the cache"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(names: &[&str]) -> Vec<Name> {
        names.iter().map(|n| name_of(n)).collect()
    }

    fn package(name: &str, scripts: Option<&[&str]>, exes: &[&str], libs: &[&str]) -> Package {
        Package {
            name: name_of(name),
            test_driver: String::new(),
            lint: Lint::default(),
            exes: names(exes),
            libs: names(libs),
            scripts: scripts.map(names),
            read: true,
            partial: scripts.is_none(),
        }
    }

    fn workspace() -> Vec<Package> {
        vec![
            package(
                "demo",
                Some(&["lint"]),
                &["smoke-two", "«a.b»"],
                &["Demo.Tests"],
            ),
            package("my-dep", None, &["probe"], &["Dep"]),
        ]
    }

    #[test]
    fn the_kind_and_the_words_of_a_driver() {
        let packages = workspace();
        let list = ["my-dep/run-all".to_owned()];
        let args = ["-x".to_owned()];
        for (text, label, words) in [
            ("lint", "lint", "script run demo/lint -x"),
            ("smoke-two", "smoke-two", "exe @demo/smoke-two -x"),
            ("«smoke-two»", "smoke-two", "exe @demo/smoke-two -x"),
            ("«a.b»", "a.b", "exe @demo/«a.b» -x"),
            ("«demo»/lint", "lint", "script run demo/lint -x"),
            (
                "«my-dep»/«run-all»",
                "my-dep/run-all",
                "script run my-dep/«run-all» -x",
            ),
            ("demo/Demo.Tests", "Demo.Tests", "build @demo/Demo.Tests -x"),
            ("my-dep/probe", "my-dep/probe", "exe @my-dep/probe -x"),
            (
                "my-dep/run-all",
                "my-dep/run-all",
                "script run my-dep/«run-all» -x",
            ),
        ] {
            let mut driver = find(&packages, text, Some(&list)).unwrap();
            assert_eq!(driver.label, label);
            let target = driver.target().unwrap_or_default();
            let words = if cfg!(windows) {
                words.replace("«run-all»", "run-all")
            } else {
                words.to_owned()
            };
            assert_eq!(driver.words(&target, &args).join(" "), words);
            driver.own = true;
            assert_eq!(driver.words(&target, &args).join(" "), "test -- -x");
        }
    }

    #[test]
    fn what_lake_lint_builds() {
        let mut packages = workspace();
        packages[0].lint = Lint {
            driver: "my-dep/probe".to_owned(),
            builtin: false,
            checks: vec!["Demo.Checks".to_owned()],
            roots: vec!["+Demo".to_owned(), "@demo/smoke-two".to_owned()],
        };
        let none: &[String] = &[];
        let modules: &[String] = &["Demo.A".to_owned()];
        let of = |packages: &[Package], builtin, driver, modules, checks| {
            let found = lint_targets(packages, builtin, driver, (modules, checks));
            (found.targets.join(" "), found.script)
        };
        for (builtin, driver, modules, checks, targets) in [
            (false, true, none, none, "@my-dep/probe"),
            // Lake says that it takes no modules here.
            (false, true, modules, none, "@my-dep/probe"),
            (
                true,
                true,
                none,
                none,
                "+Demo @demo/smoke-two +Demo.Checks @my-dep/probe",
            ),
            (true, false, modules, none, "+Demo.A +Demo.Checks"),
            (
                true,
                false,
                none,
                modules,
                "+Demo @demo/smoke-two +Demo.A +Demo.Checks",
            ),
        ] {
            let found = of(&packages, builtin, driver, modules, checks);
            assert_eq!(found, (targets.to_owned(), None));
        }
        packages[0].lint.builtin = true;
        for (driver, script) in [
            ("lint", Some("lint")),
            ("my-dep/run-all", Some("my-dep/run-all")),
            // A library and an unknown name are errors of Lake.
            ("Demo.Tests", None),
            ("Typo", None),
            ("", None),
        ] {
            driver.clone_into(&mut packages[0].lint.driver);
            let found = of(&packages, false, true, modules, none);
            let targets = "+Demo.A +Demo.Checks".to_owned();
            assert_eq!(found, (targets, script.map(str::to_owned)), "{driver}");
        }
    }

    // zan does not guess: a name that can be a script is not found until
    // Lake gives the list of the scripts.
    #[test]
    fn a_name_that_can_be_a_script() {
        let packages = workspace();
        assert_eq!(find(&packages, "my-dep/run-all", None), Err(Miss::Scripts));
        let other = ["demo/run-all".to_owned()];
        assert!(matches!(
            find(&packages, "my-dep/run-all", Some(&other)),
            Err(Miss::None { .. })
        ));
        assert!(matches!(
            find(&packages, "run-all", None),
            Err(Miss::None { .. })
        ));
    }

    #[test]
    fn a_package_that_zan_did_not_read() {
        let mut packages = workspace();
        packages[1].read = false;
        assert_eq!(
            find(&packages, "my-dep/probe", None),
            Err(Miss::new(
                "zan has not read the lakefile of the package `my-dep`"
            ))
        );
    }
}
