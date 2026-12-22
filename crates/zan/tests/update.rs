//! `zan update --lake-compat` on local Git repositories. The toolchains
//! are names only: a workspace with `lakefile.toml` needs no Lean. No test
//! uses the network.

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
        let home = Self { _tmp: tmp, root };
        fs::create_dir_all(home.root.join("home")).unwrap();
        fs::write(
            home.gitconfig(),
            "[user]\n\tname = zan test\n\temail = test@example.invalid\n\
             [init]\n\tdefaultBranch = main\n\
             [advice]\n\tdetachedHead = false\n\
             [protocol \"file\"]\n\tallow = always\n\
             [core]\n\tautocrlf = false\n",
        )
        .unwrap();
        home
    }

    fn gitconfig(&self) -> PathBuf {
        self.root.join("home").join(".gitconfig")
    }

    fn env(&self, command: &mut Command) {
        command
            .env("HOME", self.root.join("home"))
            .env("USERPROFILE", self.root.join("home"))
            .env("GIT_CONFIG_GLOBAL", self.gitconfig())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("LC_ALL", "C");
    }

    fn zan(&self, cwd: &Path, args: &[&str]) -> Output {
        let mut command = Command::new(BIN);
        command
            .args(args)
            .current_dir(cwd)
            .env_remove("ZAN_JSON")
            .env_remove("ZAN_COLOR")
            .env_remove("ZAN_OFFLINE")
            .env_remove("ZAN_TOOLCHAIN")
            .env_remove("ELAN_TOOLCHAIN")
            .env_remove("LAKE_PKG_URL_MAP")
            .env("NO_COLOR", "1")
            .env("ZAN_CACHE_DIR", self.root.join("cache"))
            .env("ZAN_CONFIG_DIR", self.root.join("config"))
            .env("ELAN_HOME", self.root.join("elan"))
            // No test may reach Reservoir.
            .env("RESERVOIR_API_URL", "http://127.0.0.1:9/api/v1");
        self.env(&mut command);
        command.output().unwrap()
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let mut command = Command::new("git");
        command.arg("-C").arg(dir).args(args);
        self.env(&mut command);
        let out = command.output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", text(&out.stderr));
        text(&out.stdout).trim().to_owned()
    }

    fn dir(&self, rel: &str) -> PathBuf {
        let dir = self.root.join(rel);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A Git repository `name` with a `lakefile.toml` and the toolchain
    /// `toolchain`, and its `file://` URL.
    fn package(&self, name: &str, toolchain: &str) -> (PathBuf, String) {
        let dir = self.dir(&format!("up/{name}"));
        self.git(&dir, &["init", "-q"]);
        fs::write(dir.join("lakefile.toml"), format!("name = \"{name}\"\n")).unwrap();
        fs::write(dir.join("lean-toolchain"), format!("{toolchain}\n")).unwrap();
        self.commit(&dir, "first");
        (dir.clone(), file_url(&dir))
    }

    fn commit(&self, dir: &Path, message: &str) -> String {
        self.git(dir, &["add", "-A"]);
        self.git(dir, &["commit", "-q", "-m", message]);
        self.git(dir, &["rev-parse", "HEAD"])
    }

    /// A workspace `app` that requires `dep` at `main`.
    fn workspace(&self, toolchain: &str, dep_url: &str) -> PathBuf {
        let ws = self.dir("ws");
        fs::write(
            ws.join("lakefile.toml"),
            format!(
                "name = \"app\"\n\n[[require]]\nname = \"dep\"\ngit = \"{dep_url}\"\nrev = \"main\"\n"
            ),
        )
        .unwrap();
        fs::write(ws.join("lean-toolchain"), format!("{toolchain}\n")).unwrap();
        ws
    }
}

fn file_url(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    if text.starts_with('/') {
        format!("file://{text}")
    } else {
        format!("file:///{text}")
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

fn git_works() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

fn manifest(ws: &Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(ws.join("lake-manifest.json")).unwrap()).unwrap()
}

const V38: &str = "leanprover/lean4:v4.38.0";

#[test]
fn update_needs_lake_compat() {
    let home = Home::new();
    let ws = home.dir("ws");
    fs::write(ws.join("lakefile.toml"), "name = \"app\"\n").unwrap();
    let out = home.zan(&ws, &["update"]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("--lake-compat"));
}

#[test]
fn update_writes_the_manifest_and_the_checkout() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (dep, url) = home.package("dep", V38);
    let c1 = home.git(&dep, &["rev-parse", "HEAD"]);
    let ws = home.workspace(V38, &url);

    let stderr = ok(&home.zan(&ws, &["update", "--lake-compat"]));
    assert!(
        stderr.contains("info: app: no previous manifest, creating one from scratch"),
        "{stderr}"
    );
    let m = manifest(&ws);
    let entry = &m["packages"][0];
    assert_eq!(entry["name"], "dep");
    assert_eq!(entry["rev"], c1.as_str());
    assert_eq!(entry["inputRev"], "main");
    assert_eq!(entry["url"], url.as_str());
    let clone = ws.join(".lake").join("packages").join("dep");
    assert_eq!(home.git(&clone, &["rev-parse", "HEAD"]), c1);
    assert_eq!(home.git(&clone, &["config", "remote.origin.url"]), url);
    let first = fs::read(ws.join("lake-manifest.json")).unwrap();
    assert!(first.ends_with(b"}\n"));

    // A second run changes nothing.
    let stderr = ok(&home.zan(&ws, &["update", "--lake-compat"]));
    assert!(stderr.contains("up to date"), "{stderr}");
    assert_eq!(fs::read(ws.join("lake-manifest.json")).unwrap(), first);

    // A new commit: the checkout moves, the build files stay, and a file
    // that git does not track is kept aside.
    fs::write(dep.join("Dep.lean"), "def x := 1\n").unwrap();
    let c2 = home.commit(&dep, "second");
    fs::create_dir_all(clone.join(".lake").join("build")).unwrap();
    fs::write(clone.join(".lake").join("build").join("out"), "o").unwrap();
    fs::write(clone.join("mine.txt"), "mine").unwrap();
    let stderr = ok(&home.zan(&ws, &["update", "--lake-compat"]));
    assert_eq!(manifest(&ws)["packages"][0]["rev"], c2.as_str());
    assert_eq!(home.git(&clone, &["rev-parse", "HEAD"]), c2);
    assert!(clone.join("Dep.lean").is_file());
    assert!(clone.join(".lake").join("build").join("out").is_file());
    assert!(!clone.join("mine.txt").exists());
    assert!(stderr.contains("Z0311"), "{stderr}");
    let kept = fs::read_dir(ws.join(".lake").join("zan").join("kept"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect::<Vec<_>>();
    assert_eq!(kept.len(), 1);
    assert!(kept[0].join("mine.txt").is_file());
}

#[test]
fn a_newer_toolchain_of_a_dependency_writes_both_files() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (_, url) = home.package("dep", V38);
    let ws = home.workspace("leanprover/lean4:v4.37.0", &url);
    let stderr = ok(&home.zan(&ws, &["update", "--lake-compat"]));
    assert!(stderr.contains("updating toolchain to"), "{stderr}");
    assert_eq!(fs::read_to_string(ws.join("lean-toolchain")).unwrap(), V38);
    assert_eq!(manifest(&ws)["packages"][0]["name"], "dep");
    assert!(!ws.join(".lake").join("zan").join("update.plan").exists());
}

#[test]
fn keep_toolchain_leaves_lean_toolchain() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (_, url) = home.package("dep", V38);
    let ws = home.workspace("leanprover/lean4:v4.37.0", &url);
    ok(&home.zan(&ws, &["update", "--lake-compat", "--no-toolchain-update"]));
    assert_eq!(
        fs::read_to_string(ws.join("lean-toolchain")).unwrap(),
        "leanprover/lean4:v4.37.0\n"
    );
    assert_eq!(manifest(&ws)["packages"][0]["name"], "dep");
}

#[test]
fn dry_run_writes_nothing() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (_, url) = home.package("dep", V38);
    let ws = home.workspace(V38, &url);
    let stderr = ok(&home.zan(&ws, &["update", "--lake-compat", "--dry-run"]));
    assert!(stderr.contains("would check out"), "{stderr}");
    assert!(
        stderr.contains("would write lake-manifest.json"),
        "{stderr}"
    );
    assert!(!ws.join("lake-manifest.json").exists());
    assert!(!ws.join(".lake").join("packages").exists());
}

#[test]
fn an_unknown_toolchain_needs_the_real_lake() {
    let home = Home::new();
    let ws = home.dir("ws");
    fs::write(ws.join("lakefile.toml"), "name = \"app\"\n").unwrap();
    fs::write(
        ws.join("lean-toolchain"),
        "leanprover/lean4-pr-releases:pr-release-1234\n",
    )
    .unwrap();
    let out = home.zan(&ws, &["update", "--lake-compat", "--dry-run"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("Z0309"), "{}", text(&out.stderr));
}

#[test]
fn a_bad_url_map_is_an_error() {
    let home = Home::new();
    let ws = home.dir("ws");
    fs::write(ws.join("lakefile.toml"), "name = \"app\"\n").unwrap();
    fs::write(ws.join("lean-toolchain"), format!("{V38}\n")).unwrap();
    let mut command = Command::new(BIN);
    command
        .args(["update", "--lake-compat"])
        .current_dir(&ws)
        .env("NO_COLOR", "1")
        .env("ZAN_CACHE_DIR", home.root.join("cache"))
        .env("ZAN_CONFIG_DIR", home.root.join("config"))
        .env("ELAN_HOME", home.root.join("elan"))
        .env_remove("ZAN_TOOLCHAIN")
        .env_remove("ELAN_TOOLCHAIN")
        .env("LAKE_PKG_URL_MAP", "{");
    let out = command.output().unwrap();
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("'LAKE_PKG_URL_MAP' has invalid JSON"),
        "{}",
        text(&out.stderr)
    );
}
