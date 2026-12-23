//! Compute the traces of the fixture workspace from its files and compare
//! them with the traces that Lake wrote.
//!
//! The fixtures are those of `tests/module_traces.rs`. The `.trace` files
//! are next to the sources, so the library directory of each package is
//! its source directory.

use std::path::{Path, PathBuf};

use zan_imports::Name;
use zan_trace::{
    Class, Glob, LeanOptions, Library, OptionValue, Package, Report, Toolchain, Unknown, Workspace,
    trace_workspace,
};

const TAGS: [&str; 4] = ["v4.32.0", "v4.36.0", "v4.37.0", "v4.38.0-rc2"];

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
        unknown: None,
    }
}

fn package(dir: &Path, name: &str, libs: Vec<Library>) -> Package {
    Package {
        name: Name::parse(name),
        id: Some(name.to_owned()),
        lib_dir: dir.to_path_buf(),
        libs,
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
    }
}

fn class_of<'a>(reports: &'a [Report], module: &str) -> &'a Class {
    let name = Name::parse(module);
    &reports
        .iter()
        .find(|r| r.module == name)
        .unwrap_or_else(|| panic!("no report for {module}"))
        .class
}

#[test]
fn the_fixture_workspace_is_the_same_as_its_traces() {
    for tag in TAGS {
        let reports = trace_workspace(&workspace(&fixture(tag), tag));
        assert_eq!(reports.len(), 15, "{tag}: {reports:#?}");
        for r in &reports {
            let at = format!("{tag} {}", r.module);
            match r.module.to_string().as_str() {
                "UsePre" => assert!(
                    matches!(r.class, Class::Unknown(Unknown::NativeLibs(_))),
                    "{at}: {:?}",
                    r.class
                ),
                "Lf" | "Lg" => assert_eq!(r.class, Class::Recorded(None), "{at}"),
                _ => assert_eq!(r.class, Class::SameTree, "{at}"),
            }
        }
    }
}

#[test]
fn an_untested_tag_gives_unknown() {
    let reports = trace_workspace(&Workspace {
        tag: "v4.37.1".to_owned(),
        ..workspace(&fixture("v4.37.0"), "v4.37.0")
    });
    for r in &reports {
        assert!(
            matches!(&r.class, Class::Unknown(Unknown::UntestedLake(t)) if t == "v4.37.1"),
            "{}: {:?}",
            r.module,
            r.class
        );
    }
}

/// Copy the fixtures of a tag to a new directory.
fn copy(tag: &str) -> tempfile::TempDir {
    fn walk(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                walk(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).unwrap();
            }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    walk(&fixture(tag), dir.path());
    dir
}

#[test]
fn a_changed_source_differs_and_its_importers_are_unknown() {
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
        Class::Unknown(Unknown::Import(why)) if why == "Pmod.A differs from its trace"
    ));
    assert_eq!(class_of(&reports, "Plain"), &Class::NoTrace);
    assert!(matches!(
        class_of(&reports, "Plat"),
        Class::Unknown(Unknown::Trace(_))
    ));
    assert_eq!(class_of(&reports, "Dep"), &Class::SameTree);
    assert_eq!(class_of(&reports, "Pre"), &Class::SameTree);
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
