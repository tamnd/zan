//! Tests of `Lakefiles`, the reader of `lakefile.toml` through
//! `zan-lakefile`.

mod common;

use common::{git_entry, manifest, temp, write};
use zan_errors::Code;
use zan_imports::Name;
use zan_resolver::{InputVer, RequireSource};
use zan_workspace::{Error, Lakefiles, PackageState, ReadError, Workspace, find_root};

const ROOT: &str = r#"name = "ws"
packagesDir = "deps"

[[require]]
name = "batteries"
git = "https://example.com/batteries"
rev = "main"
subDir = "lib"

[[require]]
name = "local"
path = "vendor/local"

[[require]]
name = "mathlib"
scope = "leanprover-community"
version = "^1.2"
"#;

#[test]
fn a_workspace_of_toml_lakefiles() {
    let (_tmp, dir) = temp();
    write(&dir, "lakefile.toml", ROOT);
    write(&dir, "lean-toolchain", "leanprover/lean4:v4.36.0\n");
    let entries = [
        git_entry("batteries", Some("lib"), "lakefile.toml"),
        git_entry("aesop", None, "lakefile"),
    ];
    write(&dir, "lake-manifest.json", &manifest("deps", &entries));
    write(
        &dir,
        "deps/batteries/lib/lakefile.toml",
        "name = \"batteries\"\nversion = \"1.0.0\"\nrevision = \"x\"\n",
    );
    write(&dir, "deps/aesop/lakefile.lean", "import Lake\n");

    let found = find_root(&dir, None).unwrap();
    let mut reader = Lakefiles::new(Some("leanprover/lean4:v4.36.0"));
    let ws = Workspace::load(&found, &mut reader).unwrap();

    assert_eq!(ws.config.name, Name::from_strs(["ws"]));
    assert_eq!(ws.packages_dir, "deps");
    assert!(!ws.config.fixed_toolchain);
    let requires = &ws.config.requires;
    assert_eq!(requires.len(), 3);
    assert_eq!(requires[0].version, InputVer::Git("main".to_owned()));
    assert_eq!(
        requires[0].source,
        Some(RequireSource::Git {
            url: "https://example.com/batteries".to_owned(),
            rev: Some("main".to_owned()),
            sub_dir: Some("lib".to_owned()),
        })
    );
    assert_eq!(
        requires[1].source,
        Some(RequireSource::Path {
            dir: "vendor/local".to_owned(),
            copy: false,
        })
    );
    assert_eq!(requires[2].scope, "leanprover-community");
    assert!(matches!(&requires[2].version, InputVer::Ver(r) if r.to_string() == "^1.2"));
    assert_eq!(requires[2].source, None);

    // The lakefile of a dependency, with a key that Lake does not read.
    let batteries = &ws.packages[0];
    assert_eq!(batteries.rel_dir, "deps/batteries/lib");
    assert_eq!(
        batteries.config().map(|c| &c.name),
        Some(&Name::from_strs(["batteries"]))
    );
    let warnings = reader.warnings();
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0].code(), Code::UnknownKey);
    assert_eq!(
        warnings[0].message(),
        "Lake ignores the key `revision` at the top level"
    );
    // The path is the one of `ConfigAt::path`, with `/` in the package
    // directory also on Windows.
    let path = dir.join("deps/batteries/lib").join("lakefile.toml");
    assert_eq!(warnings[0].details(), [format!("{}:3:0", path.display())]);

    // With no probe, a `lakefile.lean` cannot be read.
    match &ws.packages[1].state {
        PackageState::Failed { file, error } => {
            assert_eq!(file, "lakefile.lean");
            assert!(matches!(error, ReadError::Unsupported { .. }), "{error}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(reader.messages(), []);
}

#[test]
fn an_error_of_lake_in_the_root_lakefile() {
    let (_tmp, dir) = temp();
    write(&dir, "lakefile.toml", "name = \"ws\"\nsrcDir = 1\n");
    let found = find_root(&dir, None).unwrap();
    let err = Workspace::load(&found, &mut Lakefiles::new(None)).unwrap_err();
    assert_eq!(err.code(), Code::LakefileInvalid);
    let path = dir.join("lakefile.toml");
    assert_eq!(
        err.to_string(),
        format!("{}:2:9: expected string", path.display())
    );
    let diagnostic = err.to_diagnostic();
    assert_eq!(
        diagnostic.message(),
        format!("Lake cannot load `{}`: 1 error", path.display())
    );

    write(&dir, "lakefile.toml", "name = \"ws\"\n[[require]\n");
    let err = Workspace::load(&found, &mut Lakefiles::new(None)).unwrap_err();
    assert!(matches!(
        &err,
        Error::Config {
            source: ReadError::Lakefile(_),
            ..
        }
    ));
    assert_eq!(
        err.to_diagnostic().message(),
        format!("`{}` is not valid TOML", path.display())
    );
}

#[test]
fn a_require_with_no_source_and_no_scope() {
    let (_tmp, dir) = temp();
    write(
        &dir,
        "lakefile.toml",
        "name = \"ws\"\n\n[[require]]\nname = \"mathlib\"\n",
    );
    let found = find_root(&dir, None).unwrap();
    let err = Workspace::load(&found, &mut Lakefiles::new(None)).unwrap_err();
    assert_eq!(err.code(), Code::LakefileInvalid);
    assert!(
        err.to_string().ends_with(
            "lakefile.toml: the `require` of `mathlib` has no source and no scope for Reservoir"
        ),
        "{err}"
    );
}

#[test]
fn the_rules_of_the_lake_of_the_toolchain() {
    let (_tmp, dir) = temp();
    let text = r#"name = "ws"

[[require]]
name = "a"
scope = "s"
rev = "main"

[[require]]
name = "b"
git = "https://example.com/b"
version = "1.0.0"

[[require]]
name = "c"
scope = "s"
version = "git#v1"
"#;
    write(&dir, "lakefile.toml", text);
    let found = find_root(&dir, None).unwrap();

    // Lake v4.20 keeps the version as text, and ignores it for a package
    // with a source.
    let ws = Workspace::load(
        &found,
        &mut Lakefiles::new(Some("leanprover/lean4:v4.20.0")),
    )
    .unwrap();
    let versions: Vec<_> = ws.config.requires.iter().map(|r| &r.version).collect();
    assert_eq!(
        versions,
        [
            &InputVer::Git("main".to_owned()),
            &InputVer::None,
            &InputVer::Git("v1".to_owned()),
        ]
    );

    // Lake v4.20 supports no other text for a package from Reservoir,
    // also not a range, but fails only when it fetches the package. So
    // the load keeps the text, also in the lakefile of a dependency.
    write(
        &dir,
        "lakefile.toml",
        "name = \"ws\"\n\n[[require]]\nname = \"a\"\nscope = \"s\"\nversion = \"^1.0\"\n",
    );
    let ws = Workspace::load(
        &found,
        &mut Lakefiles::new(Some("leanprover/lean4:v4.20.0")),
    )
    .unwrap();
    assert_eq!(
        ws.config.requires[0].version,
        InputVer::Unsupported("^1.0".to_owned())
    );

    // The Lake of Lean v4.7.0 does not read `lakefile.toml`.
    let err =
        Workspace::load(&found, &mut Lakefiles::new(Some("leanprover/lean4:v4.7.0"))).unwrap_err();
    assert!(matches!(
        &err,
        Error::Config {
            source: ReadError::OldLake { .. },
            ..
        }
    ));
    assert!(
        err.to_string().ends_with(
            "the Lake of leanprover/lean4:v4.7.0 is older than v4.8.0 and does not read lakefile.toml"
        ),
        "{err}"
    );
}

#[test]
fn package_fields() {
    let (_tmp, dir) = temp();
    write(
        &dir,
        "lakefile.toml",
        "name = \"ws\"\nfixedToolchain = true\n",
    );
    let found = find_root(&dir, None).unwrap();
    let ws = Workspace::load(&found, &mut Lakefiles::new(None)).unwrap();
    assert!(ws.config.fixed_toolchain);
    assert_eq!(ws.packages_dir, ".lake/packages");
}
