//! `zan update` and `zan update --lake-compat` on local Git repositories.
//! The toolchains are names only: a workspace with `lakefile.toml` needs
//! no Lean. No test uses the network.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod common;

use common::recorded;

const BIN: &str = env!("CARGO_BIN_EXE_zan");

struct Home {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    /// The URL of each package that a test made. zan fetches a `file://`
    /// URL only if the user wrote it, so each run gets them in
    /// `LAKE_PKG_URL_MAP`.
    urls: std::cell::RefCell<std::collections::BTreeMap<String, String>>,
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
        let home = Self {
            _tmp: tmp,
            root,
            urls: std::cell::RefCell::default(),
        };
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
        self.zan_with(cwd, args, &[])
    }

    fn zan_with(&self, cwd: &Path, args: &[&str], vars: &[(&str, &str)]) -> Output {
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
            .env_remove("LAKE_SANDBOX")
            .env_remove("LAKE_INADVISABLY_NO_SANDBOX")
            .env("NO_COLOR", "1")
            .env("ZAN_CACHE_DIR", self.root.join("cache"))
            .env("ZAN_HOME", self.root.join("data"))
            .env("ZAN_CONFIG_DIR", self.root.join("config"))
            .env("ELAN_HOME", self.root.join("elan"))
            // No test may reach Reservoir.
            .env("RESERVOIR_API_URL", "http://127.0.0.1:9/api/v1");
        if !self.urls.borrow().is_empty() {
            let map = serde_json::to_string(&*self.urls.borrow()).unwrap();
            command.env("LAKE_PKG_URL_MAP", map);
        }
        self.env(&mut command);
        command.envs(vars.iter().copied());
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
        let url = file_url(&dir);
        self.urls.borrow_mut().insert(name.to_owned(), url.clone());
        (dir.clone(), url)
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

/// zan asks a remote for its branches and tags. For another ref, such as a
/// pull request, it asks for all refs.
#[test]
fn a_require_of_a_pull_request_works() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (dep, url) = home.package("dep", V38);
    fs::write(dep.join("Dep.lean"), "def x := 1\n").unwrap();
    let pull = home.commit(&dep, "pull request");
    home.git(&dep, &["update-ref", "refs/pull/7/head", &pull]);
    home.git(&dep, &["reset", "-q", "--hard", "HEAD~1"]);
    let ws = home.workspace(V38, &url);
    let lakefile = fs::read_to_string(ws.join("lakefile.toml")).unwrap();
    for args in [&["update"][..], &["update", "--lake-compat"]] {
        for rev in ["refs/pull/7/head", "pull/7/head"] {
            let text = lakefile.replace("\"main\"", &format!("\"{rev}\""));
            fs::write(ws.join("lakefile.toml"), text).unwrap();
            let _ = fs::remove_file(ws.join("lake-manifest.json"));
            ok(&home.zan(&ws, args));
            let entry = &manifest(&ws)["packages"][0];
            assert_eq!(entry["rev"], pull.as_str());
            assert_eq!(entry["inputRev"], rev);
        }
    }
}

#[test]
fn a_newer_toolchain_of_a_dependency_writes_both_files() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (_, url) = home.package("dep", V38);
    let ws = home.workspace("leanprover/lean4:v4.37.0", &url);
    // A dry run says that it would update the toolchain.
    for args in [
        &["update", "--dry-run"][..],
        &["update", "--lake-compat", "--dry-run"],
    ] {
        let stderr = ok(&home.zan(&ws, args));
        assert!(
            stderr.contains(&format!("would update toolchain to '{V38}'")),
            "{stderr}"
        );
        assert!(!stderr.contains("updating toolchain"), "{stderr}");
        assert_eq!(
            fs::read_to_string(ws.join("lean-toolchain")).unwrap(),
            "leanprover/lean4:v4.37.0\n"
        );
    }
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

/// A dry run shows only what the real run then does.
#[test]
fn a_dry_run_of_an_up_to_date_project_shows_no_step() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (_, url) = home.package("dep", V38);
    let ws = home.workspace(V38, &url);
    ok(&home.zan(&ws, &["update", "--lake-compat"]));
    let dry = ["update", "--lake-compat", "--dry-run"];
    let stderr = ok(&home.zan(&ws, &dry));
    assert!(!stderr.contains("would"), "{stderr}");
    assert!(stderr.contains("the manifest is up to date"), "{stderr}");
    let stderr = ok(&home.zan(&ws, &["update", "--dry-run"]));
    assert!(
        stderr.contains("Already up to date: zan would write no file"),
        "{stderr}"
    );

    // Without its clone, the real run makes the clone and writes no file.
    let clone = ws.join(".lake").join("packages").join("dep");
    fs::remove_dir_all(&clone).unwrap();
    for args in [&dry[..], &["update", "--dry-run"]] {
        let stderr = ok(&home.zan(&ws, args));
        assert!(stderr.contains("would check out"), "{stderr}");
        assert!(!stderr.contains("would write"), "{stderr}");
        assert!(stderr.contains("the manifest is up to date"), "{stderr}");
        assert!(!stderr.contains("Already up to date"), "{stderr}");
        assert!(!clone.exists());
    }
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

/// A new commit in the repository `dir`.
fn bump(home: &Home, dir: &Path, name: &str) -> String {
    fs::write(dir.join(format!("{name}.txt")), name).unwrap();
    home.commit(dir, name)
}

/// The directories in `.lake/zan/kept`.
fn kept(ws: &Path) -> Vec<PathBuf> {
    match fs::read_dir(ws.join(".lake").join("zan").join("kept")) {
        Ok(entries) => entries.map(|e| e.unwrap().path()).collect(),
        Err(_) => Vec::new(),
    }
}

#[test]
fn commits_of_the_user_in_a_clone_are_kept() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (dep, url) = home.package("dep", V38);
    let ws = home.workspace(V38, &url);
    ok(&home.zan(&ws, &["update", "--lake-compat"]));
    let clone = ws.join(".lake").join("packages").join("dep");

    // A commit on the detached `HEAD`.
    let mine = bump(&home, &clone, "mine");
    bump(&home, &dep, "up1");
    let stderr = ok(&home.zan(&ws, &["update", "--lake-compat"]));
    assert!(stderr.contains("Z0311"), "{stderr}");
    let found = kept(&ws);
    assert_eq!(found.len(), 1);
    assert_eq!(home.git(&found[0], &["rev-parse", "HEAD"]), mine);

    // A commit on a branch that is not checked out.
    let base = home.git(&clone, &["rev-parse", "HEAD"]);
    home.git(&clone, &["switch", "-q", "-c", "work"]);
    let work = bump(&home, &clone, "work");
    home.git(&clone, &["checkout", "-q", "--detach", &base]);
    assert_eq!(home.git(&clone, &["status", "--porcelain"]), "");
    bump(&home, &dep, "up2");
    let stderr = ok(&home.zan(&ws, &["update", "--lake-compat"]));
    assert!(stderr.contains("Z0311"), "{stderr}");
    assert_eq!(kept(&ws).len(), 2);
    assert!(kept(&ws).iter().any(|k| k.join(".git").exists()
        && home.git(
            k,
            &["for-each-ref", "--format=%(objectname)", "refs/heads/work"]
        ) == work));

    // A stash.
    fs::write(clone.join("lakefile.toml"), "name = \"dep\"\n# mine\n").unwrap();
    home.git(&clone, &["stash", "push", "-q"]);
    assert_eq!(home.git(&clone, &["status", "--porcelain"]), "");
    bump(&home, &dep, "up3");
    let stderr = ok(&home.zan(&ws, &["update", "--lake-compat"]));
    assert!(stderr.contains("Z0311"), "{stderr}");
    assert_eq!(kept(&ws).len(), 3);

    // A commit with a tag of the user at `HEAD`.
    let fix = bump(&home, &clone, "fix");
    home.git(&clone, &["tag", "my-fix"]);
    bump(&home, &dep, "up4");
    let stderr = ok(&home.zan(&ws, &["update", "--lake-compat"]));
    assert!(stderr.contains("Z0311"), "{stderr}");
    assert_eq!(kept(&ws).len(), 4);
    assert!(
        kept(&ws)
            .iter()
            .any(|k| k.join(".git").exists() && home.git(k, &["rev-parse", "HEAD"]) == fix)
    );
}

#[test]
fn clean_clones_of_zan_and_lake_are_removed() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (dep, url) = home.package("dep", V38);
    let ws = home.workspace(V38, &url);
    ok(&home.zan(&ws, &["update", "--lake-compat"]));
    let packages = ws.join(".lake").join("packages");
    let clone = packages.join("dep");

    // A checkout of zan.
    let c2 = bump(&home, &dep, "up1");
    let stderr = ok(&home.zan(&ws, &["update", "--lake-compat"]));
    assert!(!stderr.contains("Z0311"), "{stderr}");
    assert_eq!(home.git(&clone, &["rev-parse", "HEAD"]), c2);

    // Lake from v4.35 makes a clone with `git init` and `git fetch`.
    fs::remove_dir_all(&clone).unwrap();
    fs::create_dir_all(&clone).unwrap();
    home.git(&clone, &["init", "-q"]);
    home.git(&clone, &["remote", "add", "origin", &url]);
    home.git(&clone, &["fetch", "-q", "origin"]);
    home.git(&clone, &["checkout", "-q", "--detach", &c2]);
    let c3 = bump(&home, &dep, "up2");
    let stderr = ok(&home.zan(&ws, &["update", "--lake-compat"]));
    assert!(!stderr.contains("Z0311"), "{stderr}");
    assert_eq!(home.git(&clone, &["rev-parse", "HEAD"]), c3);

    // Lake before v4.35 runs `git clone`, which makes a branch.
    fs::remove_dir_all(&clone).unwrap();
    home.git(&packages, &["clone", "-q", &url, "dep"]);
    home.git(&clone, &["checkout", "-q", "--detach", &c3]);
    let c4 = bump(&home, &dep, "up3");
    let stderr = ok(&home.zan(&ws, &["update", "--lake-compat"]));
    assert!(!stderr.contains("Z0311"), "{stderr}");
    assert_eq!(home.git(&clone, &["rev-parse", "HEAD"]), c4);

    // Lake from v4.35 fetches only a tag when the revision is a tag.
    home.git(&dep, &["tag", "v1", &c4]);
    fs::remove_dir_all(&clone).unwrap();
    fs::create_dir_all(&clone).unwrap();
    home.git(&clone, &["init", "-q"]);
    home.git(&clone, &["fetch", "-q", &url, "+refs/tags/v1:refs/tags/v1"]);
    home.git(&clone, &["checkout", "-q", "--detach", &c4]);
    let c5 = bump(&home, &dep, "up4");
    let stderr = ok(&home.zan(&ws, &["update", "--lake-compat"]));
    assert!(!stderr.contains("Z0311"), "{stderr}");
    assert_eq!(home.git(&clone, &["rev-parse", "HEAD"]), c5);
    assert_eq!(kept(&ws), Vec::<PathBuf>::new());
}

#[test]
fn a_clone_that_a_kill_left_aside_is_not_lost() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (_, url) = home.package("dep", V38);
    let ws = home.workspace(V38, &url);
    ok(&home.zan(&ws, &["update", "--lake-compat"]));
    let packages = ws.join(".lake").join("packages");
    let clone = packages.join("dep");

    // A kill after zan moved the clone aside, and in a copy.
    let aside = packages.join(".zan-aside-1-2-3-dep");
    fs::rename(&clone, &aside).unwrap();
    fs::create_dir_all(packages.join(".zan-copy-1-2-3")).unwrap();
    let stderr = ok(&home.zan(&ws, &["update", "--lake-compat"]));
    assert!(!stderr.contains("Z0311"), "{stderr}");
    assert!(clone.join("lakefile.toml").is_file());
    assert!(!aside.exists());
    assert!(!packages.join(".zan-copy-1-2-3").exists());

    // A kill after the new clone: the old one goes to `kept`.
    fs::create_dir_all(&aside).unwrap();
    fs::write(aside.join("mine.txt"), "mine").unwrap();
    let stderr = ok(&home.zan(&ws, &["update", "--lake-compat"]));
    assert!(stderr.contains("Z0311"), "{stderr}");
    assert!(!aside.exists());
    let found = kept(&ws);
    assert_eq!(found.len(), 1);
    assert!(found[0].join("mine.txt").is_file());
}

#[cfg(unix)]
#[test]
fn a_linked_lean_toolchain_is_written_through_the_link() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (_, url) = home.package("dep", V38);
    let ws = home.workspace("leanprover/lean4:v4.37.0", &url);
    // The link goes out of the workspace, as in a test project.
    let real = home.root.join("lean-toolchain");
    fs::rename(ws.join("lean-toolchain"), &real).unwrap();
    std::os::unix::fs::symlink("../lean-toolchain", ws.join("lean-toolchain")).unwrap();
    let stderr = ok(&home.zan(&ws, &["update", "--lake-compat"]));
    assert!(stderr.contains("updating toolchain to"), "{stderr}");
    let link = fs::symlink_metadata(ws.join("lean-toolchain")).unwrap();
    assert!(link.file_type().is_symlink());
    assert_eq!(fs::read_to_string(&real).unwrap(), V38);
    assert_eq!(manifest(&ws)["packages"][0]["name"], "dep");
}

#[test]
fn a_held_lock_stops_the_update() {
    let home = Home::new();
    let ws = home.dir("ws");
    fs::write(ws.join("lakefile.toml"), "name = \"app\"\n").unwrap();
    fs::write(ws.join("lean-toolchain"), format!("{V38}\n")).unwrap();
    let dir = home.dir("ws/.lake/zan");
    let _held = zan_fs::LockOptions::exclusive()
        .lock(&dir.join("lock"), |_| {})
        .unwrap();
    let out = home.zan_with(
        &ws,
        &["update", "--lake-compat"],
        &[("ZAN_LOCK_TIMEOUT", "0")],
    );
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("Z0507"), "{}", text(&out.stderr));
    assert!(!ws.join("lake-manifest.json").exists());
    // A dry run writes nothing, so it does not need the lock.
    ok(&home.zan_with(
        &ws,
        &["update", "--lake-compat", "--dry-run"],
        &[("ZAN_LOCK_TIMEOUT", "0")],
    ));
}

/// A toolchain `name` in the toolchains directory of elan. Its `lean` and
/// `lake` write their arguments and the two sandbox variables to
/// `<toolchain>/runs`. `lib/lean/Init.olean` has the header that zan
/// reads, with the Lean `version`, for example `4.38.0`.
#[cfg(unix)]
fn fake_toolchain(home: &Home, name: &str, version: &str) -> PathBuf {
    let rel = format!(
        "elan/toolchains/{}",
        name.replace('/', "--").replace(':', "---")
    );
    let dir = home.dir(&rel);
    let bin = home.dir(&format!("{rel}/bin"));
    let script = format!(
        "#!/bin/sh\nprintf '%s %s|%s|%s\\n' \"$(basename \"$0\")\" \"$*\" \
         \"${{LAKE_SANDBOX-unset}}\" \"${{LAKE_INADVISABLY_NO_SANDBOX-unset}}\" >> '{}'\n",
        dir.join("runs").display()
    );
    for program in ["lean", "lake"] {
        common::write_program(&bin.join(program), &script);
    }
    let lib = home.dir(&format!("{rel}/lib/lean"));
    let mut header = [0u8; 88];
    header[..5].copy_from_slice(b"olean");
    header[5] = 2;
    header[7..7 + version.len()].copy_from_slice(version.as_bytes());
    header[40..80].copy_from_slice("1".repeat(40).as_bytes());
    fs::write(lib.join("Init.olean"), header).unwrap();
    dir
}

#[cfg(unix)]
#[test]
fn the_real_lake_gets_both_sandbox_variables() {
    let home = Home::new();
    let name = "leanprover/lean4-pr-releases:pr-release-1234";
    let toolchain = fake_toolchain(&home, name, "4.39.0-pr-1234");
    let ws = home.dir("ws");
    fs::write(ws.join("lakefile.lean"), "import Lake\nopen Lake DSL\n").unwrap();
    fs::write(ws.join("lean-toolchain"), format!("{name}\n")).unwrap();
    let runs = toolchain.join("runs");
    for (vars, want) in [
        (
            &[("LAKE_SANDBOX", "1"), ("LAKE_INADVISABLY_NO_SANDBOX", "1")][..],
            "lake update|1|1",
        ),
        (&[("LAKE_SANDBOX", "1")][..], "lake update|1|unset"),
        (&[("LAKE_SANDBOX", "true")][..], "lake update|true|unset"),
    ] {
        let _ = fs::remove_file(&runs);
        ok(&home.zan_with(&ws, &["update", "--lake-compat"], vars));
        assert_eq!(fs::read_to_string(&runs).unwrap(), format!("{want}\n"));
    }
}

/// With `LAKE_SANDBOX=1`, zan does not run the `lakefile.lean` of a
/// dependency. The error gives the Lake command for `zan update`.
#[cfg(unix)]
#[test]
fn lake_sandbox_stops_the_lakefile_of_a_dependency() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let toolchain = fake_toolchain(&home, V38, "4.38.0");
    let dep = home.dir("up/dep");
    home.git(&dep, &["init", "-q"]);
    fs::write(
        dep.join("lakefile.lean"),
        "import Lake\nopen Lake DSL\npackage dep\n",
    )
    .unwrap();
    fs::write(dep.join("lean-toolchain"), format!("{V38}\n")).unwrap();
    home.commit(&dep, "first");
    let ws = home.workspace(V38, &file_url(&dep));

    let out = home.zan_with(&ws, &["update", "--lake-compat"], &[("LAKE_SANDBOX", "1")]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let stderr = text(&out.stderr);
    // zan first says how it reads the manifest and the toolchain.
    assert_eq!(
        stderr.lines().find(|l| l.starts_with("error")),
        Some(
            "error[Z0318]: .lake/packages/dep/lakefile.lean: LAKE_SANDBOX is set, and zan has \
             no sandbox for the code of this lakefile"
        ),
        "{stderr}"
    );
    // The headline already says why, so there is no `cause:` line.
    assert_eq!(stderr.matches("LAKE_SANDBOX is set").count(), 1, "{stderr}");
    // This toolchain has no `Lake.CLI.Sandbox`, so no `lake --sandbox`.
    assert!(
        stderr.contains("has no sandbox. Lake has one from v4.38"),
        "{stderr}"
    );
    assert!(!stderr.contains("--sandbox"), "{stderr}");
    assert!(
        stderr.contains("If you trust this lakefile, set LAKE_INADVISABLY_NO_SANDBOX=1"),
        "{stderr}"
    );

    let cli = toolchain.join("lib/lean/Lake/CLI");
    fs::create_dir_all(&cli).unwrap();
    fs::write(cli.join("Sandbox.olean"), b"").unwrap();
    let out = home.zan_with(&ws, &["update", "--lake-compat"], &[("LAKE_SANDBOX", "1")]);
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains(&format!("run `lake --sandbox update` in {}", ws.display())),
        "{stderr}"
    );
    assert!(!toolchain.join("runs").exists());
    assert!(!ws.join("lake-manifest.json").exists());
}

/// A Git repository `name` whose `lakefile.toml` requires each of `deps`
/// (name, URL) at `main`. Its `.lake` is not in Git.
fn package_with(home: &Home, name: &str, deps: &[(&str, &str)]) -> (PathBuf, String) {
    let dir = home.dir(&format!("up/{name}"));
    home.git(&dir, &["init", "-q"]);
    let requires: Vec<String> = deps
        .iter()
        .map(|(dep, url)| {
            format!("\n[[require]]\nname = \"{dep}\"\ngit = \"{url}\"\nrev = \"main\"\n")
        })
        .collect();
    let requires = requires.concat();
    let lakefile = format!("name = \"{name}\"\n{requires}");
    fs::write(dir.join("lakefile.toml"), lakefile).unwrap();
    fs::write(dir.join("lean-toolchain"), format!("{V38}\n")).unwrap();
    fs::write(dir.join(".gitignore"), ".lake/\n").unwrap();
    home.commit(&dir, "first");
    let url = file_url(&dir);
    home.urls.borrow_mut().insert(name.to_owned(), url.clone());
    (dir.clone(), url)
}

/// Run `zan update` in the package `dir` and commit its manifest.
fn pin(home: &Home, dir: &Path) -> String {
    ok(&home.zan(dir, &["update"]));
    home.commit(dir, "pin")
}

/// The commit of the package `name` in the manifest of `ws`.
fn rev_of(ws: &Path, name: &str) -> String {
    let m = manifest(ws);
    let entry = m["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == name)
        .unwrap_or_else(|| panic!("no {name} in {m}"));
    entry["rev"].as_str().unwrap().to_owned()
}

/// The first line of `stderr` that starts with `prefix`.
fn line<'a>(stderr: &'a str, prefix: &str) -> Option<&'a str> {
    stderr.lines().find(|l| l.starts_with(prefix))
}

#[test]
fn plain_update_writes_what_lake_compat_writes() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (c, c_url) = home.package("c", V38);
    let (a, a_url) = package_with(&home, "a", &[("c", &c_url)]);
    pin(&home, &a);
    bump(&home, &c, "two");
    let (_, b_url) = package_with(&home, "b", &[("c", &c_url)]);
    let ws = home.dir("ws");
    fs::write(
        ws.join("lakefile.toml"),
        format!(
            "name = \"app\"\n\n[[require]]\nname = \"a\"\ngit = \"{a_url}\"\nrev = \"main\"\n\
             \n[[require]]\nname = \"b\"\ngit = \"{b_url}\"\nrev = \"main\"\n"
        ),
    )
    .unwrap();
    fs::write(ws.join("lean-toolchain"), format!("{V38}\n")).unwrap();

    ok(&home.zan(&ws, &["update", "--lake-compat"]));
    let lake = fs::read(ws.join("lake-manifest.json")).unwrap();
    fs::remove_file(ws.join("lake-manifest.json")).unwrap();
    fs::remove_dir_all(ws.join(".lake")).unwrap();
    let stderr = ok(&home.zan(&ws, &["update"]));
    assert_eq!(fs::read(ws.join("lake-manifest.json")).unwrap(), lake);
    assert!(line(&stderr, "Package").is_some(), "{stderr}");
    assert!(stderr.contains("wrote lake-manifest.json"), "{stderr}");
}

#[test]
fn a_second_update_is_already_up_to_date() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (dep, url) = home.package("dep", V38);
    let ws = home.workspace(V38, &url);
    let stderr = ok(&home.zan(&ws, &["update"]));
    assert!(
        stderr.contains("new, required by app"),
        "the table shows the new package: {stderr}"
    );
    let stderr = ok(&home.zan(&ws, &["update"]));
    assert!(
        stderr.contains("Already up to date (1 package checked in "),
        "{stderr}"
    );
    assert!(line(&stderr, "Package").is_none(), "{stderr}");

    // The branch moved: the full run sees it.
    let c2 = bump(&home, &dep, "two");
    let stderr = ok(&home.zan(&ws, &["update"]));
    assert!(stderr.contains("inputRev \"main\" moved"), "{stderr}");
    assert_eq!(rev_of(&ws, "dep"), c2);

    // A clone that is not at its pin is checked out again.
    let clone = ws.join(".lake").join("packages").join("dep");
    home.git(&clone, &["checkout", "-q", "HEAD~1"]);
    let stderr = ok(&home.zan(&ws, &["update"]));
    assert!(!stderr.contains("Already up to date"), "{stderr}");
    assert!(stderr.contains("the manifest is up to date"), "{stderr}");
    assert_eq!(home.git(&clone, &["rev-parse", "HEAD"]), c2);

    // A new `rev` in the lakefile of the root.
    let lakefile = fs::read_to_string(ws.join("lakefile.toml")).unwrap();
    let first = home.git(&dep, &["rev-parse", "HEAD~1"]);
    fs::write(
        ws.join("lakefile.toml"),
        lakefile.replace("rev = \"main\"", &format!("rev = \"{first}\"")),
    )
    .unwrap();
    let stderr = ok(&home.zan(&ws, &["update"]));
    assert!(stderr.contains("inputRev is now"), "{stderr}");
    assert_eq!(rev_of(&ws, "dep"), first);
}

#[test]
fn a_dependency_with_no_manifest_follows_its_branch() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (sub, sub_url) = home.package("sub", V38);
    let (_, url) = package_with(&home, "dep", &[("sub", &sub_url)]);
    let ws = home.workspace(V38, &url);
    ok(&home.zan(&ws, &["update"]));
    let stderr = ok(&home.zan(&ws, &["update"]));
    assert!(
        stderr.contains("Already up to date (2 packages"),
        "{stderr}"
    );
    // `dep` has no manifest, so `sub` follows `main` of its `require`.
    let c2 = bump(&home, &sub, "two");
    let stderr = ok(&home.zan(&ws, &["update"]));
    assert!(!stderr.contains("Already up to date"), "{stderr}");
    assert_eq!(rev_of(&ws, "sub"), c2);
}

#[test]
fn a_path_dependency_with_a_new_require_is_read_again() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (_, url) = home.package("dep", V38);
    let ws = home.dir("ws");
    let lib = home.dir("ws/lib");
    fs::write(lib.join("lakefile.toml"), "name = \"lib\"\n").unwrap();
    fs::write(
        ws.join("lakefile.toml"),
        "name = \"app\"\n\n[[require]]\nname = \"lib\"\npath = \"lib\"\n",
    )
    .unwrap();
    fs::write(ws.join("lean-toolchain"), format!("{V38}\n")).unwrap();
    ok(&home.zan(&ws, &["update"]));
    let stderr = ok(&home.zan(&ws, &["update"]));
    assert!(stderr.contains("Already up to date (1 package"), "{stderr}");
    fs::write(
        lib.join("lakefile.toml"),
        format!("name = \"lib\"\n\n[[require]]\nname = \"dep\"\ngit = \"{url}\"\nrev = \"main\"\n"),
    )
    .unwrap();
    let stderr = ok(&home.zan(&ws, &["update"]));
    assert!(stderr.contains("new, required by lib"), "{stderr}");
    assert_eq!(manifest(&ws)["packages"].as_array().unwrap().len(), 2);
}

#[test]
fn an_unknown_name_is_an_error_for_each_toolchain() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (_, url) = home.package("dep", "leanprover/lean4:v4.32.0");
    let ws = home.workspace("leanprover/lean4:v4.32.0", &url);
    let out = home.zan(&ws, &["update", "depp"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let stderr = text(&out.stderr);
    assert_eq!(
        line(&stderr, "error"),
        Some("error[Z0303]: `depp` is not a dependency of this project"),
        "{stderr}"
    );
    assert!(stderr.contains("Did you mean `dep`?"), "{stderr}");
    assert!(!ws.join(".lake").join("packages").exists());
    // Lake of v4.32 accepts the name with no message.
    ok(&home.zan(&ws, &["update", "--lake-compat", "depp"]));
}

#[test]
fn an_unknown_name_is_an_error_before_the_real_lake() {
    let home = Home::new();
    let ws = home.workspace(
        "leanprover/lean4-pr-releases:pr-release-1234",
        "file:///nowhere/dep",
    );
    let out = home.zan(&ws, &["update", "depp", "--dry-run"]);
    let stderr = text(&out.stderr);
    assert_eq!(
        line(&stderr, "error"),
        Some("error[Z0303]: `depp` is not a dependency of this project"),
        "{stderr}"
    );
    // zan does not run a `lakefile.lean` to read its `require`s, so it
    // gives the name to Lake.
    fs::remove_file(ws.join("lakefile.toml")).unwrap();
    fs::write(ws.join("lakefile.lean"), "import Lake\nopen Lake DSL\n").unwrap();
    let out = home.zan(&ws, &["update", "depp", "--dry-run"]);
    let stderr = text(&out.stderr);
    assert!(
        line(&stderr, "error").is_some_and(|l| l.starts_with("error[Z0309]")),
        "{stderr}"
    );
}

#[test]
fn a_package_that_a_dependency_pins_gets_a_warning_and_can_be_promoted() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (c, c_url) = home.package("c", V38);
    let c1 = home.git(&c, &["rev-parse", "HEAD"]);
    let (a, a_url) = package_with(&home, "a", &[("c", &c_url)]);
    pin(&home, &a);
    let ws = home.workspace(V38, &a_url);
    fs::write(
        ws.join("lakefile.toml"),
        fs::read_to_string(ws.join("lakefile.toml"))
            .unwrap()
            .replace("name = \"dep\"", "name = \"a\""),
    )
    .unwrap();
    ok(&home.zan(&ws, &["update"]));
    let c2 = bump(&home, &c, "two");

    let stderr = ok(&home.zan(&ws, &["update", "c"]));
    assert_eq!(
        line(&stderr, "warning["),
        Some(
            "warning[Z0408]: c is pinned by a, not by your lakefile; updating it alone has no effect"
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("the manifest of a pins c at {}", &c1[..7])),
        "{stderr}"
    );
    assert!(stderr.contains("`zan update c --promote`"), "{stderr}");
    assert_eq!(rev_of(&ws, "c"), c1);

    let stderr = ok(&home.zan(&ws, &["update", "c", "--promote"]));
    let lakefile = fs::read_to_string(ws.join("lakefile.toml")).unwrap();
    assert!(
        lakefile.contains(&format!("git = \"{c_url}\"")),
        "{lakefile}"
    );
    assert_eq!(rev_of(&ws, "c"), c2, "{stderr}");
    let m = manifest(&ws);
    let entry = m["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "c")
        .unwrap();
    assert_eq!(entry["inherited"], false);
    // Now the root pins it, so a dependency cannot.
    let stderr = ok(&home.zan(&ws, &["update", "c", "--promote"]));
    assert!(
        stderr.contains("c is a direct dependency already"),
        "{stderr}"
    );
}

/// Packages `c` and `d`, and packages `a` and `b` that require both at
/// `main` and pin them at different commits. The second commit of `c` has
/// `c_toolchain`. Then a workspace with `toolchain` that requires `a` and
/// `b`. Gives the workspace and the commits of `c`.
fn two_pins(home: &Home, a: &str, toolchain: &str, c_toolchain: &str) -> (PathBuf, String, String) {
    let (c, c_url) = home.package("c", V38);
    let (d, d_url) = home.package("d", V38);
    let c1 = home.git(&c, &["rev-parse", "HEAD"]);
    let deps = [("c", c_url.as_str()), ("d", d_url.as_str())];
    let (a_dir, a_url) = package_with(home, a, &deps);
    pin(home, &a_dir);
    fs::write(c.join("lean-toolchain"), format!("{c_toolchain}\n")).unwrap();
    let c2 = bump(home, &c, "two");
    bump(home, &d, "two");
    let (b_dir, b_url) = package_with(home, "b", &deps);
    pin(home, &b_dir);
    let ws = home.dir("ws");
    fs::write(
        ws.join("lakefile.toml"),
        format!(
            "name = \"app\"\n\n[[require]]\nname = \"{a}\"\ngit = \"{a_url}\"\nrev = \"main\"\n\
             \n[[require]]\nname = \"b\"\ngit = \"{b_url}\"\nrev = \"main\"\n"
        ),
    )
    .unwrap();
    fs::write(ws.join("lean-toolchain"), format!("{toolchain}\n")).unwrap();
    (ws, c1, c2)
}

/// The lines of `stderr` that start with `prefix`.
fn count(stderr: &str, prefix: &str) -> usize {
    stderr.lines().filter(|l| l.starts_with(prefix)).count()
}

#[test]
fn pins_that_differ_give_one_warning_for_each_pair_of_parents() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (ws, c1, c2) = two_pins(&home, "a", V38, V38);
    // `b` needs `c` and `d` at `main`, and the commits of `a` are on
    // `main` with the same toolchain. So the user has nothing to do, and
    // only `-v` shows the conflict.
    let stderr = ok(&home.zan(&ws, &["update"]));
    assert!(!stderr.contains("Z0408"), "{stderr}");
    fs::remove_file(ws.join("lake-manifest.json")).unwrap();
    let stderr = ok(&home.zan(&ws, &["update", "-v"]));
    assert_eq!(count(&stderr, "warning[Z0408]"), 1, "{stderr}");
    let warning = line(&stderr, "warning[Z0408]").unwrap_or_else(|| panic!("{stderr}"));
    assert!(
        warning.starts_with("warning[Z0408]: 2 packages are pinned differently by the manifest of"),
        "{stderr}"
    );
    assert!(
        stderr.contains(&c1[..7]) && stderr.contains(&c2[..7]),
        "{stderr}"
    );
    // The names come in the order of the manifest of the kept pins.
    assert!(
        stderr.contains("`zan update c d --promote`")
            || stderr.contains("`zan update d c --promote`"),
        "{stderr}"
    );
    // No Mathlib, so no note about its cache.
    assert!(!stderr.contains("Mathlib"), "{stderr}");
    // `--lake-compat` gives the messages of Lake only.
    fs::remove_file(ws.join("lake-manifest.json")).unwrap();
    let stderr = ok(&home.zan(&ws, &["update", "--lake-compat"]));
    assert!(!stderr.contains("Z0408"), "{stderr}");

    // The user named `d`, and the pin of `a` blocks its update.
    let stderr = ok(&home.zan(&ws, &["update", "d"]));
    let warning = stderr
        .lines()
        .find(|l| l.contains("pinned differently"))
        .unwrap_or_else(|| panic!("{stderr}"));
    assert!(
        warning.starts_with("warning[Z0408]: d is pinned differently"),
        "{stderr}"
    );
}

#[test]
fn a_pin_that_the_kept_commit_does_not_fit_gets_a_warning() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    // Lake keeps the pins of `b`, the later `require`. Its commit of `c`
    // has an older toolchain than the commit that `a` needs. A branch
    // moves forward, so this commit does not fit the pin of `a`.
    let (ws, c1, c2) = two_pins(&home, "a", V38, "leanprover/lean4:v4.37.0");
    let stderr = ok(&home.zan(&ws, &["update"]));
    assert_eq!(count(&stderr, "warning[Z0408]"), 1, "{stderr}");
    assert_eq!(
        line(&stderr, "warning[Z0408]"),
        Some(
            "warning[Z0408]: c is pinned differently by the manifest of b and the manifest of a; \
             Lake uses the pin of the manifest of b"
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains(&c1[..7]) && stderr.contains(&c2[..7]),
        "{stderr}"
    );
    // `d` fits, so it is not in the warning.
    assert!(!stderr.contains("  d: the manifest"), "{stderr}");
    assert!(stderr.contains("`zan update c --promote`"), "{stderr}");
    assert!(
        stderr.contains("`zan update --resolver pubgrub`"),
        "{stderr}"
    );
    let stderr = ok(&home.zan(&ws, &["update", "--lake-compat"]));
    assert!(!stderr.contains("pubgrub"), "{stderr}");
}

#[test]
fn a_new_toolchain_does_not_show_a_conflict_two_times() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (ws, _, _) = two_pins(&home, "a", "leanprover/lean4:v4.37.0", V38);
    let stderr = ok(&home.zan(&ws, &["update", "-v"]));
    assert!(stderr.contains("so zan runs the update again"), "{stderr}");
    assert_eq!(count(&stderr, "warning[Z0408]"), 1, "{stderr}");
    assert_eq!(
        fs::read_to_string(ws.join("lean-toolchain")).unwrap(),
        format!("{V38}\n")
    );
}

#[test]
fn a_pin_of_mathlib_gets_a_note_about_the_cache() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (ws, _, _) = two_pins(&home, "mathlib", V38, V38);
    // The later `require` wins, so Lake does not use the pins of Mathlib.
    let note = "so the Mathlib cache does not fit, \
                and Lake builds Mathlib from source, which can take hours";
    // The pins are on `main` with one toolchain, but the cache needs the
    // pins of Mathlib, so zan shows them with no `-v`.
    let stderr = ok(&home.zan(&ws, &["update"]));
    assert_eq!(count(&stderr, "warning[Z0408]"), 1, "{stderr}");
    assert!(stderr.contains(note), "{stderr}");
    assert!(!stderr.contains("pubgrub"), "{stderr}");
    assert!(
        stderr.contains("Lake does not use the pins of Mathlib for c, d,")
            || stderr.contains("Lake does not use the pins of Mathlib for d, c,"),
        "{stderr}"
    );
    // The solver takes the same pins, and does not say that Lake chose.
    let stderr = ok(&home.zan(&ws, &PUBGRUB));
    assert_eq!(count(&stderr, "warning[Z0408]"), 1, "{stderr}");
    assert!(
        stderr.contains("zan does not use the pins of Mathlib for") && stderr.contains(note),
        "{stderr}"
    );
    assert!(!stderr.contains("Lake uses"), "{stderr}");

    let stderr = ok(&home.zan(&ws, &["update", "c"]));
    assert!(
        stderr
            .lines()
            .any(|l| l.starts_with("warning[Z0408]: c is pinned by")
                && l.ends_with("updating it alone has no effect")),
        "{stderr}"
    );
    assert!(stderr.contains("Mathlib pins c too"), "{stderr}");

    // A name two times adds one `require`.
    let stderr = ok(&home.zan(&ws, &["update", "c", "c", "--promote"]));
    assert!(stderr.contains("Mathlib pins c too"), "{stderr}");
    let lakefile = fs::read_to_string(ws.join("lakefile.toml")).unwrap();
    assert_eq!(lakefile.matches("name = \"c\"").count(), 1, "{lakefile}");
}

#[test]
fn the_cache_note_is_not_given_two_times() {
    if !git_works() {
        return;
    }
    // e and mathlib pin c at c1, and b pins c at c2. Lake uses the pin of
    // b, so it does not use the pins of mathlib or of e.
    let home = Home::new();
    let (c, c_url) = home.package("c", V38);
    let (e_dir, e_url) = package_with(&home, "e", &[("c", &c_url)]);
    pin(&home, &e_dir);
    let deps = [("c", c_url.as_str()), ("e", e_url.as_str())];
    let (mathlib, mathlib_url) = package_with(&home, "mathlib", &deps);
    pin(&home, &mathlib);
    bump(&home, &c, "two");
    let (b_dir, b_url) = package_with(&home, "b", &[("c", &c_url)]);
    pin(&home, &b_dir);
    let ws = home.dir("ws");
    fs::write(
        ws.join("lakefile.toml"),
        format!(
            "name = \"app\"\n\n[[require]]\nname = \"mathlib\"\ngit = \"{mathlib_url}\"\nrev = \"main\"\n\
             \n[[require]]\nname = \"b\"\ngit = \"{b_url}\"\nrev = \"main\"\n"
        ),
    )
    .unwrap();
    fs::write(ws.join("lean-toolchain"), format!("{V38}\n")).unwrap();
    // Without `-v`, zan does not show the pin of e, so `-v` gives both.
    let stderr = ok(&home.zan(&ws, &["update", "-v"]));
    assert_eq!(count(&stderr, "warning[Z0408]"), 2, "{stderr}");
    assert_eq!(
        stderr
            .matches("Lake does not use the pins of Mathlib for c,")
            .count(),
        1,
        "{stderr}"
    );
    assert!(!stderr.contains("Mathlib pins c too"), "{stderr}");
}

#[test]
fn locked_is_an_error_before_the_network() {
    let home = Home::new();
    let ws = home.workspace(V38, "https://example.invalid/dep");
    let out = home.zan(&ws, &["update", "--locked"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let stderr = text(&out.stderr);
    assert!(
        line(&stderr, "error").is_some_and(|l| l.starts_with("error[Z0308]")),
        "{stderr}"
    );
}

#[test]
fn a_plain_dry_run_shows_the_table() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (_, url) = home.package("dep", V38);
    let ws = home.workspace(V38, &url);
    let stderr = ok(&home.zan(&ws, &["update", "--dry-run"]));
    assert!(line(&stderr, "Package").is_some(), "{stderr}");
    assert!(stderr.contains("new, required by app"), "{stderr}");
    assert!(
        stderr.contains("would write lake-manifest.json"),
        "{stderr}"
    );
    assert!(!stderr.contains("would check out"), "{stderr}");
    assert!(!ws.join("lake-manifest.json").exists());
    ok(&home.zan(&ws, &["update"]));
    let stderr = ok(&home.zan(&ws, &["update", "--dry-run"]));
    assert!(stderr.contains("Already up to date"), "{stderr}");
}

#[test]
fn plain_update_keeps_the_newline_of_lean_toolchain() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (_, url) = home.package("dep", V38);
    let ws = home.workspace("leanprover/lean4:v4.37.0", &url);
    ok(&home.zan(&ws, &["update"]));
    assert_eq!(
        fs::read_to_string(ws.join("lean-toolchain")).unwrap(),
        format!("{V38}\n")
    );
}

// `zan gc` keeps the toolchain of a recorded project. The record has the
// toolchain after the update, and a dry run writes nothing.
#[test]
fn an_update_records_the_project() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (_, url) = home.package("dep", V38);
    let ws = home.workspace("leanprover/lean4:v4.37.0", &url);
    let data = home.root.join("data");
    ok(&home.zan(&ws, &["update", "--dry-run"]));
    ok(&home.zan(&ws, &["update", "--lake-compat", "--dry-run"]));
    assert_eq!(recorded(&data), []);
    ok(&home.zan(&ws, &["update"]));
    assert_eq!(recorded(&data), [(ws, V38.to_owned())]);
}

/// The packages `a` and `b`, which pin `c`. `a` asks for `main`, and its
/// manifest has the first commit. `b` asks for the second commit. The last
/// `require` of the workspace is `a`, so Lake takes the first commit. Gives
/// the workspace, the repository of `a` and the commits of `c`.
fn two_needs(home: &Home) -> (PathBuf, PathBuf, String, String) {
    let (c, c_url) = home.package("c", V38);
    let c1 = home.git(&c, &["rev-parse", "HEAD"]);
    let (a, a_url) = package_with(home, "a", &[("c", &c_url)]);
    pin(home, &a);
    let c2 = bump(home, &c, "two");
    let (b, b_url) = package_with(home, "b", &[("c", &c_url)]);
    require_at(&b, &c2);
    pin(home, &b);
    let ws = home.dir("ws");
    fs::write(
        ws.join("lakefile.toml"),
        format!(
            "name = \"app\"\n\n[[require]]\nname = \"b\"\ngit = \"{b_url}\"\nrev = \"main\"\n\
             \n[[require]]\nname = \"a\"\ngit = \"{a_url}\"\nrev = \"main\"\n"
        ),
    )
    .unwrap();
    fs::write(ws.join("lean-toolchain"), format!("{V38}\n")).unwrap();
    (ws, a, c1, c2)
}

/// Change the revision of the `require` of the package in `dir`.
fn require_at(dir: &Path, rev: &str) {
    let file = dir.join("lakefile.toml");
    let old = fs::read_to_string(&file).unwrap();
    fs::write(file, old.replace("\"main\"", &format!("\"{rev}\""))).unwrap();
}

/// Change the revision of the first `require` of the workspace.
fn require_at_first(ws: &Path, rev: &str) {
    let file = ws.join("lakefile.toml");
    let old = fs::read_to_string(&file).unwrap();
    fs::write(file, old.replacen("\"main\"", &format!("\"{rev}\""), 1)).unwrap();
}

/// All the files under `dir` with their bytes, but not the lock of zan.
fn files(dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut found = std::collections::BTreeMap::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if !path.ends_with(".lake/zan/lock") {
                found.insert(path.clone(), fs::read(&path).unwrap());
            }
        }
    }
    found
}

const PUBGRUB: [&str; 3] = ["update", "--resolver", "pubgrub"];

const PREVIEW: &str = "warning: `--resolver pubgrub` is a preview and can change";

#[test]
fn the_solver_writes_the_manifest_of_lake_if_it_fits() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (c, c_url) = home.package("c", V38);
    let (a, a_url) = package_with(&home, "a", &[("c", &c_url)]);
    pin(&home, &a);
    bump(&home, &c, "two");
    // The new toolchain comes from `a`.
    let ws = home.workspace("leanprover/lean4:v4.37.0", &a_url);
    let before = files(&ws);
    let dry = ok(&home.zan(&ws, &[&PUBGRUB[..], &["--dry-run"]].concat()));
    assert_eq!(files(&ws), before);
    assert!(dry.contains("would write lake-manifest.json"), "{dry}");
    assert!(dry.contains("would write lean-toolchain"), "{dry}");
    assert!(dry.contains("follows the manifest of dep"), "{dry}");

    let stderr = ok(&home.zan(&ws, &PUBGRUB));
    assert_eq!(count(&stderr, PREVIEW), 1, "{stderr}");
    assert!(!stderr.contains("Z0"), "{stderr}");
    ok(&home.zan(&ws, &["lock", "--check"]));
    let solved = files(&ws);
    let head = |dir: &str| home.git(&ws.join(".lake/packages").join(dir), &["rev-parse", "HEAD"]);
    assert_eq!(head("c"), rev_of(&ws, "c"));

    fs::remove_dir_all(ws.join(".lake")).unwrap();
    for (path, bytes) in &before {
        fs::write(path, bytes).unwrap();
    }
    fs::remove_file(ws.join("lake-manifest.json")).unwrap();
    let stderr = ok(&home.zan(&ws, &["update"]));
    assert!(!stderr.contains("preview"), "{stderr}");
    for file in ["lake-manifest.json", "lean-toolchain"] {
        let file = ws.join(file);
        assert_eq!(fs::read(&file).unwrap(), solved[&file]);
    }
    let stderr = ok(&home.zan(&ws, &PUBGRUB));
    assert!(
        stderr.contains("Already up to date (2 packages"),
        "{stderr}"
    );
}

#[test]
fn the_solver_takes_another_commit_if_the_commit_of_lake_does_not_fit() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (ws, _, c1, c2) = two_needs(&home);
    ok(&home.zan(&ws, &["update"]));
    assert_eq!(rev_of(&ws, "c"), c1);
    let stderr = ok(&home.zan(&ws, &PUBGRUB));
    assert_eq!(rev_of(&ws, "c"), c2);
    assert_eq!(
        line(&stderr, "note:"),
        Some(&*format!(
            "note: lake update would choose `c` commit {} (from the manifest of `a`); zan chose commit {}",
            &c1[..7],
            &c2[..7]
        )),
        "{stderr}"
    );
    assert!(stderr.contains("follows the manifest of b"), "{stderr}");
    let clone = ws.join(".lake").join("packages").join("c");
    assert_eq!(home.git(&clone, &["rev-parse", "HEAD"]), c2);
    // `a` moves alone, and `b` stays.
    let stderr = ok(&home.zan(&ws, &[&PUBGRUB[..], &["a"]].concat()));
    assert!(stderr.contains("Already up to date"), "{stderr}");
    assert_eq!(rev_of(&ws, "c"), c2);
}

// `zan lock` runs only the rules of Lake. The manifest does not say which
// resolver wrote it.
#[test]
fn zan_lock_keeps_the_pins_of_the_solver_if_nothing_differs() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (ws, _, c1, c2) = two_needs(&home);
    ok(&home.zan(&ws, &PUBGRUB));
    let before = files(&ws);
    ok(&home.zan(&ws, &["lock", "--check"]));
    let stderr = ok(&home.zan(&ws, &["lock"]));
    assert!(stderr.contains("changes nothing"), "{stderr}");
    assert_eq!(files(&ws), before);
    assert_eq!(rev_of(&ws, "c"), c2);

    // When a `require` differs, the packages that only a dependency pins
    // come again from the manifests, by the rules of Lake.
    let (a, b) = (rev_of(&ws, "a"), rev_of(&ws, "b"));
    require_at_first(&ws, &b);
    let stderr = ok(&home.zan(&ws, &["lock"]));
    assert_eq!((rev_of(&ws, "a"), rev_of(&ws, "b")), (a, b));
    assert_eq!(rev_of(&ws, "c"), c1, "{stderr}");
    assert!(
        stderr
            .lines()
            .any(|l| l.contains(&c1[..7]) && l.contains(&c2[..7])),
        "{stderr}"
    );
    ok(&home.zan(&ws, &PUBGRUB));
    assert_eq!(rev_of(&ws, "c"), c2);
}

#[test]
fn a_conflict_of_the_solver_changes_no_file() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (ws, a, c1, c2) = two_needs(&home);
    ok(&home.zan(&ws, &["update"]));
    require_at(&a, &c1);
    pin(&home, &a);
    let before = files(&ws);
    for more in [&[][..], &["--dry-run"], &["a"]] {
        let out = home.zan(&ws, &[&PUBGRUB[..], more].concat());
        assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
        let stderr = text(&out.stderr);
        assert_eq!(
            line(&stderr, "error"),
            Some("error[Z0401]: `a` and `b` need different commits of `c`"),
            "{stderr}"
        );
        assert!(stderr.contains(&c2[..7]), "{stderr}");
        assert_eq!(files(&ws), before);
    }
    // The default does not change.
    ok(&home.zan(&ws, &["update"]));
    assert_eq!(rev_of(&ws, "c"), c1);
}

#[test]
fn the_solver_warns_about_a_require_that_no_manifest_has() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (_, c_url) = home.package("c", V38);
    let (dep, dep_url) = package_with(&home, "dep", &[]);
    pin(&home, &dep);
    let lakefile =
        format!("name = \"dep\"\n\n[[require]]\nname = \"c\"\ngit = \"{c_url}\"\nrev = \"main\"\n");
    fs::write(dep.join("lakefile.toml"), lakefile).unwrap();
    home.commit(&dep, "require c");
    let ws = home.workspace(V38, &dep_url);
    let stderr = ok(&home.zan(&ws, &PUBGRUB));
    assert_eq!(count(&stderr, "warning[Z0411]"), 1, "{stderr}");
    assert!(stderr.contains("zan chose `c` as"), "{stderr}");
    let solved = fs::read(ws.join("lake-manifest.json")).unwrap();
    ok(&home.zan(&ws, &["update"]));
    assert_eq!(fs::read(ws.join("lake-manifest.json")).unwrap(), solved);
}

#[test]
fn the_solver_needs_a_toolchain_that_zan_knows() {
    let home = Home::new();
    let toolchain = "leanprover/lean4-pr-releases:pr-release-1234";
    let ws = home.workspace(toolchain, "file:///nowhere/dep");
    let out = home.zan(&ws, &PUBGRUB);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let stderr = text(&out.stderr);
    assert!(
        line(&stderr, "error").is_some_and(|l| l.starts_with("error[Z0309]")),
        "{stderr}"
    );
    for more in ["--lake-compat", "--promote"] {
        let out = home.zan(&ws, &[&PUBGRUB[..], &["dep", more]].concat());
        assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
    }
}

/// A `git` for `PATH` that runs the real one. With `$STOP_ZAN`, its first
/// `read-tree` kills zan, as a kill in the middle of the checkouts does.
/// With `$OUTLIVE`, a file that does not exist, its first `read-tree` also
/// kills zan, and then goes on for one second: it makes files in the new
/// checkout as fast as it can, and makes `$OUTLIVE` at the end.
/// With `$FAIL_IN`, a list of package names, the `read-tree` of a
/// checkout of these packages fails. Each run writes its process ID to
/// `$GIT_PIDS`.
#[cfg(unix)]
fn git_wrapper(home: &Home) -> PathBuf {
    let real = Command::new("/bin/sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    let real = text(&real.stdout).trim().to_owned();
    let bin = home.dir("wrapper");
    let script = format!(
        r#"#!/bin/sh
echo $$ >> "$GIT_PIDS"
case " $* " in
*" read-tree "*)
    if [ -n "$STOP_ZAN" ]; then
        kill -9 $PPID
        exit 1
    fi
    if [ -n "$OUTLIVE" ]; then
        last=
        for arg; do
            [ "$last" = --work-tree ] && break
            last=$arg
        done
        # git also works from the top directory of the checkout.
        cd "$arg" || exit 1
        kill -9 $PPID
        (sleep 1; : > "$OUTLIVE") &
        n=0
        while [ ! -e "$OUTLIVE" ]; do
            n=$(((n + 1) % 500))
            : > "late-$n"
        done
        exit 1
    fi
    for name in $FAIL_IN; do
        case "$*" in
        *"/.$name.zan-"*)
            echo "zan test: no checkout of $name" >&2
            exit 1
            ;;
        esac
    done
    ;;
esac
exec '{real}' "$@"
"#
    );
    common::write_program(&bin.join("git"), &script);
    bin
}

/// The variables for a run of zan with the `git` of [`git_wrapper`].
#[cfg(unix)]
fn with_wrapper(home: &Home, bin: &Path) -> Vec<(&'static str, String)> {
    let path = std::env::var("PATH").unwrap_or_default();
    vec![
        ("PATH", format!("{}:{path}", bin.display())),
        (
            "GIT_PIDS",
            home.root.join("git-pids").to_string_lossy().into_owned(),
        ),
    ]
}

/// Wait until each git that the wrapper started has ended. A git that zan
/// started can outlive a killed zan.
#[cfg(unix)]
fn wait_for_git(home: &Home) {
    let pids = fs::read_to_string(home.root.join("git-pids")).unwrap_or_default();
    for pid in pids.lines() {
        for _ in 0..600 {
            let alive = Command::new("kill")
                .args(["-0", pid])
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if !alive {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}

/// Three packages at a first commit, a workspace that requires them, and
/// a second commit of each one after the first update. Gives the
/// workspace and the directories of the packages.
#[cfg(unix)]
fn three_packages(home: &Home, vars: &[(&str, &str)]) -> (PathBuf, Vec<PathBuf>) {
    let mut dirs = Vec::new();
    let mut deps = Vec::new();
    for name in ["a", "b", "c"] {
        let (dir, url) = home.package(name, V38);
        dirs.push(dir);
        deps.push((name, url));
    }
    let deps: Vec<(&str, &str)> = deps.iter().map(|(n, u)| (*n, u.as_str())).collect();
    let (ws, _) = package_with(home, "app", &deps);
    ok(&home.zan_with(&ws, &["update"], vars));
    for (dir, name) in dirs.iter().zip(["a", "b", "c"]) {
        bump(home, dir, name);
    }
    (ws, dirs)
}

#[cfg(unix)]
#[test]
fn a_kill_in_the_parallel_checkouts_loses_no_clone() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let bin = git_wrapper(&home);
    let vars = with_wrapper(&home, &bin);
    let vars: Vec<(&str, &str)> = vars.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let (ws, dirs) = three_packages(&home, &vars);

    let mut stop = vars.clone();
    stop.push(("STOP_ZAN", "1"));
    let out = home.zan_with(&ws, &["update"], &stop);
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&out.status),
        Some(9)
    );
    wait_for_git(&home);

    let stderr = ok(&home.zan_with(&ws, &["update"], &vars));
    assert!(!stderr.contains("Z0311"), "{stderr}");
    let packages = ws.join(".lake").join("packages");
    for (dir, name) in dirs.iter().zip(["a", "b", "c"]) {
        let head = home.git(dir, &["rev-parse", "HEAD"]);
        assert_eq!(home.git(&packages.join(name), &["rev-parse", "HEAD"]), head);
        assert_eq!(rev_of(&ws, name), head);
    }
    let mut left: Vec<String> = fs::read_dir(&packages)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    assert_eq!(left, ["a", "b", "c"]);
    assert_eq!(kept(&ws), Vec::<PathBuf>::new());
}

/// A kill does not stop the git that zan started. The user can start zan
/// again while that git still writes files.
#[cfg(unix)]
#[test]
fn a_git_that_outlives_zan_does_not_stop_the_next_run() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let bin = git_wrapper(&home);
    let vars = with_wrapper(&home, &bin);
    let vars: Vec<(&str, &str)> = vars.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let (_, url) = home.package("dep", V38);
    let (ws, _) = package_with(&home, "app", &[("dep", &url)]);

    let end = home.root.join("end");
    let mut outlive = vars.clone();
    outlive.push(("OUTLIVE", end.to_str().unwrap()));
    let out = home.zan_with(&ws, &["update"], &outlive);
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&out.status),
        Some(9)
    );

    ok(&home.zan_with(&ws, &["update"], &vars));
    // The old git had the lock of the store, so zan waited for it.
    assert!(end.exists());
    let packages = ws.join(".lake").join("packages");
    assert_eq!(home.git(&packages.join("dep"), &["status", "--short"]), "");
    let left: Vec<_> = fs::read_dir(&packages)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, ["dep"]);
}

#[cfg(unix)]
#[test]
fn a_failed_checkout_does_not_hide_the_others() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let bin = git_wrapper(&home);
    let vars = with_wrapper(&home, &bin);
    let vars: Vec<(&str, &str)> = vars.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let (ws, dirs) = three_packages(&home, &vars);
    let old = fs::read(ws.join("lake-manifest.json")).unwrap();

    let mut fail = vars.clone();
    fail.push(("FAIL_IN", "a c"));
    let out = home.zan_with(&ws, &["update"], &fail);
    assert!(!out.status.success());
    let stderr = text(&out.stderr);
    assert!(stderr.contains("no checkout of a"), "{stderr}");
    assert!(stderr.contains("no checkout of c"), "{stderr}");
    // The checkout of `b` ran, and the other clones are at their old
    // commits. zan wrote no manifest.
    let packages = ws.join(".lake").join("packages");
    let b_head = home.git(&dirs[1], &["rev-parse", "HEAD"]);
    assert_eq!(
        home.git(&packages.join("b"), &["rev-parse", "HEAD"]),
        b_head
    );
    let a_old = home.git(&dirs[0], &["rev-parse", "HEAD~1"]);
    assert_eq!(home.git(&packages.join("a"), &["rev-parse", "HEAD"]), a_old);
    assert_eq!(fs::read(ws.join("lake-manifest.json")).unwrap(), old);
}
