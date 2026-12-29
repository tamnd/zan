use std::path::Path;
use std::process::{Command, Output, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_zan");

mod common;

/// Run zan at `bin`.
fn zan_at(bin: &Path, args: &[&str]) -> Output {
    Command::new(bin)
        .args(args)
        .env_remove("ZAN_JSON")
        .env_remove("ZAN_COLOR")
        .env("NO_COLOR", "1")
        .output()
        .unwrap()
}

/// Put zan at `dest`. See the `common` module for why the test process
/// must not write a program itself.
fn place_zan(dest: &Path) {
    common::place(Path::new(BIN), dest);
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
    let out = zan(&["fmt"]);
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert!(
        err.starts_with("error: `zan fmt` is not available"),
        "{err}"
    );
}

#[test]
fn json_errors_go_to_stdout() {
    let out = zan(&["--json", "fmt"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(text(&out.stderr), "");
    let line = text(&out.stdout);
    assert!(line.contains(r#""type":"error""#), "{line}");
    assert!(line.contains(r#""exit_code":1"#), "{line}");
    let last: serde_json::Value = serde_json::from_str(line.lines().last().unwrap()).unwrap();
    assert_eq!(last["type"], "result", "{line}");
    assert_eq!(last["ok"], false, "{line}");
    assert_eq!(last["exit_code"], 1, "{line}");
    assert_eq!(last["data"], serde_json::Value::Null, "{line}");
}

/// With `--json`, a wrong command line also ends with the `result` line.
#[test]
fn json_has_the_result_of_a_wrong_command_line() {
    let ends = |out: &std::process::Output, part: &str| {
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert_eq!(text(&out.stderr), "");
        let events: Vec<serde_json::Value> = text(&out.stdout)
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let [error, result] = events.as_slice() else {
            panic!("not two lines: {events:?}");
        };
        assert_eq!(error["type"], "error");
        let message = error["message"].as_str().unwrap();
        assert!(message.starts_with(part), "{message}");
        assert_eq!(error["exit_code"], 2);
        assert_eq!(result["type"], "result");
        assert_eq!(result["ok"], false);
        assert_eq!(result["exit_code"], 2);
    };
    ends(&zan(&["nope", "--json"]), "unrecognized subcommand 'nope'");
    ends(
        &zan(&["--json", "add"]),
        "the following required arguments were not provided",
    );
    ends(&zan(&["+", "fmt", "--json"]), "`+` must have");
    let out = zan(&["fmt", "--nope", "--", "--json"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(text(&out.stdout), "");
    // The help is still text.
    let out = zan(&["--json", "--help"]);
    assert!(out.status.success());
    assert!(text(&out.stdout).contains("Global options"));
}

#[test]
fn toolchain_override() {
    let out = zan(&["+v4.21.0", "fmt"]);
    assert_eq!(out.status.code(), Some(1));
    let out = zan(&["+", "fmt"]);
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

/// A command line with each option that has no effect, and the name of the
/// option in the error.
const NO_EFFECT: [(&[&str], &str); 9] = [
    (&["--refresh"], "--refresh"),
    (&["--no-revocation-check"], "--no-revocation-check"),
    (&["--preview"], "--preview"),
    (&["--preview-features", "a,b"], "--preview-features"),
    (&["--config-file", "zan.toml"], "--config-file"),
    (&["--no-config"], "--no-config"),
    (&["--reconfigure"], "--reconfigure"),
    (&["-R"], "--reconfigure"),
    (&["--show-settings"], "--show-settings"),
];

/// The environment variables of the options in [`NO_EFFECT`].
const NO_EFFECT_ENV: [&str; 5] = [
    "ZAN_REFRESH",
    "ZAN_TLS_NO_REVOCATION",
    "ZAN_PREVIEW",
    "ZAN_CONFIG_FILE",
    "ZAN_NO_CONFIG",
];

#[test]
fn options_with_no_effect_are_usage_errors() {
    for id in zan_cli::NOT_AVAILABLE {
        let long = format!("--{}", id.replace('_', "-"));
        assert!(
            NO_EFFECT.iter().any(|(_, name)| *name == long),
            "no test for {long}"
        );
    }
    let home = tempfile::tempdir().unwrap();
    for (option, name) in NO_EFFECT {
        let command: &[&str] = &["cache", "dir"];
        for args in [[option, command].concat(), [command, option].concat()] {
            let out = zan_in(home.path(), &args);
            assert_eq!(out.status.code(), Some(2), "{args:?}");
            assert_eq!(text(&out.stdout), "", "{args:?}");
            let version = env!("CARGO_PKG_VERSION");
            let start = format!("error: `{name}` is not available in zan {version}. See ");
            let err = text(&out.stderr);
            assert!(err.starts_with(&start), "{args:?}: {err}");
        }
    }
    let out = zan_in(home.path(), &["--json", "--refresh", "cache", "dir"]);
    assert_eq!(out.status.code(), Some(2));
    let line = text(&out.stdout);
    assert!(line.contains(r#""type":"error""#), "{line}");
    assert!(line.contains(r#""exit_code":2"#), "{line}");
}

#[test]
fn environment_variables_with_no_effect_are_one_warning() {
    let home = tempfile::tempdir().unwrap();
    let run = |args: &[&str], env: &[(&str, &str)]| {
        let out = zan_env(home.path(), args, env);
        assert!(out.status.success(), "{env:?}: {}", text(&out.stderr));
        (text(&out.stdout), text(&out.stderr))
    };
    let version = env!("CARGO_PKG_VERSION");
    let dir = ["cache", "dir"];
    let (plain, err) = run(&dir, &[]);
    assert_eq!(err, "");
    for name in NO_EFFECT_ENV {
        // `many` is not a size.
        for value in ["1", "many"] {
            let (stdout, err) = run(&dir, &[(name, value)]);
            assert_eq!(stdout, plain);
            assert_eq!(
                err,
                format!("warning: `{name}` has no effect in zan {version}\n")
            );
        }
        assert_eq!(run(&dir, &[(name, "")]).1, "");
    }
    // A flag that is off asks for nothing.
    assert_eq!(run(&dir, &[("ZAN_PREVIEW", "0")]).1, "");
    let two = [("ZAN_CONFIG_FILE", "a"), ("ZAN_REFRESH", "1")];
    assert_eq!(
        run(&dir, &two).1,
        format!("warning: `ZAN_REFRESH`, `ZAN_CONFIG_FILE` have no effect in zan {version}\n")
    );
    assert_eq!(run(&["-qq", "cache", "dir"], &two).1, "");
    // The help and the scripts have no warning.
    assert_eq!(run(&["help", "gc"], &two).1, "");
    assert_eq!(run(&["generate-shell-completion", "zsh"], &two).1, "");
}

#[test]
fn help_and_completions_do_not_show_options_with_no_effect() {
    let runs: [&[&str]; 11] = [
        &["--help"],
        &["-h"],
        &["help"],
        &["gc", "--help"],
        &["help", "cache", "get"],
        &["generate-shell-completion", "bash"],
        &["generate-shell-completion", "elvish"],
        &["generate-shell-completion", "fish"],
        &["generate-shell-completion", "nushell"],
        &["generate-shell-completion", "powershell"],
        &["generate-shell-completion", "zsh"],
    ];
    for args in runs {
        let out = zan(args);
        assert!(out.status.success(), "{args:?}");
        let stdout = text(&out.stdout);
        // Fish writes `-l offline`.
        let shows = |long: &str| {
            let words = |c: char| !c.is_ascii_alphanumeric() && c != '-';
            stdout.split(words).any(|word| word == format!("--{long}"))
                || stdout.contains(&format!("-l {long} "))
                || stdout.contains(&format!("-l {long}\n"))
        };
        assert!(shows("offline") && shows("link-mode"), "{args:?}");
        for (_, option) in NO_EFFECT {
            assert!(!shows(&option[2..]), "{args:?} shows {option}");
        }
        for name in NO_EFFECT_ENV {
            assert!(!stdout.contains(name), "{args:?} shows {name}");
        }
    }
}

/// `--jobs` and `--link-mode` have an effect in few commands, and the help
/// says which.
#[test]
fn the_help_says_what_jobs_and_link_mode_do() {
    let out = zan(&["--help"]);
    let stdout = text(&out.stdout);
    let words = stdout.split_whitespace().collect::<Vec<_>>().join(" ");
    for part in [
        "The number of threads of `zan cache verify`",
        "for `zan build` about the number of Lean processes at the same time",
        "`zan build` gives N to Lake as `LEAN_NUM_THREADS`",
        "zan clones the files from a tree in the store if the store and the project are on XFS or btrfs",
        "`hardlink` links them from the store, only on Linux",
        "`copy` unpacks the files into the project and does not clone",
        "It also replaces each linked build file of the project by its own copy",
    ] {
        assert!(words.contains(part), "{part}: {stdout}");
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
        .env("ZAN_HOME", home.join("data"))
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
    let stdout = text(&out.stdout);
    let (available, result) = stdout.trim_end().split_once('\n').unwrap();
    assert!(
        available.contains(r#""type":"toolchain.available""#),
        "{stdout}"
    );
    let result: serde_json::Value = serde_json::from_str(result).unwrap();
    assert_eq!(result["type"], "result");
    assert_eq!(result["ok"], true);
    assert_eq!(result["exit_code"], 0);
    assert_eq!(result["data"]["toolchains"], serde_json::json!([]));
    let tag = result["data"]["available"]["stable"].as_str().unwrap();
    assert!(tag.starts_with("v4."), "{stdout}");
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
    assert!(!err.contains("ownloading"), "{err}");
    assert!(!home.path().join("cache/toolchains-v1").exists());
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
    assert_eq!(names.len(), 6, "{names:?}");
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
