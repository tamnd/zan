//! `zan new` and `zan init`. The toolchains are directories with an empty
//! `bin/lean`, and on Unix a `bin/lake` script that records its arguments.
//! No test uses the network.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod common;

use common::recorded;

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

    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        Command::new(BIN)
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
            .env("ELAN_HOME", self.root.join("elan"))
            .output()
            .unwrap()
    }

    fn dir(&self, rel: &str) -> PathBuf {
        let dir = rel
            .split('/')
            .fold(self.root.clone(), |path, part| path.join(part));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Make an installed toolchain of zan, with an empty `bin/lean`.
    fn installed(&self, release: &str) -> PathBuf {
        let bin = self.dir(&format!(
            "cache/toolchains-v1/leanprover--lean4---{release}/bin"
        ));
        fs::write(
            bin.join(format!("lean{}", std::env::consts::EXE_SUFFIX)),
            "",
        )
        .unwrap();
        bin.parent().unwrap().to_path_buf()
    }

    /// Give the toolchain a `bin/lake` that writes its arguments and its
    /// toolchain to `lake-args.txt` in the current directory.
    #[cfg(unix)]
    fn fake_lake(&self, release: &str) {
        common::write_program(
            &self.installed(release).join("bin/lake"),
            "#!/bin/sh\necho \"$@\" >> lake-args.txt\necho \"$ELAN_TOOLCHAIN\" >> lake-args.txt\n",
        );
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
    text(&out.stderr)
}

/// The files under `dir`, without `.git`, by relative path with `/`.
fn tree(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, files: &mut BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.file_name().is_some_and(|name| name == ".git") {
                continue;
            }
            if path.is_dir() {
                walk(root, &path, files);
            } else {
                let rel = path.strip_prefix(root).unwrap();
                let rel: Vec<String> = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect();
                files.insert(rel.join("/"), fs::read(&path).unwrap());
            }
        }
    }
    let mut files = BTreeMap::new();
    walk(dir, dir, &mut files);
    files
}

fn golden(case: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../zan-lakefile/tests/golden/new")
        .join(case)
}

fn git_works() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

#[test]
fn new_writes_the_files_of_lake() {
    let home = Home::new();
    home.installed("v4.36.0");
    for template in ["std", "exe", "lib", "math-lax", "math"] {
        for lang in ["toml", "lean"] {
            let case = format!("{template}-{lang}");
            let cwd = home.dir(&format!("work/{case}"));
            let mut args = vec![
                "+v4.36.0",
                "--offline",
                "new",
                "hello",
                "--template",
                template,
            ];
            if lang == "lean" {
                args.push("--lean");
            }
            let stderr = ok(&home.run(&cwd, &args));
            assert!(stderr.contains("Created project `hello`"), "{stderr}");
            assert!(
                stderr.contains("Toolchain leanprover/lean4:v4.36.0 (installed)"),
                "{stderr}"
            );
            let made = cwd.join("hello");
            assert_eq!(tree(&made), tree(&golden(&case)), "{case}");
            if git_works() {
                assert!(made.join(".git").is_dir(), "{case}");
            }
        }
    }
}

#[test]
fn init_refuses_a_lakefile() {
    let home = Home::new();
    home.installed("v4.36.0");
    let dir = home.dir("pkg");
    let stderr = ok(&home.run(&dir, &["+v4.36.0", "init", "--template", "lib"]));
    assert!(stderr.contains("Created project `pkg` at ."), "{stderr}");
    assert!(stderr.contains("Ready: lake build"), "{stderr}");
    assert!(dir.join("Pkg/Basic.lean").is_file());

    let out = home.run(&dir, &["+v4.36.0", "init"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains("Z0301"), "{}", text(&out.stderr));
}

#[test]
fn a_reserved_name_is_refused() {
    let home = Home::new();
    home.installed("v4.36.0");
    let out = home.run(&home.root, &["+v4.36.0", "new", "Lean"]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = text(&out.stderr);
    assert!(stderr.contains("Z0315"), "{stderr}");
    assert!(!home.root.join("Lean").exists());
}

#[test]
fn mathlib_needs_a_mathlib_template() {
    let home = Home::new();
    let out = home.run(&home.root, &["new", "x", "--mathlib", "--template", "std"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stderr).contains("--template math"));
    assert!(!home.root.join("x").exists());
}

#[test]
fn json_writes_one_event() {
    let home = Home::new();
    home.installed("v4.36.0");
    let out = home.run(&home.root, &["+v4.36.0", "--json", "new", "hello"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    let events: Vec<serde_json::Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let created: Vec<&serde_json::Value> = events
        .iter()
        .filter(|e| e["type"] == "project.created")
        .collect();
    assert_eq!(created.len(), 1, "{stdout}");
    let event = created[0];
    assert_eq!(event["name"], "hello");
    assert_eq!(event["template"], "std");
    assert_eq!(event["config"], "lakefile.toml");
    assert_eq!(event["toolchain"], "leanprover/lean4:v4.36.0");
    assert_eq!(event["installed"], true);
    assert!(
        event["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f == "lakefile.toml")
    );
}

#[test]
fn the_toolchain_of_the_directory_is_used() {
    let home = Home::new();
    let parent = home.dir("parent");
    fs::write(parent.join("lean-toolchain"), "leanprover/lean4:v4.37.1\n").unwrap();
    let stderr = ok(&home.run(&parent, &["--offline", "new", "child"]));
    assert!(
        stderr.contains("Toolchain leanprover/lean4:v4.37.1 (not installed)"),
        "{stderr}"
    );
    assert_eq!(
        fs::read_to_string(parent.join("child/lean-toolchain")).unwrap(),
        "leanprover/lean4:v4.37.1\n"
    );
}

#[test]
fn stable_is_the_default() {
    let home = Home::new();
    let list = home.run(&home.root, &["toolchain", "list"]);
    let stdout = text(&list.stdout);
    let stable = stdout
        .split("Available: stable ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap()
        .to_owned();
    let stderr = ok(&home.run(&home.root, &["--offline", "new", "fresh"]));
    assert!(stderr.contains("(not installed)"), "{stderr}");
    assert_eq!(
        fs::read_to_string(home.root.join("fresh/lean-toolchain")).unwrap(),
        format!("leanprover/lean4:{stable}\n")
    );
}

#[test]
fn a_mathlib_tag_selects_the_release() {
    let home = Home::new();
    let stderr = ok(&home.run(
        &home.root,
        &["--offline", "new", "fermat", "--mathlib=v4.36.0"],
    ));
    assert!(stderr.contains("did not get Mathlib"), "{stderr}");
    let dir = home.root.join("fermat");
    assert_eq!(
        fs::read_to_string(dir.join("lean-toolchain")).unwrap(),
        "leanprover/lean4:v4.36.0\n"
    );
    let lakefile = fs::read_to_string(dir.join("lakefile.toml")).unwrap();
    assert!(lakefile.contains("rev = \"v4.36.0\""), "{lakefile}");
    assert!(dir.join(".github/workflows/update.yml").is_file());
}

#[cfg(unix)]
#[test]
fn mathlib_runs_lake_update() {
    let home = Home::new();
    home.fake_lake("v4.36.0");
    ok(&home.run(&home.root, &["+v4.36.0", "new", "tagged", "--mathlib"]));
    assert_eq!(
        fs::read_to_string(home.root.join("tagged/lake-args.txt")).unwrap(),
        "update --keep-toolchain\nleanprover/lean4:v4.36.0\n"
    );

    ok(&home.run(&home.root, &["+v4.36.0", "new", "head", "--mathlib=master"]));
    let dir = home.root.join("head");
    assert_eq!(
        fs::read_to_string(dir.join("lake-args.txt")).unwrap(),
        "update\nleanprover/lean4:v4.36.0\n"
    );
    let lakefile = fs::read_to_string(dir.join("lakefile.toml")).unwrap();
    assert!(lakefile.contains("rev = \"master\""), "{lakefile}");
}

#[cfg(unix)]
#[test]
fn an_old_release_runs_lake_init() {
    let home = Home::new();
    home.fake_lake("v4.30.0");
    let stderr = ok(&home.run(
        &home.root,
        &["+v4.30.0", "--offline", "new", "old", "--template", "math"],
    ));
    assert!(stderr.contains("Created project `old`"), "{stderr}");
    let dir = home.root.join("old");
    assert_eq!(
        fs::read_to_string(dir.join("lake-args.txt")).unwrap(),
        "init old math.toml --offline\nleanprover/lean4:v4.30.0\n"
    );
    // Lake wrote the files, so zan wrote none.
    assert!(!dir.join("lakefile.toml").exists());
}

// `zan gc` keeps the toolchain of a recorded project. Before the first
// `lake` in it, only `zan new` and `zan init` can record the project. The
// toolchain need not be installed.
#[test]
fn new_and_init_record_the_project() {
    let home = Home::new();
    let v36 = "leanprover/lean4:v4.36.0";
    ok(&home.run(&home.root, &["+v4.36.0", "--offline", "new", "made"]));
    let made = home.root.join("made");
    assert_eq!(
        recorded(&home.root.join("data")),
        [(made.clone(), v36.to_owned())]
    );

    let dir = home.dir("pkg");
    ok(&home.run(&dir, &["+v4.36.0", "--offline", "init"]));
    let both = [(made, v36.to_owned()), (dir.clone(), v36.to_owned())];
    assert_eq!(recorded(&home.root.join("data")), both);

    // A failed command records nothing.
    let out = home.run(&dir, &["+v4.36.0", "--offline", "init"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(recorded(&home.root.join("data")), both);
}

// A record that zan cannot write does not stop the command.
#[test]
fn new_works_when_the_record_cannot_be_written() {
    let home = Home::new();
    fs::write(home.root.join("data"), "a file, not a directory").unwrap();
    ok(&home.run(&home.root, &["+v4.36.0", "--offline", "new", "made"]));
    assert!(home.root.join("made/lakefile.toml").is_file());
}
