//! `zan self update`, `zan self install` and `zan self uninstall` through
//! the binary. These tests use no network.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod common;

const BIN: &str = env!("CARGO_BIN_EXE_zan");
const EXE: &str = std::env::consts::EXE_SUFFIX;

fn run(bin: &Path, root: &Path, args: &[&str]) -> Output {
    command(bin, root, args).output().unwrap()
}

/// Run `bin` with `PATH` set to `path`.
fn run_on_path(bin: &Path, root: &Path, args: &[&str], path: &[&Path]) -> Output {
    command(bin, root, args)
        .env("PATH", std::env::join_paths(path).unwrap())
        .env("SHELL", "/bin/bash")
        .env_remove("ZDOTDIR")
        .output()
        .unwrap()
}

fn command(bin: &Path, root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(bin);
    command
        .args(args)
        .env_remove("ZAN_JSON")
        .env_remove("ZAN_COLOR")
        .env_remove("ELAN_HOME")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_CACHE_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("LAKE_CACHE_DIR")
        .env("NO_COLOR", "1")
        .env("HOME", root)
        .env("USERPROFILE", root)
        .env("APPDATA", root.join("AppData"))
        .env("LOCALAPPDATA", root.join("LocalAppData"))
        .env("ZAN_HOME", root.join("zan-home"))
        .env("ZAN_CACHE_DIR", root.join("cache"))
        .env("ZAN_CONFIG_DIR", root.join("config"))
        .env("ZAN_OFFLINE", "true");
    command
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

/// Put the binary into `<root>/bin` with a proxy, and write a receipt.
fn install(root: &Path) -> std::path::PathBuf {
    let exe = if cfg!(windows) { "zan.exe" } else { "zan" };
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let zan = bin.join(exe);
    common::place_copy(Path::new(BIN), &zan);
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
            created: false,
        }],
    };
    receipt
        .save(&root.join("zan-home").join(zan_self::RECEIPT))
        .unwrap();
    zan
}

/// Lake keeps using a `LAKE_CACHE_DIR` in the data of zan after zan is
/// gone, so the uninstall warns about it. A directory of the user gets no
/// warning.
#[test]
fn uninstall_warns_about_a_lake_cache_in_the_store() {
    for (dir, warned) in [("cache/lake-v1", true), ("lake-cache", false)] {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let zan = install(root);
        let out = command(&zan, root, &["self", "uninstall"])
            .env("LAKE_CACHE_DIR", root.join(dir))
            .output()
            .unwrap();
        let err = text(&out.stderr);
        assert!(out.status.success(), "{err}");
        assert_eq!(
            err.contains("`LAKE_CACHE_DIR` still points to"),
            warned,
            "{err}"
        );
    }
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

/// Another process can hold the binary open without `FILE_SHARE_DELETE` for
/// a short time, for example a virus scanner, or the agent of the Windows
/// host of GitHub Actions (`provjobd.exe`) that reads each program that
/// starts. zan then cannot rename the running binary, and the uninstall
/// still has to finish. The test holds the handle for the whole run, so
/// zan tries the rename again and then lets `cmd` delete the binary.
#[cfg(windows)]
#[test]
fn uninstall_finishes_while_another_process_reads_the_binary() {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let zan = install(root);
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&zan)
        .unwrap();
    let out = run(&zan, root, &["self", "uninstall"]);
    drop(held);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("Removed zan 0.0.1 and 1 proxy"), "{err}");
    assert!(!root.join("zan-home").exists());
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

/// Put the binary in `dir`, as `cargo install` does, with no receipt.
fn copy_zan(dir: &Path) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let zan = dir.join(format!("zan{EXE}"));
    common::place_copy(Path::new(BIN), &zan);
    zan
}

fn proxy(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}{EXE}"))
}

/// True if the files have the same bytes. The binary of a debug build has
/// hundreds of megabytes, so no test reads it as a whole.
fn same_bytes(a: &Path, b: &Path) -> bool {
    let (mut a, mut b) = (File::open(a).unwrap(), File::open(b).unwrap());
    let len = a.metadata().unwrap().len();
    if len != b.metadata().unwrap().len() {
        return false;
    }
    let (mut left, mut right) = (vec![0; 1 << 16], vec![0; 1 << 16]);
    let mut rest = usize::try_from(len).unwrap();
    while rest > 0 {
        let part = rest.min(left.len());
        a.read_exact(&mut left[..part]).unwrap();
        b.read_exact(&mut right[..part]).unwrap();
        if left[..part] != right[..part] {
            return false;
        }
        rest -= part;
    }
    true
}

/// A zan of another version: a copy with one more byte.
fn make_older_zan(to: &Path) {
    let mut file = File::create(to).unwrap();
    io::copy(&mut File::open(BIN).unwrap(), &mut file).unwrap();
    file.write_all(&[0]).unwrap();
}

/// The proxies on a machine with no elan. `elan` is the last one.
const PROXIES: [&str; 9] = [
    "zanx",
    "lean",
    "lake",
    "leanc",
    "leanmake",
    "leanchecker",
    "lean-beam",
    "lean-beam-mcp",
    "elan",
];

#[test]
fn the_binary_has_the_marker() {
    assert!(zan_self::is_zan_binary(Path::new(BIN)));
    assert_eq!(PROXIES[..8], zan_self::DEFAULT_PROXIES);
    assert_eq!(PROXIES[8], zan_self::ELAN_PROXY);
}

/// `zan self update` writes the new binary as `.zan-new-<pid>` and runs it
/// with `--version` before it replaces the old binary. zan 0.0.3 does this
/// with the release that it installs, so this name must give the version.
#[test]
fn the_new_binary_of_an_update_gives_its_version() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let new = root.join(format!(".zan-new-4242{EXE}"));
    common::place(Path::new(BIN), &new);
    let out = run(&new, root, &["--version"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        format!("zan {}\n", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn install_makes_the_proxies_once() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let bin = root.join("bin");
    let zan = copy_zan(&bin);
    let out = run_on_path(&zan, root, &["self", "install"], &[&bin]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("Made 9 proxies in "), "{err}");
    assert!(err.contains(&PROXIES.join(", ")), "{err}");
    assert!(!err.contains("PATH"), "{err}");
    // On Windows `same_file` does not know hard links, so the test
    // compares the bytes.
    for name in PROXIES {
        assert!(same_bytes(&proxy(&bin, name), &zan), "{name}");
    }
    assert!(!root.join("zan-home").join(zan_self::RECEIPT).exists());

    let out = run_on_path(&zan, root, &["self", "install"], &[&bin]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("The 9 proxies in "), "{err}");
    assert!(err.contains(" are up to date"), "{err}");
    let out = run_on_path(&zan, root, &["self", "install", "--json"], &[&bin]);
    let stdout = text(&out.stdout);
    assert!(stdout.contains(r#""type":"self.install""#), "{stdout}");
    assert!(stdout.contains(r#""changed":false"#), "{stdout}");
    let files = fs::read_dir(&bin).unwrap().count();
    assert_eq!(files, 10);
}

#[test]
fn install_keeps_a_file_that_is_not_zan() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let bin = root.join("bin");
    let zan = copy_zan(&bin);
    fs::write(proxy(&bin, "lake"), "not zan").unwrap();
    let out = run_on_path(&zan, root, &["self", "install"], &[&bin]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("warning: zan keeps `"), "{err}");
    assert!(err.contains("because it is not a link to zan"), "{err}");
    assert!(err.contains("Made 8 proxies in "), "{err}");
    assert_eq!(fs::read(proxy(&bin, "lake")).unwrap(), b"not zan");
}

#[test]
fn install_relinks_the_proxies_of_an_older_zan() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let bin = root.join("bin");
    // `cargo install` writes a new file, so the proxies stay links to the
    // older zan. Here the older zan is a copy with one more byte.
    fs::create_dir_all(&bin).unwrap();
    make_older_zan(&proxy(&bin, "lean"));
    let zan = copy_zan(&bin);
    let out = run_on_path(&zan, root, &["self", "install"], &[&bin]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("Made 8 proxies in "), "{err}");
    assert!(
        err.contains("Linked 1 proxy of an older zan to this zan: lean"),
        "{err}"
    );
    assert!(same_bytes(&proxy(&bin, "lean"), &zan));
}

#[test]
fn install_gives_the_path_line() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let bin = root.join("bin");
    let zan = copy_zan(&bin);
    let other = root.join("other");
    fs::create_dir_all(&other).unwrap();
    let out = run_on_path(&zan, root, &["self", "install"], &[&other]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("is not on PATH. To add it, "), "{err}");
    // The path of the running zan can differ in form from `bin`, for
    // example `/private/var` and `/var` on macOS, so the test checks the
    // ends of the line.
    let (start, end) = if cfg!(windows) {
        (
            "run this in PowerShell and open a new terminal: `[Environment]::SetEnvironmentVariable('Path', '",
            "bin;' + [Environment]::GetEnvironmentVariable('Path', 'User'), 'User')`",
        )
    } else {
        (
            "add this line to ~/.bashrc and open a new shell: `export PATH=\"",
            "/bin:$PATH\"`",
        )
    };
    assert!(err.contains(start), "{err}");
    assert!(err.trim_end().ends_with(end), "{err}");
}

#[test]
fn install_names_the_lean_of_elan() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let bin = root.join("bin");
    let zan = copy_zan(&bin);
    let elan = root.join(".elan").join("bin");
    fs::create_dir_all(&elan).unwrap();
    fs::write(proxy(&elan, "lean"), "elan").unwrap();
    let out = run_on_path(&zan, root, &["self", "install"], &[&elan, &bin]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(
        err.contains("of elan, so the shell does not run zan. To put zan first, "),
        "{err}"
    );
    assert_eq!(err.matches("warning:").count(), 1, "{err}");

    // With zan first, there is no warning.
    let out = run_on_path(&zan, root, &["self", "install"], &[&bin, &elan]);
    let err = text(&out.stderr);
    assert!(!err.contains("warning"), "{err}");
}

/// `text` with `/` in all paths and with `~` for `root`. On Windows zan
/// gives a path in full.
fn tidy(root: &Path, text: &str) -> String {
    let home = root.to_str().unwrap().replace('\\', "/");
    text.replace('\\', "/").replace(&home, "~")
}

/// If there is an elan, zan makes no `elan`, and changes and removes no
/// file of elan.
#[test]
fn install_makes_no_elan_next_to_an_elan() {
    for (dir, name) in [(".elan/bin", "~/.elan"), ("other", "~/other")] {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let bin = root.join("bin");
        let zan = copy_zan(&bin);
        let elan = root.join(dir);
        fs::create_dir_all(&elan).unwrap();
        fs::write(proxy(&elan, "elan"), "elan").unwrap();
        for start in ["Made 8 proxies in ", "The 8 proxies in "] {
            let out = run_on_path(&zan, root, &["self", "install"], &[&bin, &elan]);
            let err = tidy(root, &text(&out.stderr));
            assert!(out.status.success(), "{err}");
            assert!(err.starts_with(start), "{err}");
            let line = format!(
                "elan is installed in {name}, and VS Code keeps using elan. \
                 To use zan in VS Code, run `zan self install --as-elan`"
            );
            assert_eq!(err.lines().last(), Some(line.as_str()), "{err}");
        }
        assert!(!proxy(&bin, "elan").exists());
        let out = run(&zan, root, &["self", "uninstall"]);
        let err = text(&out.stderr);
        assert!(err.contains("Removed 8 proxies from "), "{err}");
        assert_eq!(fs::read(proxy(&elan, "elan")).unwrap(), b"elan");
    }
}

/// The user can install elan after zan made its `elan`. The next
/// `zan self install` keeps the `elan` of zan and links it again.
#[test]
fn install_keeps_the_elan_that_zan_made() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let zan = install(root);
    let bin = root.join("bin");
    let out = run_on_path(&zan, root, &["self", "install"], &[&bin]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    fs::remove_file(proxy(&bin, "elan")).unwrap();
    make_older_zan(&proxy(&bin, "elan"));
    let elan = root.join(".elan").join("bin");
    fs::create_dir_all(&elan).unwrap();
    fs::write(proxy(&elan, "elan"), "elan").unwrap();
    let out = run_on_path(&zan, root, &["self", "install"], &[&bin, &elan]);
    let err = text(&out.stderr);
    assert!(
        err.contains("Linked 1 proxy of an older zan to this zan: elan"),
        "{err}"
    );
    assert!(!err.contains("elan is installed"), "{err}");

    let out = run(&zan, root, &["self", "uninstall"]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    if cfg!(unix) {
        assert!(!bin.exists());
    }
    assert_eq!(fs::read(proxy(&elan, "elan")).unwrap(), b"elan");
}

/// The `elan` that zan makes runs the commands of elan.
#[test]
fn the_elan_proxy_runs_as_elan() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let bin = root.join("bin");
    let zan = copy_zan(&bin);
    let out = run_on_path(&zan, root, &["self", "install"], &[&bin]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let elan = proxy(&bin, "elan");
    let out = run_on_path(&elan, root, &["--version"], &[&bin]);
    let stdout = text(&out.stdout);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(stdout.starts_with("elan 4."), "{stdout}");
    let out = run_on_path(&elan, root, &["toolchain", "list"], &[&bin]);
    assert!(out.status.success(), "{}", text(&out.stderr));
}

/// On Windows `elan self update` runs as `elan.exe`, which is not the same
/// path as `zan.exe`. A proxy in the receipt is the zan of the receipt, and
/// another zan is not. The `elan` here is a copy, so that it is a different
/// file on each system. No test runs it.
#[test]
fn a_proxy_of_the_receipt_is_the_installed_zan() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let zan = install(root);
    let home = root.join("zan-home");
    let elan = proxy(zan.parent().unwrap(), "elan");
    fs::copy(BIN, &elan).unwrap();
    let lookup =
        |name: &str| matches!(name, "HOME" | "USERPROFILE").then(|| root.as_os_str().to_owned());
    let err = zan_self::plan_uninstall(&home, &elan, &[], lookup).unwrap_err();
    assert!(matches!(err, zan_self::Error::OtherInstall { .. }), "{err}");
    let path = home.join(zan_self::RECEIPT);
    let mut receipt = zan_self::Receipt::load(&path).unwrap().unwrap();
    receipt.proxies.push("elan".into());
    receipt.save(&path).unwrap();
    let plan = zan_self::plan_uninstall(&home, &elan, &[], lookup).unwrap();
    assert_eq!(plan.binary, zan);
}

/// The path, the size, the hash and the time of a file.
type FileState = (PathBuf, u64, [u8; 32], std::time::SystemTime);

/// The files below `dir`.
fn files(dir: &Path) -> Vec<FileState> {
    let mut found = Vec::new();
    let mut dirs = vec![dir.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let meta = entry.metadata().unwrap();
            if meta.is_dir() {
                dirs.push(entry.path());
            } else {
                let mut hasher = blake3::Hasher::new();
                hasher
                    .update_reader(File::open(entry.path()).unwrap())
                    .unwrap();
                let hash = *hasher.finalize().as_bytes();
                found.push((entry.path(), meta.len(), hash, meta.modified().unwrap()));
            }
        }
    }
    found.sort();
    found
}

/// Wait until `dir` has the files `want`. On Windows `cmd` deletes a name
/// of the running zan a moment after zan exits.
fn wait_for_files(dir: &Path, want: &[FileState]) {
    for _ in 0..40 {
        if files(dir) == want {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    let names = |list: &[FileState]| {
        list.iter()
            .map(|(path, len, _, time)| format!("{} {len} {time:?}", path.display()))
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&files(dir)), names(want));
    panic!("the bytes differ");
}

/// An elan with three programs and its settings.
fn fake_elan(root: &Path) -> PathBuf {
    let elan = root.join(".elan");
    let bin = elan.join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::write(proxy(&bin, "elan"), "the elan program").unwrap();
    for name in ["lean", "lake"] {
        fs::hard_link(proxy(&bin, "elan"), proxy(&bin, name)).unwrap();
    }
    fs::write(elan.join("settings.toml"), "version = \"12\"\n").unwrap();
    fs::write(elan.join("env"), "export PATH\n").unwrap();
    elan
}

/// `zan self install --as-elan` puts zan at the names of elan, a second run
/// changes nothing, and `zan elan restore` gives back each file.
#[test]
fn install_as_elan_and_restore() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let bin = root.join("bin");
    let zan = copy_zan(&bin);
    let elan = fake_elan(root);
    let elan_bin = elan.join("bin");
    let before = files(&elan);

    let install = ["self", "install", "--as-elan"];
    let out = run_on_path(&zan, root, &install, &[&elan_bin, &bin]);
    let err = tidy(root, &text(&out.stderr));
    assert!(out.status.success(), "{err}");
    assert!(
        err.contains(
            "Put zan at 8 names in ~/.elan/bin, so VS Code uses zan. \
             To undo it, run `zan elan restore`"
        ),
        "{err}"
    );
    assert!(!err.contains("keeps using elan"), "{err}");
    assert!(!err.contains("warning"), "{err}");
    assert!(!proxy(&bin, "elan").exists());
    for name in ["elan", "lean", "lake"] {
        assert!(
            same_bytes(&proxy(&elan_bin, name), Path::new(BIN)),
            "{name}"
        );
    }

    // The path that vscode-lean4 always uses now runs zan as elan.
    let out = run_on_path(
        &proxy(&elan_bin, "elan"),
        root,
        &["--version"],
        &[&elan_bin],
    );
    let stdout = text(&out.stdout);
    assert!(
        stdout.starts_with("elan 4.") && stdout.contains("(zan "),
        "{stdout}"
    );

    let out = run_on_path(&zan, root, &install, &[&elan_bin, &bin]);
    let err = tidy(root, &text(&out.stderr));
    assert!(
        err.contains("The programs in ~/.elan/bin are this zan"),
        "{err}"
    );
    let out = run_on_path(&zan, root, &["doctor"], &[&elan_bin, &bin]);
    let doctor = text(&out.stdout) + &text(&out.stderr);
    assert!(
        tidy(root, &doctor).contains(
            "the programs in ~/.elan/bin are zan, so VS Code uses zan. \
             `zan elan restore` undoes it"
        ),
        "{doctor}"
    );

    // An installer of elan writes its file again. zan tells how to take it.
    fs::remove_file(proxy(&elan_bin, "lake")).unwrap();
    fs::write(proxy(&elan_bin, "lake"), "a new elan").unwrap();
    let out = run_on_path(&zan, root, &["doctor"], &[&elan_bin, &bin]);
    let doctor = text(&out.stdout) + &text(&out.stderr);
    assert!(doctor.contains("but lake is not zan now"), "{doctor}");
    assert!(
        doctor.contains("`zan self install --as-elan`, or `zan elan restore`"),
        "{doctor}"
    );
    let out = run_on_path(&zan, root, &install, &[&elan_bin, &bin]);
    assert!(out.status.success(), "{}", text(&out.stderr));

    let out = run_on_path(&zan, root, &["elan", "restore"], &[&elan_bin, &bin]);
    let err = tidy(root, &text(&out.stderr));
    assert!(out.status.success(), "{err}");
    assert_eq!(err, "Gave 3 names in ~/.elan/bin back to elan\n");
    let mut want = before;
    for file in &mut want {
        if file.0 == proxy(&elan_bin, "lake") {
            let meta = fs::metadata(&file.0).unwrap();
            file.1 = meta.len();
            file.2 = *blake3::hash(b"a new elan").as_bytes();
            file.3 = meta.modified().unwrap();
        }
    }
    wait_for_files(&elan, &want);

    let out = run(&zan, root, &["elan", "restore"]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert_eq!(err, "zan has no name of elan. zan changed nothing\n");
}

/// `brew upgrade` puts a new zan in a new directory and removes the old one.
/// It does not know the names in `~/.elan/bin`, which are still the old zan.
#[test]
fn doctor_finds_an_old_zan_at_the_names_of_elan() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let elan = fake_elan(root);
    let elan_bin = elan.join("bin");
    let before = files(&elan);
    let old = root.join("Cellar/zan/0.0.1/bin");
    let new = root.join("Cellar/zan/0.0.2/bin");
    let install = ["self", "install", "--as-elan"];
    let zan = copy_zan(&old);
    let out = run_on_path(&zan, root, &install, &[&elan_bin, &old]);
    let err = tidy(root, &text(&out.stderr));
    assert!(out.status.success(), "{err}");
    assert!(
        err.contains(
            "Homebrew does not know the names of elan. After it updates zan, \
             run `zan self install --as-elan`. Before it removes zan, run `zan elan restore`"
        ),
        "{err}"
    );
    let readme = fs::read_to_string(elan.join("zan-takeover/README.txt")).unwrap();
    assert!(readme.contains("do it by hand"), "{readme}");

    let zan = copy_zan(&new);
    fs::remove_dir_all(root.join("Cellar/zan/0.0.1")).unwrap();
    // The test has one zan, so the list and one name get the old one.
    let list = elan.join("zan-takeover.json");
    let current = format!("\"version\": \"{}\"", env!("CARGO_PKG_VERSION"));
    let json = fs::read_to_string(&list).unwrap();
    assert!(json.contains(&current), "{json}");
    fs::write(&list, json.replace(&current, "\"version\": \"0.0.1\"")).unwrap();
    fs::remove_file(proxy(&elan_bin, "lake")).unwrap();
    let marker = "zan-proxy-marker 5c1e: zan self install.";
    fs::write(proxy(&elan_bin, "lake"), marker).unwrap();

    let doctor = || {
        let out = run_on_path(&zan, root, &["doctor"], &[&elan_bin, &new]);
        tidy(root, &(text(&out.stdout) + &text(&out.stderr)))
    };
    let shown = doctor();
    let want = format!(
        "the programs in ~/.elan/bin are zan 0.0.1, but this zan is {}, \
         so VS Code uses another version",
        env!("CARGO_PKG_VERSION")
    );
    assert!(shown.contains(&want), "{shown}");
    assert!(shown.contains("`zan self install --as-elan`"), "{shown}");

    let out = run_on_path(&zan, root, &install, &[&elan_bin, &new]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let shown = doctor();
    assert!(
        shown.contains("the programs in ~/.elan/bin are zan, so VS Code uses zan"),
        "{shown}"
    );
    let out = run_on_path(&zan, root, &["elan", "restore"], &[&elan_bin, &new]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    wait_for_files(&elan, &before);
}

/// The programs of the elan that [`working_elan`] makes, in the order in
/// which zan changes them.
const ELAN_NAMES: [&str; 7] = [
    "lean",
    "lake",
    "leanc",
    "leanmake",
    "leanchecker",
    "lean-beam",
    "elan",
];

/// Make a program that runs with no arguments and prints one line.
fn small_program(path: &Path, name: &str) {
    #[cfg(unix)]
    common::write_program(path, &format!("#!/bin/sh\necho the {name} program\n"));
    #[cfg(windows)]
    {
        let _ = name;
        let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        fs::copy(system.join("System32").join("hostname.exe"), path).unwrap();
    }
}

/// An elan with programs that run, and one toolchain.
fn working_elan(root: &Path) -> PathBuf {
    let elan = root.join(".elan");
    let bin = elan.join("bin");
    let toolchain = elan.join("toolchains/leanprover--lean4---v4.37.1/bin");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&toolchain).unwrap();
    small_program(&proxy(&toolchain, "lean"), "lean");
    small_program(&proxy(&bin, "elan"), "elan");
    for name in &ELAN_NAMES[..6] {
        fs::hard_link(proxy(&bin, "elan"), proxy(&bin, name)).unwrap();
    }
    fs::write(elan.join("settings.toml"), "version = \"12\"\n").unwrap();
    elan
}

/// True if `a` and `b` are names of one file. A missing file is no match.
/// On Windows zan makes copies, so there it is always false.
fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let id = |path: &Path| fs::metadata(path).ok().map(|m| (m.dev(), m.ino()));
        id(a).is_some_and(|a| Some(a) == id(b))
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        false
    }
}

/// Check that each name in `bin` is a full elan or a full zan, and that
/// `elan` and `lean` run. Gives the number of names that are zan.
fn programs_work(root: &Path, bin: &Path) -> usize {
    let size = |path: &Path| fs::metadata(path).unwrap().len();
    let is_zan = |name: &str| size(&proxy(bin, name)) == size(Path::new(BIN));
    // The copy of zan that the test runs. A hard link to it is whole, so
    // only another file needs a compare of all its bytes. The binary of
    // a debug build is large, and the test looks at it many times.
    let zan = proxy(&root.join("bin"), "zan");
    let mut count = 0;
    for name in ELAN_NAMES {
        let file = proxy(bin, name);
        if is_zan(name) {
            count += 1;
            if !same_file(&file, &zan) {
                assert!(same_bytes(&file, Path::new(BIN)), "{name}");
            }
        }
    }
    let run = |name: &str, args: &[&str]| {
        let out = command(&proxy(bin, name), root, args)
            .current_dir(root)
            .env("PATH", bin)
            .env_remove("LEAN_RECURSION_COUNT")
            .env("ELAN_TOOLCHAIN", "leanprover/lean4:v4.37.1")
            .output()
            .unwrap();
        let shown = text(&out.stdout);
        assert!(out.status.success(), "{name}: {}", text(&out.stderr));
        assert!(!shown.is_empty(), "{name}");
        shown
    };
    if is_zan("elan") {
        let shown = run("elan", &["--version"]);
        assert!(shown.contains("(zan "), "{shown}");
    } else {
        run("elan", &[]);
    }
    let shown = run("lean", &[]);
    if cfg!(unix) {
        let want = if is_zan("lean") { "lean" } else { "elan" };
        assert_eq!(shown, format!("the {want} program\n"));
    }
    count
}

/// Start zan with `args`, and kill it when `now` is true. Tells if zan was
/// still running.
fn kill_when(zan: &Path, root: &Path, args: &[&str], now: impl Fn() -> bool) -> bool {
    let mut child = command(zan, root, args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    while !now() {
        if child.try_wait().unwrap().is_some() {
            return false;
        }
        std::thread::yield_now();
    }
    let _ = child.kill();
    !child.wait().unwrap().success()
}

/// A kill of the real zan while it takes the names of elan, or gives them
/// back, leaves an `elan` and a `lean` that run. `zan elan restore` then
/// gives back each file, with the same bytes and the same time.
///
/// The test kills zan when the kept file of one name appears, or goes away.
/// The kill then comes between two names, or a moment later.
#[test]
fn a_killed_takeover_leaves_programs_that_work() {
    // On Windows zan makes copies, so fewer names keep the test short.
    let step = if cfg!(windows) { 3 } else { 1 };
    for restore in [false, true] {
        let mut between = 0;
        for round in 0..10 {
            for name in ELAN_NAMES.iter().step_by(step) {
                let tmp = tempfile::tempdir().unwrap();
                let root = tmp.path();
                let zan = copy_zan(&root.join("bin"));
                let elan = working_elan(root);
                let bin = elan.join("bin");
                let before = files(&elan);
                let kept = proxy(&elan.join("zan-takeover"), name);
                let take = ["self", "install", "--as-elan"];
                let give = ["elan", "restore"];
                let killed = if restore {
                    let out = run(&zan, root, &take);
                    assert!(out.status.success(), "{}", text(&out.stderr));
                    assert_eq!(programs_work(root, &bin), ELAN_NAMES.len());
                    kill_when(&zan, root, &give, || !kept.exists())
                } else {
                    kill_when(&zan, root, &take, || kept.exists())
                };
                let count = programs_work(root, &bin);
                if killed && count > 0 && count < ELAN_NAMES.len() {
                    between += 1;
                }
                let out = run(&zan, root, &give);
                assert!(out.status.success(), "{}", text(&out.stderr));
                wait_for_files(&elan, &before);
                assert_eq!(programs_work(root, &bin), 0);
            }
            if between > 0 {
                break;
            }
            assert!(round < 9, "no kill came between two names");
        }
    }
}

/// `zan self uninstall` gives the names back to elan.
#[test]
fn uninstall_restores_elan() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let zan = install(root);
    let bin = root.join("bin");
    let elan = fake_elan(root);
    let elan_bin = elan.join("bin");
    let before = files(&elan);
    let path: [&Path; 2] = [&elan_bin, &bin];
    let out = run_on_path(&zan, root, &["self", "install", "--as-elan"], &path);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_ne!(files(&elan), before);

    let out = run_on_path(&zan, root, &["self", "uninstall"], &path);
    let err = tidy(root, &text(&out.stderr));
    assert!(out.status.success(), "{err}");
    assert!(
        err.contains("Gave 3 names in ~/.elan/bin back to elan"),
        "{err}"
    );
    wait_for_files(&elan, &before);
    if cfg!(unix) {
        assert!(!bin.exists());
        assert!(!root.join("zan-home").exists());
    }
}

/// With no elan, `--as-elan` needs no takeover: the `elan` next to zan is
/// enough, and zan makes no home of elan.
#[test]
fn install_as_elan_with_no_elan() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let bin = root.join("bin");
    let zan = copy_zan(&bin);
    let out = run_on_path(&zan, root, &["self", "install", "--as-elan"], &[&bin]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("Made 9 proxies in "), "{err}");
    assert!(
        err.contains("elan is not installed, so the `elan` next to zan is enough"),
        "{err}"
    );
    assert!(!root.join(".elan").exists());
}

#[test]
fn install_changes_nothing_for_homebrew() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let bin = root.join("Cellar").join("zan").join("0.0.3").join("bin");
    let zan = copy_zan(&bin);
    let out = run_on_path(&zan, root, &["self", "install"], &[&bin]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(
        err.contains("Homebrew installed this zan, and its package makes the proxies"),
        "{err}"
    );
    assert_eq!(fs::read_dir(&bin).unwrap().count(), 1);
}

#[test]
fn install_adds_its_proxies_to_the_receipt() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let zan = install(root);
    let bin = root.join("bin");
    let out = run_on_path(&zan, root, &["self", "install"], &[&bin]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("Made 8 proxies in "), "{err}");
    let receipt = zan_self::Receipt::load(&root.join("zan-home").join(zan_self::RECEIPT))
        .unwrap()
        .unwrap();
    assert_eq!(receipt.proxies.len(), 9, "{:?}", receipt.proxies);
    for name in PROXIES {
        assert!(receipt.proxies.iter().any(|p| p == name), "{name}");
    }
}

/// Copy the binary into a `cargo install --root` directory.
fn cargo_root(root: &Path) -> PathBuf {
    let cargo = root.join("tools");
    let zan = copy_zan(&cargo.join("bin"));
    fs::write(
        cargo.join(".crates.toml"),
        "[v1]\n\"zan 0.0.3 (registry+https://github.com/rust-lang/crates.io-index)\" = [\"zan\"]\n",
    )
    .unwrap();
    zan
}

#[test]
fn update_from_cargo_names_cargo() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let zan = cargo_root(root);
    let out = run(&zan, root, &["self", "update"]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("Run `cargo install --locked zan`, then `zan self install`"),
        "{err}"
    );
}

/// The files in `dir`.
fn names(dir: &Path) -> Vec<OsString> {
    let mut names: Vec<OsString> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    names.sort();
    names
}

/// The store, the settings and `$ZAN_HOME` that `--purge` removes.
fn add_data(root: &Path) {
    fs::create_dir_all(root.join("cache/toolchains")).unwrap();
    fs::write(root.join("cache/toolchains/x"), [0; 2048]).unwrap();
    fs::create_dir_all(root.join("config")).unwrap();
    fs::write(root.join("config/zan.toml"), "x = 1\n").unwrap();
    fs::create_dir_all(root.join("zan-home")).unwrap();
}

#[test]
fn uninstall_from_cargo_removes_the_proxies() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let zan = cargo_root(root);
    let bin = zan.parent().unwrap().to_owned();
    let out = run_on_path(&zan, root, &["self", "install"], &[&bin]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let out = run(&zan, root, &["self", "uninstall"]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("Removed 9 proxies from "), "{err}");
    assert_eq!(
        err.lines().last(),
        Some("Now run `cargo uninstall zan`"),
        "{err}"
    );
    assert!(zan.exists());
    if cfg!(unix) {
        assert_eq!(names(&bin), [OsString::from("zan")]);
    }
}

#[test]
fn uninstall_purge_from_cargo_keeps_only_the_binary() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let zan = cargo_root(root);
    let bin = zan.parent().unwrap().to_owned();
    let out = run_on_path(&zan, root, &["self", "install"], &[&bin]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    add_data(root);

    // Without `--yes` and with no terminal, zan removes nothing.
    let out = run(&zan, root, &["self", "uninstall", "--purge"]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(err.contains("--yes"), "{err}");
    assert_eq!(names(&bin).len(), 10);
    assert!(root.join("cache/toolchains/x").exists());

    let out = run(&zan, root, &["self", "uninstall", "--purge", "--yes"]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(!err.contains("Z0309"), "{err}");
    assert!(err.contains("Removed 9 proxies from "), "{err}");
    assert!(err.contains("of data in 3 directories"), "{err}");
    assert_eq!(
        err.lines().last(),
        Some("Now run `cargo uninstall zan`"),
        "{err}"
    );
    for dir in ["cache", "config", "zan-home"] {
        assert!(!root.join(dir).exists(), "{dir}");
    }
    assert!(zan.exists());
    assert!(root.join("tools/.crates.toml").exists());
    if cfg!(unix) {
        assert_eq!(names(&bin), [OsString::from("zan")]);
    }
}

#[test]
fn uninstall_purge_from_scoop_keeps_the_package() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let bin = root.join("scoop").join("apps").join("zan").join("current");
    let zan = copy_zan(&bin);
    // The package of Scoop makes its own proxies. zan does not touch them.
    common::place_copy(Path::new(BIN), &proxy(&bin, "lean"));
    add_data(root);
    let out = run(
        &zan,
        root,
        &["self", "uninstall", "--purge", "--yes", "--json"],
    );
    let stdout = text(&out.stdout);
    assert!(out.status.success(), "{stdout} {}", text(&out.stderr));
    assert!(stdout.contains(r#""type":"self.uninstall""#), "{stdout}");
    assert!(stdout.contains(r#""manager":"Scoop""#), "{stdout}");
    assert!(
        stdout.contains(r#""next":"Now run `scoop uninstall zan`""#),
        "{stdout}"
    );
    for dir in ["cache", "config", "zan-home"] {
        assert!(!root.join(dir).exists(), "{dir}");
    }
    assert_eq!(names(&bin).len(), 2);

    let out = run(&zan, root, &["self", "uninstall"]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert_eq!(err.trim_end(), "Now run `scoop uninstall zan`");
}

#[test]
fn uninstall_of_a_bare_binary_names_the_file() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let bin = root.join("bin");
    let zan = copy_zan(&bin);
    let out = run_on_path(&zan, root, &["self", "install"], &[&bin]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let out = run(&zan, root, &["self", "uninstall"]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("Removed 9 proxies from "), "{err}");
    let last = err.lines().last().unwrap_or_default();
    assert!(last.starts_with("Now remove `"), "{err}");
    assert!(last.ends_with(&format!("zan{EXE}`")), "{err}");
    assert!(zan.exists());
}

#[test]
fn toolchain_install_and_new_say_how_to_get_lake() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    fs::create_dir_all(
        root.join("cache")
            .join("toolchains-v1")
            .join("leanprover--lean4---v4.37.1"),
    )
    .unwrap();
    let empty = root.join("empty");
    let tools = root.join("tools");
    fs::create_dir_all(&empty).unwrap();
    fs::create_dir_all(&tools).unwrap();
    fs::write(proxy(&tools, "lake"), "").unwrap();
    let note = "note: no `lake` is on PATH. Run `zan self install`";
    let bin = Path::new(BIN);
    let install = ["toolchain", "install", "v4.37.1"];

    let out = run_on_path(bin, root, &install, &[&empty]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("is already installed"), "{err}");
    assert!(err.contains(note), "{err}");
    let out = run_on_path(bin, root, &install, &[&tools]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(!err.contains(note), "{err}");

    let new = ["--offline", "new", "hello"];
    let out = command(bin, root, &new)
        .current_dir(root)
        .env("PATH", &empty)
        .output()
        .unwrap();
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains(note), "{err}");
}
