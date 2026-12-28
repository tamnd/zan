//! `zan toolchain show`, `which`, `pin` and `default`, with toolchains that
//! are directories with a `bin/lean`. No test uses the network.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_zan");

struct Home {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Home {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let root = PathBuf::from(
            root.to_str()
                .unwrap()
                .strip_prefix(r"\\?\")
                .unwrap_or(root.to_str().unwrap()),
        );
        Self { _tmp: tmp, root }
    }

    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        command
            .args(args)
            .current_dir(cwd)
            .env_remove("ZAN_JSON")
            .env_remove("ZAN_COLOR")
            .env_remove("ZAN_OFFLINE")
            .env_remove("ZAN_TOOLCHAIN")
            .env_remove("ELAN_TOOLCHAIN")
            .env("NO_COLOR", "1")
            .env("ZAN_HOME", self.root.join("data"))
            .env("ZAN_CACHE_DIR", self.root.join("cache"))
            .env("ZAN_CONFIG_DIR", self.root.join("config"))
            .env("ELAN_HOME", self.root.join("elan"));
        command
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        self.command(cwd, args).output().unwrap()
    }

    /// The path of `rel` under the root. Each part is joined, so that the
    /// path uses `\` on Windows, as the paths that zan prints do.
    fn path(&self, rel: &str) -> PathBuf {
        rel.split('/')
            .fold(self.root.clone(), |path, part| path.join(part))
    }

    fn dir(&self, rel: &str) -> PathBuf {
        let dir = self.path(rel);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn file(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.path(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    /// Make an installed toolchain of zan, with `bin/lean`.
    fn installed(&self, release: &str) -> PathBuf {
        let dir = format!("cache/toolchains-v1/leanprover--lean4---{release}");
        let exe = format!("lean{}", std::env::consts::EXE_SUFFIX);
        self.file(&format!("{dir}/bin/{exe}"), "");
        self.path(&dir)
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn ok(out: &Output) -> String {
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        text(&out.stdout),
        text(&out.stderr)
    );
    text(&out.stdout)
}

/// The newest stable release in the catalogue, from `toolchain list`.
fn stable(home: &Home) -> String {
    let out = home.run(&home.root, &["toolchain", "list"]);
    let stdout = ok(&out);
    let rest = stdout.split("Available: stable ").nth(1).unwrap();
    rest.split_whitespace().next().unwrap().to_owned()
}

#[test]
fn show_names_the_file() {
    let home = Home::new();
    let deep = home.dir("p/Foo");
    let file = home.file("p/lean-toolchain", "leanprover/lean4:v4.37.1\n");
    let out = home.run(&deep, &["toolchain", "show"]);
    assert_eq!(
        ok(&out),
        format!(
            "leanprover/lean4:v4.37.1 (not installed)\n  from {}\n",
            file.display()
        )
    );

    home.installed("v4.37.1");
    let out = home.run(&deep, &["toolchain", "show", "-v"]);
    // The table pads its first column, so compare the words of each line.
    let stdout = ok(&out);
    let lines: Vec<String> = stdout
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    let want = [
        "leanprover/lean4:v4.37.1 (installed)".to_owned(),
        format!("from {}", file.display()),
        "+toolchain argument not given".to_owned(),
        "ZAN_TOOLCHAIN unset".to_owned(),
        "ELAN_TOOLCHAIN unset".to_owned(),
        format!(
            "{} override: none \u{b7} lean-toolchain: none \u{b7} leanpkg.toml: none",
            deep.display()
        ),
        format!(
            "{} override: none \u{b7} lean-toolchain: \"leanprover/lean4:v4.37.1\" \u{2190} chosen",
            file.parent().unwrap().display()
        ),
        "default none (not consulted)".to_owned(),
    ];
    assert_eq!(lines, want, "{stdout}");
}

#[test]
fn show_with_the_environment_and_an_argument() {
    let home = Home::new();
    let cwd = home.dir("p");
    home.file("p/lean-toolchain", "v4.37.1\n");
    let stable = stable(&home);

    let out = home
        .command(&cwd, &["toolchain", "show"])
        .env("ELAN_TOOLCHAIN", "stable")
        .output()
        .unwrap();
    assert_eq!(
        ok(&out),
        format!(
            "leanprover/lean4:{stable} (not installed)\n  from channel stable\n  set by ELAN_TOOLCHAIN in the environment\n"
        )
    );

    let out = home
        .command(&cwd, &["+v4.36.0", "toolchain", "show"])
        .env("ZAN_TOOLCHAIN", "v4.35.0")
        .output()
        .unwrap();
    assert_eq!(
        ok(&out),
        "leanprover/lean4:v4.36.0 (not installed)\n  set by the +toolchain argument\n"
    );
    let out = home
        .command(&cwd, &["toolchain", "show"])
        .env("ZAN_TOOLCHAIN", "v4.35.0")
        .output()
        .unwrap();
    assert!(ok(&out).ends_with("  set by ZAN_TOOLCHAIN in the environment\n"));
}

#[test]
fn show_json() {
    let home = Home::new();
    let cwd = home.dir("p");
    let file = home.file("p/lean-toolchain", "v4.37.1\n");
    let path = home.installed("v4.37.1");
    let out = home.run(&cwd, &["--json", "toolchain", "show"]);
    let line = ok(&out);
    let event: serde_json::Value = serde_json::from_str(line.lines().next().unwrap()).unwrap();
    assert_eq!(event["type"], "toolchain.active");
    assert_eq!(event["name"], "leanprover/lean4:v4.37.1");
    assert_eq!(event["channel"], serde_json::Value::Null);
    assert_eq!(event["reason"]["kind"], "toolchain-file");
    assert_eq!(event["reason"]["path"], file.display().to_string());
    assert_eq!(event["installed"], true);
    assert_eq!(event["path"], path.display().to_string());
    assert_eq!(event["source"], "zan");
}

#[test]
fn show_without_a_toolchain_fails() {
    let home = Home::new();
    let cwd = home.dir("p");
    let out = home.run(&cwd, &["toolchain", "show"]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = text(&out.stderr);
    assert!(
        stderr.starts_with("error[Z0310]: no toolchain is set"),
        "{stderr}"
    );
    assert!(stderr.contains("zan toolchain default stable"), "{stderr}");

    home.file("p/lean-toolchain", "not a name\n");
    let out = home.run(&cwd, &["toolchain", "show"]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = text(&out.stderr);
    assert!(stderr.starts_with("error[Z0310]: `"), "{stderr}");
    assert!(stderr.contains("names `not a name`"), "{stderr}");
}

#[test]
fn which_gives_the_program() {
    let home = Home::new();
    let cwd = home.dir("p");
    home.file("p/lean-toolchain", "v4.37.1\n");
    let dir = home.installed("v4.37.1");
    let out = home.run(&cwd, &["toolchain", "which", "lean"]);
    let lean = dir
        .join("bin")
        .join(format!("lean{}", std::env::consts::EXE_SUFFIX));
    assert_eq!(ok(&out), format!("{}\n", lean.display()));

    let out = home.run(&cwd, &["toolchain", "which", "nope"]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = text(&out.stderr);
    assert!(
        stderr.starts_with("error[Z0501]: `leanprover/lean4:v4.37.1` has no program `nope`"),
        "{stderr}"
    );

    // A toolchain that is not installed is installed first, and that needs
    // the network.
    home.file("p/lean-toolchain", "v4.36.0\n");
    let out = home.run(&cwd, &["--offline", "toolchain", "which", "lean"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains("Z0101"), "{}", text(&out.stderr));
}

#[test]
fn pin_writes_lean_toolchain() {
    let home = Home::new();
    let project = home.dir("p");
    let deep = home.dir("p/Foo");

    let out = home.run(&deep, &["toolchain", "pin", "v4.37.1"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).starts_with("error[Z0304]: "),
        "{}",
        text(&out.stderr)
    );

    home.file("p/lakefile.toml", "name = \"p\"\n");
    home.installed("v4.30.0");
    let out = home.run(&deep, &["toolchain", "pin", "4.30.0"]);
    ok(&out);
    let file = project.join("lean-toolchain");
    assert_eq!(
        text(&out.stderr),
        format!("Pinned leanprover/lean4:v4.30.0 in {}\n", file.display())
    );
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "leanprover/lean4:v4.30.0\n"
    );
    let out = home.run(&deep, &["toolchain", "pin", "v4.30.0"]);
    ok(&out);
    assert_eq!(
        text(&out.stderr),
        format!(
            "{} names leanprover/lean4:v4.30.0 already\n",
            file.display()
        )
    );

    // A channel is written as its release.
    let stable = stable(&home);
    home.installed(&stable);
    let out = home.run(&deep, &["toolchain", "pin", "stable"]);
    ok(&out);
    assert_eq!(
        text(&out.stderr),
        format!("Pinned stable ({stable}) in {}\n", file.display())
    );
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        format!("leanprover/lean4:{stable}\n")
    );
    let out = home.run(&deep, &["toolchain", "pin", "stable", "--channel"]);
    ok(&out);
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "leanprover/lean4:stable\n"
    );

    // A toolchain that is not installed is installed first.
    let out = home.run(&deep, &["--offline", "toolchain", "pin", "v4.36.0"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "leanprover/lean4:stable\n"
    );
}

#[test]
fn pin_override_and_unset() {
    let home = Home::new();
    let cwd = home.dir("p");
    home.file("p/lean-toolchain", "v4.36.0\n");
    home.installed("v4.37.1");

    let out = home.run(&cwd, &["toolchain", "pin", "--override", "v4.37.1"]);
    ok(&out);
    assert_eq!(
        text(&out.stderr),
        format!(
            "Set the override for {} to leanprover/lean4:v4.37.1\n",
            cwd.display()
        )
    );
    let out = home.run(&cwd, &["toolchain", "show"]);
    assert_eq!(
        ok(&out),
        format!(
            "leanprover/lean4:v4.37.1 (installed)\n  set by the override on {}\n",
            cwd.display()
        )
    );

    let other = home.dir("q");
    let out = home.run(
        &other,
        &[
            "toolchain",
            "pin",
            "--override",
            "--unset",
            "--path",
            cwd.to_str().unwrap(),
        ],
    );
    ok(&out);
    let out = home.run(&cwd, &["toolchain", "show"]);
    assert!(ok(&out).starts_with("leanprover/lean4:v4.36.0 "));

    // `--unset` needs `--override`, and no toolchain.
    let out = home.run(&cwd, &["toolchain", "pin", "--unset"]);
    assert_eq!(out.status.code(), Some(2));
    let out = home.run(
        &cwd,
        &["toolchain", "pin", "--override", "--unset", "v4.1.0"],
    );
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn default_writes_zan_toml() {
    let home = Home::new();
    let cwd = home.dir("p");
    home.installed("v4.37.1");
    let out = home.run(&cwd, &["toolchain", "default", "v4.37.1"]);
    ok(&out);
    assert_eq!(
        text(&out.stderr),
        "The default toolchain is leanprover/lean4:v4.37.1\n"
    );
    assert_eq!(
        fs::read_to_string(home.root.join("config/zan.toml")).unwrap(),
        "[toolchain]\ndefault = \"leanprover/lean4:v4.37.1\"\n"
    );
    let out = home.run(&cwd, &["toolchain", "show"]);
    assert_eq!(
        ok(&out),
        format!(
            "leanprover/lean4:v4.37.1 (installed)\n  the default toolchain in {}\n",
            home.root.join("config").join("zan.toml").display()
        )
    );

    // The default of elan is next.
    home.file(
        "elan/settings.toml",
        "default_toolchain = \"leanprover/lean4:v4.36.0\"\nversion = \"12\"\n",
    );
    let out = home.run(&cwd, &["toolchain", "default", "none"]);
    ok(&out);
    let out = home.run(&cwd, &["toolchain", "show"]);
    assert!(
        ok(&out).starts_with(
            "leanprover/lean4:v4.36.0 (not installed)\n  the default toolchain of elan in "
        ),
        "{}",
        text(&out.stdout)
    );
}

// `zan gc` keeps the toolchain of a recorded project, so `pin` records it.
// The commands that only read record nothing.
#[test]
fn pin_records_the_project() {
    let home = Home::new();
    home.installed("v4.37.1");
    home.file("p/lakefile.toml", "name = \"p\"\n");
    home.file("p/lean-toolchain", "leanprover/lean4:v4.37.1\n");
    let deep = home.dir("p/Foo");
    let journal = home.path("data/projects.journal");
    ok(&home.run(&deep, &["toolchain", "show"]));
    ok(&home.run(&deep, &["toolchain", "which", "lean"]));
    ok(&home.run(&deep, &["toolchain", "list"]));
    assert!(!journal.exists());

    ok(&home.run(&deep, &["toolchain", "pin", "v4.37.1"]));
    let text = fs::read_to_string(&journal).unwrap();
    assert_eq!(text.lines().count(), 1, "{text}");
    let used: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
    assert_eq!(used["path"], home.path("p").display().to_string());
    assert_eq!(used["toolchain"], "leanprover/lean4:v4.37.1");
}
