//! Tests of `Workspace::load`.

mod common;

use common::{TestReader, git_entry, manifest, path_entry, temp, write};
use zan_errors::Code;
use zan_imports::Name;
use zan_resolver::ConfigLang;
use zan_workspace::{Error, Node, PackageState, Workspace, find_root};

/// A workspace with each state of a package.
fn workspace(dir: &std::path::Path) {
    write(
        dir,
        "lakefile.toml",
        "name = ws\nrequire a git https://example.com/a\nrequire b path vendor/b\nrequire c scope leanprover\nrequire e git https://example.com/e\n",
    );
    write(dir, "lean-toolchain", "leanprover/lean4:v4.38.0-rc2\n");
    let entries = [
        git_entry("a", None, "lakefile.toml"),
        path_entry("b", "vendor/b", "lakefile"),
        git_entry("c", None, "lakefile"),
        git_entry("d", None, "lakefile"),
    ];
    write(
        dir,
        "lake-manifest.json",
        &manifest(".lake/packages", &entries),
    );
    write(
        dir,
        ".lake/packages/a/lakefile.toml",
        "name = a\nrequire c scope leanprover\n",
    );
    write(dir, "vendor/b/lakefile.lean", "name = b\n");
    write(dir, "vendor/b/lakefile.toml", "name = b\n");
    write(dir, ".lake/packages/c/README.md", "");
    write(dir, ".lake/packages/zzz/lakefile.toml", "name = zzz\n");
    write(dir, ".lake/packages/file", "");
}

#[test]
fn loads_each_state_of_a_package() {
    let (_tmp, dir) = temp();
    workspace(&dir);
    let found = find_root(&dir, None).unwrap();
    let mut reader = TestReader::default();
    let ws = Workspace::load(&found, &mut reader).unwrap();

    assert_eq!(ws.dir, dir);
    assert_eq!(ws.config_file, "lakefile.toml");
    assert_eq!(ws.lang, ConfigLang::Toml);
    assert_eq!(ws.config.name, Name::parse("ws"));
    assert_eq!(
        ws.toolchain.as_deref(),
        Some("leanprover/lean4:v4.38.0-rc2")
    );
    assert_eq!(ws.manifest_file, "lake-manifest.json");
    assert_eq!(ws.manifest.as_ref().unwrap().packages.len(), 4);
    assert_eq!(ws.packages_dir, ".lake/packages");
    assert_eq!(ws.unknown_dirs, ["zzz"]);
    assert_eq!(
        reader.read,
        [
            "./lakefile.toml",
            ".lake/packages/a/lakefile.toml",
            "vendor/b/lakefile.lean"
        ]
    );

    let dirs: Vec<&str> = ws.packages.iter().map(|p| p.rel_dir.as_str()).collect();
    assert_eq!(
        dirs,
        [
            ".lake/packages/a",
            "vendor/b",
            ".lake/packages/c",
            ".lake/packages/d"
        ]
    );
    assert!(matches!(
        &ws.packages[0].state,
        PackageState::Read { file, lang: ConfigLang::Toml, both: false, .. } if file == "lakefile.toml"
    ));
    assert!(matches!(
        &ws.packages[1].state,
        PackageState::Read { file, lang: ConfigLang::Lean, both: true, .. } if file == "lakefile.lean"
    ));
    assert!(matches!(
        &ws.packages[2].state,
        PackageState::NoConfig { file } if file == "lakefile"
    ));
    assert!(matches!(ws.packages[3].state, PackageState::Missing));

    // The graph.
    let to = |node| {
        ws.edges(node)
            .iter()
            .map(|e| (e.require.pretty_name(), e.to))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        to(Node::Root),
        [
            ("a".to_owned(), Some(0)),
            ("b".to_owned(), Some(1)),
            ("c".to_owned(), Some(2)),
            ("e".to_owned(), None)
        ]
    );
    assert_eq!(to(Node::Package(0)), [("c".to_owned(), Some(2))]);
    assert_eq!(to(Node::Package(2)), []);
    assert_eq!(ws.package(&Name::parse("d")), Some(3));

    let root = ws.resolver_root();
    assert_eq!(root.name, Name::parse("ws"));
    assert_eq!(root.config_file, "lakefile.toml");
    assert_eq!(root.requires.len(), 4);
    assert_eq!(root.packages_dir, ".lake/packages");
}

/// Lake does not load a package that no `require` asks for, and none of
/// its dependencies.
#[test]
fn only_the_packages_that_the_root_reaches_are_used() {
    let (_tmp, dir) = temp();
    write(
        &dir,
        "lakefile.toml",
        "name = ws\nrequire c git https://example.com/c\nrequire a git https://example.com/a\n",
    );
    let names = ["a", "left", "b", "right", "c"];
    let entries = names.map(|name| git_entry(name, None, "lakefile.toml"));
    write(
        &dir,
        "lake-manifest.json",
        &manifest(".lake/packages", &entries),
    );
    let requires = [
        ("a", "require b git https://example.com/b\n"),
        // `left` requires itself through its dependency.
        (
            "left",
            "require b git https://example.com/b\nrequire right git https://example.com/right\n",
        ),
        ("b", ""),
        ("right", "require left git https://example.com/left\n"),
        ("c", "require b git https://example.com/b\n"),
    ];
    for (name, requires) in requires {
        write(
            &dir,
            &format!(".lake/packages/{name}/lakefile.toml"),
            &format!("name = {name}\n{requires}"),
        );
    }
    let found = find_root(&dir, None).unwrap();
    let ws = Workspace::load(&found, &mut TestReader::default()).unwrap();
    assert_eq!(ws.packages.len(), 5);
    let used: Vec<&str> = ws.used().iter().map(|p| p.rel_dir.as_str()).collect();
    assert_eq!(
        used,
        [".lake/packages/a", ".lake/packages/b", ".lake/packages/c"]
    );
}

#[test]
fn a_package_whose_lakefile_fails_does_not_stop_the_load() {
    let (_tmp, dir) = temp();
    write(&dir, "lakefile.lean", "name = ws\n");
    let entries = [
        git_entry("a", None, "lakefile.toml"),
        git_entry("c", None, "lakefile.txt"),
    ];
    write(
        &dir,
        "lake-manifest.json",
        &manifest(".lake/packages", &entries),
    );
    write(&dir, ".lake/packages/a/lakefile.toml", "fail\n");
    write(&dir, ".lake/packages/c/lakefile.txt", "name = c\n");
    let found = find_root(&dir, None).unwrap();
    let ws = Workspace::load(&found, &mut TestReader::default()).unwrap();
    let failed: Vec<String> = ws
        .packages
        .iter()
        .map(|p| match &p.state {
            PackageState::Failed { error, .. } => {
                assert_eq!(error.code(), Code::LakefileInvalid);
                error.to_string()
            }
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        failed,
        [
            "test failure",
            "the lakefile `lakefile.txt` has an extension that Lake does not read",
        ]
    );
}

#[test]
fn a_require_with_no_source_and_no_scope_is_z0305() {
    let (_tmp, dir) = temp();
    write(&dir, "lakefile.toml", "name = ws\nrequire mathlib\n");
    let found = find_root(&dir, None).unwrap();
    let err = Workspace::load(&found, &mut TestReader::default()).unwrap_err();
    assert!(matches!(err, Error::Config { .. }), "{err:?}");
    assert_eq!(err.code(), Code::LakefileInvalid);
    let diagnostic = err.to_diagnostic();
    assert!(
        diagnostic.message().ends_with(
            "lakefile.toml: the `require` of `mathlib` has no source and no scope for Reservoir"
        ),
        "{}",
        diagnostic.message()
    );
}

/// Lake skips a `require` of a dependency whose package is already in
/// the workspace (`resolveDepsCore`, Lean v4.32.0 to v4.38.0-rc2), so
/// such a `require` with no source is not an error at load.
#[test]
fn a_dependency_can_require_with_no_source() {
    let (_tmp, dir) = temp();
    write(
        &dir,
        "lakefile.toml",
        "name = ws\nrequire foo git https://example.com/foo\nrequire bar git https://example.com/bar\n",
    );
    let entries = [
        git_entry("foo", None, "lakefile.toml"),
        git_entry("bar", None, "lakefile.toml"),
    ];
    write(
        &dir,
        "lake-manifest.json",
        &manifest(".lake/packages", &entries),
    );
    write(&dir, ".lake/packages/foo/lakefile.toml", "name = foo\n");
    write(
        &dir,
        ".lake/packages/bar/lakefile.toml",
        "name = bar\nrequire foo\nrequire baz scope s\n",
    );
    let found = find_root(&dir, None).unwrap();
    let ws = Workspace::load(&found, &mut TestReader::default()).unwrap();
    let bar = ws.package(&Name::from_strs(["bar"])).unwrap();
    assert!(
        matches!(ws.packages[bar].state, PackageState::Read { .. }),
        "{:?}",
        ws.packages[bar].state
    );
    let edges: Vec<(String, Option<usize>)> = ws
        .edges(Node::Package(bar))
        .iter()
        .map(|e| (e.require.pretty_name(), e.to))
        .collect();
    assert_eq!(
        edges,
        [("foo".to_owned(), Some(0)), ("baz".to_owned(), None)]
    );
}

/// When the root has two `require`s of one name, `lake update` fetches
/// the last one, and the earlier one takes its entry.
#[test]
fn the_last_require_of_a_name_in_the_root_counts() {
    let (_tmp, dir) = temp();
    write(
        &dir,
        "lakefile.toml",
        "name = ws\nrequire foo\nrequire foo git https://example.com/foo\n",
    );
    let found = find_root(&dir, None).unwrap();
    let ws = Workspace::load(&found, &mut TestReader::default()).unwrap();
    assert_eq!(ws.config.requires.len(), 2);

    write(
        &dir,
        "lakefile.toml",
        "name = ws\nrequire foo git https://example.com/foo\nrequire foo\n",
    );
    let err = Workspace::load(&found, &mut TestReader::default()).unwrap_err();
    assert_eq!(err.code(), Code::LakefileInvalid);
}

#[test]
fn no_manifest_and_an_empty_manifest_give_no_packages() {
    let (_tmp, dir) = temp();
    write(&dir, "lakefile.toml", "name = ws\n");
    write(&dir, ".lake/packages/old/x", "");
    let found = find_root(&dir, None).unwrap();
    let ws = Workspace::load(&found, &mut TestReader::default()).unwrap();
    assert!(ws.manifest.is_none());
    assert!(ws.packages.is_empty());
    assert!(ws.toolchain.is_none());
    assert_eq!(ws.unknown_dirs, ["old"]);

    write(&dir, "lake-manifest.json", "");
    let ws = Workspace::load(&found, &mut TestReader::default()).unwrap();
    assert!(ws.manifest.is_none());
}

#[test]
fn a_bad_manifest_is_z0307() {
    let (_tmp, dir) = temp();
    write(&dir, "lakefile.toml", "name = ws\n");
    write(&dir, "lake-manifest.json", "{\"version\": 7");
    let found = find_root(&dir, None).unwrap();
    let err = Workspace::load(&found, &mut TestReader::default()).unwrap_err();
    assert!(matches!(err, Error::Manifest { .. }), "{err:?}");
    assert_eq!(err.code(), Code::ManifestUnreadable);
}

#[test]
fn a_manifest_entry_that_leaves_the_packages_dir_is_z0410() {
    let (_tmp, dir) = temp();
    write(&dir, "lakefile.toml", "name = ws\n");
    let entries = [git_entry("«../../x»", None, "lakefile.toml")];
    write(
        &dir,
        "lake-manifest.json",
        &manifest(".lake/packages", &entries),
    );
    let found = find_root(&dir, None).unwrap();
    let err = Workspace::load(&found, &mut TestReader::default()).unwrap_err();
    assert!(matches!(err, Error::UnsafePath(_)), "{err:?}");
    assert_eq!(err.code(), Code::UnsafePackagePath);

    let entries = [git_entry("a", None, "../../lakefile.toml")];
    write(
        &dir,
        "lake-manifest.json",
        &manifest(".lake/packages", &entries),
    );
    let err = Workspace::load(&found, &mut TestReader::default()).unwrap_err();
    assert_eq!(err.code(), Code::UnsafePackagePath);
}

#[test]
fn the_packages_dir_comes_from_the_root_lakefile() {
    let (_tmp, dir) = temp();
    write(
        &dir,
        "lakefile.toml",
        "name = ws\npackagesDir = deps/./pkgs\n",
    );
    let entries = [git_entry("a", Some("lib"), "lakefile.toml")];
    write(
        &dir,
        "lake-manifest.json",
        &manifest(".lake/packages", &entries),
    );
    write(&dir, "deps/pkgs/a/lib/lakefile.toml", "name = a\n");
    let found = find_root(&dir, None).unwrap();
    let ws = Workspace::load(&found, &mut TestReader::default()).unwrap();
    assert_eq!(ws.packages_dir, "deps/pkgs");
    assert_eq!(ws.packages[0].rel_dir, "deps/pkgs/a/lib");
    assert!(ws.packages[0].config().is_some());
    assert_eq!(ws.unknown_dirs, Vec::<String>::new());
}

#[test]
fn the_package_overrides_give_the_source_that_lake_builds() {
    let (_tmp, dir) = temp();
    workspace(&dir);
    let overrides = [
        path_entry("a", "copies/a", "lakefile.toml"),
        path_entry("more", "copies/more", "lakefile.toml"),
    ];
    write(
        &dir,
        ".lake/package-overrides.json",
        &manifest(".lake/packages", &overrides),
    );
    write(&dir, "copies/a/lakefile.toml", "name = a\n");
    write(&dir, "copies/more/lakefile.toml", "name = more\n");
    let found = find_root(&dir, None).unwrap();
    let ws = Workspace::load(&found, &mut TestReader::default()).unwrap();

    // The manifest is as in the file, for the comparison with `require`.
    let names = |manifest: &zan_manifest::Manifest| -> Vec<String> {
        let entries = manifest.packages.iter();
        entries.map(|entry| entry.name.to_string()).collect()
    };
    assert_eq!(names(ws.manifest.as_ref().unwrap()), ["a", "b", "c", "d"]);
    // No lakefile names `more`, so Lake does not build it.
    assert_eq!(names(ws.built_manifest().unwrap()), ["a", "b", "c", "d"]);
    let dirs: Vec<&str> = ws.packages.iter().map(|p| p.rel_dir.as_str()).collect();
    assert_eq!(
        dirs,
        [
            "copies/a",
            "vendor/b",
            ".lake/packages/c",
            ".lake/packages/d"
        ]
    );
    // The old clone stays, and no package uses it.
    assert_eq!(ws.unknown_dirs, ["a", "zzz"]);
}

#[test]
fn a_bad_file_of_package_overrides_is_z0307() {
    let (_tmp, dir) = temp();
    workspace(&dir);
    let found = find_root(&dir, None).unwrap();
    for text in ["", "{}", "{\"version\": 7"] {
        write(&dir, ".lake/package-overrides.json", text);
        let err = Workspace::load(&found, &mut TestReader::default()).unwrap_err();
        assert_eq!(err.code(), Code::ManifestUnreadable, "{text}");
        assert!(err.to_string().contains("package-overrides"), "{err}");
    }
}
