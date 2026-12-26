//! `zan lock`, `zan lock --check` and `zan lock --normalize` on a
//! workspace that the test writes to the disk. In the first tests, the
//! root `app` requires `mathlib` from Git, and `mathlib` requires
//! `batteries`. The clones are directories with a `.git/HEAD` file at the
//! pin. The last tests use Git repositories on the disk. No test uses Lean
//! or the network.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod common;

use common::recorded;

const BIN: &str = env!("CARGO_BIN_EXE_zan");

const M: &str = "1111111aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "2222222bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const X: &str = "4444444ddddddddddddddddddddddddddddddddd";

const MATHLIB_URL: &str = "https://example.invalid/mathlib";

/// The root lakefile, with `mathlib` at `rev`.
fn root(rev: &str) -> String {
    format!(
        "name = \"app\"\n\n[[require]]\nname = \"mathlib\"\ngit = \"{MATHLIB_URL}\"\nrev = \"{rev}\"\n"
    )
}

const MATHLIB: &str = "name = \"mathlib\"\n\n[[require]]\nname = \"batteries\"\nscope = \"leanprover-community\"\nversion = \"git#main\"\n";

/// A Git entry of a manifest, in the format of Lake.
fn entry(name: &str, rev: &str, input_rev: &str, inherited: bool) -> String {
    format!(
        r#"{{"url": "https://example.invalid/{name}",
   "type": "git",
   "subDir": null,
   "scope": "",
   "rev": "{rev}",
   "name": "{name}",
   "manifestFile": "lake-manifest.json",
   "inputRev": "{input_rev}",
   "inherited": {inherited},
   "configFile": "lakefile.toml"}}"#
    )
}

/// A manifest in the format of Lake.
fn manifest(entries: &[String]) -> String {
    format!(
        "{{\"version\": \"1.2.0\",\n \"packagesDir\": \".lake/packages\",\n \"packages\":\n [{}],\n \"name\": \"app\",\n \"lakeDir\": \".lake\",\n \"fixedToolchain\": false}}\n",
        entries.join(",\n  ")
    )
}

/// The manifest that matches [`root`] with `v1`.
fn good_manifest() -> String {
    manifest(&[
        entry("mathlib", M, "v1", false),
        entry("batteries", B, "main", true),
    ])
}

struct Ws {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
}

impl Ws {
    /// A workspace whose manifest matches the lakefiles.
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let dir = fs::canonicalize(tmp.path()).unwrap().join("ws");
        let ws = Ws { _tmp: tmp, dir };
        ws.write("lakefile.toml", &root("v1"));
        ws.write("lean-toolchain", "leanprover/lean4:v4.38.0\n");
        ws.write("lake-manifest.json", &good_manifest());
        ws.clone_at("mathlib", M, MATHLIB);
        ws.clone_at("batteries", B, "name = \"batteries\"\n");
        ws
    }

    /// A clone of `name` at `rev`, with the lakefile `lakefile`.
    fn clone_at(&self, name: &str, rev: &str, lakefile: &str) {
        let dir = format!(".lake/packages/{name}");
        self.write(&format!("{dir}/lakefile.toml"), lakefile);
        self.write(
            &format!("{dir}/lean-toolchain"),
            "leanprover/lean4:v4.38.0\n",
        );
        self.write(&format!("{dir}/.git/HEAD"), &format!("{rev}\n"));
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.dir.join(rel)).unwrap()
    }

    fn zan(&self, args: &[&str]) -> Output {
        self.zan_env(args, &[])
    }

    fn zan_env(&self, args: &[&str], vars: &[(&str, &str)]) -> Output {
        let home = self.dir.parent().unwrap().join("home");
        fs::create_dir_all(&home).unwrap();
        Command::new(BIN)
            .args(args)
            .current_dir(&self.dir)
            .env_remove("ZAN_JSON")
            .env_remove("ZAN_COLOR")
            .env_remove("ZAN_OFFLINE")
            .env_remove("ZAN_TOOLCHAIN")
            .env_remove("ELAN_TOOLCHAIN")
            .env_remove("LAKE_PKG_URL_MAP")
            .env_remove("COLUMNS")
            .env("NO_COLOR", "1")
            .env("LC_ALL", "C.UTF-8")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("ZAN_CACHE_DIR", home.join("cache"))
            .env("ZAN_CONFIG_DIR", home.join("config"))
            .env("ELAN_HOME", home.join("elan"))
            .envs(vars.iter().copied())
            .output()
            .unwrap()
    }

    /// Run `zan lock --check`, and check that it wrote nothing.
    fn check(&self, vars: &[(&str, &str)]) -> (i32, String) {
        let before = self.read("lake-manifest.json");
        let out = self.zan_env(&["lock", "--check"], vars);
        assert_eq!(self.read("lake-manifest.json"), before);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.code().unwrap(), text)
    }
}

#[test]
fn a_manifest_that_matches_passes() {
    let ws = Ws::new();
    let (code, text) = ws.check(&[]);
    assert_eq!(code, 0, "{text}");
    assert!(
        text.contains("lake-manifest.json matches lakefile.toml and the lakefiles of the packages"),
        "{text}"
    );
}

#[test]
fn a_new_revision_is_drift() {
    let ws = Ws::new();
    ws.write("lakefile.toml", &root("v2"));
    let (code, text) = ws.check(&[]);
    assert_eq!(code, 1, "{text}");
    assert!(
        text.contains(
            "error[Z0308]: lake-manifest.json pins mathlib at 1111111 from v1, but lakefile.toml asks for v2"
        ),
        "{text}"
    );
    assert!(
        text.contains("hint: Run `zan lock` to move mathlib to v2"),
        "{text}"
    );
    assert!(
        text.contains("lake-manifest.json does not match lakefile.toml: 1 difference"),
        "{text}"
    );
}

#[test]
fn a_branch_that_moved_upstream_is_not_drift() {
    // The clone is at another commit, as after a fetch. The manifest still
    // pins M for the input revision v1, so the requires match.
    let ws = Ws::new();
    ws.write(".lake/packages/mathlib/.git/HEAD", &format!("{X}\n"));
    let (code, text) = ws.check(&[]);
    assert_eq!(code, 0, "{text}");
    assert!(
        text.contains("is not at the commit of the manifest"),
        "{text}"
    );
    assert!(
        text.contains("lake-manifest.json matches lakefile.toml in each part that zan checked"),
        "{text}"
    );
}

#[test]
fn a_removed_require_is_drift() {
    let ws = Ws::new();
    ws.write("lakefile.toml", "name = \"app\"\n");
    let (code, text) = ws.check(&[]);
    assert_eq!(code, 1, "{text}");
    assert!(
        text.contains(
            "lake-manifest.json has an entry for mathlib, but lakefile.toml does not require it"
        ),
        "{text}"
    );
}

#[test]
fn a_new_require_is_drift() {
    let ws = Ws::new();
    ws.write(
        "lakefile.toml",
        &format!(
            "{}\n[[require]]\nname = \"extra\"\ngit = \"https://example.invalid/extra\"\nrev = \"main\"\n",
            root("v1")
        ),
    );
    let (code, text) = ws.check(&[]);
    assert_eq!(code, 1, "{text}");
    assert!(
        text.contains("lake-manifest.json has no entry for extra, which lakefile.toml requires"),
        "{text}"
    );
}

#[test]
fn an_inherited_entry_that_nothing_requires_is_drift() {
    let ws = Ws::new();
    ws.write(
        "lake-manifest.json",
        &manifest(&[
            entry("mathlib", M, "v1", false),
            entry("batteries", B, "main", true),
            entry("extra", X, "main", true),
        ]),
    );
    let (code, text) = ws.check(&[]);
    assert_eq!(code, 1, "{text}");
    assert!(
        text.contains(
            "lake-manifest.json has an entry for extra, but no package of the workspace requires it"
        ),
        "{text}"
    );
}

#[test]
fn a_missing_clone_is_not_checked_and_not_drift() {
    let ws = Ws::new();
    ws.write(
        "lake-manifest.json",
        &manifest(&[
            entry("mathlib", M, "v1", false),
            entry("batteries", B, "main", true),
            entry("extra", X, "main", true),
        ]),
    );
    fs::remove_dir_all(ws.dir.join(".lake/packages/mathlib")).unwrap();
    let (code, text) = ws.check(&[]);
    assert_eq!(code, 0, "{text}");
    assert!(
        text.contains(
            "zan did not check that each inherited entry of lake-manifest.json is still needed"
        ),
        "{text}"
    );
    assert!(text.contains("  mathlib: "), "{text}");
}

#[test]
fn another_packages_dir_is_drift() {
    let ws = Ws::new();
    ws.write(
        "lakefile.toml",
        &format!("packagesDir = \"deps\"\n{}", root("v1")),
    );
    let (code, text) = ws.check(&[]);
    assert_eq!(code, 1, "{text}");
    assert!(
        text.contains(
            "lake-manifest.json has the packages directory .lake/packages, but the workspace uses deps"
        ),
        "{text}"
    );
}

#[test]
fn no_manifest_is_drift_when_the_root_requires_packages() {
    let ws = Ws::new();
    fs::remove_file(ws.dir.join("lake-manifest.json")).unwrap();
    let out = ws.zan(&["lock", "--check"]);
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(
        text.contains("The workspace has no lake-manifest.json, and lakefile.toml has 1 `require`"),
        "{text}"
    );
    assert!(!ws.dir.join("lake-manifest.json").exists());
}

#[test]
fn the_url_map_gives_the_url_of_a_require() {
    let ws = Ws::new();
    let map = r#"{"mathlib": "https://mirror.invalid/mathlib"}"#;
    // The manifest has the URL of the lakefile, and the map has another.
    let (code, text) = ws.check(&[("LAKE_PKG_URL_MAP", map)]);
    assert_eq!(code, 1, "{text}");
    assert!(
        text.contains(
            "lake-manifest.json gets mathlib from https://example.invalid/mathlib, but LAKE_PKG_URL_MAP gives https://mirror.invalid/mathlib"
        ),
        "{text}"
    );
    // `lake update` with the map writes the mapped URL. That matches.
    ws.write(
        "lake-manifest.json",
        &good_manifest().replace(MATHLIB_URL, "https://mirror.invalid/mathlib"),
    );
    let (code, text) = ws.check(&[("LAKE_PKG_URL_MAP", map)]);
    assert_eq!(code, 0, "{text}");
}

#[test]
fn package_overrides_have_no_part_in_the_check() {
    let ws = Ws::new();
    let overrides = r#"{"schemaVersion": "1.1.0", "packages": [{"type": "path", "dir": "../mathlib", "name": "mathlib", "inherited": false, "scope": "", "configFile": "lakefile.toml", "manifestFile": "lake-manifest.json"}]}"#;
    ws.write(".lake/package-overrides.json", overrides);
    let (code, text) = ws.check(&[]);
    assert_eq!(code, 0, "{text}");
    assert!(
        text.contains("The check ignores .lake/package-overrides.json, as Lake does when it reads the manifest. The build uses it"),
        "{text}"
    );
    assert_eq!(ws.read(".lake/package-overrides.json"), overrides);
    assert!(!ws.read("lake-manifest.json").contains("../mathlib"));
}

/// A path entry of a manifest, in the format of Lake.
fn path_entry(name: &str, dir: &str) -> String {
    format!(
        r#"{{"type": "path",
   "scope": "",
   "name": "{name}",
   "manifestFile": "lake-manifest.json",
   "inherited": false,
   "dir": "{dir}",
   "configFile": "lakefile.toml"}}"#
    )
}

/// The workspace with also a `require` of `local` at `dir`, whose entry
/// has `deps/local`.
fn with_path(dir: &str) -> Ws {
    let ws = Ws::new();
    ws.write(
        "lakefile.toml",
        &format!(
            "{}\n[[require]]\nname = \"local\"\npath = \"{dir}\"\n",
            root("v1")
        ),
    );
    ws.write(
        "lake-manifest.json",
        &manifest(&[
            entry("mathlib", M, "v1", false),
            path_entry("local", "deps/local"),
            entry("batteries", B, "main", true),
        ]),
    );
    ws.write("deps/local/lakefile.toml", "name = \"local\"\n");
    ws.write("deps/other/lakefile.toml", "name = \"local\"\n");
    ws
}

#[test]
fn a_path_require_with_another_directory_is_drift() {
    let (code, text) = with_path("deps/local").check(&[]);
    assert_eq!(code, 0, "{text}");
    // The same directory, written another way.
    let (code, text) = with_path("./deps/local/").check(&[]);
    assert_eq!(code, 0, "{text}");
    let (code, text) = with_path("deps/other").check(&[]);
    assert_eq!(code, 1, "{text}");
    assert!(
        text.contains(
            "lake-manifest.json gets local from the directory deps/local, but lakefile.toml gives deps/other"
        ),
        "{text}"
    );
}

/// The workspace with the clone of `mathlib` in the subdirectory `lib`
/// of its repository, and `sub_dir` in the `require`.
fn with_sub_dir(sub_dir: Option<&str>) -> Ws {
    let ws = Ws::new();
    let line = sub_dir.map_or_else(String::new, |d| format!("subDir = \"{d}\"\n"));
    ws.write("lakefile.toml", &format!("{}{line}", root("v1")));
    ws.write(
        "lake-manifest.json",
        &good_manifest().replacen("\"subDir\": null", "\"subDir\": \"lib\"", 1),
    );
    ws.write(".lake/packages/mathlib/lib/lakefile.toml", MATHLIB);
    ws
}

#[test]
fn a_git_require_with_another_sub_dir_is_drift() {
    let (code, text) = with_sub_dir(Some("lib")).check(&[]);
    assert_eq!(code, 0, "{text}");
    assert!(
        text.contains("matches lakefile.toml and the lakefiles of the packages"),
        "{text}"
    );
    let (code, text) = with_sub_dir(Some("./lib/")).check(&[]);
    assert_eq!(code, 0, "{text}");
    let (code, text) = with_sub_dir(Some("src")).check(&[]);
    assert_eq!(code, 1, "{text}");
    assert!(
        text.contains(
            "lake-manifest.json gets mathlib from the subdirectory lib of its repository, but lakefile.toml gives the subdirectory src"
        ),
        "{text}"
    );
    let (code, text) = with_sub_dir(None).check(&[]);
    assert_eq!(code, 1, "{text}");
    assert!(
        text.contains("lakefile.toml gives no subdirectory"),
        "{text}"
    );
}

#[test]
fn a_sub_dir_that_zan_cannot_compare_does_not_hide_a_new_revision() {
    let ws = with_sub_dir(None);
    ws.write(
        "lakefile.toml",
        &format!("{}subDir = \"a\\\\b\"\n", root("v2")),
    );
    let (code, text) = ws.check(&[]);
    assert_eq!(code, 1, "{text}");
    assert!(
        text.contains(
            "lake-manifest.json pins mathlib at 1111111 from v1, but lakefile.toml asks for v2"
        ),
        "{text}"
    );
    assert!(
        text.contains("mathlib: zan cannot compare the directory lib of the manifest with"),
        "{text}"
    );
}

/// The root lakefile with `mathlib` from the Reservoir scope `scope`, and
/// the line `version`.
fn reservoir_root(scope: &str, version: &str) -> String {
    format!("name = \"app\"\n\n[[require]]\nname = \"mathlib\"\nscope = \"{scope}\"\n{version}\n")
}

#[test]
fn a_new_revision_of_a_reservoir_require_is_drift() {
    let ws = Ws::new();
    ws.write(
        "lakefile.toml",
        &reservoir_root("leanprover-community", "rev = \"v1\""),
    );
    let (code, text) = ws.check(&[]);
    assert_eq!(code, 0, "{text}");
    ws.write(
        "lakefile.toml",
        &reservoir_root("leanprover-community", "rev = \"v2\""),
    );
    let (code, text) = ws.check(&[]);
    assert_eq!(code, 1, "{text}");
    assert!(
        text.contains(
            "error[Z0308]: lake-manifest.json pins mathlib at 1111111 from v1, but lakefile.toml asks for v2"
        ),
        "{text}"
    );
    assert!(
        text.contains("Run `zan lock` to move mathlib to v2"),
        "{text}"
    );
}

#[test]
fn a_new_scope_of_a_reservoir_require_is_drift() {
    let ws = Ws::new();
    let manifest = good_manifest().replacen("\"scope\": \"\"", "\"scope\": \"old\"", 1);
    ws.write("lake-manifest.json", &manifest);
    ws.write("lakefile.toml", &reservoir_root("old", "rev = \"v1\""));
    let (code, text) = ws.check(&[]);
    assert_eq!(code, 0, "{text}");
    ws.write("lakefile.toml", &reservoir_root("new", "rev = \"v1\""));
    let (code, text) = ws.check(&[]);
    assert_eq!(code, 1, "{text}");
    assert!(
        text.contains(
            "lake-manifest.json has mathlib from the Reservoir scope old, but lakefile.toml gives new"
        ),
        "{text}"
    );
}

#[test]
fn a_reservoir_require_is_named_when_zan_did_not_check_it() {
    let ws = Ws::new();
    let no_input_rev = good_manifest().replacen("\"inputRev\": \"v1\"", "\"inputRev\": null", 1);
    let directory = manifest(&[path_entry("mathlib", "libs/mathlib")]);
    ws.write("libs/mathlib/lakefile.toml", "name = \"mathlib\"\n");
    for (version, manifest, note) in [
        (
            "rev = \"v2\"",
            no_input_rev,
            "mathlib: it asks Reservoir for the revision v2, and the manifest has no input revision",
        ),
        (
            "version = \"^1.0\"",
            good_manifest(),
            "and zan needs the network to find its revision",
        ),
        (
            "rev = \"v2\"",
            directory,
            "mathlib: it comes from Reservoir, but its entry is a directory",
        ),
    ] {
        ws.write("lake-manifest.json", &manifest);
        ws.write(
            "lakefile.toml",
            &reservoir_root("leanprover-community", version),
        );
        let (code, text) = ws.check(&[]);
        assert_eq!(code, 0, "{text}");
        assert!(text.contains(note), "{text}");
        assert!(
            text.contains("lake-manifest.json matches lakefile.toml in each part that zan checked"),
            "{text}"
        );
    }
}

#[test]
fn json_output_has_one_result() {
    let ws = Ws::new();
    ws.write("lakefile.toml", &root("v2"));
    let out = ws.zan(&["--json", "lock", "--check"]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8(out.stdout).unwrap();
    let results: Vec<serde_json::Value> = stdout
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|v| v["type"] == "result")
        .collect();
    assert_eq!(results.len(), 1, "{stdout}");
    assert_eq!(results[0]["data"]["differences"], 1, "{stdout}");
    assert!(stdout.contains("Z0308"), "{stdout}");
}

#[test]
fn a_lean_root_needs_its_toolchain() {
    let ws = Ws::new();
    fs::remove_file(ws.dir.join("lakefile.toml")).unwrap();
    ws.write(
        "lakefile.lean",
        "import Lake\nopen Lake DSL\n\npackage app\n",
    );
    let (code, text) = ws.check(&[]);
    assert_eq!(code, 1, "{text}");
    assert!(
        text.contains("zan needs the toolchain leanprover/lean4:v4.38.0 to read lakefile.lean, and it is not installed"),
        "{text}"
    );
}

#[test]
fn plain_lock_changes_nothing_when_the_manifest_matches() {
    let ws = Ws::new();
    let out = ws.zan(&["lock"]);
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{text}");
    assert!(
        text.contains(
            "lake-manifest.json matches lakefile.toml and the lakefiles of the packages, so zan lock changes nothing"
        ),
        "{text}"
    );
    assert_eq!(ws.read("lake-manifest.json"), good_manifest());

    ws.write("lakefile.toml", &root("v2"));
    let out = ws.zan(&["lock", "--locked"]);
    let text = String::from_utf8_lossy(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "{text}");
    assert!(
        text.contains("`zan lock` can change the manifest, and `--locked` does not allow a change"),
        "{text}"
    );
    assert_eq!(ws.read("lake-manifest.json"), good_manifest());
}

#[test]
fn normalize_writes_the_format_of_lake() {
    let ws = Ws::new();
    let compact = serde_json::to_string(
        &serde_json::from_str::<serde_json::Value>(&good_manifest()).unwrap(),
    )
    .unwrap();
    ws.write("lake-manifest.json", &compact);
    let out = ws.zan(&["lock", "--normalize"]);
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{text}");
    assert!(
        text.contains("Wrote lake-manifest.json in the format of Lake"),
        "{text}"
    );
    assert_eq!(ws.read("lake-manifest.json"), good_manifest());

    let out = ws.zan(&["lock", "--normalize"]);
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{text}");
    assert!(
        text.contains("lake-manifest.json is already in the format of Lake"),
        "{text}"
    );
}

// `zan gc` keeps the toolchain of a recorded project. zan writes one line a
// day for a project, so each command runs with an empty record. `zan lock`
// that writes the manifest runs the resolver, which records the project.
#[test]
fn lock_with_no_change_and_normalize_record_the_project() {
    let ws = Ws::new();
    // A name with no origin is a release of leanprover/lean4.
    ws.write("lean-toolchain", "v4.38.0\n");
    let dir = ws.dir.to_str().unwrap();
    let dir = PathBuf::from(dir.strip_prefix(r"\\?\").unwrap_or(dir));
    let expected = [(dir, "leanprover/lean4:v4.38.0".to_owned())];
    let compact = good_manifest().replace('\n', "");
    for (args, before) in [
        (&["lock"][..], good_manifest()),
        (&["lock", "--normalize"], good_manifest()),
        (&["lock", "--normalize"], compact),
    ] {
        ws.write("lake-manifest.json", &before);
        let data = ws.dir.parent().unwrap().join("data");
        let _ = fs::remove_dir_all(&data);
        let vars = [("ZAN_HOME", data.to_str().unwrap())];

        // `--check` writes nothing.
        ws.zan_env(&["lock", "--check"], &vars);
        assert_eq!(recorded(&data), [], "{args:?}");

        let out = ws.zan_env(args, &vars);
        let text = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {text}");
        assert_eq!(ws.read("lake-manifest.json"), good_manifest());
        assert_eq!(recorded(&data), expected, "{args:?}");
    }
}

#[test]
fn normalize_refuses_a_field_it_does_not_know() {
    let ws = Ws::new();
    let text = good_manifest().replace(
        "\"lakeDir\": \".lake\"",
        "\"lakeDir\": \".lake\", \"future\": 1",
    );
    ws.write("lake-manifest.json", &text);
    let out = ws.zan(&["lock", "--normalize"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains(
            "zan did not write lake-manifest.json again, because zan does not know the field future"
        ),
        "{stderr}"
    );
    assert_eq!(ws.read("lake-manifest.json"), text);
}

#[test]
fn check_and_normalize_do_not_go_together() {
    let ws = Ws::new();
    let out = ws.zan(&["lock", "--check", "--normalize"]);
    assert_eq!(out.status.code(), Some(2));
}

// Each kind of difference, repaired by the command of its hint. These
// tests use Git repositories on the disk, and `LAKE_PKG_URL_MAP` with
// their `file://` URLs.

const V38: &str = "leanprover/lean4:v4.38.0";

struct Repos {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    /// `LAKE_PKG_URL_MAP`.
    urls: BTreeMap<String, String>,
    /// The Reservoir. Without it, no Reservoir answers.
    reservoir: Option<String>,
}

impl Repos {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        // Git on Windows does not read a `\\?\` path.
        let root = PathBuf::from(
            root.to_str()
                .unwrap()
                .strip_prefix(r"\\?\")
                .unwrap_or(root.to_str().unwrap()),
        );
        fs::create_dir_all(root.join("home")).unwrap();
        fs::write(
            root.join("home/.gitconfig"),
            "[user]\n\tname = zan test\n\temail = test@example.invalid\n\
             [init]\n\tdefaultBranch = main\n\
             [advice]\n\tdetachedHead = false\n\
             [protocol \"file\"]\n\tallow = always\n\
             [core]\n\tautocrlf = false\n",
        )
        .unwrap();
        Repos {
            _tmp: tmp,
            root,
            urls: BTreeMap::new(),
            reservoir: None,
        }
    }

    fn env(&self, command: &mut Command) {
        command
            .env("HOME", self.root.join("home"))
            .env("USERPROFILE", self.root.join("home"))
            .env("GIT_CONFIG_GLOBAL", self.root.join("home/.gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("LC_ALL", "C");
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let mut command = Command::new("git");
        command.arg("-C").arg(dir).args(args);
        self.env(&mut command);
        let out = command.output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// A Git repository `name` whose `lakefile.toml` in `sub_dir` has
    /// `requires`, and its `file://` URL. The map gets the URL.
    fn repo(&mut self, name: &str, sub_dir: &str, requires: &str) -> String {
        let dir = self.root.join("up").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(dir.join(sub_dir)).unwrap();
        self.git(&dir, &["init", "-q"]);
        fs::write(
            dir.join(sub_dir).join("lakefile.toml"),
            format!("name = \"{name}\"\n{requires}"),
        )
        .unwrap();
        fs::write(dir.join(sub_dir).join("lean-toolchain"), format!("{V38}\n")).unwrap();
        self.git(&dir, &["add", "-A"]);
        self.git(&dir, &["commit", "-q", "-m", "first"]);
        let url = file_url(&dir);
        self.urls.insert(name.to_owned(), url.clone());
        url
    }

    /// The workspace `app` with `requires`.
    fn workspace(&self, requires: &str) -> PathBuf {
        let ws = self.root.join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(
            ws.join("lakefile.toml"),
            format!("name = \"app\"\n{requires}"),
        )
        .unwrap();
        fs::write(ws.join("lean-toolchain"), format!("{V38}\n")).unwrap();
        ws
    }

    fn zan(&self, ws: &Path, args: &[&str]) -> Output {
        let mut command = Command::new(BIN);
        command
            .args(args)
            .current_dir(ws)
            .env_remove("ZAN_JSON")
            .env_remove("ZAN_COLOR")
            .env_remove("ZAN_OFFLINE")
            .env_remove("ZAN_TOOLCHAIN")
            .env_remove("ELAN_TOOLCHAIN")
            .env_remove("LAKE_SANDBOX")
            .env_remove("LAKE_INADVISABLY_NO_SANDBOX")
            .env("NO_COLOR", "1")
            .env("ZAN_CACHE_DIR", self.root.join("cache"))
            .env("ZAN_CONFIG_DIR", self.root.join("config"))
            .env("ELAN_HOME", self.root.join("elan"))
            .env(
                "RESERVOIR_API_URL",
                self.reservoir
                    .as_deref()
                    .unwrap_or("http://127.0.0.1:9/api/v1"),
            )
            .env(
                "LAKE_PKG_URL_MAP",
                serde_json::to_string(&self.urls).unwrap(),
            );
        self.env(&mut command);
        command.output().unwrap()
    }

    fn update(&self, ws: &Path) {
        let out = self.zan(ws, &["update"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Run `zan lock --check`, which must find `headline` and give
    /// `zan lock` as its first hint. Then run `zan lock`, which may change
    /// the manifest only. Then `zan lock --check` must pass, and a second
    /// `zan lock` must change nothing.
    fn repair(&self, ws: &Path, headline: &str) {
        let out = self.zan(ws, &["lock", "--check"]);
        let text = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(1), "{text}");
        assert!(text.contains(headline), "{text}");
        let (hint, _) = text
            .lines()
            .find_map(|l| l.split_once("Run `").map(|(_, rest)| rest))
            .and_then(|rest| rest.split_once('`'))
            .unwrap_or_else(|| panic!("no hint: {text}"));
        assert_eq!(hint, "zan lock", "{text}");
        let before = disk(ws);
        let out = self.zan(ws, &["lock"]);
        let text = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{text}");
        assert!(
            text.contains("wrote lake-manifest.json. zan checked out nothing"),
            "{text}"
        );
        assert_eq!(disk(ws), before, "zan lock changed more than the manifest");
        let out = self.zan(ws, &["lock", "--check"]);
        let text = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "after `zan lock`: {text}");
        assert!(
            text.contains("lake-manifest.json matches lakefile.toml"),
            "{text}"
        );
        let manifest = fs::read(ws.join("lake-manifest.json")).unwrap();
        let out = self.zan(ws, &["lock"]);
        let text = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{text}");
        assert!(text.contains("so zan lock changes nothing"), "{text}");
        assert_eq!(fs::read(ws.join("lake-manifest.json")).unwrap(), manifest);
    }

    /// Add a commit to the branch `main` of the repository `name`.
    fn advance(&self, name: &str) {
        let dir = self.root.join("up").join(name);
        let mut news = fs::read_to_string(dir.join("NEWS")).unwrap_or_default();
        news.push_str("new\n");
        fs::write(dir.join("NEWS"), news).unwrap();
        self.git(&dir, &["add", "-A"]);
        self.git(&dir, &["commit", "-q", "-m", "new"]);
    }
}

/// Each file and directory of the workspace `ws` but the manifest and
/// the lock of zan, with the bytes of each file. `.lake` itself is not in
/// the list, because the lock of zan is in it.
fn disk(ws: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn walk(ws: &Path, dir: &Path, seen: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let rel = path.strip_prefix(ws).unwrap().to_path_buf();
            if rel == Path::new("lake-manifest.json") || rel == Path::new(".lake/zan") {
                continue;
            }
            if fs::symlink_metadata(&path).unwrap().is_dir() {
                if rel != Path::new(".lake") {
                    seen.insert(rel, None);
                }
                walk(ws, &path, seen);
            } else {
                seen.insert(rel, Some(fs::read(&path).unwrap()));
            }
        }
    }
    let mut seen = BTreeMap::new();
    walk(ws, ws, &mut seen);
    seen
}

/// The entries of the manifest of `ws`, by name.
fn pins(ws: &Path) -> BTreeMap<String, serde_json::Value> {
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(ws.join("lake-manifest.json")).unwrap()).unwrap();
    manifest["packages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["name"].as_str().unwrap().to_owned(), e.clone()))
        .collect()
}

/// The `file://` URL of a local path, also on Windows.
fn file_url(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    if text.starts_with('/') {
        format!("file://{text}")
    } else {
        format!("file:///{text}")
    }
}

fn git_works() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

/// A `require` of `name` from `url` at `main`, with `extra` lines.
fn git_require(name: &str, url: &str, extra: &str) -> String {
    format!("\n[[require]]\nname = \"{name}\"\ngit = \"{url}\"\nrev = \"main\"\n{extra}")
}

#[test]
fn zan_lock_repairs_no_manifest_and_a_new_require() {
    if !git_works() {
        return;
    }
    let mut r = Repos::new();
    let a = r.repo("a", ".", "");
    let b = r.repo("b", ".", "");
    let ws = r.workspace(&git_require("a", &a, ""));
    r.repair(
        &ws,
        "The workspace has no lake-manifest.json, and lakefile.toml has 1 `require`",
    );
    let a_pin = pins(&ws)["a"].clone();
    // `zan update` would move `a` to the new commit. `zan lock` keeps it.
    r.advance("a");
    fs::write(
        ws.join("lakefile.toml"),
        format!(
            "name = \"app\"\n{}{}",
            git_require("a", &a, ""),
            git_require("b", &b, "")
        ),
    )
    .unwrap();
    r.repair(
        &ws,
        "lake-manifest.json has no entry for b, which lakefile.toml requires",
    );
    assert_eq!(pins(&ws)["a"], a_pin);
}

#[test]
fn zan_lock_repairs_a_missing_entry_of_a_dependency() {
    if !git_works() {
        return;
    }
    let mut r = Repos::new();
    let c = r.repo("c", ".", "");
    let a = r.repo("a", ".", &git_require("c", &c, ""));
    let ws = r.workspace(&git_require("a", &a, ""));
    r.update(&ws);
    let good = fs::read(ws.join("lake-manifest.json")).unwrap();
    let mut manifest: serde_json::Value = serde_json::from_slice(&good).unwrap();
    manifest["packages"]
        .as_array_mut()
        .unwrap()
        .retain(|e| e["name"] != "c");
    fs::write(
        ws.join("lake-manifest.json"),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
    r.advance("a");
    r.repair(
        &ws,
        "lake-manifest.json has no entry for c, which a requires",
    );
    // `a` keeps its pin, and `c` comes back as `zan update` wrote it.
    assert_eq!(fs::read(ws.join("lake-manifest.json")).unwrap(), good);
}

#[test]
fn zan_lock_repairs_a_new_url_and_a_new_revision() {
    if !git_works() {
        return;
    }
    let mut r = Repos::new();
    let a = r.repo("a", ".", "");
    let b = r.repo("b", ".", "");
    let requires = |rev: &str| {
        format!(
            "{}{}",
            git_require("a", &a, "").replace("rev = \"main\"", &format!("rev = \"{rev}\"")),
            git_require("b", &b, "")
        )
    };
    let ws = r.workspace(&requires("main"));
    r.update(&ws);
    let b_pin = pins(&ws)["b"].clone();
    r.advance("b");
    // A mirror of `a`, through the map.
    let mirror = r.root.join("mirror/a");
    fs::create_dir_all(r.root.join("mirror")).unwrap();
    r.git(
        &r.root,
        &["clone", "-q", "--bare", &a, mirror.to_str().unwrap()],
    );
    r.urls.insert("a".to_owned(), file_url(&mirror));
    r.repair(&ws, "but LAKE_PKG_URL_MAP gives file://");
    assert_eq!(pins(&ws)["a"]["url"], file_url(&mirror));
    // A tag in place of the branch.
    r.git(&r.root.join("up/a"), &["tag", "v1"]);
    r.git(
        &r.root.join("up/a"),
        &["push", "-q", mirror.to_str().unwrap(), "v1"],
    );
    fs::write(
        ws.join("lakefile.toml"),
        format!("name = \"app\"\n{}", requires("v1")),
    )
    .unwrap();
    r.repair(&ws, "but lakefile.toml asks for v1");
    assert_eq!(pins(&ws)["a"]["inputRev"], "v1");
    assert_eq!(pins(&ws)["b"], b_pin);
}

/// A Reservoir that knows each package, and gives the branch `main`. The
/// test gives the real URL of a package in `LAKE_PKG_URL_MAP`.
fn reservoir() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/api/v1", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
            let request = lines.next().unwrap().unwrap();
            while lines.next().is_some_and(|l| l.is_ok_and(|l| !l.is_empty())) {}
            let path = request.split(' ').nth(1).unwrap();
            let full = path.strip_prefix("/api/v1/packages/").unwrap();
            let (_, name) = full.split_once('/').unwrap();
            let body = format!(
                r#"{{"data": {{"name": "{name}", "fullName": "{full}", "sources": [{{"type": "git",
                "host": "github", "repoUrl": "https://example.invalid/{full}",
                "gitUrl": "https://example.invalid/{full}", "defaultBranch": "main"}}]}}}}"#
            );
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    url
}

#[test]
fn zan_lock_repairs_a_new_revision_and_a_new_scope_from_reservoir() {
    if !git_works() {
        return;
    }
    let mut r = Repos::new();
    r.repo("a", ".", "");
    r.repo("b", ".", "");
    for name in ["a", "b"] {
        r.git(&r.root.join("up").join(name), &["tag", "v1"]);
        r.advance(name);
        r.git(&r.root.join("up").join(name), &["tag", "v2"]);
    }
    let requires = |scope: &str, a: &str| {
        format!(
            "name = \"app\"\n\n[[require]]\nname = \"a\"\nscope = \"{scope}\"\nrev = \"{a}\"\n\
             \n[[require]]\nname = \"b\"\nscope = \"org\"\nrev = \"main\"\n"
        )
    };
    let ws = r.workspace("");
    let lakefile = ws.join("lakefile.toml");
    fs::write(&lakefile, requires("org", "v1")).unwrap();
    r.reservoir = Some(reservoir());
    r.update(&ws);
    let b_pin = pins(&ws)["b"].clone();
    r.advance("b");

    // Reservoir does not answer, and zan uses the URL of the manifest.
    r.reservoir = None;
    fs::write(&lakefile, requires("org", "v2")).unwrap();
    let drift = "but lakefile.toml asks for v2";
    let manifest = fs::read(ws.join("lake-manifest.json")).unwrap();
    for (args, code, message) in [
        (["sync", "--locked"], "Z0308", "--locked does not allow"),
        (["sync", "--offline"], "Z0101", "zan needs the network"),
    ] {
        let out = r.zan(&ws, &args);
        let text = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {text}");
        for part in [drift, code, message] {
            assert!(text.contains(part), "{args:?}: {text}");
        }
        assert_eq!(fs::read(ws.join("lake-manifest.json")).unwrap(), manifest);
    }
    r.repair(&ws, drift);
    let a = pins(&ws)["a"].clone();
    assert_eq!(a["inputRev"], "v2");
    assert_eq!(a["rev"], r.git(&r.root.join("up/a"), &["rev-parse", "v2"]));
    assert_eq!(a["scope"], "org");
    assert_eq!(pins(&ws)["b"], b_pin);

    // `zan sync` writes the same manifest, and checks out the pins.
    let locked = fs::read(ws.join("lake-manifest.json")).unwrap();
    fs::write(ws.join("lake-manifest.json"), &manifest).unwrap();
    let out = r.zan(&ws, &["sync", "--no-toolchain"]);
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{text}");
    assert_eq!(fs::read(ws.join("lake-manifest.json")).unwrap(), locked);
    let clone = ws.join(".lake/packages/a");
    assert_eq!(a["rev"], r.git(&clone, &["rev-parse", "HEAD"]));

    // Another scope can be another repository, so zan asks Reservoir.
    r.reservoir = Some(reservoir());
    fs::write(&lakefile, requires("fork", "v2")).unwrap();
    r.repair(
        &ws,
        "lake-manifest.json has a from the Reservoir scope org, but lakefile.toml gives fork",
    );
    assert_eq!(pins(&ws)["a"]["scope"], "fork");
    assert_eq!(pins(&ws)["b"], b_pin);
}

#[test]
fn zan_lock_repairs_a_new_sub_dir() {
    if !git_works() {
        return;
    }
    let mut r = Repos::new();
    let a = r.repo("a", "lib", "");
    let dir = r.root.join("up/a");
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("src/lakefile.toml"), "name = \"a\"\n").unwrap();
    fs::write(dir.join("src/lean-toolchain"), format!("{V38}\n")).unwrap();
    r.git(&dir, &["add", "-A"]);
    r.git(&dir, &["commit", "-q", "-m", "src"]);
    let ws = r.workspace(&git_require("a", &a, "subDir = \"lib\"\n"));
    r.update(&ws);
    fs::write(
        ws.join("lakefile.toml"),
        format!(
            "name = \"app\"\n{}",
            git_require("a", &a, "subDir = \"src\"\n")
        ),
    )
    .unwrap();
    r.repair(
        &ws,
        "lake-manifest.json gets a from the subdirectory lib of its repository, but lakefile.toml gives the subdirectory src",
    );
}

#[test]
fn zan_lock_repairs_a_new_directory_a_copy_and_a_new_kind() {
    if !git_works() {
        return;
    }
    let mut r = Repos::new();
    let a = r.repo("a", ".", "");
    let ws = r.workspace("\n[[require]]\nname = \"a\"\npath = \"deps/a\"\n");
    for dir in ["deps/a", "deps/b"] {
        fs::create_dir_all(ws.join(dir)).unwrap();
        fs::write(ws.join(dir).join("lakefile.toml"), "name = \"a\"\n").unwrap();
        fs::write(ws.join(dir).join("lean-toolchain"), format!("{V38}\n")).unwrap();
    }
    r.update(&ws);
    let path = |dir: &str, extra: &str| {
        format!("name = \"app\"\n\n[[require]]\nname = \"a\"\npath = \"{dir}\"\n{extra}")
    };
    fs::write(ws.join("lakefile.toml"), path("deps/b", "")).unwrap();
    r.repair(
        &ws,
        "lake-manifest.json gets a from the directory deps/a, but lakefile.toml gives deps/b",
    );
    fs::write(ws.join("lakefile.toml"), path("deps/b", "copy = true\n")).unwrap();
    r.repair(
        &ws,
        "lakefile.toml asks for a copy of the directory of a, but lake-manifest.json has no copy",
    );
    fs::write(
        ws.join("lakefile.toml"),
        format!("name = \"app\"\n{}", git_require("a", &a, "")),
    )
    .unwrap();
    r.repair(
        &ws,
        "lake-manifest.json has a as a directory, but lakefile.toml requires it from Git",
    );
}

#[test]
fn zan_lock_repairs_entries_that_nothing_requires() {
    if !git_works() {
        return;
    }
    let mut r = Repos::new();
    let c = r.repo("c", ".", "");
    let a = r.repo("a", ".", &git_require("c", &c, ""));
    let b = r.repo("b", ".", "");
    let ws = r.workspace(&format!(
        "{}{}",
        git_require("a", &a, ""),
        git_require("b", &b, "")
    ));
    r.update(&ws);
    // `b` is no longer required. Its entry goes, and the others stay.
    let mut want = pins(&ws);
    want.remove("b");
    r.advance("a");
    fs::write(
        ws.join("lakefile.toml"),
        format!("name = \"app\"\n{}", git_require("a", &a, "")),
    )
    .unwrap();
    r.repair(
        &ws,
        "lake-manifest.json has an entry for b, but lakefile.toml does not require it",
    );
    assert_eq!(pins(&ws), want);
    // `c` is no longer required by `a`, and `a` moved past it. The entry
    // of `c`, which only `a` brought in, goes.
    let up_a = r.root.join("up/a");
    fs::write(up_a.join("lakefile.toml"), "name = \"a\"\n").unwrap();
    r.git(&up_a, &["commit", "-q", "-am", "no c"]);
    let clone = ws.join(".lake/packages/a");
    r.git(&clone, &["fetch", "-q", "origin"]);
    r.git(&clone, &["checkout", "-q", "FETCH_HEAD"]);
    let head = r.git(&clone, &["rev-parse", "HEAD"]);
    let text = fs::read_to_string(ws.join("lake-manifest.json")).unwrap();
    let old = want["a"]["rev"].as_str().unwrap().to_owned();
    fs::write(ws.join("lake-manifest.json"), text.replace(&old, &head)).unwrap();
    let mut want = pins(&ws);
    want.remove("c");
    r.repair(
        &ws,
        "lake-manifest.json has an entry for c, but no package of the workspace requires it",
    );
    assert_eq!(pins(&ws), want);
}

#[test]
fn zan_lock_repairs_another_packages_dir() {
    if !git_works() {
        return;
    }
    let mut r = Repos::new();
    let a = r.repo("a", ".", "");
    let ws = r.workspace(&git_require("a", &a, ""));
    r.update(&ws);
    let want = pins(&ws);
    r.advance("a");
    fs::write(
        ws.join("lakefile.toml"),
        format!(
            "name = \"app\"\npackagesDir = \"deps\"\n{}",
            git_require("a", &a, "")
        ),
    )
    .unwrap();
    r.repair(
        &ws,
        "lake-manifest.json has the packages directory .lake/packages, but the workspace uses deps",
    );
    assert_eq!(pins(&ws), want);
    assert!(!ws.join("deps").exists());
}

#[test]
fn zan_lock_stops_when_the_new_pins_need_another_toolchain() {
    if !git_works() {
        return;
    }
    let mut r = Repos::new();
    let a = r.repo("a", ".", "");
    let ws = r.workspace(&git_require("a", &a, ""));
    r.update(&ws);
    let up_a = r.root.join("up/a");
    fs::write(up_a.join("lean-toolchain"), "leanprover/lean4:v4.39.0\n").unwrap();
    r.git(&up_a, &["commit", "-q", "-am", "v4.39.0"]);
    r.git(&up_a, &["tag", "v2"]);
    fs::write(
        ws.join("lakefile.toml"),
        format!("name = \"app\"\n{}", git_require("a", &a, ""))
            .replace("rev = \"main\"", "rev = \"v2\""),
    )
    .unwrap();
    let manifest = fs::read(ws.join("lake-manifest.json")).unwrap();
    let out = r.zan(&ws, &["lock"]);
    let text = String::from_utf8_lossy(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "{text}");
    assert!(
        text.contains("the new pins need the toolchain leanprover/lean4:v4.39.0, and `zan lock` does not change lean-toolchain"),
        "{text}"
    );
    assert!(
        text.contains("Run `zan update a` to change the pins and lean-toolchain together"),
        "{text}"
    );
    // `zan lock` writes no lean-toolchain, so it does not say that it
    // updates it.
    assert!(!text.contains("toolchain to '"), "{text}");
    assert_eq!(fs::read(ws.join("lake-manifest.json")).unwrap(), manifest);
    assert_eq!(
        fs::read_to_string(ws.join("lean-toolchain")).unwrap(),
        format!("{V38}\n")
    );
}
