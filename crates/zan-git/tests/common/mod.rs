//! A local upstream repository and a git with a config of its own.
//!
//! The tests use no network. The upstream is a bare repository that git
//! reads through a `file://` URL. Set `ZAN_TEST_GIT` to test another git
//! program.

#![allow(dead_code)]

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;
use zan_git::{Git, GitStore, Origin, RemoteUrl, Rev};
use zan_store::Store;

/// The test directory, the git environment and the upstream repository.
pub(crate) struct Fixture {
    /// Everything of the test is in this directory.
    pub(crate) root: TempDir,
    /// The git program.
    pub(crate) program: PathBuf,
    /// The environment of each git process.
    pub(crate) env: Vec<(OsString, OsString)>,
    /// The bare upstream repository.
    pub(crate) bare: PathBuf,
    /// The `file://` URL of `bare`.
    pub(crate) url: String,
    /// The commits c0, c1 and c2 of `main`, oldest first. The tags `v0`
    /// (light, on c0), `v1` (on c1) and `v1-again` (on the tag `v1`) are in
    /// their history. The tags `side` (on a commit of no branch) and `blob`
    /// (on a file of no commit) are not.
    pub(crate) revs: Vec<Rev>,
}

/// The git program of the tests.
pub(crate) fn program() -> PathBuf {
    std::env::var_os("ZAN_TEST_GIT").map_or_else(|| PathBuf::from("git"), PathBuf::from)
}

/// `file://` URL of a local path, also on Windows.
pub(crate) fn file_url(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    if text.starts_with('/') {
        format!("file://{text}")
    } else {
        format!("file:///{text}")
    }
}

impl Fixture {
    /// Makes the upstream repository with three commits.
    pub(crate) fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        fs::create_dir_all(home.join(".config")).unwrap();
        fs::write(
            home.join(".gitconfig"),
            "[user]\n\tname = zan test\n\temail = test@example.invalid\n\
             [init]\n\tdefaultBranch = main\n\
             [advice]\n\tdetachedHead = false\n\
             [protocol \"file\"]\n\tallow = always\n\
             [core]\n\tautocrlf = false\n",
        )
        .unwrap();
        let env: Vec<(OsString, OsString)> = vec![
            ("HOME".into(), home.clone().into()),
            ("USERPROFILE".into(), home.clone().into()),
            ("XDG_CONFIG_HOME".into(), home.join(".config").into()),
            ("GIT_CONFIG_GLOBAL".into(), home.join(".gitconfig").into()),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            ("LC_ALL".into(), "C".into()),
        ];
        let mut fixture = Self {
            bare: root.path().join("up.git"),
            url: String::new(),
            root,
            program: program(),
            env,
            revs: Vec::new(),
        };
        fixture.url = file_url(&fixture.bare);
        fixture.make_upstream();
        fixture
    }

    /// A path in the test directory.
    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn make_upstream(&mut self) {
        let up = self.path("up");
        fs::create_dir_all(&up).unwrap();
        self.git(&up, &["init", "-q"]);
        let write = |name: &str, text: &[u8]| {
            let path = up.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        write("lakefile.toml", b"name = \"dep\"\n");
        write("Dep.lean", b"def dep : Nat := 1\n");
        write("crlf.txt", b"line\r\nwith crlf\r\n");
        write("text.txt", b"a\nb\n");
        write("run.sh", b"#!/bin/sh\necho hi\n");
        self.git(&up, &["add", "-A"]);
        self.git(&up, &["update-index", "--chmod=+x", "run.sh"]);
        self.git(&up, &["commit", "-qm", "c0"]);
        write("Dep.lean", b"def dep : Nat := 2\n");
        write("Dep/Extra.lean", b"def extra : Nat := 3\n");
        self.git(&up, &["add", "-A"]);
        // A symbolic link, made with plumbing so that it works on Windows.
        let target = self.path("link-target");
        fs::write(&target, b"Dep.lean").unwrap();
        let blob = self.git(&up, &["hash-object", "-w", &target.to_string_lossy()]);
        let info = format!("120000,{},link", blob.trim());
        self.git(&up, &["update-index", "--add", "--cacheinfo", &info]);
        self.git(&up, &["commit", "-qm", "c1"]);
        self.git(&up, &["checkout", "--", "link"]);
        write("Dep.lean", b"def dep : Nat := 3\n");
        write("Dep/Extra.lean", b"def extra : Nat := 4\n");
        // A name that is not ASCII. zan runs git with `LC_ALL=C`.
        write("notes/\u{fc}n\u{ef}.txt", b"\xc3\xbc\n");
        self.git(&up, &["add", "-A"]);
        self.git(&up, &["commit", "-qm", "c2"]);
        let log = self.git(&up, &["log", "--format=%H", "--reverse"]);
        self.revs = log.lines().map(|l| l.parse().unwrap()).collect();
        assert_eq!(self.revs.len(), 3);
        // Tags in the history of c2: a light tag, an annotated tag and a
        // tag of that tag.
        let [c0, c1] = [self.revs[0].as_str(), self.revs[1].as_str()];
        self.git(&up, &["tag", "v0", c0]);
        self.git(&up, &["tag", "-a", "-m", "v1", "v1", c1]);
        self.git(&up, &["tag", "-a", "-m", "again", "v1-again", "v1"]);
        // Tags of objects that no checkout of c2 has: a commit on another
        // branch and a file that no commit has.
        let side = self.git(&up, &["commit-tree", "-m", "side", "-p", c0, "HEAD^{tree}"]);
        self.git(&up, &["tag", "-a", "-m", "side", "side", side.trim()]);
        fs::write(&target, b"orphan\n").unwrap();
        let orphan = self.git(&up, &["hash-object", "-w", &target.to_string_lossy()]);
        self.git(&up, &["tag", "-a", "-m", "blob", "blob", orphan.trim()]);
        let bare = self.bare.to_string_lossy().into_owned();
        self.git(self.root.path(), &["clone", "-q", "--bare", "up", &bare]);
        // The upstream gives only the tip of `main` with protocol version
        // 0. zan fetches c0 and c1 too, because it uses version 2.
        self.git(&self.bare, &["config", "uploadpack.allowFilter", "true"]);
    }

    /// Adds a commit to the upstream with `git update-index` arguments,
    /// and gives the commit.
    pub(crate) fn add_commit(&self, index_args: &[&str]) -> Rev {
        let up = self.path("up");
        self.git(&up, index_args);
        self.git(&up, &["commit", "-qm", "more"]);
        let bare = self.bare.to_string_lossy().into_owned();
        self.git(&up, &["push", "-q", &bare, "HEAD:main"]);
        self.git(&up, &["rev-parse", "HEAD"])
            .trim()
            .parse()
            .unwrap()
    }

    /// Adds lines to the global git config.
    pub(crate) fn add_config(&self, text: &str) {
        let path = self.path("home/.gitconfig");
        let mut old = fs::read_to_string(&path).unwrap();
        old.push_str(text);
        fs::write(path, old).unwrap();
    }

    /// A git command in `dir` with the environment of the test.
    pub(crate) fn command(&self, dir: &Path) -> Command {
        let mut cmd = Command::new(&self.program);
        cmd.current_dir(dir);
        cmd.envs(self.env.iter().map(|(k, v)| (k, v)));
        cmd
    }

    /// Runs git in `dir` and gives the output.
    pub(crate) fn git_output(&self, dir: &Path, args: &[&str]) -> Output {
        self.command(dir).args(args).output().unwrap()
    }

    /// Runs git in `dir`, checks that it works and gives its output.
    pub(crate) fn git(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.git_output(dir, args);
        assert!(
            out.status.success(),
            "git {args:?} in {}: {}",
            dir.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    /// The git of zan, with the environment of the test.
    pub(crate) fn zan_git(&self) -> Git {
        Git::find_with_env(&self.program, self.env.clone()).unwrap()
    }

    /// A new store in the test directory.
    pub(crate) fn store(&self, name: &str) -> Store {
        Store::open(self.path(name)).unwrap()
    }

    /// The URL of the upstream, as a URL from the user.
    pub(crate) fn remote(&self) -> RemoteUrl {
        RemoteUrl::parse(&self.url, Origin::User).unwrap()
    }

    /// A clone as Lake makes it: `git clone`, then a detached checkout.
    pub(crate) fn lake_clone(&self, rev: &Rev, dir: &Path) {
        let path = dir.to_string_lossy().into_owned();
        self.git(self.root.path(), &["clone", "-q", &self.url, &path]);
        self.git(dir, &["checkout", "-q", "--detach", rev.as_str()]);
    }

    /// Moves the upstream away, so each fetch fails.
    pub(crate) fn go_offline(&self) {
        fs::rename(&self.bare, self.path("up.git.away")).unwrap();
    }

    /// Brings the upstream back.
    pub(crate) fn go_online(&self) {
        fs::rename(self.path("up.git.away"), &self.bare).unwrap();
    }

    /// The exit status and the output of a git command, to compare two
    /// repositories.
    pub(crate) fn result(&self, dir: &Path, args: &[&str]) -> (bool, String) {
        let out = self.git_output(dir, args);
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    }

    /// Checks out `rev` into `dir` with zan.
    pub(crate) fn checkout(&self, repos: &GitStore, rev: &Rev, dir: &Path) {
        let remote = self.remote();
        repos
            .open(&remote)
            .unwrap()
            .checkout(rev, dir, &self.url, &remote)
            .unwrap();
    }
}

/// The files of a work tree, without `.git`: the path, the bytes, and
/// whether the file is a link or executable.
pub(crate) fn files(dir: &Path) -> Vec<(String, Vec<u8>, &'static str)> {
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>, &'static str)>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let name = path
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if name == ".git" {
            continue;
        }
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&path).unwrap();
            out.push((
                name,
                target.to_string_lossy().into_owned().into_bytes(),
                "link",
            ));
        } else if meta.is_dir() {
            walk(root, &path, out);
        } else {
            out.push((name, fs::read(&path).unwrap(), kind(&meta)));
        }
    }
}

#[cfg(unix)]
fn kind(meta: &fs::Metadata) -> &'static str {
    use std::os::unix::fs::PermissionsExt;
    if meta.permissions().mode() & 0o111 == 0 {
        "file"
    } else {
        "exec"
    }
}

#[cfg(not(unix))]
fn kind(_: &fs::Metadata) -> &'static str {
    "file"
}

/// All files under `dir`, with their bytes.
pub(crate) fn all_bytes(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(dir) = todo.pop() {
        let Ok(iter) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in iter.flatten() {
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                todo.push(path);
            } else if let Ok(bytes) = fs::read(&path) {
                out.push((path, bytes));
            }
        }
    }
    out
}

/// Whether `haystack` has `needle`.
pub(crate) fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// The names in `dir` that start with `prefix`.
pub(crate) fn names_with_prefix(dir: &Path, prefix: &str) -> Vec<String> {
    let Ok(iter) = fs::read_dir(dir) else {
        return Vec::new();
    };
    iter.flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(prefix))
        .collect()
}
