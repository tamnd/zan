//! `zan tree` and `zan why` on a workspace that the test writes to the
//! disk: a root `app` that requires `mathlib`, which requires `batteries`
//! and `aesop`, and `aesop` requires `batteries` too. No test uses Git,
//! Lean or the network.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_zan");

const M: &str = "1111111aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "2222222bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const A: &str = "3333333ccccccccccccccccccccccccccccccccc";
const X: &str = "4444444ddddddddddddddddddddddddddddddddd";

const ROOT: &str = "name = \"app\"\n\n[[require]]\nname = \"mathlib\"\nscope = \"leanprover-community\"\nversion = \"git#v1\"\n";

const MATHLIB: &str = "import Lake\nopen Lake DSL\n\npackage mathlib\n\n\
    require \"leanprover-community\" / \"batteries\" @ git \"main\"\n\
    require \"leanprover-community\" / \"aesop\" @ git \"master\"\n";

const AESOP: &str = "name = \"aesop\"\n\n[[require]]\nname = \"batteries\"\nscope = \"leanprover-community\"\nversion = \"git#v1\"\n";

/// A Git entry of a manifest.
fn entry(name: &str, rev: &str, input_rev: &str, inherited: bool, config: &str) -> String {
    format!(
        r#"{{"url": "https://example.invalid/{name}",
   "type": "git",
   "subDir": null,
   "scope": "leanprover-community",
   "rev": "{rev}",
   "name": "{name}",
   "manifestFile": "lake-manifest.json",
   "inputRev": "{input_rev}",
   "inherited": {inherited},
   "configFile": "{config}"}}"#
    )
}

fn manifest(name: &str, entries: &[String]) -> String {
    format!(
        "{{\"version\": \"1.1.0\",\n \"packagesDir\": \".lake/packages\",\n \"packages\":\n [{}],\n \"name\": \"{name}\",\n \"lakeDir\": \".lake\"}}\n",
        entries.join(",\n  ")
    )
}

struct Ws {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
}

impl Ws {
    /// The workspace, with `extra` in the manifest of the root and in no
    /// lakefile.
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let dir = fs::canonicalize(tmp.path()).unwrap().join("ws");
        let ws = Ws { _tmp: tmp, dir };
        ws.write("lakefile.toml", ROOT);
        ws.write("lean-toolchain", "leanprover/lean4:v4.38.0\n");
        ws.write(
            "lake-manifest.json",
            &manifest(
                "app",
                &[
                    entry("mathlib", M, "v1", false, "lakefile"),
                    entry("batteries", B, "main", true, "lakefile"),
                    entry("aesop", A, "master", true, "lakefile"),
                    entry("extra", X, "main", true, "lakefile"),
                ],
            ),
        );
        let pkg = ".lake/packages";
        ws.write(&format!("{pkg}/mathlib/lakefile.lean"), MATHLIB);
        ws.write(
            &format!("{pkg}/mathlib/lean-toolchain"),
            "leanprover/lean4:v4.38.0\n",
        );
        ws.write(
            &format!("{pkg}/mathlib/lake-manifest.json"),
            &manifest(
                "mathlib",
                &[
                    entry("batteries", B, "main", false, "lakefile"),
                    entry("aesop", A, "master", false, "lakefile"),
                ],
            ),
        );
        ws.write(&format!("{pkg}/aesop/lakefile.toml"), AESOP);
        ws.write(
            &format!("{pkg}/aesop/lean-toolchain"),
            "leanprover/lean4:v4.37.0\n",
        );
        ws.write(
            &format!("{pkg}/batteries/lakefile.toml"),
            "name = \"batteries\"\n",
        );
        ws.write(
            &format!("{pkg}/batteries/lean-toolchain"),
            "leanprover/lean4:v4.38.0\n",
        );
        ws.write(&format!("{pkg}/extra/lakefile.toml"), "name = \"extra\"\n");
        ws
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn zan(&self, args: &[&str]) -> Output {
        zan_in(&self.dir, args)
    }
}

fn zan_in(cwd: &Path, args: &[&str]) -> Output {
    zan_env(cwd, args, &[])
}

fn zan_env(cwd: &Path, args: &[&str], vars: &[(&str, &str)]) -> Output {
    let home = cwd.parent().unwrap().join("home");
    fs::create_dir_all(&home).unwrap();
    Command::new(BIN)
        .args(args)
        .current_dir(cwd)
        .env_remove("ZAN_JSON")
        .env_remove("ZAN_COLOR")
        .env_remove("ZAN_OFFLINE")
        .env_remove("ZAN_TOOLCHAIN")
        .env_remove("ELAN_TOOLCHAIN")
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

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn ok(out: &Output) -> String {
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(out));
    stdout(out)
}

fn json_data(out: &Output) -> serde_json::Value {
    let text = ok(out);
    let line = text.lines().last().unwrap();
    let event: serde_json::Value = serde_json::from_str(line).unwrap();
    assert_eq!(event["type"], "result");
    assert_eq!(event["ok"], true);
    event["data"].clone()
}

#[test]
fn tree_shows_each_package_once_and_the_packages_that_nothing_requires() {
    let ws = Ws::new();
    assert_eq!(
        ok(&ws.zan(&["tree"])),
        "app\n\
         \x20 mathlib v1 (1111111)\n\
         \x20   batteries main (2222222)\n\
         \x20   aesop master (3333333)\n\
         \x20     batteries main (2222222)\n\
         \n\
         Not reached: zan did not find which package requires these.\n\
         \x20 extra main (4444444)\n"
    );
}

#[test]
fn tree_depth_invert_and_toolchains() {
    let ws = Ws::new();
    let text = ok(&ws.zan(&["tree", "--depth", "1"]));
    assert!(
        text.starts_with("app\n  mathlib v1 (1111111)\n\n"),
        "{text}"
    );
    assert_eq!(
        ok(&ws.zan(&["tree", "--invert", "batteries"])),
        "batteries main (2222222)\n\
         \x20 mathlib v1 (1111111)\n\
         \x20   app\n\
         \x20 aesop master (3333333)\n\
         \x20   mathlib v1 (1111111) (see above)\n"
    );
    let text = ok(&ws.zan(&["tree", "--toolchains"]));
    assert!(text.starts_with("app, lean v4.38.0\n"), "{text}");
    assert!(
        text.contains("  aesop master (3333333), lean v4.37.0, not v4.38.0 as the root\n"),
        "{text}"
    );
    assert!(
        text.contains("  extra main (4444444), no lean-toolchain\n"),
        "{text}"
    );
}

#[test]
fn a_long_line_is_cut_to_the_width() {
    let ws = Ws::new();
    let out = zan_env(&ws.dir, &["tree"], &[("COLUMNS", "12"), ("LC_ALL", "C")]);
    let text = ok(&out);
    assert!(text.lines().all(|l| l.chars().count() <= 12), "{text}");
    // zan does not read the locale on Windows, where it always prints UTF-8.
    let cut = if cfg!(windows) {
        "  mathl…111)\n"
    } else {
        "  math...11)\n"
    };
    assert!(text.contains(cut), "{text}");
}

#[test]
fn why_names_the_manifest_that_set_the_pin() {
    let ws = Ws::new();
    assert_eq!(
        ok(&ws.zan(&["why", "batteries"])),
        "batteries main (2222222), pinned by lake-manifest.json of mathlib\n\
         \x20 app (lakefile.toml:3) -> mathlib \"v1\" (lakefile.lean:6) -> batteries \"main\"\n\
         \x20 app (lakefile.toml:3) -> mathlib \"v1\" (lakefile.lean:7) -> aesop \"master\" \
         (lakefile.toml:3) -> batteries \"v1\"   (not used: the pin of mathlib wins)\n"
    );
    assert_eq!(
        ok(&ws.zan(&["why", "mathlib"])),
        "mathlib v1 (1111111), pinned by lakefile.toml:3 of app\n\
         \x20 app (lakefile.toml:3) -> mathlib \"v1\"\n"
    );
    assert_eq!(
        ok(&ws.zan(&["why", "app"])),
        "app is the root package of the workspace\n"
    );
}

#[test]
fn why_names_no_owner_when_the_disk_does_not_agree() {
    let ws = Ws::new();
    // The clone of mathlib has another manifest than the one that set the
    // pin, as after an edit or an older update.
    ws.write(
        ".lake/packages/mathlib/lake-manifest.json",
        &manifest(
            "mathlib",
            &[
                entry("batteries", X, "main", false, "lakefile"),
                entry("aesop", A, "master", false, "lakefile"),
            ],
        ),
    );
    let text = ok(&ws.zan(&["why", "batteries"]));
    assert!(
        text.starts_with("batteries main (2222222), pinned by lake-manifest.json\n"),
        "{text}"
    );
    assert!(!text.contains("not used"), "{text}");
}

#[test]
fn why_in_json() {
    let ws = Ws::new();
    let data = json_data(&ws.zan(&["--json", "why", "batteries"]));
    assert_eq!(data["pinned_by"]["kind"], "manifest");
    assert_eq!(data["pinned_by"]["package"], "mathlib");
    assert_eq!(data["chains_total"], 2);
    assert_eq!(data["chains"][0]["used"], true);
    assert_eq!(data["chains"][1]["used"], false);
    assert_eq!(data["chains"][1]["steps"][1]["package"], "mathlib");
    assert_eq!(data["chains"][1]["steps"][1]["line"], 7);
    assert_eq!(data["rev"], B);
}

#[test]
fn tree_in_json() {
    let ws = Ws::new();
    let data = json_data(&ws.zan(&["--json", "tree"]));
    assert_eq!(data["root"]["name"], "app");
    assert_eq!(data["root"]["requires"][0]["name"], "mathlib");
    assert_eq!(data["packages"][0]["requires"][1]["line"], 7);
    assert_eq!(data["packages"][2]["toolchain"], "leanprover/lean4:v4.37.0");
    assert_eq!(data["not_reached"], serde_json::json!(["extra"]));
}

#[test]
fn a_missing_clone_is_named_and_not_shown_as_a_leaf() {
    let ws = Ws::new();
    fs::remove_dir_all(ws.dir.join(".lake/packages/aesop")).unwrap();
    let out = ws.zan(&["tree"]);
    let text = ok(&out);
    assert!(
        text.contains(
            "    aesop master (3333333), .lake/packages/aesop is missing, so its requires are not known\n"
        ),
        "{text}"
    );
    let err = stderr(&out);
    assert!(
        err.contains("aesop is not in .lake/packages, so zan does not know its requires"),
        "{err}"
    );
    assert!(err.contains("Run `lake build`"), "{err}");

    // mathlib's manifest set the pin before the walk met aesop, so zan
    // still knows the owner.
    let text = ok(&ws.zan(&["why", "batteries"]));
    assert!(
        text.starts_with("batteries main (2222222), pinned by lake-manifest.json of mathlib\n"),
        "{text}"
    );
    assert!(
        text.contains("zan did not read all requires of these packages"),
        "{text}"
    );
    assert!(
        text.contains("  aesop: .lake/packages/aesop is missing"),
        "{text}"
    );
}

#[test]
fn a_lakefile_lean_that_zan_cannot_read() {
    let ws = Ws::new();
    ws.write(
        ".lake/packages/mathlib/lakefile.lean",
        &format!("{MATHLIB}/- a comment with no end\n"),
    );
    let text = ok(&ws.zan(&["tree"]));
    assert!(
        text.contains(
            "  mathlib v1 (1111111), zan cannot read the requires of its lakefile.lean\n"
        ),
        "{text}"
    );
    assert!(
        text.contains("Not reached: zan did not find which package requires these.\n"),
        "{text}"
    );
    // No owner: zan does not know what mathlib requires.
    let text = ok(&ws.zan(&["why", "batteries"]));
    assert!(
        text.starts_with(
            "batteries main (2222222), pinned by lake-manifest.json\n  zan found no require of batteries\n"
        ),
        "{text}"
    );
    assert!(
        text.contains("  mathlib: zan cannot read the requires of its lakefile.lean"),
        "{text}"
    );
}

#[test]
fn names_from_files_lose_their_control_characters() {
    let ws = Ws::new();
    ws.write(
        "lake-manifest.json",
        &manifest(
            "app",
            &[entry("mathlib", M, "v1\\u001b[2J", false, "lakefile")],
        ),
    );
    let text = ok(&ws.zan(&["tree"]));
    assert!(!text.contains('\u{1b}'), "{text:?}");
    assert!(text.contains("mathlib v1[2J (1111111)"), "{text}");
}

#[test]
fn errors_of_why() {
    let ws = Ws::new();
    let out = ws.zan(&["why", "batterie"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(
        err.contains("batterie is not a package of lake-manifest.json"),
        "{err}"
    );
    assert!(err.contains("Did you mean batteries?"), "{err}");

    let out = ws.zan(&["why", "Mathlib.Data.Nat"]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stderr(&out).contains("takes a package name"));

    fs::remove_file(ws.dir.join("lake-manifest.json")).unwrap();
    let out = ws.zan(&["tree"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("Run `zan update` to make it"),
        "{}",
        stderr(&out)
    );
}
