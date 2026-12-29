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
    assert_eq!(shadowed[0]["area"], "path");
    assert_eq!(shadowed[0]["check"], "shadowed");
    assert_eq!(shadowed[0]["code"], "Z0511");
    assert!(shadowed[0]["fix"].as_str().unwrap().starts_with("move "));
    for check in data {
        for key in ["area", "check", "status", "detail", "fix"] {
            assert!(check.get(key).is_some(), "{key} in {check}");
        }
    }
}

/// zan next to elan is a normal install, so doctor gives no warning. It names
/// the tool of each program.
#[test]
fn elan_with_the_lake_of_zan_is_named() {
    let home = Home::new();
    home.file(&format!("elan/bin/elan{EXE}"), "elan");
    home.file(&format!("other/elan{EXE}"), "elan");
    home.dir("empty");
    let run = |dirs: [&str; 2]| {
        let path = dirs.map(|dir| home.root.join(dir));
        let out = home.doctor(&home.root.join("work"), &path, &[], &[]);
        let stdout = text(&out.stdout);
        assert_eq!(out.status.code(), Some(0), "{stdout}");
        assert!(problems(&stdout).is_empty(), "{stdout}");
        stdout.replace('\\', "/")
    };
    let one = "VS Code uses elan, not zan";
    let both = format!("bin/elan{EXE}, but lean, lake are zan, so VS Code uses both");
    let fix = "both. `zan self install --as-elan` makes all of them zan";

    for path in [["bin", "elan/bin"], ["elan/bin", "bin"]] {
        let out = run(path);
        assert!(out.contains(&both) && out.contains(fix), "{out}");
        assert!(!out.contains(one), "{out}");
    }

    // elan is not on PATH, and VS Code then puts it first.
    let out = run(["bin", "empty"]);
    assert!(out.contains(one) && !out.contains("uses both"), "{out}");

    // `--as-elan` does not change an elan in another directory.
    let out = run(["bin", "other"]);
    assert!(out.contains("uses both") && !out.contains(fix), "{out}");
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
fn an_off_build_gate_is_a_warning() {
    let home = Home::new();
    let line = "  ! project: the build gate is off: the environment has ZAN_BUILD_GATE=0";
    let out = home.run(&[], &[("ZAN_BUILD_GATE", "0")]);
    let stdout = text(&out.stdout);
    assert!(stdout.contains(line), "{stdout}");
    assert!(stdout.contains("fix: Unset ZAN_BUILD_GATE"), "{stdout}");
    for value in ["1", "on"] {
        let out = home.run(&[], &[("ZAN_BUILD_GATE", value)]);
        let stdout = text(&out.stdout);
        assert!(!stdout.contains("build gate"), "{value}: {stdout}");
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
#[cfg(windows)]
fn a_long_project_path_is_a_warning() {
    let home = Home::new();
    let bin = [home.root.join("bin")];
    let stdout = text(&home.run(&[], &[]).stdout);
    assert!(
        stdout.contains("  ✓ Windows: current directory: "),
        "{stdout}"
    );

    // A path of about 200 characters: Windows starts programs in it, but
    // the build files of Mathlib do not fit.
    let used = home.root.as_os_str().len();
    let long = "d".repeat(200_usize.saturating_sub(used).max(1));
    home.file(&format!("{long}/lakefile.toml"), "name = \"demo\"\n");
    let dir = home.root.join(long);
    let stdout = text(&home.doctor(&dir, &bin, &[], &[]).stdout);
    assert!(
        stdout.contains("  ! Windows: the project path has "),
        "{stdout}"
    );
    assert!(
        stdout.contains("fix: move the project to a shorter directory"),
        "{stdout}"
    );
    assert!(!stdout.contains("LongPathsEnabled"), "{stdout}");
    let json = text(&home.doctor(&dir, &bin, &["--json"], &[]).stdout);
    assert!(json.contains("\"long_paths_enabled\":"), "{json}");
}

#[test]
#[cfg(windows)]
fn defender_guidance_is_not_a_warning() {
    let stdout = text(&Home::new().run(&[], &[]).stdout);
    let off = "  ✓ Windows: the real-time protection of Defender is off";
    let command = "`Add-MpPreference -ExclusionPath '";
    assert!(stdout.contains(off) != stdout.contains(command), "{stdout}");
    assert!(!stdout.contains("! Windows: if Defender"), "{stdout}");
}

#[test]
#[cfg(windows)]
#[ignore = "needs a ReFS volume in ZAN_TEST_REFS"]
fn doctor_names_the_link_mode_on_refs() {
    let root = std::env::var_os("ZAN_TEST_REFS").expect("ZAN_TEST_REFS is not set");
    let cache = tempfile::tempdir_in(PathBuf::from(root)).unwrap();
    let home = Home::new();
    home.store();
    for name in ["VERSION", "CACHEDIR.TAG"] {
        let from = home.root.join("cache").join(name);
        fs::copy(from, cache.path().join(name)).unwrap();
    }
    let dir = cache.path().to_str().unwrap();
    let stdout = text(&home.run(&[], &[("ZAN_CACHE_DIR", dir)]).stdout);
    assert!(
        stdout.contains(
            "  ✓ link mode: hardlink works in the store; the file system can \
             clone files, but zan does not use this on Windows"
        ),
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

/// A user who can write everywhere, such as root, does not see the warning.
#[cfg(unix)]
#[test]
fn a_store_of_another_user_is_a_warning() {
    use std::os::unix::fs::PermissionsExt as _;

    let home = Home::new();
    home.store();
    home.dir("cache/tmp");
    let tmp = home.root.join("cache/tmp");
    let mode = |mode| fs::set_permissions(&tmp, fs::Permissions::from_mode(mode)).unwrap();
    mode(0o555);
    let root = fs::write(tmp.join("x"), "").is_ok();
    let out = home.run(&[], &[]);
    mode(0o755);
    if root {
        return;
    }
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert!(
        stdout.contains("  ! link mode: you cannot write in the store "),
        "{stdout}"
    );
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

/// A pack in the store whose checksum at the end is not the hash of its
/// bytes.
fn damaged_pack(home: &Home, rev: &str) -> PathBuf {
    let mut bytes = b"PACK\0\0\0\x02\0\0\0\0".to_vec();
    bytes.extend([0; 20]);
    let dir = home.dir("cache/git-v1/0123456789abcdef/zan-packs");
    let pack = dir.join(format!("{rev}.pack"));
    fs::write(&pack, &bytes).unwrap();
    pack
}

#[test]
fn a_changed_pack_is_found_with_deep() {
    let home = Home::new();
    home.store();
    let rev = "0123456789abcdef0123456789abcdef01234567";
    let pack = damaged_pack(&home, rev);

    let out = home.run(&[], &[]);
    let stdout = text(&out.stdout);
    assert!(!stdout.contains("package pack"), "{stdout}");

    let out = home.run(&["--deep"], &[]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert!(
        stdout.contains(&format!(
            "  ✗ store: 1 of 1 package packs have changed bytes: {rev}"
        )),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!("{rev}.pack with the .idx and .tags files")),
        "{stdout}"
    );
    assert!(
        stdout.contains("then run `zan sync` in each project"),
        "{stdout}"
    );
    // `zan doctor` changes nothing.
    assert!(pack.exists());
}

/// A package with a hard link of a damaged pack has the same bytes, so
/// the fix names the package too.
#[cfg(unix)]
#[test]
fn a_changed_pack_names_the_packages_that_link_it() {
    let home = Home::new();
    home.store();
    let rev = "89abcdef0123456789abcdef0123456789abcdef";
    let pack = damaged_pack(&home, rev);
    let project = home.dir("proj");
    home.file("proj/lean-toolchain", "leanprover/lean4:v4.37.1\n");
    let objects = home.dir("proj/.lake/packages/batteries/.git/objects/pack");
    fs::hard_link(&pack, objects.join("pack-00.pack")).unwrap();
    home.dir("proj/.lake/packages/aesop/.git/objects/pack");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let record = serde_json::json!({"version": 1, "projects": [{
        "path": project.display().to_string(),
        "toolchain": "leanprover/lean4:v4.37.1",
        "last_used": now,
    }]});
    home.file("data/projects.json", &record.to_string());

    let out = home.run(&["--deep"], &[]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert!(
        stdout.contains(&format!("package packs have changed bytes: {rev}; these packages have a damaged pack as a hard link: ")),
        "{stdout}"
    );
    assert!(stdout.contains("proj/.lake/packages/batteries"), "{stdout}");
    assert!(!stdout.contains("aesop"), "{stdout}");
    assert!(stdout.contains(", remove "), "{stdout}");
    assert!(
        stdout.contains("(save your own changes in each package first)"),
        "{stdout}"
    );
    assert!(pack.exists());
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

/// A source file that changed in two toolchains is a warning with one
/// command. The command puts the right content back in both.
#[test]
fn a_changed_source_file_of_lean_is_a_warning() {
    const FILE: &str = "src/lean/Init.lean";
    let home = Home::new();
    home.store();
    let store = zan_store::Store::open(home.root.join("cache"))
        .unwrap()
        .sync(false);
    let names = ["v4.37.1", "v4.37.0"].map(|v| format!("leanprover/lean4:{v}"));
    let sources = names.clone().map(|name| {
        let staging = store.staging("test").unwrap();
        let file = staging.path().join(FILE);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "prelude\n").unwrap();
        let adopted = store.adopt(staging.path()).unwrap();
        let receipt = zan_toolchain::Receipt {
            name: name.clone(),
            tree: adopted.tree.id(),
            files: adopted.files,
            bytes: adopted.bytes,
        };
        let path = staging.path().join(zan_toolchain::RECEIPT);
        fs::write(path, receipt.encode()).unwrap();
        let dest = home
            .dir("cache/toolchains-v1")
            .join(zan_version::dir_name(&name));
        store.publish_tree(staging, &dest, &adopted.tree).unwrap();
        dest.join(FILE)
    });
    let out = home.run(&[], &[]);
    let stdout = text(&out.stdout);
    assert!(stdout.contains("2 installed, all trees valid"), "{stdout}");

    // VS Code does the same when the user selects "Overwrite".
    let mut permissions = fs::metadata(&sources[0]).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    fs::set_permissions(&sources[0], permissions).unwrap();
    fs::write(&sources[0], "changed\n").unwrap();
    // Do not open the file in the other toolchain before doctor: that
    // updates its directory entry on NTFS, and hides a check that uses it.

    let out = home.run(&[], &[]);
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains(&format!(
            "{}, {}: 2 source files of Lean changed, for example ",
            names[0], names[1]
        )),
        "{stdout}"
    );
    assert_eq!(fs::read(&sources[1]).unwrap(), b"changed\n");
    let fix = format!("`zan toolchain install {} {}`", names[0], names[1]);
    // The store has one object, so the sample of the store check finds it.
    assert_eq!(stdout.matches(&fix).count(), 2, "{stdout}");
    let out = home.run(&["--deep"], &[]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert_eq!(stdout.matches(&fix).count(), 2, "{stdout}");

    // The download of the archive replaces the object. This test has no
    // archive, so it puts only the right object into the store.
    store.put_bytes(b"prelude\n", false).unwrap();
    let out = Command::new(home.root.join("bin").join(format!("zan{EXE}")))
        .args(["toolchain", "install", &names[0], &names[1]])
        .current_dir(home.root.join("work"))
        .env("HOME", &home.root)
        .env("USERPROFILE", &home.root)
        .env("ZAN_HOME", home.root.join("data"))
        .env("ZAN_CACHE_DIR", home.root.join("cache"))
        .env("ZAN_CONFIG_DIR", home.root.join("config"))
        .env("ELAN_HOME", home.root.join("elan"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    for source in &sources {
        assert_eq!(fs::read(source).unwrap(), b"prelude\n");
        assert!(fs::metadata(source).unwrap().permissions().readonly());
    }
    let out = home.run(&["--deep"], &[]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains("2 installed, all trees valid"), "{stdout}");
}

/// Makes a store tree of `rev` in the repository `repo` of the store, with
/// the file `a.txt` and its index, as a checkout makes it. With `damaged`,
/// the file then gets other bytes of the same size and the same time, so
/// only a hash finds the change.
#[cfg(unix)]
fn store_tree(home: &Home, repo: &str, rev: &str, damaged: bool) -> PathBuf {
    let trees = home.dir(&format!("cache/git-v1/{repo}/zan-trees"));
    let tree = trees.join(rev);
    let files = tree.join("files");
    fs::create_dir_all(&files).unwrap();
    fs::write(files.join("a.txt"), "hello\n").unwrap();
    let git_dir = home.root.join(format!("index-git-{rev}"));
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_INDEX_FILE", tree.join("index"))
            .args([
                "-c",
                "index.version=2",
                "-c",
                "feature.manyFiles=false",
                "-c",
                "core.untrackedCache=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
    };
    git(&["init", "--quiet", "--bare", git_dir.to_str().unwrap()]);
    git(&[
        "--git-dir",
        git_dir.to_str().unwrap(),
        "--work-tree",
        files.to_str().unwrap(),
        "add",
        "a.txt",
    ]);
    fs::write(tree.join("core"), "").unwrap();
    fs::write(trees.join(format!("{rev}.ok")), "copy\n").unwrap();
    if damaged {
        let path = files.join("a.txt");
        let time = fs::metadata(&path).unwrap().modified().unwrap();
        fs::write(&path, "jello\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }
    tree
}

/// `zan doctor --deep` names each damaged store tree and changes nothing.
#[cfg(unix)]
#[test]
fn damaged_package_trees_are_found_with_deep() {
    let home = Home::new();
    home.store();
    let repo = "0123456789abcdef";
    let sound = store_tree(&home, repo, &"a".repeat(40), false);
    let one = store_tree(&home, repo, &"b".repeat(40), true);
    let two = store_tree(&home, "fedcba9876543210", &"c".repeat(40), true);

    let out = home.run(&[], &[]);
    let stdout = text(&out.stdout);
    assert!(!stdout.contains("package tree"), "{stdout}");

    let out = home.run(&["--deep"], &[]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert!(
        stdout.contains("  ✗ store: 2 of 3 package trees have damaged files"),
        "{stdout}"
    );
    let fix = format!(
        "delete the directories {}, {}; the next checkout of each revision makes its tree again",
        one.display(),
        two.display()
    );
    assert!(stdout.contains(&fix), "{stdout}");
    assert!(!stdout.contains(&sound.display().to_string()), "{stdout}");
    for tree in [&sound, &one, &two] {
        assert!(tree.join("files/a.txt").is_file());
        assert!(tree.with_extension("ok").is_file());
    }
    assert_eq!(fs::read(one.join("files/a.txt")).unwrap(), b"jello\n");

    fs::remove_dir_all(&one).unwrap();
    fs::remove_dir_all(&two).unwrap();
    let out = home.run(&["--deep"], &[]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert!(
        stdout.contains("1 package tree re-hashed, all valid"),
        "{stdout}"
    );
}
