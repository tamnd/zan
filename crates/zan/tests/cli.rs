use std::path::Path;
use std::process::{Command, Output, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_zan");

/// Run zan at `bin`. A run of a new copy of zan can fail with "Text file
/// busy" (see [`place_zan`]), so the run tries again for a short time.
fn zan_at(bin: &Path, args: &[&str]) -> Output {
    let mut tries = 0;
    loop {
        let result = Command::new(bin)
            .args(args)
            .env_remove("ZAN_JSON")
            .env_remove("ZAN_COLOR")
            .env("NO_COLOR", "1")
            .output();
        match result {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 100 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            result => return result.unwrap(),
        }
    }
}

/// Put a copy of zan at `dest`. A hard link writes no file, so no other
/// test can hold it open. A copy is open for writing for a moment. If a
/// test on another thread forks then, its child holds the file open until
/// it runs its own program, and a run of the copy in that time fails with
/// "Text file busy".
fn place_zan(dest: &Path) {
    if std::fs::hard_link(BIN, dest).is_err() {
        std::fs::copy(BIN, dest).unwrap();
    }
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
    let out = zan(&["outdated"]);
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert!(
        err.starts_with("error: `zan outdated` is not available"),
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
    for shell in ["bash", "zsh", "fish", "elvish", "nushell", "powershell"] {
        let out = zan(&["generate-shell-completion", shell]);
        assert!(out.status.success(), "{shell}");
        assert!(text(&out.stdout).contains("toolchain"), "{shell}");
    }
}

#[test]
fn proxy_names_select_the_proxy() {
    // In the target directory, which is on the file system of zan, so a
    // hard link works.
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let name = format!("elan{}", std::env::consts::EXE_SUFFIX);
    let elan = dir.path().join(name);
    place_zan(&elan);
    let out = zan_at(&elan, &["--version"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(text(&out.stdout).starts_with("elan 4.5.0 (zan "));
}

/// Run zan with an empty store and an empty elan home.
fn zan_in(home: &Path, args: &[&str]) -> Output {
    zan_env(home, args, &[])
}

/// Run zan as [`zan_in`] does, with more environment variables.
fn zan_env(home: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(BIN);
    command
        .args(args)
        .env_remove("ZAN_JSON")
        .env_remove("ZAN_COLOR")
        .env_remove("ZAN_OFFLINE")
        .env_remove("ZAN_CA_BUNDLE")
        .env_remove("SSL_CERT_FILE")
        .env("NO_COLOR", "1")
        .env("ZAN_CACHE_DIR", home.join("cache"))
        .env("ELAN_HOME", home.join("elan"));
    for (name, value) in env {
        command.env(name, value);
    }
    command.output().unwrap()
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

#[test]
fn a_closed_pipe_is_not_a_panic() {
    let runs: [&[&str]; 8] = [
        &["generate-shell-completion", "bash"],
        &["generate-shell-completion", "elvish"],
        &["generate-shell-completion", "fish"],
        &["generate-shell-completion", "nushell"],
        &["generate-shell-completion", "powershell"],
        &["generate-shell-completion", "zsh"],
        &["--help"],
        &["help", "toolchain"],
    ];
    for args in runs {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let out = Command::new(BIN)
            .args(args)
            .env("NO_COLOR", "1")
            .stdout(writer)
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        let stderr = text(&out.stderr);
        assert!(!stderr.contains("panicked"), "{args:?}: {stderr}");
        assert_eq!(out.status.code(), Some(0), "{args:?}: {stderr}");
    }
}

/// The names of the flags that an environment variable can set.
fn env_flags() -> Vec<String> {
    zan_cli::command()
        .get_arguments()
        .filter(|arg| !arg.get_action().takes_values())
        .filter_map(|arg| arg.get_env())
        .map(|name| name.to_string_lossy().into_owned())
        .collect()
}

#[test]
fn env_flags_take_the_values_of_the_proxies() {
    let names = env_flags();
    assert_eq!(names.len(), 10, "{names:?}");
    let home = tempfile::tempdir().unwrap();
    for name in &names {
        for value in ["1", "yes", "TRUE", "0", "off", ""] {
            let out = zan_env(home.path(), &["toolchain", "list"], &[(name, value)]);
            assert!(
                out.status.success(),
                "{name}={value}: {}",
                text(&out.stderr)
            );
        }
    }
}

#[test]
fn env_flags_mean_what_they_say() {
    let home = tempfile::tempdir().unwrap();
    for (value, json) in [("1", true), ("on", true), ("0", false), ("false", false)] {
        let out = zan_env(home.path(), &["toolchain", "list"], &[("ZAN_JSON", value)]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        let stdout = text(&out.stdout);
        assert_eq!(
            stdout.starts_with("{\"zan\":1,"),
            json,
            "ZAN_JSON={value}: {stdout}"
        );
    }
    let out = zan_env(
        home.path(),
        &["toolchain", "install", "v4.37.1"],
        &[("ZAN_OFFLINE", "1"), ("ZAN_NATIVE_TLS", "TRUE")],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains("Z0101"), "{}", text(&out.stderr));
}

#[test]
fn the_cert_file_reaches_the_client() {
    let home = tempfile::tempdir().unwrap();
    let missing = home.path().join("missing.pem");
    let missing = missing.to_str().unwrap();
    let install = ["toolchain", "install", "v4.37.1"];
    let flag = [&["--offline", "--cert", missing][..], &install].concat();
    for out in [
        zan_env(home.path(), &flag, &[]),
        zan_env(
            home.path(),
            &install,
            &[("ZAN_OFFLINE", "1"), ("ZAN_CA_BUNDLE", missing)],
        ),
        zan_env(
            home.path(),
            &install,
            &[("ZAN_OFFLINE", "1"), ("SSL_CERT_FILE", missing)],
        ),
    ] {
        assert_eq!(out.status.code(), Some(1));
        let stderr = text(&out.stderr);
        assert!(stderr.contains("missing.pem"), "{stderr}");
        assert!(
            stderr.contains("--cert, ZAN_CA_BUNDLE or SSL_CERT_FILE"),
            "{stderr}"
        );
        assert!(!stderr.contains("Z0101"), "{stderr}");
    }
}
