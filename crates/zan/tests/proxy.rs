//! The proxies, with toolchains whose programs are shell scripts. No test
//! uses the network.

#![cfg(unix)]

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_zan");

/// A script that writes its arguments and its environment.
const SCRIPT: &str = r#"#!/bin/sh
for arg in "$@"; do printf 'arg:%s\n' "$arg"; done
printf 'ELAN_TOOLCHAIN=%s\n' "$ELAN_TOOLCHAIN"
printf 'ZAN_TOOLCHAIN=%s\n' "$ZAN_TOOLCHAIN"
printf 'LEAN_RECURSION_COUNT=%s\n' "$LEAN_RECURSION_COUNT"
printf 'PATH=%s\n' "$PATH"
printf 'LAKE_CACHE_DIR=%s\n' "${LAKE_CACHE_DIR-unset}"
printf 'ELAN=%s\n' "${ELAN-unset}"
printf 'LAKE=%s\n' "${LAKE-unset}"
if [ -n "$SIGNAL" ]; then kill -"$SIGNAL" $$; fi
exit "${EXIT:-0}"
"#;

struct Home {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Home {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        Self { _tmp: tmp, root }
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

    fn script(&self, rel: &str) -> PathBuf {
        let path = self.file(rel, SCRIPT);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// Make an installed toolchain of zan whose `lean` is the script.
    fn installed(&self, release: &str) -> PathBuf {
        let dir = format!("cache/toolchains-v1/leanprover--lean4---{release}");
        self.script(&format!("{dir}/bin/lean"));
        self.root.join(dir)
    }

    /// Make an installed toolchain whose `program` is the shell script
    /// `body`.
    fn program(&self, release: &str, program: &str, body: &str) {
        self.installed(release);
        let dir = format!("cache/toolchains-v1/leanprover--lean4---{release}");
        let path = self.file(
            &format!("{dir}/bin/{program}"),
            &format!("#!/bin/sh\n{body}"),
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Put zan in `dir` with the name `name`.
    fn proxy(&self, dir: &str, name: &str) -> PathBuf {
        let path = self.dir(dir).join(name);
        if fs::hard_link(BIN, &path).is_err() {
            fs::copy(BIN, &path).unwrap();
        }
        path
    }

    fn command(&self, program: &Path, cwd: &Path, path: &[&Path]) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(cwd)
            .env_remove("ZAN_JSON")
            .env_remove("ZAN_COLOR")
            .env_remove("ZAN_OFFLINE")
            .env_remove("ZAN_TOOLCHAIN")
            .env_remove("ELAN_TOOLCHAIN")
            .env_remove("LEAN_RECURSION_COUNT")
            .env_remove("ELAN_NO_OVERRIDE_NOTICE")
            .env_remove("ZAN_NO_OVERRIDE_NOTICE")
            .env_remove("LAKE_CACHE_DIR")
            .env_remove("LAKE")
            .env_remove("ELAN")
            .env_remove("XDG_CACHE_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env("HOME", self.root.join("home"))
            .env("NO_COLOR", "1")
            .env("ZAN_CACHE_DIR", self.root.join("cache"))
            .env("ZAN_CONFIG_DIR", self.root.join("config"))
            .env("ELAN_HOME", self.root.join("elan"))
            .env(
                "PATH",
                std::env::join_paths(
                    path.iter()
                        .copied()
                        .chain([Path::new("/usr/bin"), Path::new("/bin")]),
                )
                .unwrap(),
            );
        command
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn ok(out: &Output) -> String {
    assert!(
        out.status.success(),
        "status: {:?}\nstdout: {}\nstderr: {}",
        out.status,
        text(&out.stdout),
        text(&out.stderr)
    );
    text(&out.stdout)
}

fn line<'a>(stdout: &'a str, key: &str) -> &'a str {
    stdout
        .lines()
        .find_map(|line| line.strip_prefix(key))
        .unwrap_or_else(|| panic!("no {key} in {stdout}"))
}

#[test]
fn the_program_gets_the_arguments_and_the_environment() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "leanprover/lean4:v4.37.1\n");
    home.installed("v4.37.1");
    let lean = home.proxy("bin", "lean");
    let bin = lean.parent().unwrap();

    let out = home
        .command(&lean, &project, &[bin])
        .args([
            OsStr::new("a b"),
            OsStr::new("--run"),
            OsStr::new(""),
            OsStr::from_bytes(b"x\xffy"),
        ])
        .output()
        .unwrap();
    ok(&out);
    assert!(out.stderr.is_empty(), "{}", text(&out.stderr));
    let mut want = b"arg:a b\narg:--run\narg:\narg:x\xffy\n".to_vec();
    want.extend_from_slice(b"ELAN_TOOLCHAIN=leanprover/lean4:v4.37.1\n");
    assert!(out.stdout.starts_with(&want), "{}", text(&out.stdout));
    let stdout = text(&out.stdout);
    assert_eq!(line(&stdout, "ZAN_TOOLCHAIN="), "leanprover/lean4:v4.37.1");
    assert_eq!(line(&stdout, "LEAN_RECURSION_COUNT="), "1");
    let path = line(&stdout, "PATH=");
    assert_eq!(
        path.split(':').next(),
        Some(bin.to_str().unwrap()),
        "{path}"
    );
}

#[test]
fn the_exit_status_passes_through() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.37.1\n");
    home.installed("v4.37.1");
    let lean = home.proxy("bin", "lean");
    let bin = lean.parent().unwrap();

    let out = home
        .command(&lean, &project, &[bin])
        .env("EXIT", "42")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(42));

    let out = home
        .command(&lean, &project, &[bin])
        .env("SIGNAL", "SEGV")
        .output()
        .unwrap();
    assert_eq!(out.status.signal(), Some(11), "{:?}", out.status);
}

#[test]
fn a_plus_argument_selects_the_toolchain() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.37.1\n");
    home.installed("v4.37.1");
    home.installed("v4.36.0");
    let lean = home.proxy("bin", "lean");
    let bin = lean.parent().unwrap();

    let out = home
        .command(&lean, &project, &[bin])
        .args(["+v4.36.0", "x"])
        .output()
        .unwrap();
    let stdout = ok(&out);
    assert!(
        stdout.starts_with("arg:x\nELAN_TOOLCHAIN=leanprover/lean4:v4.36.0\n"),
        "{stdout}"
    );

    let out = home
        .command(&lean, &project, &[bin])
        .arg("+")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn an_override_prints_the_notes_of_elan() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.37.1\n");
    home.installed("v4.36.0");
    home.installed("v4.37.1");
    let lean = home.proxy("bin", "lean");
    let bin = lean.parent().unwrap();
    home.file(
        "config/overrides.toml",
        &format!(
            "[overrides]\n\"{}\" = \"leanprover/lean4:v4.36.0\"\n",
            project.display()
        ),
    );

    let out = home.command(&lean, &project, &[bin]).output().unwrap();
    let stdout = ok(&out);
    assert!(
        stdout.contains("ELAN_TOOLCHAIN=leanprover/lean4:v4.36.0\n"),
        "{stdout}"
    );
    let dir = project.display();
    assert_eq!(
        text(&out.stderr),
        format!(
            "note: using toolchain 'leanprover/lean4:v4.36.0' from override set on '{dir}'\n\
             note: to remove: zan toolchain pin --override --unset --path '{dir}' | to suppress: ELAN_NO_OVERRIDE_NOTICE=1\n"
        )
    );

    let out = home
        .command(&lean, &project, &[bin])
        .env("ELAN_NO_OVERRIDE_NOTICE", "1")
        .output()
        .unwrap();
    ok(&out);
    assert!(out.stderr.is_empty(), "{}", text(&out.stderr));

    // The override of elan names the command of elan.
    fs::remove_file(home.root.join("config/overrides.toml")).unwrap();
    home.file(
        "elan/settings.toml",
        &format!(
            "version = \"12\"\n\n[overrides]\n\"{}\" = \"leanprover/lean4:v4.36.0\"\n",
            project.display()
        ),
    );
    let out = home.command(&lean, &project, &[bin]).output().unwrap();
    ok(&out);
    assert!(
        text(&out.stderr).contains(&format!(
            "note: to remove: elan override unset --path '{dir}' |"
        )),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn a_missing_program_comes_from_path() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.37.1\n");
    home.installed("v4.37.1");
    let tool = home.proxy("bin", "leanfoo");
    let bin = tool.parent().unwrap();

    // Only the proxy has the name: the proxy does not run itself.
    let out = home.command(&tool, &project, &[bin]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = text(&out.stderr);
    assert!(
        stderr.starts_with("error[Z0501]: `leanprover/lean4:v4.37.1` has no program `leanfoo`"),
        "{stderr}"
    );

    let other = home.script("other/leanfoo");
    let out = home
        .command(&tool, &project, &[bin, other.parent().unwrap()])
        .arg("x")
        .output()
        .unwrap();
    let stdout = ok(&out);
    assert!(
        stdout.starts_with("arg:x\nELAN_TOOLCHAIN=leanprover/lean4:v4.37.1\n"),
        "{stdout}"
    );
    assert_eq!(line(&stdout, "LEAN_RECURSION_COUNT="), "1");
}

#[test]
fn proxies_that_call_each_other_stop() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.37.1\n");
    home.installed("v4.37.1");
    let first = home.proxy("bin", "leanfoo");
    let second = home.proxy("bin2", "leanfoo");
    let out = home
        .command(
            &first,
            &project,
            &[first.parent().unwrap(), second.parent().unwrap()],
        )
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = text(&out.stderr);
    assert!(stderr.starts_with("error[Z0501]: "), "{stderr}");
    assert!(stderr.contains("`LEAN_RECURSION_COUNT` is 5"), "{stderr}");
}

#[test]
fn a_toolchain_that_is_not_installed_is_installed() {
    let home = Home::new();
    let project = home.dir("p");
    let file = home.file("p/lean-toolchain", "v4.36.0\n");
    let lean = home.proxy("bin", "lean");
    let bin = lean.parent().unwrap();
    let out = home
        .command(&lean, &project, &[bin])
        .env("ZAN_OFFLINE", "1")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = text(&out.stderr);
    assert!(
        stderr.starts_with(&format!(
            "note: installing leanprover/lean4:v4.36.0, from {}\n",
            file.display()
        )),
        "{stderr}"
    );
    assert!(stderr.contains("Z0101"), "{stderr}");
}

#[test]
fn no_toolchain_is_an_error() {
    let home = Home::new();
    let project = home.dir("p");
    let lean = home.proxy("bin", "lean");
    let out = home
        .command(&lean, &project, &[lean.parent().unwrap()])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).starts_with("error[Z0310]: "),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn lake_uses_the_cache_of_zan_and_no_elan() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.37.1\n");
    home.installed("v4.37.1");
    home.script("cache/toolchains-v1/leanprover--lean4---v4.37.1/bin/lake");
    let lake = home.proxy("bin", "lake");
    let bin = lake.parent().unwrap();

    let out = home
        .command(&lake, &project, &[bin])
        .arg("build")
        .output()
        .unwrap();
    let stdout = ok(&out);
    assert!(stdout.starts_with("arg:build\n"), "{stdout}");
    let cache = home.root.join("cache/lake-v1");
    assert_eq!(line(&stdout, "LAKE_CACHE_DIR="), cache.to_str().unwrap());
    assert_eq!(line(&stdout, "ELAN="), "");

    // A value of the user stays, also an empty value.
    for value in ["", "/x"] {
        let out = home
            .command(&lake, &project, &[bin])
            .env("LAKE_CACHE_DIR", value)
            .output()
            .unwrap();
        assert_eq!(line(&ok(&out), "LAKE_CACHE_DIR="), value);
    }

    // The exit status and the signal of Lake pass through.
    let out = home
        .command(&lake, &project, &[bin])
        .env("EXIT", "42")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(42));
    let out = home
        .command(&lake, &project, &[bin])
        .env("SIGNAL", "TERM")
        .output()
        .unwrap();
    assert_eq!(out.status.signal(), Some(15), "{:?}", out.status);
}

#[test]
fn lake_runs_again_when_it_changes_the_toolchain() {
    let home = Home::new();
    let project = home.dir("p");
    let file = home.file("p/lean-toolchain", "v4.36.0\n");
    // As Lake does: write the new toolchain, and stop with exit code 4.
    home.program(
        "v4.36.0",
        "lake",
        "echo \"old $*\"; echo v4.37.1 > lean-toolchain; exit 4\n",
    );
    home.program("v4.37.1", "lake", "echo \"new $*\"\n");
    let lake = home.proxy("bin", "lake");
    let bin = lake.parent().unwrap();

    let out = home
        .command(&lake, &project, &[bin])
        .args(["update", "x"])
        .output()
        .unwrap();
    assert_eq!(ok(&out), "old update x\nnew update x\n");
    assert_eq!(
        text(&out.stderr),
        "note: Lake changed the toolchain from leanprover/lean4:v4.36.0 \
         to leanprover/lean4:v4.37.1, so zan runs Lake again\n"
    );

    // Exit code 4 with the same toolchain is the result of Lake.
    home.program("v4.37.1", "lake", "echo same; exit 4\n");
    let out = home.command(&lake, &project, &[bin]).output().unwrap();
    assert_eq!(out.status.code(), Some(4));
    assert_eq!(text(&out.stdout), "same\n");
    assert!(out.stderr.is_empty(), "{}", text(&out.stderr));

    // zan runs Lake again only one time.
    fs::write(&file, "v4.36.0\n").unwrap();
    home.program(
        "v4.37.1",
        "lake",
        "echo new; echo v4.36.0 > lean-toolchain; exit 4\n",
    );
    let out = home.command(&lake, &project, &[bin]).output().unwrap();
    assert_eq!(out.status.code(), Some(4));
    assert_eq!(text(&out.stdout), "old \nnew\n");
}

#[test]
fn the_language_server_gets_the_lake_proxy() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.37.1\n");
    home.installed("v4.37.1");
    let lean = home.proxy("bin", "lean");
    let bin = lean.parent().unwrap();

    // No `lake` proxy: no `LAKE`.
    let out = home
        .command(&lean, &project, &[bin])
        .arg("--server")
        .output()
        .unwrap();
    assert_eq!(line(&ok(&out), "LAKE="), "unset");

    let lake = home.proxy("bin", "lake");
    let out = home
        .command(&lean, &project, &[bin])
        .arg("--server")
        .output()
        .unwrap();
    assert_eq!(line(&ok(&out), "LAKE="), lake.to_str().unwrap());

    let out = home.command(&lean, &project, &[bin]).output().unwrap();
    assert_eq!(line(&ok(&out), "LAKE="), "unset");

    let out = home
        .command(&lean, &project, &[bin])
        .arg("--server")
        .env("LAKE", "/my/lake")
        .output()
        .unwrap();
    assert_eq!(line(&ok(&out), "LAKE="), "/my/lake");
}
