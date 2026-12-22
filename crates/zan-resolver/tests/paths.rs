//! The resolver refuses paths that leave their directory.
//!
//! Lake accepts these paths. zan refuses them on purpose (see the crate
//! docs). The source here is a small table: one Git remote with one
//! commit, and the files of the workspace.

use std::collections::BTreeMap;

use zan_errors::Code;
use zan_imports::Name;
use zan_reservoir::{GitSource, Package, Version};
use zan_resolver::{
    ConfigLang, Error, Input, InputVer, Location, Outcome, PathKind, Ref, Refs, Require,
    RequireSource, Root, Source, SourceError, Step, UpdateEpoch, resolve,
};

const URL: &str = "https://example.com/dep";
const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

/// The files of the commit of the remote.
const COMMIT_FILES: &[&str] = &["lakefile.toml", "sub/lakefile.toml"];

#[derive(Debug, Clone, Default)]
struct Table {
    /// The files of the workspace.
    files: Vec<String>,
    /// The Reservoir package for every name.
    reservoir: Option<Package>,
}

fn has(files: &[impl AsRef<str>], path: &str) -> bool {
    path == "."
        || files.iter().any(|f| {
            let f = f.as_ref();
            f == path || f.starts_with(&format!("{path}/"))
        })
}

impl Source for Table {
    fn refs(&mut self, _url: &str) -> Result<Refs, SourceError> {
        Ok(Refs {
            head: Some("refs/heads/master".to_owned()),
            refs: vec![Ref {
                name: "refs/heads/master".to_owned(),
                oid: COMMIT.to_owned(),
                peeled: None,
            }],
        })
    }

    fn commit(&mut self, _url: &str, oid: &str) -> Result<Option<String>, SourceError> {
        Ok((oid == COMMIT).then(|| oid.to_owned()))
    }

    fn read(&mut self, at: &Location) -> Result<Option<Vec<u8>>, SourceError> {
        let found = match at {
            Location::Workspace(path) => self.files.iter().any(|f| f == path),
            Location::Git { path, .. } => COMMIT_FILES.contains(&path.as_str()),
        };
        Ok(found.then(Vec::new))
    }

    fn exists(&mut self, at: &Location) -> Result<bool, SourceError> {
        Ok(match at {
            Location::Workspace(path) => has(&self.files, path),
            Location::Git { path, .. } => has(COMMIT_FILES, path),
        })
    }

    fn requires(
        &mut self,
        _name: &Name,
        _at: &Location,
        _lang: ConfigLang,
    ) -> Result<Vec<Require>, SourceError> {
        Ok(Vec::new())
    }

    fn reservoir_package(
        &mut self,
        _scope: &str,
        _name: &str,
    ) -> Result<Option<Package>, SourceError> {
        Ok(self.reservoir.clone())
    }

    fn reservoir_versions(
        &mut self,
        _scope: &str,
        _name: &str,
    ) -> Result<Vec<Version>, SourceError> {
        Ok(Vec::new())
    }
}

fn require(name: &str, source: Option<RequireSource>) -> Require {
    Require {
        name: Name::from_strs([name]),
        scope: String::new(),
        version: InputVer::None,
        source,
    }
}

fn git(sub_dir: Option<&str>) -> RequireSource {
    RequireSource::Git {
        url: URL.to_owned(),
        rev: None,
        sub_dir: sub_dir.map(str::to_owned),
    }
}

fn input(requires: Vec<Require>) -> Input {
    let mut root = Root::new(Name::from_strs(["root"]));
    "lakefile.toml".clone_into(&mut root.config_file);
    root.requires = requires;
    Input {
        root,
        to_update: Vec::new(),
        keep_pins: false,
        update_toolchain: false,
        url_map: BTreeMap::new(),
        clones: BTreeMap::new(),
    }
}

fn run(input: &Input, table: &Table) -> Result<Vec<Step>, Error> {
    run_at(UpdateEpoch::LATEST, input, table)
}

fn run_at(epoch: UpdateEpoch, input: &Input, table: &Table) -> Result<Vec<Step>, Error> {
    let mut table = table.clone();
    table.files.push("lakefile.toml".to_owned());
    let mut events = Vec::new();
    match resolve(input, epoch, &mut table, &mut events)? {
        Outcome::Done(resolution) => Ok(resolution.steps),
        Outcome::Restart { .. } => panic!("no restart without a toolchain update"),
    }
}

fn unsafe_path(result: Result<Vec<Step>, Error>) -> (PathKind, String) {
    match result {
        Err(e @ Error::UnsafePath { .. }) => {
            assert_eq!(e.code(), Code::UnsafePackagePath);
            assert_eq!(e.to_diagnostic().code(), Code::UnsafePackagePath);
            let Error::UnsafePath { kind, .. } = &e else {
                unreachable!()
            };
            (*kind, e.to_string())
        }
        other => panic!("expected an unsafe path, got {other:?}"),
    }
}

#[test]
fn names_that_leave_the_packages_directory_are_refused() {
    for name in [
        "../../x",
        "..",
        "a/..",
        ".",
        "/etc",
        "..\\..\\x",
        "C:\\x",
        "a\\b",
    ] {
        // Lake before v4.35 clones in another way, to the same place.
        for epoch in [UpdateEpoch::V4_32, UpdateEpoch::LATEST] {
            let result = run_at(
                epoch,
                &input(vec![require(name, Some(git(None)))]),
                &Table::default(),
            );
            let (kind, _) = unsafe_path(result);
            assert_eq!(kind, PathKind::Clone, "{name}");
        }
    }
    let result = run(
        &input(vec![require("../../x", Some(git(None)))]),
        &Table::default(),
    );
    assert_eq!(
        unsafe_path(result).1,
        "../../x: package directory `.lake/packages/../../x` is not inside `.lake/packages`"
    );
}

#[test]
fn names_with_a_slash_that_stay_inside_work() {
    for (name, dir) in [
        ("a/b", ".lake/packages/a/b"),
        ("a/../b", ".lake/packages/b"),
        ("..x", ".lake/packages/..x"),
    ] {
        let steps = run(
            &input(vec![require(name, Some(git(None)))]),
            &Table::default(),
        )
        .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(
            steps,
            [Step::Checkout {
                dir: dir.to_owned(),
                url: URL.to_owned(),
                commit: COMMIT.to_owned(),
            }]
        );
    }
}

/// Names that stay inside but mean another thing on Windows, or reach the
/// Git directory of another package.
#[test]
fn names_that_are_not_plain_are_refused() {
    let copy = Some(RequireSource::Path {
        dir: "dep".to_owned(),
        copy: true,
    });
    let table = Table {
        files: vec!["dep/lakefile.toml".to_owned()],
        reservoir: None,
    };
    for name in [
        ".. ",
        ".. .",
        "a.",
        "a/b ",
        "ab:c",
        "a\0b",
        "a\u{1b}[2J",
        "a<b",
        "a?b",
        "a*b",
        "a|b",
        "a\"b",
        "con",
        "Nul.lean",
        "com1",
        "LPT9.txt",
        "a/.git/hooks",
        "a/.GIT",
        "a/git~1/hooks",
    ] {
        let (kind, _) = unsafe_path(run(
            &input(vec![require(name, Some(git(None)))]),
            &Table::default(),
        ));
        assert_eq!(kind, PathKind::Clone, "{name:?}");
        let (kind, _) = unsafe_path(run(&input(vec![require(name, copy.clone())]), &table));
        assert_eq!(kind, PathKind::Copy, "{name:?}");
    }
    let message = |name: &str| {
        unsafe_path(run(
            &input(vec![require(name, Some(git(None)))]),
            &Table::default(),
        ))
        .1
    };
    assert_eq!(
        message("con"),
        "con: package directory `.lake/packages/con`: the part `con` is a device name on Windows"
    );
    assert_eq!(
        message("a/.git/hooks"),
        "a/.git/hooks: package directory `.lake/packages/a/.git/hooks`: the part `.git` \
         can name the Git directory of a package"
    );
    assert_eq!(
        message(".. "),
        ".. : package directory `.lake/packages/.. `: the part `.. ` ends with a space"
    );
    // A control character in the message cannot change the terminal.
    assert_eq!(
        message("a\u{1b}[2J"),
        "a\\u{1b}[2J: package directory `.lake/packages/a\\u{1b}[2J`: the part \
         `a\\u{1b}[2J` has the control character U+001B"
    );
    // These names are plain on every host.
    for name in ["console", ".github", "a.b", "a b", "COM10"] {
        run(
            &input(vec![require(name, Some(git(None)))]),
            &Table::default(),
        )
        .unwrap_or_else(|e| panic!("{name}: {e}"));
    }
}

#[test]
fn copies_stay_in_the_packages_directory() {
    let copy = Some(RequireSource::Path {
        dir: "dep".to_owned(),
        copy: true,
    });
    let table = Table {
        files: vec!["dep/lakefile.toml".to_owned()],
        reservoir: None,
    };
    let (kind, _) = unsafe_path(run(&input(vec![require("../x", copy.clone())]), &table));
    assert_eq!(kind, PathKind::Copy);

    let table = Table {
        files: vec!["dep/lakefile.toml".to_owned()],
        reservoir: None,
    };
    let steps = run(&input(vec![require("x", copy)]), &table).expect("a safe copy");
    assert_eq!(
        steps,
        [Step::Copy {
            from: "dep".to_owned(),
            to: ".lake/packages/x".to_owned(),
        }]
    );
}

#[test]
fn path_dependencies_outside_the_workspace_still_work() {
    // Lake reads a path dependency where it is. The resolver changes
    // nothing there, so it does not refuse it.
    let table = Table {
        files: vec!["../shared/lakefile.toml".to_owned()],
        reservoir: None,
    };
    let source = Some(RequireSource::Path {
        dir: "../shared".to_owned(),
        copy: false,
    });
    let steps = run(&input(vec![require("shared", source)]), &table).expect("a path dep");
    assert_eq!(steps, []);
}

#[test]
fn sub_dirs_stay_in_the_clone() {
    for sub in [
        "../x",
        "../../x",
        "/x",
        "a\\..\\..\\x",
        "C:\\x",
        "sub.",
        "sub ",
        "aux",
        "a:b",
    ] {
        let result = run(
            &input(vec![require("a", Some(git(Some(sub))))]),
            &Table::default(),
        );
        assert_eq!(unsafe_path(result).0, PathKind::SubDir, "{sub}");
    }
    for sub in ["sub", "./sub", "x/../sub"] {
        run(
            &input(vec![require("a", Some(git(Some(sub))))]),
            &Table::default(),
        )
        .unwrap_or_else(|e| panic!("{sub}: {e}"));
    }
}

#[test]
fn reservoir_names_stay_in_the_packages_directory() {
    let package = |name: &str| Package {
        name: name.to_owned(),
        full_name: format!("s/{name}"),
        git: Some(GitSource {
            url: URL.to_owned(),
            github_url: None,
            default_branch: Some("master".to_owned()),
            sub_dir: None,
        }),
    };
    let mut dep = require("a", None);
    dep.scope = "s".to_owned();
    let table = Table {
        files: Vec::new(),
        reservoir: Some(package("../a")),
    };
    let (kind, _) = unsafe_path(run(&input(vec![dep.clone()]), &table));
    assert_eq!(kind, PathKind::Clone);

    let table = Table {
        files: Vec::new(),
        reservoir: Some(package("a")),
    };
    run(&input(vec![dep]), &table).expect("a safe Reservoir name");
}

/// A manifest with one Git entry `a`, and a `packagesDir`.
fn manifest(packages_dir: &str, config_file: &str, manifest_file: &str) -> String {
    let json = |text: &str| text.replace('\\', "\\\\");
    let (config_file, manifest_file) = (json(config_file), json(manifest_file));
    format!(
        r#"{{"version": "1.1.0",
 "packagesDir": "{packages_dir}",
 "packages":
 [{{"url": "{URL}",
   "type": "git",
   "subDir": null,
   "scope": "",
   "rev": "{COMMIT}",
   "name": "a",
   "manifestFile": "{manifest_file}",
   "inputRev": "master",
   "inherited": false,
   "configFile": "{config_file}"}}],
 "name": "root",
 "lakeDir": ".lake"}}
"#
    )
}

/// Run with the manifest, and update only `b`, so that the entry of `a`
/// is used as it is.
fn run_with_manifest(text: &str, extra: &[&str]) -> Result<Vec<Step>, Error> {
    let mut input = input(vec![
        require("a", Some(git(None))),
        require("b", Some(git(None))),
    ]);
    input.to_update = vec![Name::from_strs(["b"])];
    let mut table = Table::default();
    table.files.push("lakefile.toml".to_owned());
    table.files.push("lake-manifest.json".to_owned());
    table.files.extend(extra.iter().map(|f| (*f).to_owned()));
    let mut source = WithManifest { table, text };
    let mut events = Vec::new();
    match resolve(&input, UpdateEpoch::LATEST, &mut source, &mut events)? {
        Outcome::Done(resolution) => Ok(resolution.steps),
        Outcome::Restart { .. } => panic!("no restart without a toolchain update"),
    }
}

/// A table that gives `text` for the manifest of the root.
struct WithManifest<'a> {
    table: Table,
    text: &'a str,
}

impl Source for WithManifest<'_> {
    fn refs(&mut self, url: &str) -> Result<Refs, SourceError> {
        self.table.refs(url)
    }

    fn commit(&mut self, url: &str, oid: &str) -> Result<Option<String>, SourceError> {
        self.table.commit(url, oid)
    }

    fn read(&mut self, at: &Location) -> Result<Option<Vec<u8>>, SourceError> {
        if *at == Location::Workspace("lake-manifest.json".to_owned()) {
            return Ok(Some(self.text.as_bytes().to_vec()));
        }
        self.table.read(at)
    }

    fn exists(&mut self, at: &Location) -> Result<bool, SourceError> {
        self.table.exists(at)
    }

    fn requires(
        &mut self,
        name: &Name,
        at: &Location,
        lang: ConfigLang,
    ) -> Result<Vec<Require>, SourceError> {
        self.table.requires(name, at, lang)
    }

    fn reservoir_package(
        &mut self,
        scope: &str,
        name: &str,
    ) -> Result<Option<Package>, SourceError> {
        self.table.reservoir_package(scope, name)
    }

    fn reservoir_versions(&mut self, scope: &str, name: &str) -> Result<Vec<Version>, SourceError> {
        self.table.reservoir_versions(scope, name)
    }
}

#[test]
fn entry_files_stay_in_the_package_directory() {
    let ok = manifest(".lake/packages", "lakefile.toml", "lake-manifest.json");
    run_with_manifest(&ok, &[]).expect("a safe manifest");

    for config in [
        "../../evil.lean",
        "/etc/evil.lean",
        "..\\evil.lean",
        ".",
        "lakefile.lean.",
        "nul.lean",
    ] {
        let text = manifest(".lake/packages", config, "lake-manifest.json");
        let (kind, _) = unsafe_path(run_with_manifest(&text, &[]));
        assert_eq!(kind, PathKind::ConfigFile, "{config}");
    }
    for file in ["../m.json", "/m.json", "C:\\m.json", "m.json ", "prn.json"] {
        let text = manifest(".lake/packages", "lakefile.toml", file);
        let (kind, _) = unsafe_path(run_with_manifest(&text, &[]));
        assert_eq!(kind, PathKind::ManifestFile, "{file}");
    }
}

#[test]
fn old_packages_dir_stays_in_the_workspace() {
    let text = manifest("../outside", "lakefile.toml", "lake-manifest.json");
    let (kind, message) = unsafe_path(run_with_manifest(&text, &["../outside/x/f"]));
    assert_eq!(kind, PathKind::PackagesDir);
    assert_eq!(
        message,
        "lake-manifest.json: old packages directory `../outside` is not inside the workspace"
    );

    let text = manifest(".", "lakefile.toml", "lake-manifest.json");
    let (kind, _) = unsafe_path(run_with_manifest(&text, &["x"]));
    assert_eq!(kind, PathKind::PackagesDir);

    // An old directory that is not there is not renamed, so it is not
    // refused.
    let text = manifest("../gone", "lakefile.toml", "lake-manifest.json");
    run_with_manifest(&text, &[]).expect("nothing to rename");

    let text = manifest("old", "lakefile.toml", "lake-manifest.json");
    let steps = run_with_manifest(&text, &["old/a/f"]).expect("a safe rename");
    assert_eq!(
        steps[0],
        Step::MovePackagesDir {
            from: "old".to_owned(),
            to: ".lake/packages".to_owned(),
        }
    );
}

/// Lake before v4.32.0 keeps the `version` of a `require` as text, and
/// fails on text that is not `git#REV` only when it fetches the package
/// from Reservoir. The check comes before the request to Reservoir.
#[test]
fn an_old_version_text_fails_when_lake_fetches() {
    let mut dep = require("doc-gen4", None);
    dep.scope = "leanprover".to_owned();
    dep.version = InputVer::Unsupported("^1.0".to_owned());
    let err = run(&input(vec![dep]), &Table::default()).unwrap_err();
    assert_eq!(err.code(), Code::LakefileInvalid);
    assert_eq!(
        err.to_string(),
        "«doc-gen4»: unsupported dependency version format '^1.0' (should be \"git#<rev>\")"
    );
}
