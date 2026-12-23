//! The commands of the `elan` proxy that change something, with the
//! arguments of vscode-lean4 0.0.247 (`src/utils/elan.ts`). The extension
//! looks at the exit code, and shows stderr to the user after an error.
//! These tests use no network. `tests/elan.rs` has the commands that only
//! write the state.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod common;

const BIN: &str = env!("CARGO_BIN_EXE_zan");
const EXE: &str = std::env::consts::EXE_SUFFIX;

/// The newest stable release in the catalogue. zan installed it.
const ZAN: &str = "leanprover/lean4:v4.37.1";
const ZAN_DIR: &str = "cache/toolchains-v1/leanprover--lean4---v4.37.1";
/// elan installed this one.
const ELAN: &str = "leanprover/lean4:v4.36.0";
const ELAN_DIR: &str = ".elan/toolchains/leanprover--lean4---v4.36.0";
/// Not installed.
const MISSING: &str = "leanprover/lean4:v4.35.0";

struct World {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    elan: PathBuf,
}

impl World {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_owned();
        for dir in [ZAN_DIR, ELAN_DIR] {
            let bin = root.join(dir).join("bin");
            fs::create_dir_all(&bin).unwrap();
            fs::write(bin.join(format!("lean{EXE}")), "").unwrap();
        }
        let elan = root.join("bin").join(format!("elan{EXE}"));
        fs::create_dir_all(elan.parent().unwrap()).unwrap();
        common::place(Path::new(BIN), &elan);
        Self {
            _tmp: tmp,
            root,
            elan,
        }
    }

    /// Run `elan` with `args`. Gives the exit code, stdout and stderr.
    fn elan(&self, args: &[&str]) -> (Option<i32>, String, String) {
        let mut command = Command::new(&self.elan);
        for name in [
            "ELAN_HOME",
            "ELAN_TOOLCHAIN",
            "ZAN_TOOLCHAIN",
            "ZAN_JSON",
            "ZAN_COLOR",
            "XDG_CACHE_HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
        ] {
            command.env_remove(name);
        }
        let Output {
            status,
            stdout,
            stderr,
        } = command
            .args(args)
            .current_dir(&self.root)
            .env("NO_COLOR", "1")
            .env("HOME", &self.root)
            .env("USERPROFILE", &self.root)
            .env("APPDATA", self.root.join("AppData"))
            .env("LOCALAPPDATA", self.root.join("LocalAppData"))
            .env("ZAN_HOME", self.root.join("data"))
            .env("ZAN_CACHE_DIR", self.root.join("cache"))
            .env("ZAN_CONFIG_DIR", self.root.join("config"))
            .env("ZAN_OFFLINE", "1")
            .output()
            .unwrap();
        (
            status.code(),
            String::from_utf8(stdout).unwrap(),
            String::from_utf8(stderr).unwrap(),
        )
    }

    fn has(&self, dir: &str) -> bool {
        self.root.join(dir).join("bin").is_dir()
    }
}

/// The extension runs `elan toolchain install` with one name, and an exit
/// code of 0 is a success. A channel is its newest release.
#[test]
fn an_installed_toolchain_is_not_an_error() {
    let world = World::new();
    for (name, release) in [
        ("leanprover/lean4:stable", ZAN),
        ("stable", ZAN),
        (ZAN, ZAN),
        (ELAN, ELAN),
    ] {
        for args in [&["toolchain", "install", name][..], &["install", name]] {
            assert_eq!(
                world.elan(args),
                (
                    Some(0),
                    String::new(),
                    format!("info: toolchain '{release}' is already installed\n")
                ),
                "{args:?}"
            );
        }
    }
}

/// `tests/mirror.rs` has the same command with a server.
#[test]
fn an_install_that_fails_exits_with_one() {
    let world = World::new();
    let (code, stdout, stderr) = world.elan(&["toolchain", "install", ZAN, MISSING]);
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(stdout, "");
    assert!(
        stderr.starts_with(&format!("info: toolchain '{ZAN}' is already installed\n")),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("toolchain {MISSING} is not installed")),
        "{stderr}"
    );
}

/// A path on Windows can have both separators.
fn slashes(text: &str) -> String {
    text.replace('\\', "/")
}

/// The extension gives the names of `elan toolchain gc --json`, and these
/// can be toolchains of elan too.
#[test]
fn uninstall_removes_only_the_toolchains_of_zan() {
    let world = World::new();
    let elan_bin = world.root.join(".elan/bin").join(format!("elan{EXE}"));

    let (code, stdout, stderr) = world.elan(&["toolchain", "uninstall", ELAN, MISSING, ZAN]);
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(stdout, "");
    assert!(!world.has(ZAN_DIR));
    assert!(world.has(ELAN_DIR));
    for line in [
        format!("info: toolchain '{MISSING}' is not installed\n"),
        format!("Removed {ZAN}\n"),
        format!("zan did not install `{ELAN}`\n"),
        format!(
            "Remove the directory `{}`",
            world.root.join(ELAN_DIR).display()
        ),
    ] {
        assert!(
            slashes(&stderr).contains(&slashes(&line)),
            "no {line:?} in {stderr}"
        );
    }

    // With a real elan, the hint names it by its path: `elan` is zan here.
    fs::create_dir_all(elan_bin.parent().unwrap()).unwrap();
    fs::write(&elan_bin, "elan").unwrap();
    let (code, _, stderr) = world.elan(&["toolchain", "uninstall", ELAN]);
    assert_eq!(code, Some(1), "{stderr}");
    let hint = format!("Run `{} toolchain uninstall {ELAN}`", elan_bin.display());
    assert!(
        slashes(&stderr).contains(&slashes(&hint)),
        "no {hint:?} in {stderr}"
    );

    // After `zan self install --as-elan`, zan keeps the program of elan in
    // another directory, and the hint names that one.
    let kept = world
        .root
        .join(".elan/zan-takeover")
        .join(format!("elan{EXE}"));
    fs::create_dir_all(kept.parent().unwrap()).unwrap();
    fs::rename(&elan_bin, &kept).unwrap();
    common::place(Path::new(BIN), &elan_bin);
    let (code, _, stderr) = world.elan(&["toolchain", "uninstall", ELAN]);
    assert_eq!(code, Some(1), "{stderr}");
    let hint = format!("Run `{} toolchain uninstall {ELAN}`", kept.display());
    assert!(
        slashes(&stderr).contains(&slashes(&hint)),
        "no {hint:?} in {stderr}"
    );
}

#[test]
fn uninstall_of_toolchains_of_zan_exits_with_zero() {
    let world = World::new();
    for (args, stderr) in [
        (
            &["toolchain", "uninstall", ZAN][..],
            format!("Removed {ZAN}\n"),
        ),
        (
            &["toolchain", "uninstall", ZAN],
            format!("info: toolchain '{ZAN}' is not installed\n"),
        ),
        (
            &["toolchain", "remove", ZAN],
            format!("info: toolchain '{ZAN}' is not installed\n"),
        ),
        (
            &["uninstall", ZAN],
            format!("info: toolchain '{ZAN}' is not installed\n"),
        ),
    ] {
        assert_eq!(
            world.elan(args),
            (Some(0), String::new(), stderr),
            "{args:?}"
        );
    }
    assert!(!world.has(ZAN_DIR));
}

/// A menu entry of the extension runs `elan self uninstall -y`. It must not
/// remove zan.
#[test]
fn self_uninstall_is_refused() {
    let world = World::new();
    for args in [&["self", "uninstall", "-y"][..], &["self", "uninstall"]] {
        assert_eq!(
            world.elan(args),
            (
                Some(1),
                String::new(),
                "error: this is zan's elan-compatible CLI; to remove zan run: \
                 zan self uninstall\n"
                    .to_owned()
            )
        );
    }
    assert!(world.elan.is_file());
    assert!(world.has(ZAN_DIR) && world.has(ELAN_DIR));
}

/// `elan self update` is `zan self update`, which stops here because no
/// installer put this zan in place.
#[test]
fn self_update_updates_zan() {
    let world = World::new();
    let (code, stdout, stderr) = world.elan(&["self", "update"]);
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(stdout, "");
    assert!(stderr.contains("Z0309"), "{stderr}");
}

#[test]
fn bad_arguments_exit_with_two() {
    let world = World::new();
    for args in [
        &["toolchain", "install"][..],
        &["toolchain", "install", "--bogus", ZAN],
        &["toolchain", "uninstall"],
        &["toolchain", "uninstall", ZAN, "--bogus"],
        &["self", "update", "--bogus"],
    ] {
        let (code, stdout, stderr) = world.elan(args);
        assert_eq!(code, Some(2), "{args:?}: {stderr}");
        assert_eq!(stdout, "", "{args:?}");
    }
    assert!(world.has(ZAN_DIR));
}
