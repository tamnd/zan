//! `zan self update` and `zan self uninstall` through the binary. These
//! tests use no network.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_zan");

fn run(bin: &Path, root: &Path, args: &[&str]) -> Output {
    Command::new(bin)
        .args(args)
        .env_remove("ZAN_JSON")
        .env_remove("ZAN_COLOR")
        .env_remove("ELAN_HOME")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_CACHE_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env("NO_COLOR", "1")
        .env("HOME", root)
        .env("USERPROFILE", root)
        .env("APPDATA", root.join("AppData"))
        .env("LOCALAPPDATA", root.join("LocalAppData"))
        .env("ZAN_HOME", root.join("zan-home"))
        .env("ZAN_CACHE_DIR", root.join("cache"))
        .env("ZAN_CONFIG_DIR", root.join("config"))
        .env("ZAN_OFFLINE", "true")
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn update_without_receipt_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let out = run(Path::new(BIN), root.path(), &["self", "update"]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("Z0309"), "{err}");
    assert!(err.contains("receipt.json"), "{err}");
}

#[test]
fn update_rejects_a_bad_version() {
    let root = tempfile::tempdir().unwrap();
    let out = run(
        Path::new(BIN),
        root.path(),
        &["self", "update", "--version", "one"],
    );
    let err = text(&out.stderr);
    assert!(err.contains("`one` is not a zan version"), "{err}");
}

/// Copy the binary into `<root>/bin` with a proxy, and write a receipt.
fn install(root: &Path) -> std::path::PathBuf {
    let exe = if cfg!(windows) { "zan.exe" } else { "zan" };
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let zan = bin.join(exe);
    fs::copy(BIN, &zan).unwrap();
    let lean = bin.join(if cfg!(windows) { "lean.exe" } else { "lean" });
    fs::hard_link(&zan, &lean).unwrap();
    let profile = root.join(".profile");
    let line = "export PATH=\"/x:$PATH\" # zan";
    fs::write(&profile, format!("export A=1\n{line}\n")).unwrap();
    let receipt = zan_self::Receipt {
        installer: "install.sh".into(),
        version: "0.0.1".into(),
        target: "test".into(),
        install_dir: bin.clone(),
        binary: exe.into(),
        proxies: vec!["lean".into(), "lake".into()],
        download_url: None,
        path_edits: vec![zan_self::PathEdit::Line {
            file: profile,
            line: line.into(),
        }],
    };
    receipt
        .save(&root.join("zan-home").join(zan_self::RECEIPT))
        .unwrap();
    zan
}

#[test]
fn uninstall_removes_the_installation() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let zan = install(root);
    fs::create_dir_all(root.join("cache/toolchains")).unwrap();

    let out = run(&zan, root, &["self", "uninstall", "--purge"]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(err.contains("--yes"), "{err}");
    assert!(zan.exists());

    let out = run(&zan, root, &["self", "uninstall"]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("Removed zan 0.0.1 and 1 proxy"), "{err}");
    assert!(!root.join("zan-home").exists());
    assert_eq!(
        fs::read_to_string(root.join(".profile")).unwrap(),
        "export A=1\n"
    );
    assert!(root.join("cache/toolchains").is_dir());
    if cfg!(unix) {
        assert!(!zan.exists());
        // The install directory is empty, so it goes too.
        assert!(!root.join("bin").exists());
    }
}

#[test]
fn uninstall_purge_with_yes() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let zan = install(root);
    fs::create_dir_all(root.join("cache/toolchains")).unwrap();
    fs::write(root.join("cache/toolchains/x"), [0; 2048]).unwrap();
    fs::create_dir_all(root.join(".elan/bin")).unwrap();
    let out = run(
        &zan,
        root,
        &["self", "uninstall", "--purge", "--yes", "--json"],
    );
    let stdout = text(&out.stdout);
    assert!(out.status.success(), "{stdout} {}", text(&out.stderr));
    assert!(stdout.contains(r#""type":"self.uninstall""#), "{stdout}");
    assert!(!root.join("cache").exists());
    assert!(!root.join("zan-home").exists());
    assert!(root.join(".elan/bin").is_dir());
}
