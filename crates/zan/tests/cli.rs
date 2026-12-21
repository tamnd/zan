use std::path::Path;
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_zan");

fn zan_at(bin: &Path, args: &[&str]) -> Output {
    Command::new(bin)
        .args(args)
        .env_remove("ZAN_JSON")
        .env_remove("ZAN_COLOR")
        .env("NO_COLOR", "1")
        .output()
        .unwrap()
}

fn zan(args: &[&str]) -> Output {
    zan_at(Path::new(BIN), args)
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn version() {
    for flag in ["--version", "-V"] {
        let out = zan(&[flag]);
        assert!(out.status.success());
        assert_eq!(
            text(&out.stdout),
            format!("zan {}\n", env!("CARGO_PKG_VERSION"))
        );
    }
}

#[test]
fn no_arguments_is_a_usage_error() {
    let out = zan(&[]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        text(&out.stderr).contains("Usage: zan"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn unknown_command_is_a_usage_error() {
    let out = zan(&["toolchains"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        text(&out.stderr).contains("'toolchain'"),
        "a suggestion: {}",
        text(&out.stderr)
    );
}

#[test]
fn help_flag_goes_to_stdout() {
    let out = zan(&["--help"]);
    assert!(out.status.success());
    let help = text(&out.stdout);
    for word in ["toolchain", "cache", "Global options", "--offline"] {
        assert!(help.contains(word), "missing {word}");
    }
}

#[test]
fn commands_that_are_not_ready_fail_with_exit_1() {
    let out = zan(&["cache", "get"]);
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert!(
        err.starts_with("error: `zan cache get` is not available"),
        "{err}"
    );
}

#[test]
fn json_errors_go_to_stdout() {
    let out = zan(&["--json", "build"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(text(&out.stderr), "");
    let line = text(&out.stdout);
    assert!(line.contains(r#""type":"error""#), "{line}");
    assert!(line.contains(r#""exit":1"#), "{line}");
}

#[test]
fn toolchain_override() {
    let out = zan(&["+v4.21.0", "build"]);
    assert_eq!(out.status.code(), Some(1));
    let out = zan(&["+", "build"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stderr).contains("toolchain name"));
}

#[test]
fn help_for_codes_and_commands() {
    let out = zan(&["help", "Z0201"]);
    assert!(out.status.success());
    let t = text(&out.stdout);
    assert!(t.starts_with("Z0201: "), "{t}");
    assert!(t.contains("https://zan.tamnd.com/docs/errors/Z0201"), "{t}");

    let out = zan(&["help", "cache", "get"]);
    assert!(out.status.success());
    assert!(text(&out.stdout).contains("--mathlib"));

    let out = zan(&["help", "nothing-here"]);
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn completions() {
    for shell in ["bash", "zsh", "fish", "elvish", "powershell"] {
        let out = zan(&["generate-shell-completion", shell]);
        assert!(out.status.success(), "{shell}");
        assert!(text(&out.stdout).contains("toolchain"), "{shell}");
    }
}

#[test]
fn proxy_names_select_the_proxy() {
    let dir = tempfile::tempdir().unwrap();
    let name = format!("elan{}", std::env::consts::EXE_SUFFIX);
    let elan = dir.path().join(name);
    std::fs::copy(BIN, &elan).unwrap();
    let out = zan_at(&elan, &["--version"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains("cannot run `elan` as a proxy yet"));
}

/// Run zan with an empty store and an empty elan home.
fn zan_in(home: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .env_remove("ZAN_JSON")
        .env_remove("ZAN_COLOR")
        .env_remove("ZAN_OFFLINE")
        .env("NO_COLOR", "1")
        .env("ZAN_CACHE_DIR", home.join("cache"))
        .env("ELAN_HOME", home.join("elan"))
        .output()
        .unwrap()
}

#[test]
fn toolchain_list_shows_the_channels() {
    let home = tempfile::tempdir().unwrap();
    let out = zan_in(home.path(), &["toolchain", "list"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(stdout.starts_with("Available: stable v4."), "{stdout}");
    assert!(stdout.contains(" \u{b7} nightly nightly-"), "{stdout}");

    let out = zan_in(home.path(), &["--json", "toolchain", "list"]);
    assert!(out.status.success());
    assert!(text(&out.stdout).contains(r#""type":"toolchain.available""#));
}

#[test]
fn toolchain_uninstall_of_a_missing_toolchain_fails() {
    let home = tempfile::tempdir().unwrap();
    let out = zan_in(home.path(), &["toolchain", "uninstall", "v4.37.1"]);
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert!(
        err.starts_with("error[Z0501]: zan did not install `leanprover/lean4:v4.37.1`"),
        "{err}"
    );
}

#[test]
fn toolchain_install_offline_fails() {
    let home = tempfile::tempdir().unwrap();
    let out = zan_in(
        home.path(),
        &["--offline", "toolchain", "install", "v4.37.1"],
    );
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(err.contains("Z0101"), "{err}");
    let left = std::fs::read_dir(home.path().join("cache/toolchains-v1"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| Path::new(n).extension().is_none_or(|e| e != "lock"))
        .count();
    assert_eq!(left, 0);
}
