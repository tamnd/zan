//! `zan sync` and `zan sync --check` on a workspace whose root `app`
//! requires `a` from a Git repository on the disk. `LAKE_PKG_URL_MAP` has
//! its `file://` URL. The toolchain is not installed, so most runs have
//! `--no-toolchain`. No test uses Lean or the network: the test of the
//! Mathlib cache has a fake toolchain and a cache server in the test.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod common;

use common::recorded;

const BIN: &str = env!("CARGO_BIN_EXE_zan");

const V38: &str = "leanprover/lean4:v4.38.0";
#[cfg(unix)]
const V36: &str = "leanprover/lean4:v4.36.0";

struct Repos {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    /// `LAKE_PKG_URL_MAP`.
    urls: BTreeMap<String, String>,
    /// More variables for each run of zan.
    vars: Vec<(&'static str, String)>,
}

impl Repos {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        // Git on Windows does not read a `\\?\` path.
        let root = PathBuf::from(
            root.to_str()
                .unwrap()
                .strip_prefix(r"\\?\")
                .unwrap_or(root.to_str().unwrap()),
        );
        fs::create_dir_all(root.join("home")).unwrap();
        fs::write(
            root.join("home/.gitconfig"),
            "[user]\n\tname = zan test\n\temail = test@example.invalid\n\
             [init]\n\tdefaultBranch = main\n\
             [advice]\n\tdetachedHead = false\n\
             [protocol \"file\"]\n\tallow = always\n\
             [core]\n\tautocrlf = false\n",
        )
        .unwrap();
        Repos {
            _tmp: tmp,
            root,
            urls: BTreeMap::new(),
            vars: Vec::new(),
        }
    }

    fn env(&self, command: &mut Command) {
        command
            .env("HOME", self.root.join("home"))
            .env("USERPROFILE", self.root.join("home"))
            .env("GIT_CONFIG_GLOBAL", self.root.join("home/.gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("LC_ALL", "C");
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let mut command = Command::new("git");
        command.arg("-C").arg(dir).args(args);
        self.env(&mut command);
        let out = command.output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// A Git repository `name` with a `lakefile.toml`, and its `file://`
    /// URL. The map gets the URL.
    fn repo(&mut self, name: &str) -> String {
        let dir = self.up(name);
        fs::create_dir_all(&dir).unwrap();
        self.git(&dir, &["init", "-q"]);
        fs::write(dir.join("lakefile.toml"), format!("name = \"{name}\"\n")).unwrap();
        fs::write(dir.join("lean-toolchain"), format!("{V38}\n")).unwrap();
        fs::write(dir.join("README"), "first\n").unwrap();
        self.git(&dir, &["add", "-A"]);
        self.git(&dir, &["commit", "-q", "-m", "first"]);
        let url = file_url(&dir);
        self.urls.insert(name.to_owned(), url.clone());
        url
    }

    fn up(&self, name: &str) -> PathBuf {
        self.root.join("up").join(name)
    }

    /// The workspace `app` that requires `name` from `url` at `main`.
    fn workspace(&self, name: &str, url: &str) -> PathBuf {
        let ws = self.root.join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(
            ws.join("lakefile.toml"),
            format!(
                "name = \"app\"\n\n[[require]]\nname = \"{name}\"\ngit = \"{url}\"\nrev = \"main\"\n"
            ),
        )
        .unwrap();
        fs::write(ws.join("lean-toolchain"), format!("{V38}\n")).unwrap();
        ws
    }

    fn zan(&self, ws: &Path, args: &[&str]) -> Output {
        self.command(ws, args).output().unwrap()
    }

    /// The command of [`Repos::zan`], to start it.
    fn command(&self, ws: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        command
            .args(args)
            .current_dir(ws)
            .env_remove("ZAN_JSON")
            .env_remove("ZAN_COLOR")
            .env_remove("ZAN_OFFLINE")
            .env_remove("ZAN_TOOLCHAIN")
            .env_remove("ELAN_TOOLCHAIN")
            .env_remove("MATHLIB_CACHE_DIR")
            .env_remove("LAKE_SANDBOX")
            .env_remove("LAKE_INADVISABLY_NO_SANDBOX")
            .env_remove("MATHLIB_CACHE_BASE_URL")
            .env_remove("MATHLIB_CACHE_GET_URL")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .env("NO_COLOR", "1")
            .env("ZAN_CACHE_DIR", self.root.join("cache"))
            .env("ZAN_LEANTAR", "toolchain")
            .env("ZAN_CONFIG_DIR", self.root.join("config"))
            .env("ZAN_HOME", self.root.join("zan-home"))
            .env("ELAN_HOME", self.root.join("elan"))
            .env("RESERVOIR_API_URL", "http://127.0.0.1:9/api/v1");
        if self.urls.is_empty() {
            command.env_remove("LAKE_PKG_URL_MAP");
        } else {
            let map = serde_json::to_string(&self.urls).unwrap();
            command.env("LAKE_PKG_URL_MAP", map);
        }
        self.env(&mut command);
        command.envs(self.vars.iter().map(|(k, v)| (k, v)));
        command
    }

    /// Run zan, which must succeed, and give its stderr.
    fn ok(&self, ws: &Path, args: &[&str]) -> String {
        let out = self.zan(ws, args);
        let text = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "zan {args:?}: {text}");
        text
    }

    /// Add a commit to the branch `main` of the repository `name`, and
    /// give it.
    fn advance(&self, name: &str, text: &str) -> String {
        let dir = self.up(name);
        fs::write(dir.join("README"), text).unwrap();
        self.git(&dir, &["add", "-A"]);
        self.git(&dir, &["commit", "-q", "-m", text]);
        self.git(&dir, &["rev-parse", "HEAD"])
    }

    /// The `HEAD` of the clone of `name` in `ws`.
    fn head(&self, ws: &Path, name: &str) -> String {
        self.git(&clone(ws, name), &["rev-parse", "HEAD"])
    }
}

fn clone(ws: &Path, name: &str) -> PathBuf {
    ws.join(".lake").join("packages").join(name)
}

/// The pin of `name` in the manifest of `ws`.
fn pin(ws: &Path, name: &str) -> String {
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(ws.join("lake-manifest.json")).unwrap()).unwrap();
    manifest["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == name)
        .and_then(|e| e["rev"].as_str())
        .unwrap()
        .to_owned()
}

/// Set the pin of `name` in the manifest of `ws`, as a `git pull` of the
/// workspace does when another person ran `zan update`.
fn set_pin(ws: &Path, name: &str, rev: &str) {
    let path = ws.join("lake-manifest.json");
    let old = pin(ws, name);
    let text = fs::read_to_string(&path).unwrap();
    fs::write(&path, text.replace(&old, rev)).unwrap();
}

/// The last line of `text`.
fn last(text: &str) -> &str {
    text.lines().last().unwrap_or_default()
}

/// The `file://` URL of a local path, also on Windows.
fn file_url(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    if text.starts_with('/') {
        format!("file://{text}")
    } else {
        format!("file:///{text}")
    }
}

fn git_works() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

/// A workspace that requires `a`, after `zan update`.
fn updated() -> (Repos, PathBuf) {
    let mut r = Repos::new();
    let a = r.repo("a");
    let ws = r.workspace("a", &a);
    r.ok(&ws, &["update"]);
    (r, ws)
}

#[test]
fn sync_checks_out_a_new_pin_after_a_pull() {
    if !git_works() {
        return;
    }
    let (r, ws) = updated();
    let new = r.advance("a", "second\n");
    set_pin(&ws, "a", &new);
    let manifest = fs::read(ws.join("lake-manifest.json")).unwrap();
    let text = r.ok(&ws, &["sync", "--no-toolchain"]);
    assert_eq!(r.head(&ws, "a"), new, "{text}");
    assert_eq!(
        last(&text),
        "Synced 1 package with lake-manifest.json: checked out 1 package",
        "{text}"
    );
    assert_eq!(fs::read(ws.join("lake-manifest.json")).unwrap(), manifest);
    let text = r.ok(&ws, &["sync", "--no-toolchain"]);
    assert_eq!(
        last(&text),
        "Synced 1 package with lake-manifest.json: it was in place already",
        "{text}"
    );
}

// `zan gc` keeps the toolchain of a recorded project. Here the record is
// empty, and the manifest matches, so no resolver runs.
#[test]
fn sync_records_the_project() {
    if !git_works() {
        return;
    }
    let (r, ws) = updated();
    let data = r.root.join("zan-home");
    fs::remove_dir_all(&data).unwrap();
    r.ok(&ws, &["sync", "--offline", "--check", "--no-toolchain"]);
    assert_eq!(recorded(&data), []);
    r.ok(&ws, &["sync", "--no-toolchain"]);
    assert_eq!(recorded(&data), [(ws, V38.to_owned())]);
}

#[test]
fn sync_after_a_kill_before_the_write_goes_back_to_the_manifest() {
    if !git_works() {
        return;
    }
    let (r, ws) = updated();
    let old = pin(&ws, "a");
    let manifest = fs::read(ws.join("lake-manifest.json")).unwrap();
    // `zan update` checks out the new pin, and a kill stops it before it
    // writes the manifest.
    let new = r.advance("a", "second\n");
    r.ok(&ws, &["update"]);
    assert_eq!(r.head(&ws, "a"), new);
    fs::write(ws.join("lake-manifest.json"), &manifest).unwrap();
    // Then the branch moves upstream. The manifest pins a commit, so sync
    // does not follow the branch.
    r.advance("a", "third\n");
    let text = r.ok(&ws, &["sync", "--no-toolchain"]);
    assert_eq!(r.head(&ws, "a"), old, "{text}");
    assert_eq!(fs::read(ws.join("lake-manifest.json")).unwrap(), manifest);
    assert!(!text.contains("Z0311"), "{text}");
    assert!(!ws.join(".lake/zan/kept").exists());
}

#[test]
fn sync_writes_the_manifest_for_a_new_require_and_checks_it_out() {
    if !git_works() {
        return;
    }
    let mut r = Repos::new();
    let a = r.repo("a");
    let ws = r.workspace("a", &a);
    let text = r.ok(&ws, &["sync", "--no-toolchain"]);
    let head = r.git(&r.up("a"), &["rev-parse", "HEAD"]);
    assert_eq!(pin(&ws, "a"), head, "{text}");
    assert_eq!(r.head(&ws, "a"), head, "{text}");
    assert_eq!(
        last(&text),
        "Synced 1 package with lake-manifest.json: wrote lake-manifest.json, checked out 1 package",
        "{text}"
    );
}

#[test]
fn a_changed_file_stays_in_place() {
    if !git_works() {
        return;
    }
    let (r, ws) = updated();
    let old = pin(&ws, "a");
    let new = r.advance("a", "second\n");
    set_pin(&ws, "a", &new);
    fs::write(clone(&ws, "a").join("README"), "mine\n").unwrap();
    let text = r.ok(&ws, &["sync", "--no-toolchain"]);
    assert_eq!(r.head(&ws, "a"), old, "{text}");
    assert_eq!(
        fs::read_to_string(clone(&ws, "a").join("README")).unwrap(),
        "mine\n"
    );
    assert!(text.contains("Z0311"), "{text}");
    assert_eq!(
        last(&text),
        "Synced 0 of 1 package with lake-manifest.json. zan left a as it is, with changes that lake-manifest.json does not have",
        "{text}"
    );
    assert!(!ws.join(".lake/zan/kept").exists());
}

#[test]
fn a_local_commit_stays_in_place() {
    if !git_works() {
        return;
    }
    let (r, ws) = updated();
    let new = r.advance("a", "second\n");
    set_pin(&ws, "a", &new);
    let dir = clone(&ws, "a");
    fs::write(dir.join("README"), "mine\n").unwrap();
    r.git(&dir, &["commit", "-q", "-a", "-m", "mine"]);
    let mine = r.head(&ws, "a");
    let text = r.ok(&ws, &["sync", "--no-toolchain"]);
    assert_eq!(r.head(&ws, "a"), mine, "{text}");
    assert!(text.contains("Z0311"), "{text}");
    assert!(last(&text).contains("zan left a as it is"), "{text}");
    assert!(!ws.join(".lake/zan/kept").exists());
}

#[test]
fn locked_with_a_difference_fails_before_the_network() {
    if !git_works() {
        return;
    }
    let mut r = Repos::new();
    let a = r.repo("a");
    let ws = r.workspace("a", &a);
    let out = r.zan(&ws, &["sync", "--locked", "--no-toolchain"]);
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("Z0308"), "{text}");
    assert!(
        text.contains("--locked does not allow zan sync to change it"),
        "{text}"
    );
    assert!(text.contains("Run `zan sync` without --locked"), "{text}");
    assert!(!ws.join("lake-manifest.json").exists());
    assert!(!ws.join(".lake/packages").exists());
    assert!(!r.root.join("cache/git-v1").exists());
}

#[test]
fn offline_sync_needs_the_pins_in_the_store() {
    if !git_works() {
        return;
    }
    let (r, ws) = updated();
    let old = pin(&ws, "a");
    let new = r.advance("a", "second\n");
    set_pin(&ws, "a", &new);
    let out = r.zan(&ws, &["sync", "--offline", "--no-toolchain"]);
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("Z0101"), "{text}");
    assert!(
        text.contains("the Git store does not have the pin of a"),
        "{text}"
    );
    assert_eq!(r.head(&ws, "a"), old);
    // The store has the old pin, so an offline sync goes back to it.
    set_pin(&ws, "a", &old);
    r.ok(&ws, &["sync", "--no-toolchain"]);
    set_pin(&ws, "a", &new);
    r.ok(&ws, &["sync", "--no-toolchain"]);
    set_pin(&ws, "a", &old);
    let text = r.ok(&ws, &["sync", "--offline", "--no-toolchain"]);
    assert_eq!(r.head(&ws, "a"), old, "{text}");
}

/// Lets the user write each directory under `dir`, or none of them. Gives
/// `false` if the user can write them in any case, as root can.
#[cfg(unix)]
fn set_writable(dir: &Path, on: bool) -> bool {
    use std::os::unix::fs::PermissionsExt;

    let mode = |mode| fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
    mode(0o755);
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            set_writable(&entry.path(), on);
        } else if entry.file_name() == "lock"
            || entry.path().extension().is_some_and(|e| e == "lock")
        {
            let mode = if on { 0o644 } else { 0o444 };
            fs::set_permissions(entry.path(), fs::Permissions::from_mode(mode)).unwrap();
        }
    }
    if on {
        return true;
    }
    mode(0o555);
    fs::write(dir.join("probe"), "").is_err()
}

#[cfg(unix)]
#[test]
fn sync_works_in_a_project_that_only_reads() {
    if !git_works() {
        return;
    }
    let (r, ws) = updated();
    r.ok(&ws, &["sync", "--no-toolchain"]);
    let old = pin(&ws, "a");
    let new = r.advance("a", "second\n");
    let args = ["sync", "--offline", "--no-toolchain"];
    if !set_writable(&ws, false) {
        return;
    }
    let text = r.ok(&ws, &args);
    assert_eq!(
        last(&text),
        "Synced 1 package with lake-manifest.json: it was in place already",
        "{text}"
    );

    // A clone that is not at its pin needs a write.
    set_writable(&ws, true);
    set_pin(&ws, "a", &new);
    set_writable(&ws, false);
    let out = r.zan(&ws, &args);
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{text}");
    assert!(
        text.contains("Z0508") && text.contains("a is not at its pin"),
        "{text}"
    );
    set_writable(&ws, true);
    assert_eq!(r.head(&ws, "a"), old);
}

#[cfg(unix)]
#[test]
fn sync_uses_a_store_that_only_reads() {
    if !git_works() {
        return;
    }
    let (r, ws) = updated();
    r.ok(&ws, &["sync", "--no-toolchain"]);
    let cache = r.root.join("cache");
    let next = r.root.join("next");
    fs::create_dir(&next).unwrap();
    for name in ["lakefile.toml", "lean-toolchain", "lake-manifest.json"] {
        fs::copy(ws.join(name), next.join(name)).unwrap();
    }
    if !set_writable(&cache, false) {
        return;
    }
    let text = r.ok(&next, &["sync", "--offline", "--no-toolchain"]);
    assert_eq!(
        last(&text),
        "Synced 1 package with lake-manifest.json: checked out 1 package",
        "{text}"
    );
    assert_eq!(r.head(&next, "a"), pin(&ws, "a"));

    // The store does not have the new commit, and zan cannot add it.
    let new = r.advance("a", "second\n");
    set_pin(&next, "a", &new);
    let out = r.zan(&next, &["sync", "--no-toolchain"]);
    set_writable(&cache, true);
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{text}");
    assert!(
        text.contains("Z0508") && text.contains("the store does not have all of this package"),
        "{text}"
    );
}

#[test]
fn check_passes_when_the_machine_has_all() {
    if !git_works() {
        return;
    }
    let (r, ws) = updated();
    let text = r.ok(&ws, &["sync", "--offline", "--check", "--no-toolchain"]);
    assert_eq!(
        last(&text),
        "This machine has what zan sync --offline needs: 1 pinned commit",
        "{text}"
    );
    assert!(
        text.contains("zan did not check the build of app and a: `lake build` can need the network for a cloud release of one of them"),
        "{text}"
    );
}

#[test]
fn check_names_each_missing_part_and_writes_nothing() {
    if !git_works() {
        return;
    }
    let (r, ws) = updated();
    // The toolchain is not installed.
    let out = r.zan(&ws, &["sync", "--offline", "--check"]);
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(
        text.contains("Z0101") && text.contains(&format!("the toolchain {V38} is not installed")),
        "{text}"
    );
    // The clone has its pin, so the check needs no store.
    fs::remove_dir_all(r.root.join("cache")).unwrap();
    r.ok(&ws, &["sync", "--offline", "--check", "--no-toolchain"]);
    assert!(!r.root.join("cache").exists());
    // A new pin is neither in the clone nor in the store.
    let new = r.advance("a", "second\n");
    set_pin(&ws, "a", &new);
    let manifest = fs::read(ws.join("lake-manifest.json")).unwrap();
    let out = r.zan(&ws, &["sync", "--offline", "--check", "--no-toolchain"]);
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(
        text.contains(&format!(
            "the Git store and the clones do not have a at {new}"
        )),
        "{text}"
    );
    assert_eq!(
        last(&text),
        "zan sync --offline cannot finish: 1 part is missing on this machine",
        "{text}"
    );
    assert!(!r.root.join("cache").exists());
    assert_eq!(fs::read(ws.join("lake-manifest.json")).unwrap(), manifest);
    assert_ne!(r.head(&ws, "a"), new);
}

#[test]
fn check_needs_no_new_pins() {
    if !git_works() {
        return;
    }
    let mut r = Repos::new();
    let a = r.repo("a");
    let ws = r.workspace("a", &a);
    let out = r.zan(&ws, &["sync", "--check", "--no-toolchain"]);
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(
        text.contains("needs new pins") && text.contains("Z0308"),
        "{text}"
    );
    assert!(!ws.join("lake-manifest.json").exists());
    assert!(!ws.join(".lake").exists());
}

#[test]
fn mathlib_with_no_toolchain_gets_no_cache() {
    if !git_works() {
        return;
    }
    let mut r = Repos::new();
    let url = r.repo("mathlib");
    let ws = r.workspace("mathlib", &url);
    let text = r.ok(&ws, &["sync", "--no-toolchain"]);
    assert!(
        text.contains("zan did not get the Mathlib cache: the toolchain is not installed"),
        "{text}"
    );
    let text = r.ok(&ws, &["sync", "--no-toolchain", "--no-artifacts"]);
    assert!(!text.contains("Mathlib cache"), "{text}");
}

#[test]
fn locked_fails_for_a_clone_that_is_not_at_its_pin() {
    if !git_works() {
        return;
    }
    let (r, ws) = updated();
    let new = r.advance("a", "second\n");
    set_pin(&ws, "a", &new);
    let dir = clone(&ws, "a");
    fs::write(dir.join("README"), "mine\n").unwrap();
    r.git(&dir, &["commit", "-q", "-a", "-m", "mine"]);
    let mine = r.head(&ws, "a");
    let out = r.zan(&ws, &["sync", "--locked", "--no-toolchain"]);
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(text.contains("Z0311"), "{text}");
    assert!(
        text.contains(
            "a is not at its pin in lake-manifest.json, and --locked needs each clone at its pin"
        ),
        "{text}"
    );
    assert_eq!(r.head(&ws, "a"), mine, "{text}");
}

#[test]
fn locked_warns_for_a_changed_file_at_the_pin() {
    if !git_works() {
        return;
    }
    let (r, ws) = updated();
    let old = pin(&ws, "a");
    fs::write(clone(&ws, "a").join("README"), "mine\n").unwrap();
    let text = r.ok(&ws, &["sync", "--locked", "--no-toolchain"]);
    assert!(text.contains("Z0311"), "{text}");
    assert!(last(&text).contains("zan left a as it is"), "{text}");
    assert_eq!(r.head(&ws, "a"), old, "{text}");
    assert_eq!(
        fs::read_to_string(clone(&ws, "a").join("README")).unwrap(),
        "mine\n"
    );
}

/// The file in which [`Repos::mathlib`] saves the configuration of
/// Mathlib as TOML, for the fake `lake translate-config`.
#[test]
fn check_hashes_compares_each_file_with_the_pin() {
    if !git_works() {
        return;
    }
    let (r, ws) = updated();
    let args = ["sync", "--offline", "--check", "--hashes", "--no-toolchain"];
    let text = r.ok(&ws, &args);
    assert!(
        text.contains("zan hashed the files of 1 clone and the build files of 0 modules"),
        "{text}"
    );
    // A file that Lake makes shows only with `-v`.
    let readme = clone(&ws, "a").join("README");
    fs::write(clone(&ws, "a").join("extra.txt"), "x").unwrap();
    let text = r.ok(&ws, &args);
    assert!(!text.contains("extra.txt"), "{text}");
    let mut verbose = args.to_vec();
    verbose.push("-v");
    let text = r.ok(&ws, &verbose);
    assert!(
        text.contains("a has 1 file that git does not track: `extra.txt`"),
        "{text}"
    );

    // The same size and the same mtime.
    let time = fs::metadata(&readme).unwrap().modified().unwrap();
    fs::write(&readme, "other\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&readme)
        .unwrap()
        .set_modified(time)
        .unwrap();
    let out = r.zan(&ws, &args);
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(text.contains("Z0319"), "{text}");
    assert!(
        text.contains(&format!(
            "1 file of a is not as in its pin {}: `README`",
            &pin(&ws, "a")[..12]
        )),
        "{text}"
    );
    let mut json = args.to_vec();
    json.push("--json");
    let out = r.zan(&ws, &json);
    let text = String::from_utf8_lossy(&out.stdout);
    let result: serde_json::Value = text
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|event| event["type"] == "result")
        .unwrap_or_else(|| panic!("{text}"));
    let hashes = &result["data"]["hashes"];
    assert_eq!(hashes["clones"], 1, "{text}");
    assert_eq!(
        hashes["packages"][0]["changed"],
        serde_json::json!(["README"]),
        "{text}"
    );
    assert_eq!(
        hashes["packages"][0]["untracked"],
        serde_json::json!(["extra.txt"]),
        "{text}"
    );
}

#[test]
fn check_hashes_shows_20_files_and_json_has_all() {
    if !git_works() {
        return;
    }
    let (r, ws) = updated();
    let dir = clone(&ws, "a");
    for i in 0..25 {
        fs::write(dir.join(format!("new{i:02}.txt")), "x").unwrap();
    }
    let args = [
        "sync",
        "--offline",
        "--check",
        "--hashes",
        "--no-toolchain",
        "-v",
    ];
    let text = r.ok(&ws, &args);
    assert!(
        text.contains("a has 25 files that git does not track: `new00.txt`"),
        "{text}"
    );
    assert!(text.contains("`new19.txt` and 5 more"), "{text}");
    assert!(!text.contains("new20.txt"), "{text}");
    let mut json = args.to_vec();
    json.push("--json");
    let out = r.zan(&ws, &json);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("new24.txt"), "{text}");
}

#[test]
fn hashes_needs_check() {
    let (r, ws) = (Repos::new(), PathBuf::from("."));
    let out = r.zan(&ws, &["sync", "--hashes"]);
    assert_eq!(out.status.code(), Some(2));
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(text.contains("--check"), "{text}");
}

#[cfg(unix)]
const MATHLIB_TOML: &str = "mathlib-config.toml";

#[cfg(unix)]
impl Repos {
    /// A Mathlib with a `lakefile.lean` and one module, and the toolchain
    /// v4.36.0 for it. Its `leantar` writes each run to `leantar.log`.
    fn mathlib(&mut self) -> String {
        let dir = self.up("mathlib");
        fs::create_dir_all(&dir).unwrap();
        self.git(&dir, &["init", "-q"]);
        fs::write(
            dir.join("lakefile.lean"),
            "import Lake\nopen Lake DSL\n\npackage mathlib\n",
        )
        .unwrap();
        fs::write(self.root.join(MATHLIB_TOML), "name = \"mathlib\"\n").unwrap();
        fs::write(dir.join("lean-toolchain"), format!("{V36}\n")).unwrap();
        fs::write(dir.join(".gitignore"), "/.lake\n").unwrap();
        fs::write(dir.join("Mathlib.lean"), "").unwrap();
        zan_cache_mathlib::key::sample::write(&dir, 5).unwrap();
        // The cache step reads the manifest of Mathlib.
        fs::write(
            dir.join("lake-manifest.json"),
            "{\"version\": \"1.1.0\",\n \"packagesDir\": \".lake/packages\",\n \"packages\": [],\n \"name\": \"mathlib\",\n \"lakeDir\": \".lake\"}\n",
        )
        .unwrap();
        self.git(&dir, &["add", "-A"]);
        self.git(&dir, &["commit", "-q", "-m", "first"]);
        let url = file_url(&dir);
        self.urls.insert("mathlib".to_owned(), url.clone());

        let toolchain = self
            .root
            .join("cache/toolchains-v1/leanprover--lean4---v4.36.0");
        fs::create_dir_all(toolchain.join("bin")).unwrap();
        fs::write(toolchain.join("bin/lean"), "").unwrap();
        common::mathlib_toolchain(
            &toolchain,
            &self.root.join(MATHLIB_TOML),
            &format!(
                "#!/bin/sh\ncat > /dev/null\necho \"$*\" >> '{}'\n",
                self.root.join("leantar.log").display()
            ),
        );
        url
    }

    /// The number of runs of `leantar`.
    fn unpacks(&self) -> usize {
        fs::read_to_string(self.root.join("leantar.log"))
            .unwrap_or_default()
            .lines()
            .count()
    }
}

#[cfg(unix)]
#[test]
fn sync_gets_the_mathlib_cache_and_then_does_nothing() {
    if !git_works() {
        return;
    }
    let mut r = Repos::new();
    let url = r.mathlib();
    let ws = r.workspace("mathlib", &url);
    fs::write(ws.join("lean-toolchain"), format!("{V36}\n")).unwrap();
    let server = common::CacheServer::start();
    // Each request to another computer goes to a proxy on port 9, where
    // nothing listens.
    r.vars = vec![
        ("MATHLIB_CACHE_GET_URL", server.url.clone()),
        ("HTTPS_PROXY", "http://127.0.0.1:9".to_owned()),
        ("HTTP_PROXY", "http://127.0.0.1:9".to_owned()),
        ("ALL_PROXY", "http://127.0.0.1:9".to_owned()),
        ("ZAN_HTTP_TIMEOUT", "5".to_owned()),
    ];
    let text = r.ok(&ws, &["sync"]);
    assert_eq!(server.requests(), 1, "{text}");
    assert_eq!(r.unpacks(), 1, "{text}");
    assert_eq!(
        last(&text),
        "Synced 1 package with lake-manifest.json: wrote lake-manifest.json, checked out 1 package",
        "{text}"
    );
    let manifest = fs::read(ws.join("lake-manifest.json")).unwrap();
    let text = r.ok(&ws, &["sync"]);
    assert_eq!(server.requests(), 1, "{text}");
    assert_eq!(r.unpacks(), 1, "{text}");
    assert_eq!(
        last(&text),
        "Synced 1 package with lake-manifest.json: it was in place already",
        "{text}"
    );
    assert_eq!(fs::read(ws.join("lake-manifest.json")).unwrap(), manifest);
    let text = r.ok(&ws, &["sync", "--check"]);
    assert!(
        last(&text).starts_with("This machine has what zan sync --offline needs: the toolchain"),
        "{text}"
    );
    assert!(
        text.contains("zan did not check the build of app: `lake build` can need the network for a cloud release of it"),
        "{text}"
    );

    // A build file with the hash of its trace, and one with another.
    let lib = clone(&ws, "mathlib").join(".lake/build/lib/lean");
    fs::create_dir_all(&lib).unwrap();
    let hash = zan_hash::Hash::of_bytes(b"olean").0;
    fs::write(lib.join("Mathlib.olean"), "olean").unwrap();
    fs::write(
        lib.join("Mathlib.trace"),
        format!(r#"{{"depHash": "1", "outputs": {{"o": ["{hash:016x}.olean"], "i": ["{hash:016x}.ilean"]}}}}"#),
    )
    .unwrap();
    let args = ["sync", "--offline", "--check", "--hashes"];
    let text = r.ok(&ws, &args);
    assert!(
        text.contains("zan hashed the files of 1 clone and the build files of 1 module"),
        "{text}"
    );
    fs::write(lib.join("Mathlib.olean"), "other").unwrap();
    let out = r.zan(&ws, &args);
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(
        text.contains(
            "1 build file of mathlib is not as in its trace: `.lake/build/lib/lean/Mathlib.olean`"
        ),
        "{text}"
    );
}

/// A project that requires Mathlib, as it is after `git clone` on a
/// computer that has the toolchain: with a manifest and no `.lake`. The
/// store has Mathlib and its cache file from an earlier `zan sync`, so
/// `unpacks` is 1. `bin/lake` writes each `lake build` to `lake.log`.
#[cfg(unix)]
fn fresh_clone() -> (Repos, PathBuf, common::CacheServer) {
    let mut r = Repos::new();
    let url = r.mathlib();
    let ws = r.workspace("mathlib", &url);
    fs::write(ws.join("lean-toolchain"), format!("{V36}\n")).unwrap();
    let server = common::CacheServer::start();
    r.vars = vec![
        ("MATHLIB_CACHE_GET_URL", server.url.clone()),
        ("HTTPS_PROXY", "http://127.0.0.1:9".to_owned()),
        ("HTTP_PROXY", "http://127.0.0.1:9".to_owned()),
        ("ALL_PROXY", "http://127.0.0.1:9".to_owned()),
        ("ZAN_HTTP_TIMEOUT", "5".to_owned()),
    ];
    // With a map, only Lake can clone the packages.
    r.urls.clear();
    common::write_program(
        &r.root
            .join("cache/toolchains-v1/leanprover--lean4---v4.36.0/bin/lake"),
        &format!(
            "#!/bin/sh\nif [ \"$1\" = build ]; then echo \"$*\" >> '{}'; exit 0; fi\nfor out; do :; done\ncp '{}' \"$out\"\n",
            r.root.join("lake.log").display(),
            r.root.join(MATHLIB_TOML).display()
        ),
    );
    r.ok(&ws, &["sync"]);
    assert_eq!(r.unpacks(), 1);
    fs::remove_dir_all(ws.join(".lake")).unwrap();
    (r, ws, server)
}

#[cfg(unix)]
impl Repos {
    /// The number of times that `lake build` ran.
    fn builds(&self) -> usize {
        fs::read_to_string(self.root.join("lake.log"))
            .unwrap_or_default()
            .lines()
            .count()
    }
}

#[cfg(unix)]
#[test]
fn a_build_in_a_fresh_clone_gets_mathlib_first() {
    if !git_works() {
        return;
    }
    let (r, ws, _server) = fresh_clone();
    let manifest = fs::read(ws.join("lake-manifest.json")).unwrap();
    let text = r.ok(&ws, &["build"]);
    assert!(
        clone(&ws, "mathlib").join("Mathlib.lean").is_file(),
        "{text}"
    );
    assert_eq!((r.unpacks(), r.builds()), (2, 1), "{text}");
    // The next build has all.
    let text = r.ok(&ws, &["build"]);
    assert_eq!((r.unpacks(), r.builds()), (2, 2), "{text}");
    assert_eq!(fs::read(ws.join("lake-manifest.json")).unwrap(), manifest);

    // The `lake` of zan does the same.
    fs::remove_dir_all(ws.join(".lake")).unwrap();
    let lake = r.root.join("bin/lake");
    fs::create_dir_all(r.root.join("bin")).unwrap();
    std::os::unix::fs::symlink(BIN, &lake).unwrap();
    let mut command = Command::new(&lake);
    let zan = r.command(&ws, &["build"]);
    command.arg("build").current_dir(&ws);
    for (key, value) in zan.get_envs() {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
    let out = command.output().unwrap();
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{text}");
    assert!(
        clone(&ws, "mathlib").join("Mathlib.lean").is_file(),
        "{text}"
    );
    assert_eq!((r.unpacks(), r.builds()), (3, 3), "{text}");

    // The store has all files, so this needs no network.
    fs::remove_dir_all(ws.join(".lake")).unwrap();
    let text = r.ok(&ws, &["build", "--offline"]);
    assert_eq!((r.unpacks(), r.builds()), (4, 4), "{text}");
}

#[cfg(unix)]
#[test]
fn a_build_in_a_fresh_clone_that_gets_no_cache() {
    if !git_works() {
        return;
    }
    let (r, ws, _server) = fresh_clone();
    // `zan check` cannot get Mathlib, and Lake would compile it.
    let out = r.zan(&ws, &["check"]);
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(text.contains("error[Z0201]"), "{text}");
    assert!(text.contains("Run `zan sync`"), "{text}");
    // With `--frozen`, zan and Lake take the packages as they are.
    let text = r.ok(&ws, &["build", "--frozen"]);
    assert!(!clone(&ws, "mathlib").exists(), "{text}");
    assert_eq!((r.unpacks(), r.builds()), (1, 1), "{text}");
    // Lake can compile Mathlib, so zan gets only the source.
    let text = r.ok(&ws, &["build", "--allow-build=mathlib"]);
    assert!(
        clone(&ws, "mathlib").join("Mathlib.lean").is_file(),
        "{text}"
    );
    assert_eq!((r.unpacks(), r.builds()), (1, 2), "{text}");
}

#[test]
fn a_build_with_no_project() {
    let r = Repos::new();
    let empty = r.root.join("empty");
    fs::create_dir_all(&empty).unwrap();
    for command in ["build", "test", "lint", "check", "watch"] {
        let out = r.zan(&empty, &[command]);
        let text = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{command}: {text}");
        assert!(text.starts_with("error[Z0304]: "), "{command}: {text}");
    }
}

/// The variables of a `get` that downloads from `server` only, and asks
/// for the `leantar` of tamnd/leantar there too.
#[cfg(target_os = "linux")]
fn fork_vars(server: &common::CacheServer, leantar: &str) -> Vec<(&'static str, String)> {
    vec![
        ("MATHLIB_CACHE_GET_URL", server.url.clone()),
        ("ZAN_LEANTAR", leantar.to_owned()),
        ("ZAN_LEANTAR_URL", server.url.clone()),
        ("HTTPS_PROXY", "http://127.0.0.1:9".to_owned()),
        ("HTTP_PROXY", "http://127.0.0.1:9".to_owned()),
        ("ALL_PROXY", "http://127.0.0.1:9".to_owned()),
        ("ZAN_HTTP_TIMEOUT", "5".to_owned()),
    ]
}

// zan uses the fork only on Linux.
#[cfg(target_os = "linux")]
#[test]
fn a_leantar_archive_with_another_hash_leaves_the_toolchain_leantar() {
    if !git_works() {
        return;
    }
    let mut r = Repos::new();
    let url = r.mathlib();
    let ws = r.workspace("mathlib", &url);
    fs::write(ws.join("lean-toolchain"), format!("{V36}\n")).unwrap();
    r.ok(&ws, &["sync", "--no-artifacts"]);
    // The server sends its `.ltar` file for each request, also for the
    // archive of tamnd/leantar, so that archive has the wrong SHA-256.
    let server = common::CacheServer::start();
    r.vars = fork_vars(&server, "");
    let out = r.zan(&ws, &["--json", "cache", "get"]);
    let text = String::from_utf8_lossy(&out.stderr);
    let json = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}{json}");
    assert_eq!(server.requests(), 2, "{text}{json}");
    assert_eq!(r.unpacks(), 1, "{text}{json}");
    assert!(json.contains("has the SHA-256"), "{json}");
    assert!(json.contains(r#""leantar":"toolchain""#), "{json}");
    let tools = r.root.join("cache/tools-v1/leantar");
    let kept: Vec<_> = walk(&tools);
    assert!(kept.iter().all(|p| p.is_dir()), "{kept:?}");

    let bad = vec![("ZAN_LEANTAR", "fork".to_owned())];
    r.vars = bad;
    let out = r.zan(&ws, &["cache", "get"]);
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{text}");
    assert!(
        text.contains("ZAN_LEANTAR must be `toolchain` or empty, not `fork`"),
        "{text}"
    );
}

/// The Linux targets of tamnd/leantar.
#[cfg(target_os = "linux")]
const FORK_TARGETS: [&str; 4] = [
    "x86_64-unknown-linux-gnu",
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-gnu",
    "aarch64-unknown-linux-musl",
];

/// A Mathlib project whose store has `script`, with the file mode `mode`,
/// as the `leantar` of tamnd/leantar. The `get` needs no download of it.
#[cfg(target_os = "linux")]
fn with_fork(script: &str, mode: u32) -> (Repos, PathBuf, common::CacheServer) {
    use std::os::unix::fs::PermissionsExt as _;
    let mut r = Repos::new();
    let url = r.mathlib();
    let ws = r.workspace("mathlib", &url);
    fs::write(ws.join("lean-toolchain"), format!("{V36}\n")).unwrap();
    r.ok(&ws, &["sync", "--no-artifacts"]);
    for target in FORK_TARGETS {
        let dir = r
            .root
            .join("cache/tools-v1/leantar/v0.1.21-zan.3")
            .join(target);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("leantar");
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
    }
    let server = common::CacheServer::start();
    r.vars = fork_vars(&server, "");
    (r, ws, server)
}

/// A `get` with a fork that fails on its batch. The `leantar` of the
/// toolchain unpacks the batch again with `-f`, and the `get` succeeds.
/// zan says it, and counts it in JSON, so that CI with real files can
/// fail on it.
///
/// `kept` tells if the program of the fork stays in the store. zan removes
/// it only when it did not start.
#[cfg(target_os = "linux")]
fn the_toolchain_leantar_unpacks_again(script: &str, mode: u32, kept: bool) {
    if !git_works() {
        return;
    }
    let (r, ws, server) = with_fork(script, mode);
    let out = r.zan(&ws, &["--json", "cache", "get"]);
    let text = String::from_utf8_lossy(&out.stderr);
    let json = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}{json}");
    assert_eq!(server.requests(), 1, "{text}{json}");
    let log = fs::read_to_string(r.root.join("leantar.log")).unwrap();
    assert_eq!(
        log.lines().collect::<Vec<_>>(),
        ["-f -x --delete-corrupted -j -"],
        "{text}{json}"
    );
    assert!(
        json.contains("zan unpacks the batch again with the `leantar` of the toolchain"),
        "{json}"
    );
    assert!(json.contains(r#""leantar":"fork""#), "{json}");
    assert!(json.contains(r#""leantar_failures":1"#), "{json}");
    // The store has one program for each target, and the `get` used one.
    let left = FORK_TARGETS
        .iter()
        .filter(|target| {
            r.root
                .join("cache/tools-v1/leantar/v0.1.21-zan.3")
                .join(target)
                .join("leantar")
                .is_file()
        })
        .count();
    assert_eq!(left, if kept { 4 } else { 3 }, "{text}{json}");
    assert_eq!(
        json.contains("because it did not start, so the next `get` downloads it again"),
        !kept,
        "{json}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_fork_that_cannot_run_leaves_the_batch_to_the_toolchain_leantar() {
    the_toolchain_leantar_unpacks_again("#!/bin/sh\nexit 0\n", 0o644, false);
}

#[cfg(target_os = "linux")]
#[test]
fn a_fork_that_fails_after_half_of_the_files_leaves_the_batch_to_the_toolchain_leantar() {
    // The fork puts the trace in place, as leantar 0.1.21 renames it
    // first, and stops before the other files.
    let lib = ".lake/packages/mathlib/.lake/build/lib/lean";
    the_toolchain_leantar_unpacks_again(
        &format!(
            "#!/bin/sh\ncat > /dev/null\nmkdir -p {lib}\necho '{{\"depHash\": \"0000000000000007\"}}' > {lib}/Mathlib.trace\nexit 1\n"
        ),
        0o755,
        true,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_fork_that_a_signal_kills_leaves_the_batch_to_the_toolchain_leantar() {
    the_toolchain_leantar_unpacks_again("#!/bin/sh\ncat > /dev/null\nkill -9 $$\n", 0o755, true);
}

#[cfg(target_os = "linux")]
#[test]
fn the_fork_unpacks_with_nothing_of_the_toolchain() {
    if !git_works() {
        return;
    }
    let script = "#!/bin/sh\ncat > /dev/null\necho \"$*\" >> \"$(dirname \"$0\")/fork.log\"\n";
    let (r, ws, server) = with_fork(script, 0o755);
    // The toolchain is gone, and its install cannot reach a server. The
    // `get` unpacks all the same, and only warns about the install.
    fs::remove_dir_all(
        r.root
            .join("cache/toolchains-v1/leanprover--lean4---v4.36.0"),
    )
    .unwrap();
    let out = r.zan(&ws, &["--json", "cache", "get"]);
    let text = String::from_utf8_lossy(&out.stderr);
    let json = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}{json}");
    assert_eq!(server.requests(), 1, "{text}{json}");
    assert_eq!(r.unpacks(), 0, "{text}{json}");
    let runs: Vec<String> = FORK_TARGETS
        .iter()
        .filter_map(|target| {
            fs::read_to_string(
                r.root
                    .join("cache/tools-v1/leantar/v0.1.21-zan.3")
                    .join(target)
                    .join("fork.log"),
            )
            .ok()
        })
        .collect();
    assert_eq!(runs, ["-x --delete-corrupted -j -\n"], "{text}{json}");
    assert!(json.contains(r#""leantar":"fork""#), "{json}");
    assert!(json.contains(r#""leantar_failures":0"#), "{json}");
    assert!(json.contains(r#""unpacked":1"#), "{json}");
}

// A get of the needed modules unpacks with the fork too, and with the
// `leantar` of the toolchain when the fork fails.
#[cfg(target_os = "linux")]
#[test]
fn a_needed_get_uses_the_fork_and_the_toolchain_leantar_after_it() {
    if !git_works() {
        return;
    }
    for (code, failures) in [(0, 0), (1, 1)] {
        let script = format!("#!/bin/sh\ncat > /dev/null\nexit {code}\n");
        let (r, ws, server) = with_fork(&script, 0o755);
        fs::write(ws.join("App.lean"), "import Mathlib\n").unwrap();
        let out = r.zan(&ws, &["--json", "cache", "get", "--needed"]);
        let text = String::from_utf8_lossy(&out.stderr);
        let json = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{text}{json}");
        assert_eq!(server.requests(), 1, "{text}{json}");
        assert_eq!(r.unpacks(), failures, "{text}{json}");
        let got = json
            .lines()
            .find(|line| line.contains(r#""type":"cache.got""#))
            .unwrap();
        assert!(got.contains(r#""needed":true"#), "{got}");
        assert!(got.contains(r#""leantar":"fork""#), "{got}");
        assert!(
            got.contains(&format!(r#""leantar_failures":{failures}"#)),
            "{got}"
        );
        assert!(got.contains(r#""closure":""#), "{got}");
        assert!(!got.contains(r#""all":"#), "{got}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn when_both_leantars_fail_the_error_is_the_one_without_the_fork() {
    if !git_works() {
        return;
    }
    let (mut r, ws, _server) = with_fork("#!/bin/sh\ncat > /dev/null\nexit 1\n", 0o755);
    common::write_program(
        &r.root
            .join("cache/toolchains-v1/leanprover--lean4---v4.36.0/bin/leantar"),
        "#!/bin/sh\ncat > /dev/null\nexit 1\n",
    );
    let with = r.zan(&ws, &["cache", "get"]);
    let fork = String::from_utf8_lossy(&with.stderr).into_owned();
    assert_eq!(with.status.code(), Some(1), "{fork}");
    assert!(
        fork.contains("leantar failed with exit status: 1 on a batch of 1 files"),
        "{fork}"
    );
    r.vars.push(("ZAN_LEANTAR", "toolchain".to_owned()));
    let without = r.zan(&ws, &["cache", "get"]);
    let toolchain = String::from_utf8_lossy(&without.stderr);
    assert_eq!(without.status.code(), Some(1), "{toolchain}");
    assert_eq!(fork, toolchain);
}

/// The files and directories under `dir`.
#[cfg(target_os = "linux")]
fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(walk(&path));
        }
        found.push(path);
    }
    found
}

#[cfg(unix)]
#[test]
fn a_needed_get_leaves_the_rest_to_a_plain_get_and_sync_check_sees_it() {
    if !git_works() {
        return;
    }
    let mut r = Repos::new();
    let url = r.mathlib();
    // Mathlib has four modules: `Mathlib`, `Mathlib.A`, `Mathlib.B` and
    // `Mathlib.C`. `Mathlib.A` imports `Mathlib.B`.
    let dir = r.up("mathlib");
    fs::create_dir_all(dir.join("Mathlib")).unwrap();
    fs::write(
        dir.join("Mathlib.lean"),
        "import Mathlib.A\nimport Mathlib.C\n",
    )
    .unwrap();
    fs::write(dir.join("Mathlib/A.lean"), "import Mathlib.B\n").unwrap();
    fs::write(dir.join("Mathlib/B.lean"), "").unwrap();
    fs::write(dir.join("Mathlib/C.lean"), "").unwrap();
    r.git(&dir, &["add", "-A"]);
    r.git(&dir, &["commit", "-q", "-m", "modules"]);
    let ws = r.workspace("mathlib", &url);
    fs::write(ws.join("lean-toolchain"), format!("{V36}\n")).unwrap();
    fs::write(ws.join("App.lean"), "/- The app. -/\nimport Mathlib.A\n").unwrap();
    let server = common::CacheServer::start();
    r.vars = vec![
        ("MATHLIB_CACHE_GET_URL", server.url.clone()),
        ("HTTPS_PROXY", "http://127.0.0.1:9".to_owned()),
        ("HTTP_PROXY", "http://127.0.0.1:9".to_owned()),
        ("ALL_PROXY", "http://127.0.0.1:9".to_owned()),
        ("ZAN_HTTP_TIMEOUT", "5".to_owned()),
    ];
    let text = r.ok(&ws, &["sync", "--no-artifacts"]);
    assert_eq!(server.requests(), 0, "{text}");

    let text = r.ok(&ws, &["cache", "get", "--needed"]);
    assert_eq!(server.requests(), 2, "{text}");
    assert!(
        last(&text).starts_with("Got the 2 modules that the project needs"),
        "{text}"
    );
    assert!(
        last(&text).ends_with("Run `zan cache get` to get all"),
        "{text}"
    );

    let out = r.zan(&ws, &["sync", "--check"]);
    let text = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success(), "{text}");
    assert!(
        text.contains("the store does not have 2 of the 4 archives that the Mathlib sources need"),
        "{text}"
    );

    // A plain get after it gets the rest, and keeps its record.
    let text = r.ok(&ws, &["cache", "get"]);
    assert_eq!(server.requests(), 4, "{text}");
    let text = r.ok(&ws, &["sync", "--check"]);
    assert!(
        last(&text).starts_with("This machine has what zan sync --offline needs: the toolchain"),
        "{text}"
    );
    let text = r.ok(&ws, &["sync"]);
    assert_eq!(server.requests(), 4, "{text}");
}

/// The Lean commit of v4.36.0, which has a probe.
#[cfg(unix)]
const GITHASH_V36: &str = "611c117bfaf7b7ae1cfcf246ce6fba31e8f509e9";

/// A `lean` that writes `Main.c`, and counts its runs. It first runs the
/// script `lean-step` next to `bin`, if there is one.
#[cfg(unix)]
const PROBE_LEAN: &str = r#"#!/bin/sh
here=$(dirname "$0")/..
echo run >> "$here/lean-runs"
if [ -f "$here/lean-step" ]; then . "$here/lean-step"; fi
: > Main.c
"#;

/// A `leanc` that writes `Main.o`, or a probe program.
#[cfg(unix)]
const PROBE_LEANC: &str = r#"#!/bin/sh
case " $* " in
  *" -c "*) : > Main.o ;;
  *) printf '#!/bin/sh\n' > zan-probe; chmod +x zan-probe ;;
esac
"#;

/// A Mathlib workspace after one `zan cache get`, its cache server, and
/// the toolchain v4.36.0, with which zan can build its probe. The runs of
/// zan have `ZAN_SETUP_FILE_NATIVE=on` and no `CI`.
#[cfg(unix)]
fn probe_ready() -> (Repos, PathBuf, common::CacheServer, PathBuf) {
    let mut r = Repos::new();
    let url = r.mathlib();
    let ws = r.workspace("mathlib", &url);
    fs::write(ws.join("lean-toolchain"), format!("{V36}\n")).unwrap();
    let toolchain = r
        .root
        .join("cache/toolchains-v1/leanprover--lean4---v4.36.0");
    let lib = toolchain.join("lib/lean");
    let mut header = [0u8; 88];
    header[..5].copy_from_slice(b"olean");
    header[5] = 2;
    header[7..13].copy_from_slice(b"4.36.0");
    header[40..80].copy_from_slice(GITHASH_V36.as_bytes());
    fs::write(lib.join("Init.olean"), header).unwrap();
    for name in ["Lake_shared", "Init_shared", "leanshared"] {
        fs::write(lib.join(format!("lib{name}.so")), b"").unwrap();
    }
    common::write_program(&toolchain.join("bin/lean"), PROBE_LEAN);
    common::write_program(&toolchain.join("bin/leanc"), PROBE_LEANC);
    let server = common::CacheServer::start();
    r.vars = vec![
        ("MATHLIB_CACHE_GET_URL", server.url.clone()),
        ("HTTPS_PROXY", "http://127.0.0.1:9".to_owned()),
        ("HTTP_PROXY", "http://127.0.0.1:9".to_owned()),
        ("ALL_PROXY", "http://127.0.0.1:9".to_owned()),
        ("ZAN_HTTP_TIMEOUT", "5".to_owned()),
        ("CI", String::new()),
    ];
    r.ok(&ws, &["sync", "--no-artifacts"]);
    let text = r.ok(&ws, &["cache", "get"]);
    assert!(!text.contains("probe"), "{text}");
    // `zan sync` read the `lakefile.lean` of Mathlib with the probe, so it
    // built the probe. The tests start with no probe.
    let probes = r.root.join("cache/tools-v1/probe");
    if probes.exists() {
        fs::remove_dir_all(&probes).unwrap();
    }
    if toolchain.join("lean-runs").exists() {
        fs::remove_file(toolchain.join("lean-runs")).unwrap();
    }
    r.vars.push(("ZAN_SETUP_FILE_NATIVE", "on".to_owned()));
    (r, ws, server, toolchain)
}

/// The runs of the `lean` of [`probe_ready`].
#[cfg(unix)]
fn lean_runs(toolchain: &Path) -> usize {
    fs::read_to_string(toolchain.join("lean-runs"))
        .unwrap_or_default()
        .lines()
        .count()
}

/// The program of the probe for v4.36.0 in the store of `r`, which only a
/// finished build writes.
#[cfg(unix)]
fn probe_program(r: &Repos) -> PathBuf {
    r.root
        .join("cache/tools-v1/probe/2")
        .join(GITHASH_V36)
        .join("zan-probe")
}

/// The files under `dir` and their bytes.
#[cfg(unix)]
fn files_of(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(next) = dirs.pop() {
        for entry in fs::read_dir(&next).unwrap().flatten() {
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                dirs.push(path);
            } else {
                let bytes = if kind.is_symlink() {
                    fs::read_link(&path)
                        .unwrap()
                        .into_os_string()
                        .into_encoded_bytes()
                } else {
                    fs::read(&path).unwrap()
                };
                files.insert(path, bytes);
            }
        }
    }
    files
}

// When `lake setup-file` gives the answer of zan only with a built probe,
// `zan cache get` builds the probe after its summary, also when all files
// were up to date. The next get finds it and builds nothing.
#[cfg(unix)]
#[test]
fn a_cache_get_builds_the_probe_after_its_summary() {
    if !git_works() {
        return;
    }
    let (r, ws, server, toolchain) = probe_ready();
    let requests = server.requests();
    let text = r.ok(&ws, &["cache", "get"]);
    assert_eq!(server.requests(), requests, "{text}");
    let got = text.find("Got the Mathlib cache for").expect(&text);
    let building = text
        .find("Building the probe of zan for v4.36.0, once for this toolchain")
        .expect(&text);
    assert!(got < building, "{text}");
    assert!(last(&text).starts_with("Built the probe in "), "{text}");
    assert_eq!(lean_runs(&toolchain), 1);
    assert!(probe_program(&r).is_file());

    let text = r.ok(&ws, &["cache", "get"]);
    assert!(!text.contains("probe"), "{text}");
    assert!(
        last(&text).starts_with("Got the Mathlib cache for"),
        "{text}"
    );
    assert_eq!(lean_runs(&toolchain), 1);
}

// zan does not build the probe in CI, with `-q` or `--json`, or when
// `lake setup-file` does not give the answer of zan.
#[cfg(unix)]
#[test]
fn a_cache_get_does_not_build_the_probe_when_no_answer_needs_it() {
    if !git_works() {
        return;
    }
    let (mut r, ws, _server, toolchain) = probe_ready();
    let on = r.vars.clone();
    for (name, value) in [
        ("CI", "true"),
        ("ZAN_SETUP_FILE_NATIVE", "off"),
        ("ZAN_SETUP_FILE_NATIVE", "check"),
    ] {
        r.vars.clone_from(&on);
        r.vars.retain(|(k, _)| *k != name);
        r.vars.push((name, value.to_owned()));
        let text = r.ok(&ws, &["cache", "get"]);
        assert!(!text.contains("probe"), "{name}={value}: {text}");
    }
    r.vars = on;
    for flags in [&["-q"][..], &["--json"]] {
        let args: Vec<&str> = flags.iter().copied().chain(["cache", "get"]).collect();
        let out = r.zan(&ws, &args);
        let text = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{flags:?}: {text}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            !text.contains("probe") && !stdout.contains("probe"),
            "{flags:?}: {text}{stdout}"
        );
    }
    assert_eq!(lean_runs(&toolchain), 0);
    assert!(!probe_program(&r).exists());
}

// A probe that does not build is a warning. The get exits with 0, and its
// files are the same as with no build.
#[cfg(unix)]
#[test]
fn a_probe_that_does_not_build_does_not_change_the_get() {
    if !git_works() {
        return;
    }
    let (r, ws, _server, toolchain) = probe_ready();
    let before = files_of(&ws);
    fs::write(
        toolchain.join("lean-step"),
        "echo \"Main.lean:1:0: error: boom\" >&2\nexit 1\n",
    )
    .unwrap();
    let text = r.ok(&ws, &["cache", "get"]);
    assert!(
        text.contains("warning: zan could not build its probe: "),
        "{text}"
    );
    assert!(
        text.find("Got the Mathlib cache for").expect(&text)
            < text.find("warning: zan could not build").unwrap(),
        "{text}"
    );
    assert_eq!(lean_runs(&toolchain), 1);
    assert!(!probe_program(&r).exists());
    assert_eq!(files_of(&ws), before);
}

// Two gets at the same time build the probe once: one waits for the lock
// of the other.
#[cfg(unix)]
#[test]
fn two_gets_at_the_same_time_build_the_probe_once() {
    if !git_works() {
        return;
    }
    let (r, ws, _server, toolchain) = probe_ready();
    fs::write(toolchain.join("lean-step"), "sleep 2\n").unwrap();
    let children: Vec<_> = (0..2)
        .map(|_| {
            r.command(&ws, &["cache", "get"])
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for child in children {
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_eq!(lean_runs(&toolchain), 1);
    assert!(probe_program(&r).is_file());
}

// Ctrl-C or a kill during the build stops the get as before, and leaves no
// probe that zan takes as built. The next get builds it.
#[cfg(unix)]
#[test]
fn a_stopped_probe_build_leaves_no_probe() {
    use std::os::unix::process::CommandExt as _;
    use std::time::{Duration, Instant};
    if !git_works() {
        return;
    }
    let (r, ws, _server, toolchain) = probe_ready();
    fs::write(toolchain.join("lean-step"), "sleep 60\n").unwrap();
    for (runs, signal) in [(1, "-INT"), (2, "-KILL")] {
        // As in a shell, zan and its `lean` are in one process group, and
        // Ctrl-C sends `SIGINT` to the group. A shell starts a command in
        // the background with SIGINT ignored, and zan and `lean` would keep
        // it ignored. So the test can run that way too, zan starts with the
        // default.
        let mut command = r.command(&ws, &["cache", "get"]);
        #[allow(unsafe_code, reason = "libc has no safe wrapper for signal")]
        // SAFETY: `signal` is safe between fork and exec.
        unsafe {
            command.pre_exec(|| {
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                Ok(())
            });
        }
        let mut child = command.process_group(0).spawn().unwrap();
        let start = Instant::now();
        while lean_runs(&toolchain) < runs {
            assert!(start.elapsed() < Duration::from_secs(60), "no build");
            std::thread::sleep(Duration::from_millis(20));
        }
        let status = Command::new("kill")
            .arg(signal)
            .arg("--")
            .arg(format!("-{}", child.id()))
            .status()
            .unwrap();
        assert!(status.success());
        let out = child.wait().unwrap();
        assert!(!out.success(), "{signal}");
        assert!(!probe_program(&r).exists(), "{signal}");
    }
    fs::remove_file(toolchain.join("lean-step")).unwrap();
    let text = r.ok(&ws, &["cache", "get"]);
    assert!(last(&text).starts_with("Built the probe in "), "{text}");
    assert_eq!(lean_runs(&toolchain), 3);
    assert!(probe_program(&r).is_file());
}
