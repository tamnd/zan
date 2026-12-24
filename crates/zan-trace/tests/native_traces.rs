//! Compute the traces of the object files and the static libraries of a
//! real build and compare them with the traces that Lake wrote.
//!
//! The project is `tests/fixtures/lake/<tag>/link`, and its folder `build`
//! is the `.lake/build` of a Linux runner after `lake build Link Exp Dbg`.
//! It has the `.trace` and the `.hash` files, and each test writes a file
//! for each `.hash` file.

use std::path::{Path, PathBuf};

use zan_imports::Name;
use zan_trace::{
    Action, Epoch, Glob, LeanOptions, Library, Make, Native, NativeReports, OptionValue, Package,
    Report, StaticLib, Toolchain, Workspace, trace_native, trace_workspace,
};

const TAG: &str = "v4.36.0";

fn fixture(tag: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/lake")
        .join(tag)
}

/// A copy of the project of a tag, with a file for each `.hash` file.
fn copy(tag: &str) -> tempfile::TempDir {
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
    walk(&fixture(tag).join("link"), dir.path());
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
    let build = root.join("build");
    let githash = std::fs::read_to_string(fixture(tag).join("lean-githash.txt")).unwrap();
    let version = tag.strip_prefix('v').unwrap();
    // `buildType = "debug"` sets an option of Lean too.
    let mut dbg = lib(root, "Dbg", "link_Dbg", &["Dbg"], &debug);
    dbg.options
        .insert(Name::parse("debugAssertions"), OptionValue::Bool(true));
    Workspace {
        packages: vec![Package {
            name: Name::parse("link"),
            id: Some("link".to_owned()),
            lib_dir: build.join("lib/lean"),
            ir_dir: build.join("ir"),
            native_dir: build.join("lib"),
            cache_read: false,
            cache_write: false,
            libs: vec![
                lib(root, "Link", "link_Link", &["Link"], &link),
                lib(root, "Exp", "own_name", &globs, &release),
                dbg,
            ],
            exes: Vec::new(),
            extern_libs: false,
        }],
        tag: tag.to_owned(),
        toolchain: Toolchain {
            version_core: version.split('-').next().unwrap().to_owned(),
            githash: githash.trim().to_owned(),
        },
        platform_target: Some("x86_64-unknown-linux-gnu".to_owned()),
        lake_cache: root.join("cache"),
        targets: None,
    }
}

const fn wanted(library: usize, export: bool) -> StaticLib {
    StaticLib {
        package: 0,
        library,
        export,
    }
}

/// The four libraries of the build: `Link:static`, `Exp:static.export`,
/// `Dbg:static` and `Dbg:static.export`.
const WANTED: [StaticLib; 4] = [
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

/// The name of an object file or a library, and a check of its answer.
type Expect = (&'static str, fn(&Make) -> bool);

/// Each object file and each library is up to date, but for these.
fn check(native: &NativeReports, others: &[Expect]) {
    let objects = native
        .objects
        .iter()
        .map(|o| (o.module.to_string(), &o.make));
    let libs = native.libs.iter().map(|l| {
        let name = l.file.file_name().unwrap().to_str().unwrap();
        (name.to_owned(), &l.make)
    });
    let mut left = others.len();
    for (name, make) in objects.chain(libs) {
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
        assert_eq!(native.libs.len(), 4, "{tag}");
        for o in &native.objects {
            assert!(o.export, "{tag} {}", o.module);
            assert_eq!(o.make, Make::UpToDate, "{tag} {}", o.module);
        }
        for l in &native.libs {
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
    let libs: Vec<bool> = native.libs.iter().map(|l| makes(&l.make)).collect();
    assert_eq!(libs, [true, false, false, false], "{:?}", native.libs);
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
    assert!(native.objects.is_empty() && native.libs.is_empty());
}
