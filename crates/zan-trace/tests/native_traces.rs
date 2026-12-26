//! Compute the traces of the object files, the static libraries and the
//! executables of a real build and compare them with the traces that Lake
//! wrote.
//!
//! The projects are `tests/fixtures/lake/<tag>/link` and `<tag>/exe`, and
//! their folders `build` are the `.lake/build` of a Linux runner after
//! `lake build Link Exp Dbg` and `lake build`. They have the `.trace` and
//! the `.hash` files, and each test writes a file for each `.hash` file.
//! `<tag>/exe-darwin` and `<tag>/exe-windows` have only the traces of the
//! executables of the same project on the other systems.

use std::path::{Path, PathBuf};
use std::time::Duration;

use zan_hash::Hash;
use zan_imports::Name;
use zan_trace::{
    Action, Copies, Epoch, ExeInputs, ExeLink, Executable, Glob, IndexConfig, Input, InputValue,
    LeanOptions, Library, Link, Make, Native, NativeReports, OptionValue, Package, Report,
    StaticLib, Target, Toolchain, TraceFile, Workspace, exe_trace, trace_native, trace_workspace,
    trace_workspace_with,
};

const TAG: &str = "v4.36.0";

fn fixture(tag: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/lake")
        .join(tag)
}

/// A copy of the project `link` of a tag, with a file for each `.hash`
/// file.
fn copy(tag: &str) -> tempfile::TempDir {
    copy_of(tag, "link")
}

fn copy_of(tag: &str, project: &str) -> tempfile::TempDir {
    fn walk(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                walk(&entry.path(), &target);
                continue;
            }
            std::fs::copy(entry.path(), &target).unwrap();
            if target.extension().is_some_and(|e| e == "hash") {
                std::fs::write(target.with_extension(""), "bytes").unwrap();
            }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    walk(&fixture(tag).join(project), dir.path());
    dir
}

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|a| (*a).to_owned()).collect()
}

/// A library as the probe gives it on Linux. The libraries of the project
/// have the arguments `-DPKG_ARG=1 -Wno-unused-variable` of the package.
fn lib(root: &Path, name: &str, lib_name: &str, globs: &[&str], leanc_args: &[&str]) -> Library {
    Library {
        name: Name::parse(name),
        src_dir: root.to_path_buf(),
        roots: vec![Name::parse(name)],
        globs: globs.iter().map(|g| Glob::One(Name::parse(g))).collect(),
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
        native: Native {
            leanc_args: Ok(args(leanc_args)),
            objects: Ok(vec![true]),
            objects_export: Ok(vec![true]),
            ..Native::of_name(lib_name)
        },
    }
}

/// The workspace of the project, as the lakefile describes it.
fn workspace(root: &Path, tag: &str) -> Workspace {
    const PKG: [&str; 2] = ["-DPKG_ARG=1", "-Wno-unused-variable"];
    let release = ["-O3", "-DNDEBUG", PKG[0], PKG[1]];
    let link = ["-O3", "-DNDEBUG", PKG[0], PKG[1], "-DLIB_ARG"];
    let debug = ["-O0", "-g", PKG[0], PKG[1]];
    let globs = ["Exp.Z", "Exp", "Exp.B9"];
    // `buildType = "debug"` sets an option of Lean too.
    let mut dbg = lib(root, "Dbg", "link_Dbg", &["Dbg"], &debug);
    dbg.options
        .insert(Name::parse("debugAssertions"), OptionValue::Bool(true));
    let libs = vec![
        lib(root, "Link", "link_Link", &["Link"], &link),
        lib(root, "Exp", "own_name", &globs, &release),
        dbg,
    ];
    workspace_of(root, tag, vec![package(root, "link", libs)])
}

fn package(root: &Path, name: &str, libs: Vec<Library>) -> Package {
    let build = root.join("build");
    Package {
        name: Name::parse(name),
        id: Some(name.to_owned()),
        lib_dir: build.join("lib/lean"),
        ir_dir: build.join("ir"),
        native_dir: build.join("lib"),
        bin_dir: build.join("bin"),
        cache_read: false,
        cache_write: false,
        copies: Copies::Needed,
        libs,
        exes: Vec::new(),
        extern_libs: false,
    }
}

fn toolchain(tag: &str) -> Toolchain {
    let githash = std::fs::read_to_string(fixture(tag).join("lean-githash.txt")).unwrap();
    let version = tag.strip_prefix('v').unwrap();
    Toolchain {
        version_core: version.split('-').next().unwrap().to_owned(),
        githash: githash.trim().to_owned(),
    }
}

fn workspace_of(root: &Path, tag: &str, packages: Vec<Package>) -> Workspace {
    Workspace {
        packages,
        tag: tag.to_owned(),
        toolchain: toolchain(tag),
        platform_target: Some(LINUX.to_owned()),
        deployment_target: None,
        lake_cache: root.join("cache"),
        targets: None,
    }
}

const LINUX: &str = "x86_64-unknown-linux-gnu";

const fn wanted(library: usize, export: bool) -> Link {
    Link::Static(StaticLib {
        package: 0,
        library,
        export,
    })
}

/// The four libraries of the build: `Link:static`, `Exp:static.export`,
/// `Dbg:static` and `Dbg:static.export`.
const WANTED: [Link; 4] = [
    wanted(0, false),
    wanted(1, true),
    wanted(2, false),
    wanted(2, true),
];

fn run(ws: &Workspace) -> (Vec<Report>, NativeReports) {
    let modules = trace_workspace(ws);
    let native = trace_native(ws, &modules, &WANTED);
    (modules, native)
}

fn object<'a>(native: &'a NativeReports, module: &str) -> &'a Make {
    let name = Name::parse(module);
    let mut all = native.objects.iter().filter(|o| o.module == name);
    let first = all
        .next()
        .unwrap_or_else(|| panic!("no object of {module}"));
    assert!(all.next().is_none(), "{module} has two objects");
    &first.make
}

/// The name of an object file or a linked file, and a check of its answer.
type Expect = (&'static str, fn(&Make) -> bool);

/// Each object file and each linked file is up to date, but for these.
fn check(native: &NativeReports, others: &[Expect]) {
    let objects = native
        .objects
        .iter()
        .map(|o| (o.module.to_string(), &o.make));
    let links = native.links.iter().map(|l| {
        let name = l.file.file_name().unwrap().to_str().unwrap();
        (name.to_owned(), &l.make)
    });
    let mut left = others.len();
    for (name, make) in objects.chain(links) {
        if let Some((_, is)) = others.iter().find(|(n, _)| *n == name) {
            left -= 1;
            assert!(is(make), "{name}: {make:?}");
        } else {
            assert_eq!(*make, Make::UpToDate, "{name}");
        }
    }
    assert_eq!(left, 0, "{native:#?}");
}

fn makes(make: &Make) -> bool {
    matches!(make, Make::Makes(_))
}

fn may_make(make: &Make) -> bool {
    matches!(make, Make::MayMake(_))
}

fn restores(make: &Make) -> bool {
    matches!(make, Make::Restores)
}

fn unknown(make: &Make) -> bool {
    matches!(make, Make::Unknown(_))
}

fn build(dir: &tempfile::TempDir, file: &str) -> PathBuf {
    dir.path().join("build").join(file)
}

#[test]
fn a_built_project_is_up_to_date_in_each_tag() {
    for tag in Epoch::tested_tags() {
        let dir = copy(tag);
        let (modules, native) = run(&workspace(dir.path(), tag));
        for m in &modules {
            assert_eq!(m.action, Action::UpToDate, "{tag} {}", m.module);
        }
        assert_eq!(native.objects.len(), 10, "{tag}: {native:#?}");
        assert_eq!(native.links.len(), 4, "{tag}");
        for o in &native.objects {
            assert!(o.export, "{tag} {}", o.module);
            assert_eq!(o.make, Make::UpToDate, "{tag} {}", o.module);
        }
        for l in &native.links {
            assert!(l.file.is_file(), "{tag} {}", l.file.display());
            assert_eq!(l.make, Make::UpToDate, "{tag} {}", l.file.display());
        }
    }
}

#[test]
fn a_missing_object_file_compiles_and_the_library_may_change() {
    let dir = copy(TAG);
    std::fs::remove_file(build(&dir, "ir/Link/A.c.o.export")).unwrap();
    let (modules, native) = run(&workspace(dir.path(), TAG));
    assert!(modules.iter().all(|m| m.action == Action::UpToDate));
    // The new object file can have the same bytes as the old one.
    check(&native, &[("Link.A", makes), ("liblink_Link.a", may_make)]);
    let Make::Makes(why) = object(&native, "Link.A") else {
        unreachable!()
    };
    assert!(why.ends_with("A.c.o.export is missing"), "{why}");
}

const SETTLE: Duration = Duration::from_millis(80);

/// The reports of the modules from a run with the index; they must be the
/// reports of a run with no index. The value says if they are the kept
/// answer.
fn indexed(ws: &Workspace, config: &IndexConfig) -> (Vec<Report>, bool) {
    let (modules, stats) = trace_workspace_with(ws, config);
    let without = trace_workspace(ws);
    assert_eq!(format!("{modules:?}"), format!("{without:?}"), "{stats:?}");
    (modules, stats.answered)
}

/// The kept answer of the modules: after the settle time, a run keeps
/// the answer if there is no answer yet, and the next run takes it. On
/// other systems than Unix, the reports of a run with no index.
fn answer(ws: &Workspace, config: &IndexConfig) -> Vec<Report> {
    std::thread::sleep(SETTLE + Duration::from_millis(30));
    indexed(ws, config);
    let (modules, answered) = indexed(ws, config);
    // The index is only on Unix; elsewhere each run computes all, and the
    // object files and libraries must come out the same.
    assert_eq!(answered, cfg!(unix), "the answer is not taken");
    modules
}

#[test]
fn a_missing_native_file_is_seen_when_the_module_answer_is_kept() {
    let dir = copy(TAG);
    let ws = workspace(dir.path(), TAG);
    let index = tempfile::tempdir().unwrap();
    let mut config = IndexConfig::new(index.path().join("zan-trace-index"), "salt".to_owned());
    config.settle = SETTLE;
    check(&trace_native(&ws, &answer(&ws, &config), &WANTED), &[]);
    // The object files and the libraries are not facts of the answer, so
    // they are traced again after the answer of the modules, both in the
    // run just after the change and when the answer is taken again.
    let object: [Expect; 2] = [("Link.A", makes), ("liblink_Link.a", may_make)];
    std::fs::remove_file(build(&dir, "ir/Link/A.c.o.export")).unwrap();
    let (modules, _) = indexed(&ws, &config);
    check(&trace_native(&ws, &modules, &WANTED), &object);
    check(&trace_native(&ws, &answer(&ws, &config), &WANTED), &object);
    let both: [Expect; 3] = [object[0], object[1], ("liblink_Dbg.a", makes)];
    std::fs::remove_file(build(&dir, "lib/liblink_Dbg.a")).unwrap();
    let (modules, _) = indexed(&ws, &config);
    check(&trace_native(&ws, &modules, &WANTED), &both);
    check(&trace_native(&ws, &answer(&ws, &config), &WANTED), &both);
}

#[test]
fn a_missing_library_links() {
    let dir = copy(TAG);
    std::fs::remove_file(build(&dir, "lib/liblink_Link.a")).unwrap();
    std::fs::remove_file(build(&dir, "lib/liblink_Dbg.a.trace")).unwrap();
    let (_, native) = run(&workspace(dir.path(), TAG));
    let others: [Expect; 2] = [("liblink_Link.a", makes), ("liblink_Dbg.a", makes)];
    check(&native, &others);
    // It links too if an object file is not known.
    std::fs::remove_file(build(&dir, "ir/Link/A.c.o.export")).unwrap();
    let (_, native) = run(&workspace(dir.path(), TAG));
    check(&native, &[others[0], others[1], ("Link.A", makes)]);
}

#[test]
fn other_arguments_of_leanc_compile_each_module() {
    let dir = copy(TAG);
    let mut ws = workspace(dir.path(), TAG);
    ws.packages[0].libs[2].native.leanc_args = Ok(args(&["-O0", "-g"]));
    let (_, native) = run(&ws);
    check(
        &native,
        &[
            ("Dbg", makes),
            ("liblink_Dbg.a", may_make),
            ("liblink_Dbg.a.export", may_make),
        ],
    );
    let Make::Makes(why) = object(&native, "Dbg") else {
        unreachable!()
    };
    assert_eq!(
        why,
        "`traceArgs: #[-O0, -g, -DLEAN_EXPORTING]` was \
         `traceArgs: #[-O0, -g, -DPKG_ARG=1, -Wno-unused-variable, -DLEAN_EXPORTING]`"
    );
}

#[test]
fn a_changed_c_file_compiles_and_a_module_that_builds_may_compile() {
    let dir = copy(TAG);
    std::fs::write(build(&dir, "ir/Dbg.c.hash"), "0123456789abcdef").unwrap();
    std::fs::write(dir.path().join("Exp.lean"), "def exp := 3\n").unwrap();
    let (modules, native) = run(&workspace(dir.path(), TAG));
    for m in &modules {
        let builds = matches!(m.action, Action::Builds(_));
        assert_eq!(builds, m.module == Name::parse("Exp"), "{m:?}");
    }
    let Make::Makes(why) = object(&native, "Dbg") else {
        panic!("{:?}", object(&native, "Dbg"));
    };
    assert!(why.ends_with("Dbg.c changed"), "{why}");
    let others: [Expect; 3] = [
        ("Dbg", makes),
        ("liblink_Dbg.a", may_make),
        ("liblink_Dbg.a.export", may_make),
    ];
    // `Exp` does not import `Exp.B10` now, so the library has fewer object
    // files, and surely links.
    assert_eq!(native.objects.len(), 9);
    check(
        &native,
        &[
            others[0],
            others[1],
            others[2],
            ("Exp", may_make),
            ("libown_name.a.export", makes),
        ],
    );
}

#[test]
fn the_artifact_cache_gives_the_files_back() {
    let dir = copy(TAG);
    let object = build(&dir, "ir/Link/A.c.o.export");
    let library = build(&dir, "lib/liblink_Link.a");
    let descr = |file: &Path| {
        let mut trace = file.as_os_str().to_owned();
        trace.push(".trace");
        let trace = std::fs::read_to_string(trace).unwrap();
        let (_, rest) = trace.split_once("\"outputs\": \"").unwrap();
        rest.split_once('"').unwrap().0.to_owned()
    };
    let artifacts = dir.path().join("cache/artifacts");
    std::fs::create_dir_all(&artifacts).unwrap();
    for file in [&object, &library] {
        std::fs::write(artifacts.join(descr(file)), "bytes").unwrap();
        std::fs::remove_file(file).unwrap();
    }
    let mut ws = workspace(dir.path(), TAG);
    let gone: [Expect; 2] = [("Link.A", makes), ("liblink_Link.a", makes)];
    check(&run(&ws).1, &gone);
    ws.packages[0].cache_read = true;
    let back: [Expect; 2] = [("Link.A", restores), ("liblink_Link.a", restores)];
    check(&run(&ws).1, &back);
    // With an object file that compiles, the cache can have the library.
    std::fs::remove_file(artifacts.join(descr(&object))).unwrap();
    let cut: [Expect; 2] = [("Link.A", makes), ("liblink_Link.a", may_make)];
    check(&run(&ws).1, &cut);
}

/// A package that writes to the cache puts each file there under the hash
/// of its inputs, so of two files with the same inputs one can come from the
/// cache.
#[test]
fn a_file_with_the_inputs_of_another_file_may_come_from_the_cache() {
    let dir = copy(TAG);
    let mut ws = workspace(dir.path(), TAG);
    let (modules, native) = run(&ws);
    for o in &native.objects {
        let name = o.module.to_string();
        let text = if name == "Link.Z" { "Link.Base" } else { &name };
        let object = o.file.to_str().unwrap();
        std::fs::write(object.strip_suffix(".o.export").unwrap(), text).unwrap();
    }
    for file in ["liblink_Link.a", "liblink_Dbg.a", "liblink_Dbg.a.export"] {
        std::fs::remove_file(build(&dir, &format!("lib/{file}.trace"))).unwrap();
    }
    let package = &mut ws.packages[0];
    (package.cache_read, package.cache_write) = (true, true);
    let native = trace_native(&ws, &modules, &WANTED);
    for o in &native.objects {
        let same = ["Link.Base", "Link.Z"].contains(&o.module.to_string().as_str());
        assert!(if same { may_make } else { makes }(&o.make), "{o:?}");
    }
    // `Dbg:static` and `Dbg:static.export` have the same object files.
    let libs: Vec<bool> = native.links.iter().map(|l| makes(&l.make)).collect();
    assert_eq!(libs, [true, false, false, false], "{:?}", native.links);
}

#[test]
fn a_setting_that_zan_does_not_compute_is_unknown() {
    let dir = copy(TAG);
    let mut ws = workspace(dir.path(), TAG);
    ws.packages[0].libs[0].native.other_objects = Some("it has `moreLinkObjs`".to_owned());
    ws.packages[0].libs[2].native.objects = Err("a facet of a plugin".to_owned());
    let (_, native) = run(&ws);
    check(
        &native,
        &[("liblink_Link.a", unknown), ("liblink_Dbg.a", unknown)],
    );
    ws.platform_target = None;
    assert!(run(&ws).1.objects.iter().all(|o| unknown(&o.make)));
}

#[test]
fn no_library_gives_no_object_file() {
    let dir = copy(TAG);
    let ws = workspace(dir.path(), TAG);
    let native = trace_native(&ws, &trace_workspace(&ws), &[]);
    assert!(native.objects.is_empty() && native.links.is_empty());
}

/// The file names of the executables of the project `exe`: `plain`,
/// `interp`, `my.tool` and `again`.
const EXES: [&str; 4] = ["plain", "own-name", "my-tool", "again"];

/// The workspace of the project `exe`, as the lakefiles describe it.
fn exe_workspace(root: &Path, tag: &str) -> Workspace {
    let release = ["-O3", "-DNDEBUG", "-DPKG_ARG=1"];
    let util = [release[0], release[1], release[2], "-DLIB_ARG"];
    let interp = [release[0], release[1], release[2], "-DEXE_ARG"];
    let exe = |dir: &str, name: &str, exe_root: &str, file: &str, leanc_args: &[&str]| {
        let link = ExeLink {
            args: Ok(args(&["-L.", "-L./more"])),
            ..ExeLink::of_file(file)
        };
        Executable {
            root: Name::parse(exe_root),
            lib: lib(&root.join(dir), name, name, &[exe_root], leanc_args),
            link,
        }
    };
    let mut exes = vec![
        exe("", "plain", "Main", EXES[0], &release),
        exe("apps", "interp", "Interp", EXES[1], &interp),
        exe("apps", "my.tool", "Tool", EXES[2], &release),
        exe("", "again", "Core.Again", EXES[3], &release),
    ];
    exes[1].link.interpreter = true;
    exes[1].link.args = Ok(args(&["-L.", "-L./more", "-L./of_the_exe"]));
    let libs = vec![
        lib(root, "Util", "exe_Util", &["Util"], &util),
        lib(root, "Core", "exe_Core", &["Core"], &release),
    ];
    let dep = root.join("dep");
    let args = ["-O3", "-DNDEBUG", "-DDEP_ARG"];
    let dep_libs = vec![lib(&dep, "Dep", "dep_Dep", &["Dep"], &args)];
    let packages = vec![
        Package {
            exes,
            ..package(root, "exe", libs)
        },
        package(&dep, "dep", dep_libs),
    ];
    Workspace {
        targets: Some((0..EXES.len()).map(|e| Target::Executable(0, e)).collect()),
        ..workspace_of(root, tag, packages)
    }
}

fn run_exes(ws: &Workspace) -> NativeReports {
    let wanted: Vec<Link> = (0..EXES.len()).map(|e| Link::Exe(0, e)).collect();
    trace_native(ws, &trace_workspace(ws), &wanted)
}

fn why<'a>(native: &'a NativeReports, file: &str) -> &'a str {
    let link = native.links.iter().find(|l| l.file.ends_with(file));
    match &link.unwrap().make {
        Make::Makes(why) | Make::MayMake(why) | Make::Unknown(why) => why,
        make => panic!("{file}: {make:?}"),
    }
}

#[test]
fn a_built_executable_is_up_to_date_in_each_tag() {
    for tag in Epoch::tested_tags() {
        let dir = copy_of(tag, "exe");
        let ws = exe_workspace(dir.path(), tag);
        for m in trace_workspace(&ws) {
            assert_eq!(m.action, Action::UpToDate, "{tag} {}", m.module);
        }
        let native = run_exes(&ws);
        assert_eq!(native.objects.len(), 11, "{tag}: {native:#?}");
        for (link, name) in native.links.iter().zip(EXES) {
            assert_eq!(link.file, build(&dir, "bin").join(name), "{tag}");
        }
        check(&native, &[]);
    }
}

/// The trace of an executable from the object files in it, for each trace
/// of each system that the fixtures have.
#[test]
fn the_trace_of_an_executable_is_as_lake_writes_it_on_each_system() {
    let mut count = 0;
    for tag in Epoch::tested_tags() {
        for (folder, platform) in [
            ("exe/build/bin", LINUX),
            ("exe-darwin", "arm64-apple-darwin24.6.0"),
            ("exe-windows", "x86_64-w64-windows-gnu"),
        ] {
            let Ok(files) = std::fs::read_dir(fixture(tag).join(folder)) else {
                continue;
            };
            let toolchain = toolchain(tag);
            for file in files.map(|f| f.unwrap().path()) {
                let name = file.file_name().unwrap().to_str().unwrap();
                let Some(name) = name.strip_suffix(".trace") else {
                    continue;
                };
                let (root, interpreter, last) = match name.trim_end_matches(".exe") {
                    "plain" => ("Main", false, None),
                    "own-name" => ("Interp", true, Some("-L./of_the_exe")),
                    "my-tool" => ("Tool", false, None),
                    _ => ("Core.Again", false, None),
                };
                let mut args = args(&["-L.", "-L./more"]);
                args.extend(last.map(str::to_owned));
                let old = TraceFile::parse(&std::fs::read(&file).unwrap()).unwrap();
                let inputs = ExeInputs {
                    tag,
                    toolchain: &toolchain,
                    platform: old_platform(&old, platform),
                    root: &Name::parse(root),
                    interpreter,
                    args: &args,
                    deployment_target: None,
                };
                let ours = exe_trace(&inputs, objects_of(&old)).unwrap();
                assert_eq!(ours.to_inputs(), old.inputs, "{tag} {folder} {name}");
                assert_eq!(ours.hash, old.dep_hash, "{tag} {folder} {name}");
                count += 1;
            }
        }
    }
    assert_eq!(count, 4 * (12 + 4 + 3));
}

/// The platform in the trace, which has `darwin` or `windows` as `platform`
/// has.
fn old_platform<'a>(old: &'a TraceFile, platform: &str) -> &'a str {
    let word = ["linux", "darwin", "windows"]
        .into_iter()
        .find(|w| platform.contains(w))
        .unwrap();
    let mut captions = old.inputs.iter().map(|i| i.caption.as_str());
    captions
        .find(|c| c.contains(word) && !c.contains(' '))
        .unwrap()
}

/// The object files in the trace of an executable.
fn objects_of(old: &TraceFile) -> Vec<(Hash, String)> {
    let mut at = &old.inputs[0];
    while let InputValue::Inputs(inputs) = &at.value {
        if !matches!(inputs[0].value, InputValue::Inputs(_)) {
            let hash = |i: &Input| match i.value {
                InputValue::Hash(hash) => (hash, i.caption.clone()),
                _ => panic!("{i:?}"),
            };
            return inputs.iter().map(hash).collect();
        }
        at = &inputs[0];
    }
    panic!("no object files: {old:?}")
}

#[test]
fn only_macos_from_v4_34_has_a_deployment_target() {
    let trace = |tag: &str, platform: &str, deployment_target| {
        let inputs = ExeInputs {
            tag,
            toolchain: &toolchain("v4.34.0"),
            platform,
            root: &Name::parse("Main"),
            interpreter: false,
            args: &[],
            deployment_target,
        };
        exe_trace(&inputs, []).map(|t| t.inputs.last().unwrap().caption.clone())
    };
    let mac = "arm64-apple-darwin24.6.0";
    let last = |tag, platform, set| trace(tag, platform, set).unwrap();
    let set = "MACOSX_DEPLOYMENT_TARGET: 13.0";
    assert_eq!(last("v4.34.0", mac, Some("13.0")), set);
    assert_eq!(last("v4.37.1", mac, None), "MACOSX_DEPLOYMENT_TARGET: 99.0");
    assert_eq!(last("v4.33.1", mac, Some("13.0")), mac);
    assert_eq!(last("v4.32.2", mac, Some("13.0")), mac);
    assert_eq!(last("v4.37.1", LINUX, Some("13.0")), LINUX);
    assert_eq!(trace("v4.31.0", mac, None), None);
}

#[test]
fn a_missing_executable_links_and_its_object_files_stay() {
    let dir = copy_of(TAG, "exe");
    std::fs::remove_file(build(&dir, "bin/plain")).unwrap();
    std::fs::remove_file(build(&dir, "bin/again.trace")).unwrap();
    let native = run_exes(&exe_workspace(dir.path(), TAG));
    check(&native, &[("plain", makes), ("again", makes)]);
}

#[test]
fn a_change_of_an_import_may_link_each_executable_that_uses_it() {
    let dir = copy_of(TAG, "exe");
    std::fs::write(dir.path().join("dep/Dep/A.lean"), "def depA := 7\n").unwrap();
    let native = run_exes(&exe_workspace(dir.path(), TAG));
    // `my-tool` has no module of `dep`, and `again` has only `Dep.B`.
    let (yes, no) = (native.links.iter()).partition::<Vec<_>, _>(|l| may_make(&l.make));
    let names = |links: &[&zan_trace::LinkReport]| -> Vec<String> {
        let name =
            |l: &&zan_trace::LinkReport| l.file.file_name().unwrap().to_str().unwrap().into();
        links.iter().map(name).collect()
    };
    assert_eq!(names(&yes), ["plain", "own-name"]);
    assert_eq!(names(&no), ["my-tool", "again"]);
    assert!(no.iter().all(|l| l.make == Make::UpToDate), "{no:?}");
    let text = "the object file of Main may compile: ";
    assert!(why(&native, "plain").starts_with(text), "{native:?}");
}

#[test]
fn a_new_import_surely_links_the_executable() {
    let dir = copy_of(TAG, "exe");
    let text = "import Util.Z\nimport Core.Base\ndef main : IO Unit := pure ()\n";
    std::fs::write(dir.path().join("apps/Tool.lean"), text).unwrap();
    let native = run_exes(&exe_workspace(dir.path(), TAG));
    check(&native, &[("Tool", may_make), ("my-tool", makes)]);
    assert_eq!(why(&native, "my-tool"), "it has other object files");
}

#[test]
fn other_settings_of_the_link_link_only_the_executable() {
    for tag in ["v4.32.2", TAG] {
        let dir = copy_of(tag, "exe");
        let mut ws = exe_workspace(dir.path(), tag);
        ws.packages[0].exes[0].link.args = Ok(args(&["-L."]));
        ws.packages[0].exes[2].link.interpreter = true;
        let others: [Expect; 2] = [("plain", makes), ("my-tool", makes)];
        let native = run_exes(&ws);
        check(&native, &others);
        let text = why(&native, "plain");
        assert!(text.contains("-L./more"), "{text}");
        let text = why(&native, "my-tool");
        assert!(text.contains("-rdynamic"), "{text}");
        // The executable surely links, also if an object file is not known.
        std::fs::remove_file(build(&dir, "ir/Util/Z.c.o.export")).unwrap();
        let native = run_exes(&ws);
        let other: [Expect; 2] = [("Util.Z", makes), ("my-tool", makes)];
        check(&native, &[others[0], other[0], other[1]]);
        assert_eq!(why(&native, "my-tool"), text);
    }
}

#[test]
fn a_setting_of_the_link_that_zan_does_not_compute_is_unknown() {
    let run = |change: &dyn Fn(&mut Workspace)| {
        let dir = copy_of(TAG, "exe");
        let mut ws = exe_workspace(dir.path(), TAG);
        change(&mut ws);
        run_exes(&ws)
    };
    let own = ("own-name", unknown as fn(&Make) -> bool);
    // The executable, and the executables with a module of the library.
    let native = run(&|ws| ws.packages[0].exes[1].link.other = Some("an extern_lib".into()));
    check(&native, &[own]);
    let native = run(&|ws| ws.packages[0].exes[1].link.args = Err("no settings".into()));
    check(&native, &[own]);
    let native = run(&|ws| ws.packages[0].exes[1].lib.native.other_libs = Some("libs".into()));
    check(&native, &[own]);
    assert_eq!(why(&native, "own-name"), "interp: libs");
    let native = run(&|ws| {
        ws.packages[1].libs[0].native.other_libs = Some("it has `moreLinkLibs`".into());
    });
    check(&native, &[own, ("plain", unknown), ("again", unknown)]);
    assert_eq!(why(&native, "plain"), "Dep: it has `moreLinkLibs`");
    let native = run(&|ws| ws.packages[0].libs[0].native.other_objects = Some("objects".into()));
    check(&native, &[own, ("plain", unknown), ("my-tool", unknown)]);
    // A tag that zan does not know, and no platform.
    let native = run(&|ws| ws.tag = "v4.99.0".to_owned());
    assert!(native.links.iter().all(|l| unknown(&l.make)), "{native:?}");
    let native = run(&|ws| ws.platform_target = None);
    assert!(native.links.iter().all(|l| unknown(&l.make)), "{native:?}");
}

/// A facet that zan does not see can replace the one that links. So a file
/// with a module of a hidden library is unknown, if it is there or not.
#[test]
fn a_file_with_a_module_of_a_hidden_library_is_unknown() {
    for missing in [false, true] {
        let dir = copy_of(TAG, "exe");
        if missing {
            std::fs::remove_file(build(&dir, "bin/plain")).unwrap();
        }
        let mut ws = exe_workspace(dir.path(), TAG);
        let dep = StaticLib {
            package: 1,
            library: 0,
            export: false,
        };
        let wanted = [Link::Exe(0, 0), Link::Exe(0, 2), Link::Static(dep)];
        let makes_of = |ws: &Workspace| {
            let native = trace_native(ws, &trace_workspace(ws), &wanted);
            native.links.into_iter().map(|l| l.make).collect::<Vec<_>>()
        };
        assert_eq!(makes(&makes_of(&ws)[0]), missing);
        // The settings of the library are known, so only `hidden` decides.
        ws.packages[1].libs[0].hidden = Some("a facet".to_owned());
        assert_eq!(
            makes_of(&ws),
            [
                Make::Unknown("Dep: a facet".to_owned()),
                Make::UpToDate,
                Make::Unknown("Dep: a facet".to_owned()),
            ],
            "missing: {missing}"
        );
    }
}

/// Lake makes one object file for the module `Core.Again`, with the
/// settings of the executable or of the library.
#[test]
fn a_module_with_two_settings_is_unknown() {
    let dir = copy_of(TAG, "exe");
    let mut ws = exe_workspace(dir.path(), TAG);
    let text = "import Util.Z\nimport Core.Again\ndef x : Nat := 1\n";
    std::fs::write(dir.path().join("apps/Tool.lean"), text).unwrap();
    ws.packages[0].libs[1].native.leanc_args = Ok(args(&["-O1"]));
    let native = run_exes(&ws);
    assert!(unknown(object(&native, "Core.Again")), "{native:#?}");
    let again = native.links.iter().find(|l| l.file.ends_with("again"));
    assert!(unknown(&again.unwrap().make), "{again:?}");
}

/// Two executables with the same root and the same settings have the same
/// inputs, so one can come from the cache of the other.
#[test]
fn an_executable_with_the_inputs_of_another_may_come_from_the_cache() {
    let dir = copy_of(TAG, "exe");
    let mut ws = exe_workspace(dir.path(), TAG);
    let exes = &mut ws.packages[0].exes;
    exes[2] = exes[0].clone();
    exes[2].link.file_name = "again-plain".to_owned();
    std::fs::remove_file(build(&dir, "bin/plain")).unwrap();
    let links = |ws: &Workspace| -> Vec<Make> {
        let native = run_exes(ws);
        [0, 2].map(|i: usize| native.links[i].make.clone()).to_vec()
    };
    assert!(links(&ws).iter().all(makes));
    let package = &mut ws.packages[0];
    (package.cache_read, package.cache_write) = (true, true);
    // The module `Main` is the root of two executables, so zan does not know
    // the trace of `plain`.
    let now = links(&ws);
    assert!(unknown(&now[0]) && may_make(&now[1]), "{now:?}");
    ws.packages[0].exes[2].link.args = Ok(Vec::new());
    assert!(!may_make(&links(&ws)[1]), "{:?}", links(&ws));
}
