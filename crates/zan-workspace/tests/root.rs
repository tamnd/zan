//! Tests of `find_root` (spec 8.1.1).

mod common;

use common::{git_entry, manifest, path_entry, temp, write};
use zan_errors::Code;
use zan_resolver::ConfigLang;
use zan_workspace::{Dependency, Error, Note, find_root};

#[test]
fn finds_the_root_from_a_subdirectory() {
    let (_tmp, dir) = temp();
    write(&dir, "ws/lakefile.toml", "name = ws\n");
    write(&dir, "ws/A/B/C.lean", "");
    let found = find_root(&dir.join("ws/A/B"), None).unwrap();
    assert_eq!(found.dir, dir.join("ws"));
    assert_eq!(found.lang, ConfigLang::Toml);
    assert_eq!(found.config_file(), "lakefile.toml");
    assert!(!found.both);
    assert_eq!(found.dependency, None);
    assert_eq!(found.notes(), []);
}

#[test]
fn the_nearest_lakefile_wins() {
    let (_tmp, dir) = temp();
    write(&dir, "ws/lakefile.toml", "name = ws\n");
    write(&dir, "ws/inner/lakefile.lean", "name = inner\n");
    let found = find_root(&dir.join("ws/inner"), None).unwrap();
    assert_eq!(found.dir, dir.join("ws/inner"));
    assert_eq!(found.lang, ConfigLang::Lean);
}

#[test]
fn lakefile_lean_wins_over_lakefile_toml() {
    let (_tmp, dir) = temp();
    write(&dir, "lakefile.toml", "name = ws\n");
    write(&dir, "lakefile.lean", "name = ws\n");
    let found = find_root(&dir, None).unwrap();
    assert_eq!(found.lang, ConfigLang::Lean);
    assert!(found.both);
    assert_eq!(found.notes(), [Note::BothLakefiles]);
    assert_eq!(
        found.notes()[0].to_string(),
        "both lakefile.lean and lakefile.toml exist; using lakefile.lean (as Lake does)"
    );
}

#[test]
fn a_directory_named_like_a_lakefile_does_not_count() {
    let (_tmp, dir) = temp();
    write(&dir, "ws/lakefile.toml", "name = ws\n");
    write(&dir, "ws/sub/lakefile.lean/x", "");
    let found = find_root(&dir.join("ws/sub"), None).unwrap();
    assert_eq!(found.dir, dir.join("ws"));
}

#[test]
fn the_project_option_does_no_search() {
    let (_tmp, dir) = temp();
    write(&dir, "ws/lakefile.toml", "name = ws\n");
    write(&dir, "other/lakefile.lean", "name = other\n");
    let found = find_root(&dir.join("ws"), Some(&dir.join("other"))).unwrap();
    assert_eq!(found.dir, dir.join("other"));
    assert_eq!(found.lang, ConfigLang::Lean);

    // A project directory with no lakefile is an error, also when a parent
    // has one.
    write(&dir, "ws/sub/x", "");
    let err = find_root(&dir, Some(&dir.join("ws/sub"))).unwrap_err();
    assert!(matches!(err, Error::NotAProject { .. }), "{err:?}");
    assert_eq!(err.code(), Code::NoProject);

    let err = find_root(&dir, Some(&dir.join("missing"))).unwrap_err();
    assert!(matches!(err, Error::Io { .. }), "{err:?}");
}

#[test]
fn no_lakefile_is_z0304() {
    let (_tmp, dir) = temp();
    write(&dir, "a/b/x", "");
    let err = find_root(&dir.join("a/b"), None).unwrap_err();
    assert!(matches!(err, Error::NoProject { .. }), "{err:?}");
    assert_eq!(err.code(), Code::NoProject);
    assert!(
        err.to_string()
            .starts_with("no lakefile.lean or lakefile.toml in "),
        "{err}"
    );
    assert_eq!(err.to_diagnostic().code(), Code::NoProject);
}

#[test]
fn a_dependency_belongs_to_its_workspace() {
    let (_tmp, dir) = temp();
    let entries = [
        git_entry("batteries", None, "lakefile.toml"),
        git_entry("mono", Some("lib"), "lakefile.lean"),
    ];
    write(&dir, "ws/lakefile.lean", "name = ws\n");
    write(
        &dir,
        "ws/lake-manifest.json",
        &manifest(".lake/packages", &entries),
    );
    write(
        &dir,
        "ws/.lake/packages/batteries/lakefile.toml",
        "name = batteries\n",
    );
    write(&dir, "ws/.lake/packages/batteries/Batteries/Data.lean", "");

    let found = find_root(&dir.join("ws/.lake/packages/batteries/Batteries"), None).unwrap();
    assert_eq!(found.dir, dir.join("ws"));
    assert_eq!(found.lang, ConfigLang::Lean);
    assert_eq!(
        found.dependency,
        Some(Dependency {
            name: "batteries".to_owned(),
            rel_dir: ".lake/packages/batteries".to_owned(),
        })
    );
    let note = found.notes()[0].to_string();
    assert_eq!(
        note,
        format!(
            ".lake/packages/batteries belongs to the workspace at {}; using it (pass --project to override)",
            dir.join("ws").display()
        )
    );

    // A package in `subDir`, in a repository with its own lakefile at the
    // top.
    write(&dir, "ws/.lake/packages/mono/lakefile.toml", "name = top\n");
    write(
        &dir,
        "ws/.lake/packages/mono/lib/lakefile.lean",
        "name = mono\n",
    );
    let found = find_root(&dir.join("ws/.lake/packages/mono/lib"), None).unwrap();
    assert_eq!(found.dir, dir.join("ws"));
    assert_eq!(found.dependency.unwrap().rel_dir, ".lake/packages/mono/lib");
    // The top of that repository is not a package of the workspace.
    let found = find_root(&dir.join("ws/.lake/packages/mono"), None).unwrap();
    assert_eq!(found.dir, dir.join("ws/.lake/packages/mono"));
    assert_eq!(found.dependency, None);
}

#[test]
fn a_package_that_the_manifest_does_not_list_is_its_own_root() {
    let (_tmp, dir) = temp();
    let entries = [git_entry("batteries", None, "lakefile.toml")];
    write(&dir, "ws/lakefile.toml", "name = ws\n");
    write(
        &dir,
        "ws/lake-manifest.json",
        &manifest(".lake/packages", &entries),
    );
    write(&dir, "ws/.lake/packages/old/lakefile.toml", "name = old\n");
    let found = find_root(&dir.join("ws/.lake/packages/old"), None).unwrap();
    assert_eq!(found.dir, dir.join("ws/.lake/packages/old"));
    assert_eq!(found.dependency, None);

    // A broken manifest changes nothing.
    write(&dir, "ws/lake-manifest.json", "{");
    let found = find_root(&dir.join("ws/.lake/packages/old"), None).unwrap();
    assert_eq!(found.dir, dir.join("ws/.lake/packages/old"));
}

#[test]
fn the_packages_dir_comes_from_the_manifest() {
    let (_tmp, dir) = temp();
    let entries = [git_entry("batteries", None, "lakefile.toml")];
    write(&dir, "ws/lakefile.toml", "name = ws\n");
    write(&dir, "ws/lake-manifest.json", &manifest("deps", &entries));
    write(
        &dir,
        "ws/deps/batteries/lakefile.toml",
        "name = batteries\n",
    );
    let found = find_root(&dir.join("ws/deps/batteries"), None).unwrap();
    assert_eq!(found.dir, dir.join("ws"));
    assert_eq!(found.dependency.unwrap().rel_dir, "deps/batteries");
}

#[test]
fn a_path_dependency_in_place_is_its_own_root() {
    // The spec checks the packages directory only. A path dependency in
    // the workspace is a package that builds alone.
    let (_tmp, dir) = temp();
    let entries = [path_entry("foo", "vendor/foo", "lakefile")];
    write(&dir, "ws/lakefile.toml", "name = ws\n");
    write(
        &dir,
        "ws/lake-manifest.json",
        &manifest(".lake/packages", &entries),
    );
    write(&dir, "ws/vendor/foo/lakefile.toml", "name = foo\n");
    let found = find_root(&dir.join("ws/vendor/foo"), None).unwrap();
    assert_eq!(found.dir, dir.join("ws/vendor/foo"));
}
