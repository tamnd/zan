//! Compute the traces of the fixture workspace from its files and compare
//! them with the traces that Lake wrote.
//!
//! The fixtures are those of `tests/module_traces.rs`. The `.trace` files
//! are next to the sources, so the library directory of each package is
//! its source directory. The fixtures have no artifacts, so each test
//! copies them and writes an artifact and its `.hash` file for each
//! output of each trace, as a build leaves them.

use std::path::{Path, PathBuf};

use zan_imports::Name;
use zan_trace::{
    Action, Class, Copies, ExeLink, Executable, Glob, KnownDep, LeanOptions, Library, Native,
    OptionValue, Package, Report, Restore, Shown, Target, Toolchain, TraceFile, Unknown, Workspace,
    trace_workspace,
};

const TAGS: [&str; 12] = [
    "v4.32.0",
    "v4.32.1",
    "v4.32.2",
    "v4.33.0",
    "v4.33.1",
    "v4.34.0",
    "v4.34.1",
    "v4.35.0",
    "v4.36.0",
    "v4.37.0",
    "v4.37.1",
    "v4.38.0-rc2",
];

fn fixture(tag: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/lake")
        .join(tag)
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn lib(dir: &Path, name: &str) -> Library {
    let n = Name::parse(name);
    Library {
        name: n.clone(),
        src_dir: dir.to_path_buf(),
        roots: vec![n.clone()],
        globs: vec![Glob::One(n)],
        options: LeanOptions::new(),
        lean_args: Vec::new(),
        platform_independent: None,
        precompile_imports: false,
        should_precompile: false,
        native_libs: None,
        custom_deps: None,
        known_dep: None,
        needs: Vec::new(),
        unknown: None,
        checkout: None,
        hidden: None,
        requires_module_system: false,
        allow_non_modules: false,
        native: Native::of_name(name),
    }
}

fn package(dir: &Path, name: &str, libs: Vec<Library>) -> Package {
    Package {
        name: Name::parse(name),
        id: Some(name.to_owned()),
        dir: dir.to_path_buf(),
        lib_dir: dir.to_path_buf(),
        ir_dir: dir.to_path_buf(),
        native_dir: dir.to_path_buf(),
        bin_dir: dir.to_path_buf(),
        cache_read: false,
        cache_write: false,
        copies: Copies::Needed,
        libs,
        exes: Vec::new(),
        extern_libs: false,
    }
}

fn options(list: &[(&str, OptionValue)]) -> LeanOptions {
    let mut options = LeanOptions::new();
    for (name, value) in list {
        options.insert(Name::parse(name), value.clone());
    }
    options
}

/// The workspace of the fixtures, as the lakefiles describe it.
fn workspace(root: &Path, tag: &str) -> Workspace {
    use OptionValue::{Bool, Nat, Str};
    let dep = root.join("dep");
    let pmod = root.join("pmod");
    let lfile = root.join("lfile");
    let pmod_options = options(&[
        ("autoImplicit", Bool(false)),
        ("relaxedAutoImplicit", Bool(false)),
        ("pp.unicode.fun", Bool(true)),
        ("pp.proofs", Bool(true)),
        ("pp.oneline", Bool(false)),
        ("pp.mvars", Bool(true)),
        ("pp.fieldNotation.generalized", Bool(true)),
        ("pp.deepTerms.threshold", Nat(60)),
        ("trace.profiler.output", Str("⋯ \"x\"".to_owned())),
        ("linter.unusedVariables", Bool(false)),
        ("linter.missingDocs", Bool(false)),
        ("maxSynthPendingDepth", Nat(3)),
        ("synthInstance.maxHeartbeats", Nat(30000)),
        ("trace.Meta.synthInstance", Bool(false)),
        ("diagnostics.threshold", Nat(25)),
    ]);
    let pmod_libs = ["Pmod", "Plain", "Plat", "Pre", "UsePre", "Crlf"]
        .into_iter()
        .map(|name| {
            let mut l = lib(&pmod, name);
            l.options = pmod_options.clone();
            l.lean_args = vec!["-DmaxHeartbeats=400000".to_owned()];
            match name {
                "Plain" => l.platform_independent = Some(true),
                "Plat" => l.platform_independent = Some(false),
                "Pre" => {
                    l.precompile_imports = true;
                    l.should_precompile = true;
                }
                "Crlf" => l.lean_args.push("-DmaxRecDepth=700".to_owned()),
                _ => {}
            }
            l
        })
        .collect();
    let lfile_libs = ["Lf", "Lg"]
        .into_iter()
        .map(|name| {
            let mut l = lib(&lfile, name);
            l.options = options(&[("autoImplicit", Bool(false)), ("pp.all", Bool(true))]);
            l.lean_args = vec!["-DmaxHeartbeats=300000".to_owned()];
            l.custom_deps = Some("the package target pkgstamp".to_owned());
            l
        })
        .collect();
    let version = tag.strip_prefix('v').unwrap();
    Workspace {
        packages: vec![
            package(&dep, "dep", vec![lib(&dep, "Dep")]),
            package(&pmod, "pmod", pmod_libs),
            package(&lfile, "lfile", lfile_libs),
        ],
        tag: tag.to_owned(),
        toolchain: Toolchain {
            version_core: version.split('-').next().unwrap().to_owned(),
            githash: read(&fixture(tag).join("lean-githash.txt"))
                .trim()
                .to_owned(),
        },
        platform_target: Some("x86_64-unknown-linux-gnu".to_owned()),
        deployment_target: None,
        lake_cache: root.join(".lake").join("cache"),
        targets: None,
    }
}

fn report<'a>(reports: &'a [Report], module: &str) -> &'a Report {
    let name = Name::parse(module);
    reports
        .iter()
        .find(|r| r.module == name)
        .unwrap_or_else(|| panic!("no report for {module}"))
}

fn class_of<'a>(reports: &'a [Report], module: &str) -> &'a Class {
    &report(reports, module).class
}

fn action_of<'a>(reports: &'a [Report], module: &str) -> &'a Action {
    &report(reports, module).action
}

#[test]
fn the_fixture_workspace_is_the_same_as_its_traces() {
    for tag in TAGS {
        let dir = copy(tag);
        let reports = trace_workspace(&workspace(dir.path(), tag));
        assert_eq!(reports.len(), 15, "{tag}: {reports:#?}");
        for r in &reports {
            let at = format!("{tag} {}", r.module);
            match r.module.to_string().as_str() {
                "UsePre" => assert!(
                    matches!(r.class, Class::Unknown(Unknown::NativeLibs(_))),
                    "{at}: {:?}",
                    r.class
                ),
                "Lf" | "Lg" => {
                    assert_eq!(r.class, Class::Recorded(None), "{at}");
                    assert!(
                        matches!(r.action, Action::Unknown(Unknown::CustomTarget(_))),
                        "{at}: {:?}",
                        r.action
                    );
                }
                _ => {
                    assert_eq!(r.class, Class::SameTree, "{at}");
                    assert_eq!(r.action, Action::UpToDate, "{at}");
                }
            }
        }
    }
}

/// Lake warns about a file with no `module` that imports a module of a
/// library with `requiresModuleSystem`, once for each import.
#[test]
fn a_file_with_no_module_header_has_the_warnings_of_lake() {
    let tag = "v4.36.0";
    let dir = copy(tag);
    let mut ws = workspace(dir.path(), tag);
    let warnings = |ws: &Workspace, module: &str| {
        let reports = trace_workspace(ws);
        report(&reports, module).warnings.clone()
    };
    assert!(trace_workspace(&ws).iter().all(|r| r.warnings.is_empty()));

    ws.packages[0].libs[0].requires_module_system = true;
    ws.packages[1].libs[0].requires_module_system = true;
    let source = dir.path().join("pmod").join("Pmod").join("D.lean");
    std::fs::write(source, "import Dep\nimport Pmod.A\n").unwrap();
    let file = |name: &str| Path::new("Pmod").join(name).display().to_string();
    let missing = |name: &str| {
        let file = file(name);
        format!("{file}: missing `module` header as required by the `requiresModuleSystem` option")
    };
    let from_dep = format!(
        "{}: imports `Dep` from package `dep`, which is designed for use with the module system; consider adding `module` to the start of this file",
        file("D.lean")
    );
    assert_eq!(warnings(&ws, "Pmod.D"), [from_dep, missing("D.lean")]);
    assert_eq!(
        warnings(&ws, "Pmod.E"),
        [missing("E.lean"), missing("E.lean")]
    );
    // These two files have a `module` header, and this one has no import
    // of a library with the setting.
    for module in ["Pmod.A", "Pmod.C", "Lg"] {
        assert!(warnings(&ws, module).is_empty(), "{module}");
    }

    ws.packages[1].libs[0].allow_non_modules = true;
    assert!(warnings(&ws, "Pmod.D").is_empty(), "`Dep` allows it");
    // Another library of the package does not have the setting.
    assert_eq!(warnings(&ws, "Plat").len(), 1);
}

/// Lake builds the shared library of a precompiled library before it reads
/// the trace of a module that imports it, also when that module is up to
/// date. So zan never says that such a module is up to date, whatever the
/// shared library is. The copy has no shared library of `Pre` at all, and
/// other settings of the object files of `Pre` change nothing either.
#[test]
fn an_importer_of_a_precompiled_library_is_never_up_to_date() {
    type Change = fn(&mut Library);
    let tag = "v4.37.1";
    let dir = copy(tag);
    let variants: [(&str, Change); 3] = [
        ("as built", |_| {}),
        ("other leancArgs", |l| {
            l.native.leanc_args = Ok(vec!["-O0".to_owned()]);
        }),
        ("precompileLibrary only", |l| l.precompile_imports = false),
    ];
    for (what, change) in variants {
        let mut ws = workspace(dir.path(), tag);
        let mut libs = ws.packages.iter_mut().flat_map(|p| &mut p.libs);
        change(libs.find(|l| l.name == Name::parse("Pre")).unwrap());
        let reports = trace_workspace(&ws);
        let r = report(&reports, "UsePre");
        assert!(
            matches!(r.action, Action::Unknown(Unknown::NativeLibs(_))),
            "{what}: {:?}",
            r.action
        );
    }
}

#[test]
fn a_workspace_with_no_artifacts_builds() {
    let tag = "v4.36.0";
    let reports = trace_workspace(&workspace(&fixture(tag), tag));
    let Action::Builds(why) = action_of(&reports, "Dep") else {
        panic!("{:?}", action_of(&reports, "Dep"));
    };
    assert!(why.ends_with("Dep.olean is missing"), "{why}");
    // The hash of the import is not known, but an artifact is missing, so
    // Lake builds whatever the hash is.
    let Action::Builds(why) = action_of(&reports, "Pmod.A") else {
        panic!("{:?}", action_of(&reports, "Pmod.A"));
    };
    assert!(why.ends_with("A.olean is missing"), "{why}");
}

#[test]
fn the_root_of_an_executable_has_the_library_of_the_executable() {
    let tag = "v4.36.0";
    let dir = copy(tag);
    let dep = dir.path().join("dep");
    std::fs::write(dep.join("App.lean"), "import Dep\n").unwrap();
    let mut ws = workspace(dir.path(), tag);
    let exe = |name: &str| {
        let mut l = lib(&dep, name);
        l.roots.clear();
        l.globs.clear();
        Executable {
            root: Name::parse("App"),
            lib: l,
            link: ExeLink::of_file("app"),
        }
    };
    ws.packages[0].exes = vec![exe("app"), exe("app2")];
    ws.targets = Some(vec![Target::Executable(0, 0)]);
    let reports = trace_workspace(&ws);
    assert_eq!(reports.len(), 2, "{reports:#?}");
    let app = report(&reports, "App");
    assert_eq!(app.package, Some(Name::parse("dep")));
    assert_eq!(app.library, Some(Name::parse("app")));
    assert_eq!(app.class, Class::NoTrace);
    assert!(matches!(app.action, Action::Builds(_)), "{:?}", app.action);
    assert_eq!(*action_of(&reports, "Dep"), Action::UpToDate);
    // Two executables with the same root: Lake builds it once, with the
    // settings of one of them.
    ws.targets = Some(vec![Target::Executable(0, 0), Target::Executable(0, 1)]);
    let reports = trace_workspace(&ws);
    assert!(
        matches!(
            action_of(&reports, "App"),
            Action::Unknown(Unknown::Ambiguous(_))
        ),
        "{:?}",
        action_of(&reports, "App")
    );
}

/// Changes one setting of a library.
type Change = fn(&mut Library);

/// Lake builds a module once, also if two libraries of the package have it.
/// zan knows it if the settings of the libraries are the same.
#[test]
fn libraries_with_the_same_settings_share_a_module() {
    let tag = "v4.36.0";
    let dir = copy(tag);
    let dep = dir.path().join("dep");
    let mut ws = workspace(dir.path(), tag);
    ws.packages[0].libs.push(lib(&dep, "Dep"));
    ws.packages[0].libs[1].name = Name::parse("Again");
    ws.targets = Some(vec![Target::Library(0, 0), Target::Library(0, 1)]);
    assert_eq!(
        *action_of(&trace_workspace(&ws), "Dep"),
        Action::UpToDate,
        "the same settings"
    );
    let changes: [(&str, Change); 5] = [
        ("lean_args", |l| l.lean_args.push("-DmaxRecDepth=2".into())),
        ("allow_non_modules", |l| l.allow_non_modules = true),
        ("requires_module_system", |l| {
            l.requires_module_system = true;
        }),
        ("precompile_imports", |l| l.precompile_imports = true),
        ("leanc_args", |l| {
            l.native.leanc_args = Ok(vec!["-O0".into()]);
        }),
    ];
    for (what, change) in changes {
        let mut ws = ws.clone();
        change(&mut ws.packages[0].libs[1]);
        let reports = trace_workspace(&ws);
        let action = action_of(&reports, "Dep");
        assert!(
            matches!(action, Action::Unknown(Unknown::Ambiguous(_))),
            "{what}: {action:?}"
        );
    }
}

/// Lake links the shared library of a precompiled library from all of its
/// modules, and first builds the shared libraries of the libraries that
/// these modules import. So it builds modules that nothing imports.
#[test]
fn the_modules_of_a_shared_library_come_in() {
    let dir = tempfile::tempdir().unwrap();
    let sources = [
        ("app", "App", "import Plugin.Used\n"),
        ("app", "Other", ""),
        ("plugin", "Plugin.Used", "import Base.Used\n"),
        ("plugin", "Plugin.Unused", "import Far.Used\n"),
        ("base", "Base.Used", ""),
        ("base", "Base.Unused", ""),
        ("far", "Far.Used", ""),
        ("far", "Far.Unused", ""),
        ("far", "Loose", ""),
    ];
    for (package, module, text) in sources {
        let path = module
            .split('.')
            .fold(dir.path().join(package), |p, s| p.join(s));
        let path = path.with_extension("lean");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let all = |package: &str, name: &str| {
        let mut l = lib(&dir.path().join(package), name);
        l.globs = vec![Glob::Submodules(Name::parse(name))];
        l
    };
    let one = |package: &str, name: &str| lib(&dir.path().join(package), name);
    let pkg = |name: &str, libs| package(&dir.path().join(name), name, libs);
    let mut ws = workspace(dir.path(), "v4.37.1");
    ws.packages = vec![
        pkg("app", vec![one("app", "App"), one("app", "Other")]),
        pkg("plugin", vec![all("plugin", "Plugin")]),
        pkg("base", vec![all("base", "Base")]),
        pkg("far", vec![all("far", "Far"), one("far", "Loose")]),
    ];
    ws.targets = Some(vec![Target::Library(0, 0)]);
    let modules = |ws: &Workspace| -> Vec<String> {
        let reports = trace_workspace(ws);
        reports.iter().map(|r| r.module.to_string()).collect()
    };
    let imports = ["App", "Plugin.Used", "Base.Used"];
    assert_eq!(modules(&ws), imports, "nothing is precompiled");
    assert!(!ws.packages.iter().any(Package::brings_modules));
    let linked = [
        "App",
        "Plugin.Unused",
        "Plugin.Used",
        "Base.Unused",
        "Base.Used",
        "Far.Unused",
        "Far.Used",
    ];
    // `precompileLibrary` of the imported library.
    ws.packages[1].libs[0].should_precompile = true;
    assert!(ws.packages[1].brings_modules());
    assert_eq!(modules(&ws), linked, "the import is precompiled");
    let reports = trace_workspace(&ws);
    assert!(matches!(
        action_of(&reports, "Base.Unused"),
        Action::Builds(why) if why == "it has no trace"
    ));
    // `precompileImports` of the library of the importer.
    ws.packages[1].libs[0].should_precompile = false;
    ws.packages[0].libs[0].precompile_imports = true;
    assert_eq!(modules(&ws), linked, "the importer precompiles its imports");
    // The precompiled library itself does not load the libraries of its
    // imports while its modules build.
    ws.packages[0].libs[0].precompile_imports = false;
    ws.packages[1].libs[0].should_precompile = true;
    ws.targets = Some(vec![Target::Module(Name::parse("Plugin.Used"))]);
    assert_eq!(
        modules(&ws),
        ["Plugin.Used", "Base.Used"],
        "no other library"
    );
    // A library that nothing builds asks for nothing.
    ws.targets = Some(vec![Target::Library(0, 1)]);
    assert_eq!(modules(&ws), ["Other"], "no import");
}

/// Lake builds the targets that a library needs before it builds a module
/// of the library, and then the targets that those libraries need.
#[test]
fn the_modules_of_the_needs_come_in() {
    let dir = tempfile::tempdir().unwrap();
    for (module, text) in [
        ("A", ""),
        ("B", ""),
        ("C", "import D\n"),
        ("D", ""),
        ("E", ""),
        ("Main", "import B\n"),
        ("Free", ""),
    ] {
        std::fs::write(dir.path().join(format!("{module}.lean")), text).unwrap();
    }
    let mut ws = workspace(dir.path(), "v4.37.1");
    let libs = ["A", "B", "C", "D", "E", "Free"].map(|n| lib(dir.path(), n));
    ws.packages = vec![package(dir.path(), "demo", libs.to_vec())];
    let mut main = lib(dir.path(), "tool");
    main.roots.clear();
    main.globs.clear();
    ws.packages[0].exes = vec![Executable {
        root: Name::parse("Main"),
        lib: main,
        link: ExeLink::of_file("tool"),
    }];
    let modules = |ws: &Workspace, target: Target| -> Vec<String> {
        let mut ws = ws.clone();
        ws.targets = Some(vec![target]);
        let reports = trace_workspace(&ws);
        let mut names: Vec<_> = reports.iter().map(|r| r.module.to_string()).collect();
        names.sort();
        names
    };
    let a = || Target::Library(0, 0);
    assert_eq!(modules(&ws, a()), ["A"]);
    // `A` needs `C`, and `C` imports `D`, which needs `E`.
    ws.packages[0].libs[0].needs = vec![Target::Library(0, 2)];
    ws.packages[0].libs[3].needs = vec![Target::Library(0, 4)];
    assert!(ws.packages[0].brings_modules());
    assert_eq!(modules(&ws, a()), ["A", "C", "D", "E"]);
    assert_eq!(
        modules(&ws, Target::Module(Name::parse("A"))),
        ["A", "C", "D", "E"]
    );
    assert_eq!(modules(&ws, Target::Library(0, 1)), ["B"]);
    // Two libraries need the same library, and two need each other.
    ws.packages[0].libs[1].needs = vec![Target::Library(0, 2)];
    ws.packages[0].libs[4].needs = vec![Target::Library(0, 1)];
    assert_eq!(modules(&ws, a()), ["A", "B", "C", "D", "E"]);
    // One module, and the root module of an executable.
    ws.packages[0].libs[0].needs = vec![Target::Module(Name::parse("B"))];
    ws.packages[0].libs[1].needs.clear();
    assert_eq!(modules(&ws, a()), ["A", "B"]);
    ws.packages[0].libs[0].needs = vec![Target::Executable(0, 0)];
    assert_eq!(modules(&ws, a()), ["A", "B", "Main"]);
    // What an executable needs.
    ws.packages[0].exes[0].lib.needs = vec![Target::Library(0, 5)];
    assert_eq!(
        modules(&ws, Target::Executable(0, 0)),
        ["B", "Free", "Main"]
    );
    // A shared library also needs the shared libraries of its imports.
    ws.packages[0].libs[2].globs = vec![Glob::One(Name::parse("C"))];
    ws.packages[0].libs[3].globs = ["D", "Free"].map(|n| Glob::One(Name::parse(n))).to_vec();
    ws.packages[0].libs[3].needs.clear();
    ws.packages[0].libs[0].needs = vec![Target::Library(0, 2)];
    assert_eq!(modules(&ws, a()), ["A", "C", "D"]);
    ws.packages[0].libs[0].needs = vec![Target::Shared(0, 2)];
    assert_eq!(modules(&ws, a()), ["A", "C", "D", "Free"]);
}

/// Lake stops with a build cycle when a library needs a library that imports
/// it. It builds no module of the cycle.
#[test]
fn needs_that_make_a_cycle_are_unknown() {
    let dir = tempfile::tempdir().unwrap();
    for (module, text) in [
        ("A", ""),
        ("B", "import A\n"),
        ("C", ""),
        ("D", "import C\n"),
        ("Free", ""),
    ] {
        std::fs::write(dir.path().join(format!("{module}.lean")), text).unwrap();
    }
    let mut ws = workspace(dir.path(), "v4.37.1");
    let libs = ["A", "B", "C", "D", "Free"].map(|n| lib(dir.path(), n));
    ws.packages = vec![package(dir.path(), "demo", libs.to_vec())];
    let cycle = |ws: &Workspace| -> Vec<String> {
        trace_workspace(ws)
            .iter()
            .filter(|r| matches!(&r.action, Action::Unknown(Unknown::Cycle(_))))
            .map(|r| r.module.to_string())
            .collect()
    };
    // `B` needs its own import.
    ws.packages[0].libs[1].needs = vec![Target::Library(0, 0)];
    assert_eq!(cycle(&ws), [""; 0]);
    // `A` needs `B`, which imports `A`. `C` needs the cycle, and `D` imports
    // `C`.
    ws.packages[0].libs[0].needs = vec![Target::Library(0, 1)];
    ws.packages[0].libs[2].needs = vec![Target::Module(Name::parse("B"))];
    assert_eq!(cycle(&ws), ["A", "B", "C", "D"]);
    // A library that needs itself.
    ws.packages[0].libs[0].needs = vec![Target::Library(0, 0)];
    ws.packages[0].libs[1].needs.clear();
    ws.packages[0].libs[2].needs.clear();
    assert_eq!(cycle(&ws), ["A", "B"]);
}

/// A module that comes in only through a shared library has its own trace,
/// as each other module.
#[test]
fn a_linked_module_that_nothing_imports_has_its_trace() {
    let tag = "v4.37.1";
    let dir = copy(tag);
    let new = dir.path().join("new");
    std::fs::create_dir_all(new.join("Plugin")).unwrap();
    std::fs::write(new.join("App.lean"), "import Plugin\n").unwrap();
    std::fs::write(new.join("Plugin.lean"), "").unwrap();
    std::fs::write(new.join("Plugin").join("Extra.lean"), "import Dep\n").unwrap();
    let mut plugin = lib(&new, "Plugin");
    plugin.globs = vec![Glob::AndSubmodules(Name::parse("Plugin"))];
    plugin.should_precompile = true;
    let mut ws = workspace(dir.path(), tag);
    ws.packages
        .push(package(&new, "new", vec![lib(&new, "App"), plugin]));
    ws.targets = Some(vec![Target::Library(3, 0)]);
    let reports = trace_workspace(&ws);
    assert_eq!(reports.len(), 4, "{reports:#?}");
    assert_eq!(class_of(&reports, "Dep"), &Class::SameTree);
    assert_eq!(action_of(&reports, "Dep"), &Action::UpToDate);
    for module in ["Plugin", "Plugin.Extra"] {
        assert!(
            matches!(action_of(&reports, module), Action::Builds(_)),
            "{module}: {:?}",
            action_of(&reports, module)
        );
    }
    ws.packages[3].libs[1].should_precompile = false;
    assert_eq!(trace_workspace(&ws).len(), 2, "only App and Plugin");
}

#[test]
fn an_untested_tag_gives_unknown() {
    let dir = copy("v4.37.0");
    let reports = trace_workspace(&Workspace {
        tag: "v4.37.2".to_owned(),
        ..workspace(dir.path(), "v4.37.0")
    });
    for r in &reports {
        assert!(
            matches!(&r.class, Class::Unknown(Unknown::UntestedLake(t)) if t == "v4.37.2"),
            "{}: {:?}",
            r.module,
            r.class
        );
    }
}

/// Copy the fixtures of a tag to a new directory, with the artifacts of
/// each trace.
fn copy(tag: &str) -> tempfile::TempDir {
    fn walk(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                walk(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), &target).unwrap();
                if target.extension().is_some_and(|e| e == "trace") {
                    write_artifacts(&target);
                }
            }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    for project in ["dep", "pmod", "lfile"] {
        walk(&fixture(tag).join(project), &dir.path().join(project));
    }
    dir
}

/// The artifacts that the `outputs` of a trace name, as `(path, hash)`.
/// The library directory and the IR directory of each package are the
/// directory of its sources.
fn artifacts(trace: &Path) -> Vec<(PathBuf, zan_hash::Hash)> {
    let file = TraceFile::parse(read(trace).as_bytes()).unwrap();
    file.artifacts()
        .unwrap()
        .unwrap_or_default()
        .into_iter()
        .map(|(_, a)| (trace.with_extension(&a.ext), a.hash))
        .collect()
}

/// Write each artifact of a trace and its `.hash` file.
fn write_artifacts(trace: &Path) {
    for (path, hash) in artifacts(trace) {
        std::fs::write(&path, format!("bytes of {}", path.display())).unwrap();
        std::fs::write(hash_file(&path), hash.to_string()).unwrap();
    }
}

fn hash_file(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".hash");
    PathBuf::from(name)
}

#[test]
fn a_changed_source_differs_and_its_importers_may_build() {
    let tag = "v4.37.0";
    let dir = copy(tag);
    // Each part on its own, so that the path has the separators of the
    // system, as the path of zan has.
    let a = dir.path().join("pmod").join("Pmod").join("A.lean");
    let mut text = read(&a);
    text.push_str("\ndef changed := 1\n");
    std::fs::write(&a, text).unwrap();
    std::fs::remove_file(dir.path().join("pmod/Plain.trace")).unwrap();
    std::fs::write(dir.path().join("pmod/Plat.trace"), "{").unwrap();
    let mut ws = workspace(dir.path(), tag);
    ws.platform_target = None;
    let reports = trace_workspace(&ws);
    let Class::Differs(d) = class_of(&reports, "Pmod.A") else {
        panic!("{:?}", class_of(&reports, "Pmod.A"));
    };
    assert_eq!(d.path, [a.to_string_lossy().into_owned()]);
    assert!(matches!(
        class_of(&reports, "Pmod.B"),
        Class::Unknown(Unknown::Import(why)) if why == "Pmod.A builds"
    ));
    assert!(matches!(action_of(&reports, "Pmod.A"), Action::Builds(_)));
    assert_eq!(
        action_of(&reports, "Pmod.B"),
        &Action::MayBuild(vec![Name::parse("Pmod.A")])
    );
    assert!(
        matches!(action_of(&reports, "Plain"), Action::Builds(why) if why == "it has no trace")
    );
    assert!(matches!(
        action_of(&reports, "Plat"),
        Action::Builds(why) if why.starts_with("Lake cannot read its trace")
    ));
    assert_eq!(class_of(&reports, "Plain"), &Class::NoTrace);
    assert!(matches!(
        class_of(&reports, "Plat"),
        Class::Unknown(Unknown::Trace(_))
    ));
    assert_eq!(class_of(&reports, "Dep"), &Class::SameTree);
    assert_eq!(class_of(&reports, "Pre"), &Class::SameTree);
}

/// An option of the library changed, and each module of it builds, also the
/// modules whose imports build first.
#[test]
fn a_module_with_a_changed_option_builds_whatever_its_imports_get() {
    for tag in TAGS {
        let dir = copy(tag);
        let mut ws = workspace(dir.path(), tag);
        for lib in ws.packages.iter_mut().flat_map(|p| &mut p.libs) {
            lib.options
                .insert(Name::parse("maxRecDepth"), OptionValue::Nat(1000));
        }
        for r in trace_workspace(&ws) {
            let at = format!("{tag} {}", r.module);
            let (Class::Differs(d) | Class::Recorded(Some(d))) = &r.class else {
                panic!("{at}: {:?}", r.class);
            };
            assert_eq!(
                d.path.first().map(String::as_str),
                Some("options"),
                "{at}: {d}"
            );
            assert!(
                matches!(&r.action, Action::Builds(why) if why.contains("options")),
                "{at}: {:?}",
                r.action
            );
        }
    }
}

/// With another `Lean`, each module builds because of the toolchain, also
/// if the two versions of Lake write the trace in different forms.
#[test]
fn another_toolchain_is_the_first_difference() {
    for old in TAGS {
        for new in TAGS.iter().filter(|new| **new != old) {
            let dir = copy(old);
            let mut ws = workspace(dir.path(), old);
            let now = workspace(dir.path(), new);
            (ws.tag, ws.toolchain) = (now.tag, now.toolchain);
            for r in trace_workspace(&ws) {
                let at = format!("{old} to {new}: {}", r.module);
                let (Class::Differs(d) | Class::Recorded(Some(d))) = &r.class else {
                    panic!("{at}: {:?}", r.class);
                };
                assert!(
                    d.path.is_empty() && d.ours.starts_with("\"Lean "),
                    "{at}: {d}"
                );
                assert!(d.disk.starts_with("\"Lean "), "{at}: {d}");
                assert!(
                    matches!(r.action, Action::Builds(_)),
                    "{at}: {:?}",
                    r.action
                );
            }
        }
    }
}

/// Each setting of a module is an input of its own, and a module with none
/// changed waits for its imports.
#[test]
fn the_own_inputs_of_a_module_whose_import_builds() {
    type Edit = fn(&mut Workspace, &Path);
    let tag = "v4.37.0";
    let edits: [(&str, Edit, &str); 6] = [
        ("nothing", |_, _| {}, ""),
        ("source", |_, b| append(b), "B.lean: zan"),
        (
            "leanArgs",
            |ws, _| ws.packages[1].libs[0].lean_args.push("-q".to_owned()),
            "Module.leanArgs: #[-DmaxHeartbeats=400000, -q]",
        ),
        (
            "package id",
            |ws, _| ws.packages[1].id = Some("other".to_owned()),
            "Package.id?: (some other)",
        ),
        (
            "platform",
            |ws, _| ws.packages[1].libs[0].platform_independent = Some(false),
            "zan \"x86_64-unknown-linux-gnu\", disk no input",
        ),
        // zan does not know the options, and the source is the same.
        (
            "unknown setting",
            |ws, _| {
                let lib = &mut ws.packages[1].libs[0];
                lib.options = LeanOptions::new();
                lib.unknown = Some("`buildType`".to_owned());
            },
            "",
        ),
    ];
    for (what, edit, wanted) in edits {
        let dir = copy(tag);
        append(&dir.path().join("pmod").join("Pmod").join("A.lean"));
        let mut ws = workspace(dir.path(), tag);
        edit(
            &mut ws,
            &dir.path().join("pmod").join("Pmod").join("B.lean"),
        );
        let reports = trace_workspace(&ws);
        match action_of(&reports, "Pmod.B") {
            Action::Builds(why) => {
                assert!(!wanted.is_empty() && why.contains(wanted), "{what}: {why}");
                assert!(matches!(class_of(&reports, "Pmod.B"), Class::Differs(_)));
            }
            Action::Unknown(Unknown::Config(_)) if what == "unknown setting" => {}
            other => assert!(
                wanted.is_empty() && matches!(other, Action::MayBuild(_)),
                "{what}: {other:?}"
            ),
        }
    }
}

/// With outputs of the package in Lake's artifact cache, Lake can restore
/// the module, so zan does not say that it builds.
#[test]
fn a_changed_module_may_build_if_the_cache_has_outputs() {
    let tag = "v4.37.0";
    let dir = copy(tag);
    let pmod = dir.path().join("pmod").join("Pmod");
    append(&pmod.join("A.lean"));
    append(&pmod.join("B.lean"));
    let mut ws = workspace(dir.path(), tag);
    ws.packages[1].cache_read = true;
    let may = |ws: &Workspace| {
        let reports = trace_workspace(ws);
        assert!(matches!(class_of(&reports, "Pmod.B"), Class::Differs(_)));
        matches!(action_of(&reports, "Pmod.B"), Action::MayBuild(_))
    };
    // The outputs in the trace are for the old source.
    assert!(!may(&ws));
    let outputs = ws.lake_cache.join("outputs").join("pmod");
    std::fs::create_dir_all(&outputs).unwrap();
    std::fs::write(outputs.join("0123456789abcdef.json"), "{}").unwrap();
    assert!(may(&ws));
}

fn append(source: &Path) {
    let mut text = read(source);
    text.push_str("\ndef changed := 1\n");
    std::fs::write(source, text).unwrap();
}

/// Lake checks out another commit of `dep` before it builds, so the files on
/// the disk say nothing: zan cannot tell for the package and its importers.
#[test]
fn a_package_that_lake_checks_out_is_unknown() {
    let tag = "v4.37.0";
    let dir = copy(tag);
    let mut ws = workspace(dir.path(), tag);
    let before = trace_workspace(&ws);
    assert_eq!(class_of(&before, "Dep"), &Class::SameTree);
    ws.packages[0].libs[0].checkout = Some("another commit".to_owned());
    // The new commit can have the file again, or a module that is in no
    // package now.
    for change in ["none", "no source", "a new import"] {
        match change {
            "no source" => std::fs::remove_file(dir.path().join("dep/Dep.lean")).unwrap(),
            "a new import" => {
                let pre = dir.path().join("pmod/Pre.lean");
                let text = format!("import Other.New\n{}", read(&pre));
                std::fs::write(&pre, text).unwrap();
            }
            _ => {}
        }
        let reports = trace_workspace(&ws);
        let checkout = |module: &str| {
            matches!(
                action_of(&reports, module),
                Action::Unknown(why @ Unknown::Checkout(_)) if why.kind() == "checkout"
            )
        };
        assert!(
            checkout("Dep"),
            "{change}: {:?}",
            action_of(&reports, "Dep")
        );
        for module in ["Pmod.A", "Pmod.B", "Pmod"] {
            let action = action_of(&reports, module);
            assert!(
                matches!(action, Action::Unknown(_) | Action::MayBuild(_)),
                "{change}: {module}: {action:?}"
            );
        }
        // `Lf` does not import the package.
        assert_eq!(
            class_of(&reports, "Lf"),
            class_of(&before, "Lf"),
            "{change}"
        );
        assert_eq!(
            action_of(&reports, "Lf"),
            action_of(&before, "Lf"),
            "{change}"
        );
        assert_eq!(checkout("Pre"), change == "a new import", "{change}");
    }
}

/// A library that Lake may build in a way that zan does not see is unknown,
/// also for a module with no trace or with a changed source. A setting that
/// zan does not know only hides the hash: Lake builds such a module.
#[test]
fn a_hidden_library_is_unknown_also_where_a_setting_builds() {
    let tag = "v4.37.0";
    let dir = copy(tag);
    append(&dir.path().join("pmod").join("Pmod").join("A.lean"));
    std::fs::remove_file(dir.path().join("pmod/Plain.trace")).unwrap();
    for hidden in [false, true] {
        let mut ws = workspace(dir.path(), tag);
        for lib in &mut ws.packages[1].libs {
            if hidden {
                lib.hidden = Some("a facet".to_owned());
            } else {
                lib.unknown = Some("`buildType`".to_owned());
            }
        }
        let reports = trace_workspace(&ws);
        for module in ["Pmod.A", "Plain", "Pre"] {
            let action = action_of(&reports, module);
            if hidden {
                assert!(
                    matches!(action, Action::Unknown(why @ Unknown::Hidden(_)) if why.kind() == "hidden"),
                    "{module}: {action:?}"
                );
            } else if module != "Pre" {
                assert!(matches!(action, Action::Builds(_)), "{module}: {action:?}");
            }
        }
        assert_eq!(class_of(&reports, "Plain"), &Class::NoTrace);
        // `Dep` is in another package.
        assert_eq!(class_of(&reports, "Dep"), &Class::SameTree);
        assert_eq!(action_of(&reports, "Dep"), &Action::UpToDate);
    }
}

#[test]
fn a_trace_from_a_cache_compares_the_dep_hash() {
    let tag = "v4.36.0";
    let dir = copy(tag);
    let path = dir.path().join("dep/Dep.trace");
    let mut file = zan_trace::TraceFile::parse(read(&path).as_bytes()).unwrap();
    file.inputs.clear();
    file.synthetic = true;
    std::fs::write(&path, file.write()).unwrap();
    let reports = trace_workspace(&workspace(dir.path(), tag));
    assert_eq!(class_of(&reports, "Dep"), &Class::SameDepHash);
    assert_eq!(class_of(&reports, "Pmod.A"), &Class::SameTree);
}

#[test]
fn a_trace_that_cannot_be_read_is_unknown_and_not_missing() {
    let tag = "v4.38.0-rc2";
    let dir = copy(tag);
    let path = dir.path().join("dep").join("Dep.trace");
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    let reports = trace_workspace(&workspace(dir.path(), tag));
    let Class::Unknown(Unknown::Trace(why)) = class_of(&reports, "Dep") else {
        panic!("{:?}", class_of(&reports, "Dep"));
    };
    assert!(why.starts_with(&path.display().to_string()), "{why}");
    assert!(matches!(
        class_of(&reports, "Pmod.A"),
        Class::Unknown(Unknown::Import(_))
    ));
}

#[test]
fn a_changed_hash_file_goes_to_the_importers() {
    let tag = "v4.36.0";
    let dir = copy(tag);
    let olean = dir.path().join("dep").join("Dep.olean");
    std::fs::write(hash_file(&olean), "00000000000000ff").unwrap();
    let reports = trace_workspace(&workspace(dir.path(), tag));
    // Lake trusts the `.hash` file and gives its hash to the importers.
    assert_eq!(action_of(&reports, "Dep"), &Action::UpToDate);
    assert!(matches!(class_of(&reports, "Pmod.A"), Class::Differs(_)));
    let Action::Builds(why) = action_of(&reports, "Pmod.A") else {
        panic!("{:?}", action_of(&reports, "Pmod.A"));
    };
    let note = format!(
        "the .hash file of {} does not match its trace",
        olean.display()
    );
    assert!(why.ends_with(&note), "{why}");
    assert_eq!(
        action_of(&reports, "Pmod.B"),
        &Action::MayBuild(vec![Name::parse("Pmod.A")])
    );
}

#[test]
fn a_missing_hash_file_hashes_the_artifact() {
    let tag = "v4.36.0";
    let dir = copy(tag);
    let olean = dir.path().join("dep").join("Dep.olean");
    std::fs::remove_file(hash_file(&olean)).unwrap();
    let reports = trace_workspace(&workspace(dir.path(), tag));
    // The bytes of the fixture artifact do not have the hash of the trace,
    // so the importer builds, as with Lake.
    assert_eq!(action_of(&reports, "Dep"), &Action::UpToDate);
    let Action::Builds(why) = action_of(&reports, "Pmod.A") else {
        panic!("{:?}", action_of(&reports, "Pmod.A"));
    };
    assert!(
        why.ends_with(&format!("{} does not match its trace", olean.display())),
        "{why}"
    );
    // A `.hash` file that Lake cannot read is the same as no file.
    std::fs::write(hash_file(&olean), "0000000000000ff").unwrap();
    let again = trace_workspace(&workspace(dir.path(), tag));
    assert_eq!(action_of(&again, "Pmod.A"), action_of(&reports, "Pmod.A"));
}

#[test]
fn a_deleted_olean_builds_or_unpacks_the_archive() {
    let tag = "v4.36.0";
    let dir = copy(tag);
    let dep = dir.path().join("dep");
    std::fs::remove_file(dep.join("Dep.olean")).unwrap();
    let reports = trace_workspace(&workspace(dir.path(), tag));
    let Action::Builds(why) = action_of(&reports, "Dep") else {
        panic!("{:?}", action_of(&reports, "Dep"));
    };
    assert!(why.ends_with("Dep.olean is missing"), "{why}");
    assert_eq!(
        action_of(&reports, "Pmod.A"),
        &Action::MayBuild(vec![Name::parse("Dep")])
    );
    // With an `.ltar` archive, Lake unpacks it.
    let ltar = dep.join("Dep.ltar");
    std::fs::write(&ltar, "archive").unwrap();
    let reports = trace_workspace(&workspace(dir.path(), tag));
    assert_eq!(
        action_of(&reports, "Dep"),
        &Action::Restores(Restore::Archive(ltar, Shown::Replayed))
    );
    assert!(matches!(
        class_of(&reports, "Pmod.A"),
        Class::Unknown(Unknown::Import(why)) if why == "Dep unpacks an archive"
    ));
    assert_eq!(
        action_of(&reports, "Pmod.A"),
        &Action::MayBuild(vec![Name::parse("Dep")])
    );
}

#[test]
fn a_module_only_in_the_lake_cache_restores() {
    let tag = "v4.36.0";
    let dir = copy(tag);
    let trace = dir.path().join("dep").join("Dep.trace");
    let file = TraceFile::parse(read(&trace).as_bytes()).unwrap();
    let cache = dir.path().join("lake-cache");
    let outputs = cache.join("outputs").join("dep");
    let arts = cache.join("artifacts");
    std::fs::create_dir_all(&outputs).unwrap();
    std::fs::create_dir_all(&arts).unwrap();
    let out = outputs.join(format!("{}.json", file.dep_hash));
    let json = serde_json::json!({"schemaVersion": "2026-02-25", "data": file.outputs});
    std::fs::write(&out, json.to_string()).unwrap();
    let mut in_cache = Vec::new();
    for (path, hash) in artifacts(&trace) {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let ext = name.split_once('.').unwrap().1;
        let to = arts.join(format!("{hash}.{ext}"));
        std::fs::rename(&path, &to).unwrap();
        std::fs::remove_file(hash_file(&path)).unwrap();
        in_cache.push(to);
    }
    std::fs::remove_file(&trace).unwrap();
    let mut ws = workspace(dir.path(), tag);
    ws.lake_cache = cache;
    ws.packages[0].cache_read = true;
    let reports = trace_workspace(&ws);
    assert_eq!(class_of(&reports, "Dep"), &Class::NoTrace);
    assert_eq!(
        action_of(&reports, "Dep"),
        &Action::Restores(Restore::Cache(out, Shown::Reused))
    );
    // The outputs give the hashes, so the importers are known.
    assert_eq!(class_of(&reports, "Pmod.A"), &Class::SameTree);
    assert_eq!(action_of(&reports, "Pmod.A"), &Action::UpToDate);
    // One artifact is not in the cache: Lake builds.
    std::fs::remove_file(&in_cache[0]).unwrap();
    let reports = trace_workspace(&ws);
    assert!(matches!(action_of(&reports, "Dep"), Action::Builds(why) if why == "it has no trace"));
    assert_eq!(
        action_of(&reports, "Pmod.A"),
        &Action::MayBuild(vec![Name::parse("Dep")])
    );
}

/// With the cache on, Lake takes an artifact that is not in the build
/// directory from the cache, and copies only the `.ilean` file, or each
/// file with `restoreAllArtifacts`.
#[test]
fn a_file_that_lake_takes_from_its_cache_is_no_work() {
    let tag = "v4.36.0";
    let dir = copy(tag);
    let trace = dir.path().join("dep").join("Dep.trace");
    let cache = dir.path().join("lake-cache");
    let arts = cache.join("artifacts");
    std::fs::create_dir_all(&arts).unwrap();
    let mut files = Vec::new();
    for (path, hash) in artifacts(&trace) {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let ext = name.split_once('.').unwrap().1.to_owned();
        std::fs::copy(&path, arts.join(format!("{hash}.{ext}"))).unwrap();
        files.push((ext, path));
    }
    let mut ws = workspace(dir.path(), tag);
    ws.lake_cache = cache;
    (ws.packages[0].cache_read, ws.packages[0].cache_write) = (true, true);
    assert_eq!(action_of(&trace_workspace(&ws), "Dep"), &Action::UpToDate);
    let restores = Action::Restores(Restore::Cache(trace, Shown::Replayed));
    assert!(files.iter().any(|(ext, _)| ext == "ilean") && files.len() > 2);
    for (ext, path) in &files {
        let kept = std::fs::read(path).unwrap();
        std::fs::remove_file(path).unwrap();
        for copies in [Copies::Needed, Copies::All] {
            ws.packages[0].copies = copies;
            let reports = trace_workspace(&ws);
            let expected = if copies == Copies::All || ext == "ilean" {
                &restores
            } else {
                &Action::UpToDate
            };
            assert_eq!(action_of(&reports, "Dep"), expected, "{ext} {copies:?}");
            assert_eq!(action_of(&reports, "Pmod.A"), &Action::UpToDate, "{ext}");
        }
        std::fs::write(path, kept).unwrap();
    }
}

/// The `widget` directory of a ProofWidgets package with a replayed
/// `widgetJsAll` job (the layout of the unit tests of `known.rs`). The
/// hashes come from an independent script (Python), not from zan.
fn widget_package(root: &Path) {
    use zan_hash::Hash;
    let write = |rel: &str, bytes: &[u8]| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    };
    let trace = |hash: u64| {
        TraceFile::new(Hash(hash), Vec::new(), None, serde_json::json!([]))
            .write()
            .into_bytes()
    };
    write("widget/src/index.ts", b"export * from './sub/b'\n");
    write("widget/src/sub/b.tsx", b"export const b = 2\n");
    write("widget/src/a.js", b"let a = 1\n");
    write("widget/rollup.config.js", b"export default {}\n");
    write("widget/tsconfig.json", b"{}\n");
    write("widget/package.json", b"{\"name\": \"w\"}\n");
    write("widget/package-lock.json", b"{\"lockfileVersion\": 3}\n");
    write(
        "widget/package-lock.json.trace",
        &trace(0x402a_1a5d_7ea1_1a7f),
    );
    write("widget/js/lake.trace", &trace(0x3be3_a45a_3080_e1ea));
}

#[test]
fn the_job_of_widget_js_all_enters_the_trace() {
    let tag = "v4.36.0";
    let dir = copy(tag);
    let pw = dir.path().join("pw");
    widget_package(&pw);
    let mut ws = workspace(dir.path(), tag);
    ws.packages[0].libs[0].known_dep = Some(KnownDep::WidgetJsAll(pw.clone()));

    // The saved tree of Dep has no job in its extra input: zan computes
    // the job, so this is a mismatch, and the importer is unknown.
    let reports = trace_workspace(&ws);
    let Action::Mismatch(why) = action_of(&reports, "Dep") else {
        panic!("{:?}", action_of(&reports, "Dep"));
    };
    assert!(
        why.starts_with("the computed hash of widgetJsAll does not give the saved depHash"),
        "{why}"
    );
    assert!(
        matches!(
            class_of(&reports, "Pmod.A"),
            Class::Unknown(Unknown::Import(_))
        ),
        "{:?}",
        class_of(&reports, "Pmod.A")
    );
    assert!(matches!(action_of(&reports, "Pmod.A"), Action::Unknown(_)));

    // A trace with only the depHash, as in the Mathlib cache: a wrong hash
    // is a mismatch, and the computed hash is up to date.
    let path = dir.path().join("dep").join("Dep.trace");
    let mut file = TraceFile::parse(read(&path).as_bytes()).unwrap();
    file.inputs.clear();
    file.synthetic = true;
    std::fs::write(&path, file.write()).unwrap();
    let reports = trace_workspace(&ws);
    let Action::Mismatch(why) = action_of(&reports, "Dep") else {
        panic!("{:?}", action_of(&reports, "Dep"));
    };
    assert!(why.starts_with("the saved trace has only a hash"), "{why}");
    let Class::Differs(d) = class_of(&reports, "Dep") else {
        panic!("{:?}", class_of(&reports, "Dep"));
    };
    file.dep_hash = d.ours.parse().unwrap();
    std::fs::write(&path, file.write()).unwrap();
    let reports = trace_workspace(&ws);
    assert_eq!(class_of(&reports, "Dep"), &Class::SameDepHash);
    assert_eq!(action_of(&reports, "Dep"), &Action::UpToDate);
    assert_eq!(action_of(&reports, "Pmod.A"), &Action::UpToDate);

    // A changed source of the widget: Lake runs npm and builds Dep.
    std::fs::write(pw.join("widget/src/a.js"), "let a = 3\n").unwrap();
    let reports = trace_workspace(&ws);
    let Action::Builds(why) = action_of(&reports, "Dep") else {
        panic!("{:?}", action_of(&reports, "Dep"));
    };
    assert!(
        why.ends_with("widgetJsAll builds: widget/js/lake.trace does not match"),
        "{why}"
    );
    assert_eq!(
        action_of(&reports, "Pmod.A"),
        &Action::MayBuild(vec![Name::parse("Dep")])
    );
    // The source of the importer changed too: Lake compiles it, whatever
    // the job of the widget gives.
    let a = dir.path().join("pmod").join("Pmod").join("A.lean");
    let before = read(&a);
    append(&a);
    let reports = trace_workspace(&ws);
    assert!(
        matches!(action_of(&reports, "Pmod.A"), Action::Builds(_)),
        "{:?}",
        action_of(&reports, "Pmod.A")
    );
    assert!(matches!(class_of(&reports, "Pmod.A"), Class::Differs(_)));
    std::fs::write(&a, before).unwrap();

    // `npm install` is unknown, with the kind of a custom target.
    std::fs::remove_file(pw.join("widget/package-lock.json")).unwrap();
    let reports = trace_workspace(&ws);
    assert!(
        matches!(class_of(&reports, "Dep"), Class::Unknown(Unknown::CustomTarget(why))
            if why.starts_with("widgetJsAll, and zan does not know its job")),
        "{:?}",
        class_of(&reports, "Dep")
    );
}
