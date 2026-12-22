//! Tests for `zan doctor`. Each test makes a home with zan, its proxies and
//! an install receipt, and runs that copy of zan with a clean environment.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod common;

const BIN: &str = env!("CARGO_BIN_EXE_zan");
const EXE: &str = std::env::consts::EXE_SUFFIX;

/// A home directory with zan in `bin/`.
struct Home {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Home {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        // Windows gives `\\?\C:\...`, and zan shows `C:\...`.
        let root = match root.to_str().and_then(|r| r.strip_prefix(r"\\?\")) {
            Some(plain) => PathBuf::from(plain),
            None => root,
        };
        let home = Self { _tmp: tmp, root };
        for name in ["zan", "lean", "lake"] {
            let path = home.dir("bin").join(format!("{name}{EXE}"));
            common::place(Path::new(BIN), &path);
        }
        let receipt = serde_json::json!({
            "schema": 1,
            "installer": "install.sh",
            "version": env!("CARGO_PKG_VERSION"),
            "target": "test",
            "install_dir": home.root.join("bin"),
            "binary": format!("zan{EXE}"),
            "proxies": ["zanx", "lean", "lake"],
            "path_edits": [],
        });
        home.file("data/receipt.json", &receipt.to_string());
        home.dir("work");
        home
    }

    /// Make an empty store in `cache/`.
    fn store(&self) {
        self.file("cache/VERSION", "1\n");
        self.file(
            "cache/CACHEDIR.TAG",
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        );
    }

    fn dir(&self, rel: &str) -> PathBuf {
        let dir = self.root.join(rel);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn file(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    /// Run `bin/zan doctor` in `cwd` with `PATH` set to `path`.
    fn doctor(&self, cwd: &Path, path: &[PathBuf], args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut command = Command::new(self.root.join("bin").join(format!("zan{EXE}")));
        command
            .arg("doctor")
            .args(args)
            .current_dir(cwd)
            .env_clear();
        for name in ["SystemRoot", "SYSTEMROOT", "windir", "TEMP", "TMP"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
            .env("PATH", std::env::join_paths(path).unwrap())
            .env("HOME", &self.root)
            .env("USERPROFILE", &self.root)
            .env("ZAN_HOME", self.root.join("data"))
            .env("ZAN_CACHE_DIR", self.root.join("cache"))
            .env("ZAN_CONFIG_DIR", self.root.join("config"))
            .env("ELAN_HOME", self.root.join("elan"))
            .env("XDG_CONFIG_HOME", self.root.join(".config"))
            .env("XDG_DATA_HOME", self.root.join(".local/share"))
            .env("SHELL", "/bin/sh")
            .env("LANG", "C.UTF-8")
            .env("NO_COLOR", "1");
        for (name, value) in env {
            command.env(name, value);
        }
        command.output().unwrap()
    }

    /// Run `zan doctor` in `work/` with only `bin/` on `PATH`.
    fn run(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        self.doctor(&self.root.join("work"), &[self.root.join("bin")], args, env)
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The lines of the checks with a problem.
fn problems(out: &str) -> Vec<&str> {
    out.lines().filter(|l| l.starts_with("  ✗")).collect()
}

#[test]
fn a_clean_install_has_no_problems() {
    let home = Home::new();
    let out = home.run(&[], &[]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert!(problems(&stdout).is_empty(), "{stdout}");
    let first = stdout.lines().next().unwrap();
    assert!(
        first.starts_with(&format!("zan {} (installer, ", env!("CARGO_PKG_VERSION"))),
        "{stdout}"
    );
    for line in [
        "  ✓ install: installed by install.sh",
        "  ✓ PATH: lean, lake resolve to zan",
        "  ✓ elan: elan is not installed",
        "  ✓ toolchains: no toolchains of zan",
        "  ✓ store: ",
        "  ✓ project: ",
        "  ✓ system: ",
        "  ✓ network: no proxy variables",
    ] {
        assert!(stdout.contains(line), "missing {line:?} in\n{stdout}");
    }
    let last = stdout.lines().last().unwrap();
    assert!(last.starts_with("0 problems, "), "{stdout}");
    assert!(
        last.ends_with("Network checks skipped; run `zan doctor --network` to include them."),
        "{stdout}"
    );
    assert_eq!(text(&out.stderr), "");
}

#[test]
fn a_lake_before_zan_on_path_is_a_problem() {
    let home = Home::new();
    let other = home.dir("other");
    home.file(&format!("other/lake{EXE}"), "not zan");
    let out = home.doctor(
        &home.root.join("work"),
        &[other, home.root.join("bin")],
        &[],
        &[],
    );
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    let problems = problems(&stdout);
    assert_eq!(problems.len(), 1, "{stdout}");
    assert!(problems[0].contains("comes before"), "{stdout}");
    assert!(
        stdout.contains("  ✓ PATH: lean resolves to zan"),
        "{stdout}"
    );
    assert!(stdout.contains("      fix: move "), "{stdout}");
    assert!(
        stdout.lines().last().unwrap().starts_with("1 problem, "),
        "{stdout}"
    );

    let out = home.doctor(
        &home.root.join("work"),
        &[home.root.join("other"), home.root.join("bin")],
        &[],
        &[("ZAN_JSON", "1")],
    );
    assert_eq!(out.status.code(), Some(1));
    let stdout = text(&out.stdout);
    let result: serde_json::Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(result["type"], "result");
    assert_eq!(result["ok"], false);
    assert_eq!(result["exit_code"], 1);
    assert_eq!(result["summary"]["problems"], 1);
    let data = result["data"].as_array().unwrap();
    let shadowed: Vec<_> = data.iter().filter(|c| c["status"] == "fail").collect();
    assert_eq!(shadowed.len(), 1, "{stdout}");
    assert_eq!(shadowed[0]["area"], "PATH");
    assert_eq!(shadowed[0]["check"], "shadowed");
    assert_eq!(shadowed[0]["code"], "Z0511");
    assert!(shadowed[0]["fix"].as_str().unwrap().starts_with("move "));
    for check in data {
        for key in ["area", "check", "status", "detail", "fix"] {
            assert!(check.get(key).is_some(), "{key} in {check}");
        }
    }
}

#[test]
fn zan_not_on_path_is_a_problem() {
    let home = Home::new();
    let out = home.doctor(&home.root.join("work"), &[home.dir("empty")], &[], &[]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert!(stdout.contains("bin is not on PATH"), "{stdout}");
    assert!(
        stdout.contains("  ! PATH: lean, lake are not on PATH"),
        "{stdout}"
    );
}

#[test]
fn without_utf8_the_symbols_are_words() {
    let home = Home::new();
    let out = home.run(&[], &[("LANG", "C")]);
    let stdout = text(&out.stdout);
    if cfg!(windows) {
        assert!(stdout.contains("  ✓ PATH: "), "{stdout}");
    } else {
        assert!(stdout.contains("  ok   PATH: "), "{stdout}");
        assert!(!stdout.contains('✓'), "{stdout}");
    }
}

#[test]
fn a_channel_in_lean_toolchain_is_a_warning() {
    let home = Home::new();
    home.file("proj/lakefile.toml", "name = \"proj\"\n");
    home.file("proj/lean-toolchain", "leanprover/lean4:stable\n");
    let out = home.doctor(&home.root.join("proj"), &[home.root.join("bin")], &[], &[]);
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("  ! project: lean-toolchain names the channel stable, not a version"),
        "{stdout}"
    );
    assert!(
        stdout.contains("fix: `zan toolchain pin stable` writes the release"),
        "{stdout}"
    );
    assert!(
        stdout.contains("lakefile.toml, no lake-manifest.json yet"),
        "{stdout}"
    );
}

#[test]
fn a_bad_manifest_is_a_problem() {
    let home = Home::new();
    home.file("proj/lakefile.lean", "import Lake\n");
    home.file("proj/lean-toolchain", "leanprover/lean4:v4.21.0\n");
    home.file("proj/lake-manifest.json", "{");
    home.dir("proj/.lake");
    home.store();
    let out = home.doctor(&home.root.join("proj"), &[home.root.join("bin")], &[], &[]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    let problems = problems(&stdout);
    assert_eq!(problems.len(), 1, "{stdout}");
    assert!(problems[0].starts_with("  ✗ project: "), "{stdout}");
    assert!(
        stdout.contains("toolchain leanprover/lean4:v4.21.0"),
        "{stdout}"
    );
    assert!(stdout.contains("  ✓ link mode: "), "{stdout}");
    let left: Vec<_> = fs::read_dir(home.root.join("proj/.lake"))
        .unwrap()
        .collect();
    assert!(left.is_empty(), "the probe left {left:?}");
}

#[test]
fn the_store_is_checked() {
    let home = Home::new();
    home.store();
    home.dir("cache/objects-v9");
    let out = home.run(&[], &[]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert!(
        stdout.contains("0 objects re-hashed, all valid"),
        "{stdout}"
    );
    assert!(
        stdout.contains("  ! store: objects-v9 in the store are not known"),
        "{stdout}"
    );
    assert!(stdout.contains("  ✓ link mode: "), "{stdout}");
    assert_eq!(
        fs::read_dir(home.root.join("cache/tmp")).unwrap().count(),
        0
    );

    fs::remove_file(home.root.join("cache/CACHEDIR.TAG")).unwrap();
    let out = home.run(&[], &[]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert!(problems(&stdout)[0].starts_with("  ✗ store: "), "{stdout}");
}

#[test]
fn missing_completions_are_a_warning() {
    let home = Home::new();
    let shell = [("SHELL", "/usr/bin/fish")];
    let out = home.run(&[], &shell);
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("  ! completions: no fish completions for zan"),
        "{stdout}"
    );
    assert!(
        stdout.contains("fix: `zan generate-shell-completion fish > "),
        "{stdout}"
    );
    home.file(".config/fish/completions/zan.fish", "complete -c zan\n");
    let out = home.run(&[], &shell);
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("  ✓ completions: fish completions in "),
        "{stdout}"
    );
}

#[test]
fn the_report_has_no_home_directory() {
    let home = Home::new();
    let out = home.run(&["--report"], &[("USER", "doctor-test-user")]);
    let stdout = text(&out.stdout);
    assert!(stdout.starts_with("### zan doctor report\n"), "{stdout}");
    assert!(stdout.contains("\n```text\nzan "), "{stdout}");
    assert!(
        stdout.contains("PATH: lean, lake resolve to zan"),
        "{stdout}"
    );
    let root = home.root.to_string_lossy();
    assert!(!stdout.contains(root.as_ref()), "{stdout}");
    assert!(stdout.contains('~'), "{stdout}");
}

#[test]
fn network_checks_need_the_flag() {
    let home = Home::new();
    let out = home.run(&["--network"], &[("ZAN_OFFLINE", "1")]);
    let stdout = text(&out.stdout);
    assert!(stdout.contains("  ! install: --offline is set"), "{stdout}");
    assert!(!stdout.contains("Network checks skipped"), "{stdout}");
}

#[test]
fn a_bad_lock_timeout_is_a_warning() {
    let home = Home::new();
    let out = home.run(&[], &[("ZAN_LOCK_TIMEOUT", "soon")]);
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("  ! system: ZAN_LOCK_TIMEOUT=soon is not a time"),
        "{stdout}"
    );
    let out = home.run(&[], &[("ZAN_LOCK_TIMEOUT", "30m")]);
    assert!(
        !text(&out.stdout).contains("ZAN_LOCK_TIMEOUT"),
        "{}",
        text(&out.stdout)
    );
}

#[test]
fn a_damaged_record_of_projects_is_z0517() {
    let home = Home::new();
    home.file("data/projects.json", "{\"projects\": [");
    let out = home.run(&[], &[("ZAN_JSON", "1")]);
    let stdout = text(&out.stdout);
    let result: serde_json::Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    let data = result["data"].as_array().unwrap();
    let record: Vec<_> = data.iter().filter(|c| c["check"] == "projects").collect();
    assert_eq!(record.len(), 1, "{stdout}");
    assert_eq!(record[0]["status"], "warn");
    assert_eq!(record[0]["code"], "Z0517");
    let detail = record[0]["detail"].as_str().unwrap();
    assert!(detail.contains("projects.json"), "{detail}");
    assert!(detail.contains("`zan gc` removes nothing"), "{detail}");
    assert!(
        record[0]["fix"]
            .as_str()
            .unwrap()
            .starts_with("correct the file")
    );
    // A warning is not a problem.
    assert_eq!(out.status.code(), Some(0), "{stdout}");
}
