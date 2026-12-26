//! The clones of packages in a project, as Lake or zan left them.
//!
//! zan reads and changes these clones only with local git commands. A
//! command never fetches, except [`Git::fetch_into_clone`]: the others
//! allow no network protocol. Only
//! [`Git::clone_state`] reads a plain clone from its files, as git reads
//! them, because it runs for each clone in each `zan sync`.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::config;
use crate::error::{Error, NotInStore};
use crate::git::{Git, GitVersion, clean_stderr};
use crate::rev::Rev;
use crate::url::RemoteUrl;

/// What zan reads from a clone in the packages directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneState {
    /// The commit at `HEAD`, if the clone has one.
    pub head: Option<Rev>,
    /// The URL of the remote `origin`, if the clone has one.
    pub origin: Option<String>,
}

impl Git {
    /// Reads the clone in `dir`. Gives `None` if `dir` has no `.git`.
    ///
    /// A clone of zan or Lake has the commit in `.git/HEAD` and the URL in
    /// `.git/config`, and zan then reads the two files with no git. For
    /// other clones, such as one on a branch or one with an `include` in
    /// its config, zan asks git.
    ///
    /// # Errors
    ///
    /// git cannot start, or it cannot read the clone.
    pub fn clone_state(&self, dir: &Path) -> Result<Option<CloneState>, Error> {
        let git_dir = dir.join(".git");
        let Ok(meta) = fs::symlink_metadata(&git_dir) else {
            return Ok(None);
        };
        if meta.is_dir()
            && let Some(state) = plain_state(&git_dir)
        {
            return Ok(Some(state));
        }
        let head = self.in_clone(dir, &["rev-parse", "--verify", "--quiet", "HEAD"])?;
        let head = if head.status.success() {
            Rev::parse(String::from_utf8_lossy(&head.stdout).trim()).ok()
        } else {
            None
        };
        let origin = self.in_clone(dir, &["config", "--get", "remote.origin.url"])?;
        let origin = match origin.status.code() {
            Some(0) => Some(
                String::from_utf8_lossy(&origin.stdout)
                    .trim_end()
                    .to_owned(),
            ),
            // `git config --get` exits with 1 when the key is not set.
            Some(1) => None,
            _ => return Err(failed("config", &origin)),
        };
        Ok(Some(CloneState { head, origin }))
    }

    /// Whether the clone in `dir` has changes that a new checkout would
    /// lose: a tracked file that is not as in `HEAD`, or a file that git
    /// does not track and does not ignore. The `.lake` directory of the
    /// package does not count.
    ///
    /// # Errors
    ///
    /// git cannot start, or `git status` fails.
    pub fn clone_changed(&self, dir: &Path) -> Result<bool, Error> {
        let output = self.in_clone(
            dir,
            &[
                "status",
                "--porcelain",
                "--untracked-files=normal",
                "--ignore-submodules=none",
                "--",
                ".",
                ":(exclude).lake",
            ],
        )?;
        if !output.status.success() {
            return Err(failed("status", &output));
        }
        Ok(!output.stdout.is_empty())
    }

    /// Whether zan made the clone in `dir`: a checkout of zan has the key
    /// `zan.store` in its own `.git/config`. A clone of Lake or of the
    /// user does not have it.
    ///
    /// # Errors
    ///
    /// git cannot start, or it cannot read the config.
    pub fn made_by_zan(&self, dir: &Path) -> Result<bool, Error> {
        let output = self.in_clone(dir, &["config", "--local", "--get", "zan.store"])?;
        match output.status.code() {
            Some(0) => Ok(!output.stdout.trim_ascii().is_empty()),
            // `git config --get` exits with 1 when the key is not set.
            Some(1) => Ok(false),
            _ => Err(failed("config", &output)),
        }
    }

    /// The tips of the clone in `dir` that hold commits of the user:
    /// `HEAD`, each branch in `refs/heads` and `refs/stash`, if the tip
    /// is not reachable from `refs/remotes/*` or a commit of `known`. A
    /// commit of `known` that the clone does not have does not count.
    /// Each tip is given once. A tag does not make a tip safe, because
    /// the user can tag a commit of their own.
    ///
    /// The caller can then ask whether another place, such as the Git
    /// store, has the tip. A stash is always a tip of the user, because
    /// no remote has it.
    ///
    /// # Errors
    ///
    /// git cannot start, or it cannot read the clone.
    pub fn clone_local_tips(&self, dir: &Path, known: &[Rev]) -> Result<Vec<Rev>, Error> {
        let refs = self.in_clone(
            dir,
            &[
                "for-each-ref",
                "--format=%(objectname)",
                "refs/heads",
                "refs/stash",
            ],
        )?;
        if !refs.status.success() {
            return Err(failed("for-each-ref", &refs));
        }
        let mut tips: Vec<String> = String::from_utf8_lossy(&refs.stdout)
            .lines()
            .map(str::to_owned)
            .collect();
        let head = self.in_clone(dir, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])?;
        if head.status.success() {
            tips.push(String::from_utf8_lossy(&head.stdout).trim().to_owned());
        }
        tips.sort();
        tips.dedup();
        let mut present = Vec::new();
        for rev in known {
            let spec = format!("{}^{{commit}}", rev.as_str());
            if self
                .in_clone(dir, &["cat-file", "-e", &spec])?
                .status
                .success()
            {
                present.push(rev.as_str().to_owned());
            }
        }
        let mut local = Vec::new();
        for tip in tips {
            let mut args = vec![
                "rev-list",
                "--max-count=1",
                tip.as_str(),
                "--not",
                "--remotes",
            ];
            args.extend(present.iter().map(String::as_str));
            let output = self.in_clone(dir, &args)?;
            if !output.status.success() {
                return Err(failed("rev-list", &output));
            }
            if !output.stdout.trim_ascii().is_empty() {
                local.push(Rev::parse(&tip).map_err(|_| failed("rev-list", &output))?);
            }
        }
        Ok(local)
    }

    /// Sets the URL of the remote `origin` of the clone in `dir`.
    ///
    /// # Errors
    ///
    /// git cannot start, or `git config` fails.
    pub fn set_origin(&self, dir: &Path, url: &str) -> Result<(), Error> {
        let output = self.in_clone(dir, &["config", "remote.origin.url", url])?;
        if output.status.success() {
            Ok(())
        } else {
            Err(failed("config", &output))
        }
    }

    /// Whether the repository with its git directory at `git_dir` has the
    /// commit `rev`. git asks no remote.
    ///
    /// # Errors
    ///
    /// git cannot start.
    pub fn has_commit_at(&self, git_dir: &Path, rev: &Rev) -> Result<bool, Error> {
        let spec = format!("{}^{{commit}}", rev.as_str());
        Ok(self
            .in_git_dir(git_dir, &["cat-file", "-e", &spec])?
            .status
            .success())
    }

    /// The paths that differ between the commits `from` and `to` in the
    /// repository with its git directory at `git_dir`, with the blob of
    /// each side. A renamed file gives its old path as deleted and its new
    /// path as added. git asks no remote, so the trees of the two commits
    /// must be there.
    ///
    /// # Errors
    ///
    /// git cannot start, or `git diff-tree` fails, for example because a
    /// tree is not there.
    pub fn changed_paths(
        &self,
        git_dir: &Path,
        from: &Rev,
        to: &Rev,
    ) -> Result<Vec<ChangedPath>, Error> {
        let output = self.in_git_dir(
            git_dir,
            &[
                "diff-tree",
                "-r",
                "-z",
                "--no-renames",
                "--raw",
                "--no-abbrev",
                from.as_str(),
                to.as_str(),
            ],
        )?;
        if !output.status.success() {
            return Err(failed("diff-tree", &output));
        }
        Ok(parse_raw(&output.stdout))
    }

    /// Reads the blobs `ids` in the repository with its git directory at
    /// `git_dir`, with one `git cat-file --batch`, and gives each to `each`
    /// in the order of `ids`: its index, and its bytes, or `None` if git
    /// does not have it. git asks no remote. Only one blob is in memory at
    /// a time.
    ///
    /// In a partial clone, `git cat-file` of git 2.39 to 2.44 stops at the
    /// first missing blob. So git runs in an empty git directory with no
    /// remote, and reads the objects of `git_dir`.
    ///
    /// # Errors
    ///
    /// git cannot start, it fails, it cannot read a blob that is there, or
    /// its output is not as expected.
    pub fn read_blobs(
        &self,
        git_dir: &Path,
        ids: &[&str],
        mut each: impl FnMut(usize, Option<Vec<u8>>),
    ) -> Result<(), Error> {
        if ids.is_empty() {
            return Ok(());
        }
        let objects = self.objects_dir(git_dir)?;
        let empty = EmptyGitDir::new(ids[0].len() == 64)?;
        let mut cmd = self.git_dir_command(&empty.0, &["cat-file", "--batch"]);
        cmd.env("GIT_OBJECT_DIRECTORY", objects);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|source| Error::GitMissing {
            program: self.program().to_path_buf(),
            source,
        })?;
        let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(batch_error("git gave no pipes"));
        };
        let mut input = String::with_capacity(ids.len() * 41);
        for id in ids {
            input.push_str(id);
            input.push('\n');
        }
        // A thread writes the ids while this one reads, so that no pipe
        // fills up.
        let mut missing = false;
        let read = std::thread::scope(|scope| {
            scope.spawn(move || {
                // If git stops early, the read below gives the error.
                let _ = stdin.write_all(input.as_bytes());
            });
            let read = read_batch(&mut BufReader::new(stdout), ids.len(), &mut |i, blob| {
                missing |= blob.is_none();
                each(i, blob);
            });
            if read.is_err() {
                // git can wait for a reader, and the writer for git.
                let _ = child.kill();
            }
            read
        });
        let output = child
            .wait_with_output()
            .map_err(|source| Error::GitMissing {
                program: self.program().to_path_buf(),
                source,
            })?;
        // For a damaged blob, git writes an error, says "missing" and exits
        // with 0.
        let damaged = missing
            && output
                .stderr
                .split(|&b| b == b'\n')
                .any(|line| line.starts_with(b"error: "));
        if damaged || !output.status.success() {
            return Err(failed("cat-file", &output));
        }
        read
    }

    /// Fetches the commit `rev` from `from`, or from its mirror, into the
    /// clone in `dir`. The fetch adds objects and nothing else: no ref and
    /// no `FETCH_HEAD` changes, and the files of the clone stay. In a
    /// shallow clone, the fetch has a depth of 1, so that git does not
    /// fetch the full history. In a full clone it has no depth, because a
    /// depth makes the clone shallow.
    ///
    /// zan calls `before` just before git fetches, so that the caller can
    /// say so. Gives `false` if git is older than 2.29, which cannot fetch
    /// with no `FETCH_HEAD`, and zan did not fetch and did not call
    /// `before`.
    ///
    /// # Errors
    ///
    /// In offline mode, [`Error::Offline`]. git cannot start, or the fetch
    /// fails.
    pub fn fetch_into_clone(
        &self,
        dir: &Path,
        rev: &Rev,
        from: &RemoteUrl,
        before: impl FnOnce(),
    ) -> Result<bool, Error> {
        const NO_FETCH_HEAD: GitVersion = GitVersion {
            major: 2,
            minor: 29,
            patch: 0,
        };
        if !self.can_ask(from) {
            return Err(Error::Offline {
                url: self.shown(from),
                missing: NotInStore::Commit(rev.to_string()),
            });
        }
        if self.version() < NO_FETCH_HEAD {
            return Ok(false);
        }
        let shallow = self.in_clone(dir, &["rev-parse", "--is-shallow-repository"])?;
        if !shallow.status.success() {
            return Err(failed("rev-parse", &shallow));
        }
        let asked = self.asked(from).as_str().to_owned();
        let mut cmd = self.remote(from);
        cmd.args(["-c", "core.fsmonitor=false", "-C"])
            .arg(dir)
            .args([
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-write-fetch-head",
                "--no-recurse-submodules",
            ]);
        if shallow.stdout.trim_ascii() == b"true" {
            cmd.arg("--depth=1");
        }
        cmd.args(["--", asked.as_str(), rev.as_str()]);
        before();
        self.run(cmd, "fetch", Some(from))?;
        Ok(true)
    }

    /// The full path of the objects of the repository at `git_dir`. It can
    /// be in another directory, if `git_dir` is a `.git` file.
    fn objects_dir(&self, git_dir: &Path) -> Result<PathBuf, Error> {
        let mut dir = git_dir.join("objects");
        if !dir.is_dir() {
            let output = self.in_git_dir(git_dir, &["rev-parse", "--git-path", "objects"])?;
            if !output.status.success() {
                return Err(failed("rev-parse", &output));
            }
            dir = path_of(output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout));
        }
        // With a directory that git cannot read, each object is "missing".
        fs::read_dir(&dir).map_err(Error::io("read", &dir))?;
        std::path::absolute(&dir).map_err(Error::io("read", &dir))
    }

    /// A local git command in the repository with its git directory at
    /// `git_dir`. git fetches no missing object.
    fn git_dir_command(&self, git_dir: &Path, args: &[&str]) -> Command {
        let mut cmd = self.local_no_fetch();
        cmd.args(["-c", "core.fsmonitor=false", "--git-dir"])
            .arg(git_dir)
            .args(args);
        cmd
    }

    /// Runs a local git command in the repository with its git directory
    /// at `git_dir`, which can be a clone's `.git` or a store repository.
    fn in_git_dir(&self, git_dir: &Path, args: &[&str]) -> Result<Output, Error> {
        let mut cmd = self.git_dir_command(git_dir, args);
        cmd.stdin(Stdio::null());
        cmd.output().map_err(|source| Error::GitMissing {
            program: self.program().to_path_buf(),
            source,
        })
    }

    /// Runs a local git command in the clone `dir`. git does not look for
    /// a repository above `dir`, because the caller checked that `dir`
    /// has `.git`.
    pub(crate) fn in_clone(&self, dir: &Path, args: &[&str]) -> Result<Output, Error> {
        self.in_clone_env(dir, None, args)
    }

    /// [`Git::in_clone`] with the index file `index` in place of the index
    /// of the clone.
    pub(crate) fn in_clone_with_index(
        &self,
        dir: &Path,
        index: &Path,
        args: &[&str],
    ) -> Result<Output, Error> {
        self.in_clone_env(dir, Some(index), args)
    }

    fn in_clone_env(
        &self,
        dir: &Path,
        index: Option<&Path>,
        args: &[&str],
    ) -> Result<Output, Error> {
        let mut cmd = self.local_no_fetch();
        if let Some(index) = index {
            cmd.env("GIT_INDEX_FILE", index);
        }
        cmd.args(["-c", "core.fsmonitor=false", "-C"])
            .arg(dir)
            .args(args)
            .stdin(Stdio::null());
        cmd.output().map_err(|source| Error::GitMissing {
            program: self.program().to_path_buf(),
            source,
        })
    }
}

/// The settings in the environment that change what `git config` gives.
const CONFIG_VARS: [&str; 3] = ["GIT_CONFIG", "GIT_CONFIG_COUNT", "GIT_CONFIG_PARAMETERS"];

/// The state of a plain clone with its `.git` directory at `git_dir`, read
/// from its files. `None` if only git can tell it: `HEAD` is not a commit
/// hash, a part of the repository is in another place, or the config has
/// a setting that zan does not read, such as an `include` or an
/// extension. The local config comes after the global one, so its
/// `remote.origin.url` is the one that `git config --get` gives.
fn plain_state(git_dir: &Path) -> Option<CloneState> {
    if CONFIG_VARS
        .iter()
        .any(|var| std::env::var_os(var).is_some())
    {
        return None;
    }
    // git takes a directory as a repository only with these.
    if !git_dir.join("objects").is_dir() || !git_dir.join("refs").is_dir() {
        return None;
    }
    if fs::symlink_metadata(git_dir.join("commondir")).is_ok() {
        return None;
    }
    let head = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.strip_suffix('\n').unwrap_or(&head);
    if head.len() != 40 {
        return None;
    }
    let head = Rev::parse(head).ok()?;
    let text = fs::read_to_string(git_dir.join("config")).ok()?;
    for line in text.lines() {
        let line = line.trim();
        // A value that goes on in the next line, or a section of the old
        // form `[remote.origin]`, which git reads in another way.
        let old_section = line.starts_with('[') && !line.contains('"') && line.contains('.');
        if line.ends_with('\\') || old_section {
            return None;
        }
    }
    let entries = config::parse(&text);
    let other =
        |e: &config::Entry| matches!(e.section.as_str(), "include" | "includeif" | "extensions");
    if entries.iter().any(other) {
        return None;
    }
    let origin = config::get(&entries, "remote", "origin", "url")?;
    Some(CloneState {
        head: Some(head),
        origin: Some(origin),
    })
}

/// The error of a local git command that failed.
pub(crate) fn failed(op: &'static str, output: &Output) -> Error {
    Error::Git {
        op,
        url: None,
        status: output.status.code(),
        stderr: clean_stderr(&output.stderr, None),
    }
}

/// The path that git writes as `bytes`.
#[cfg(unix)]
fn path_of(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}

/// The path that git writes as `bytes`.
#[cfg(not(unix))]
fn path_of(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).as_ref())
}

/// A git directory with no objects, no refs and no remote, in the temporary
/// directory. The drop removes it.
struct EmptyGitDir(PathBuf);

impl EmptyGitDir {
    /// With `sha256`, the object ids are SHA-256 and not SHA-1.
    fn new(sha256: bool) -> Result<Self, Error> {
        let path = std::env::temp_dir().join(format!("zan-git-dir-{}", crate::repo::unique()));
        fs::create_dir(&path).map_err(Error::io("create directory", &path))?;
        let dir = Self(path);
        for name in ["objects", "refs"] {
            let path = dir.0.join(name);
            fs::create_dir(&path).map_err(Error::io("create directory", &path))?;
        }
        let write = |name: &str, text: &str| {
            let path = dir.0.join(name);
            fs::write(&path, text).map_err(Error::io("write", &path))
        };
        write("HEAD", "ref: refs/heads/main\n")?;
        if sha256 {
            write(
                "config",
                "[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat = sha256\n",
            )?;
        }
        Ok(dir)
    }
}

impl Drop for EmptyGitDir {
    fn drop(&mut self) {
        zan_fs::clean_dir(&self.0);
    }
}

/// A path that differs between two commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedPath {
    /// The path, with `/`.
    pub path: String,
    /// What changed.
    pub change: Change,
    /// The blob at the path in the first commit, if it has the path.
    pub old: Option<String>,
    /// The blob at the path in the second commit, if it has the path.
    pub new: Option<String>,
}

/// What changed at a path between two commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// The second commit has the path, and the first does not.
    Added,
    /// The first commit has the path, and the second does not.
    Deleted,
    /// Both commits have the path, with other contents or another mode.
    Modified,
}

/// The output of `git diff-tree -z --raw --no-abbrev --no-renames`: for
/// each path, `:MODE MODE OLD NEW STATUS` and the path, each with a NUL at
/// the end. A blob id of zeros means that the side has no file.
fn parse_raw(stdout: &[u8]) -> Vec<ChangedPath> {
    let mut fields = stdout.split(|&b| b == 0).filter(|f| !f.is_empty());
    let mut paths = Vec::new();
    while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
        let meta = String::from_utf8_lossy(meta.strip_prefix(b":").unwrap_or(meta)).into_owned();
        let parts: Vec<&str> = meta.split(' ').collect();
        let [_, _, old, new, status] = parts[..] else {
            continue;
        };
        let blob = |id: &str| (!id.bytes().all(|b| b == b'0')).then(|| id.to_owned());
        let change = match status.as_bytes().first() {
            Some(b'A') => Change::Added,
            Some(b'D') => Change::Deleted,
            _ => Change::Modified,
        };
        paths.push(ChangedPath {
            path: String::from_utf8_lossy(path).into_owned(),
            change,
            old: blob(old),
            new: blob(new),
        });
    }
    paths
}

/// An error in the output of `git cat-file --batch`.
fn batch_error(what: &str) -> Error {
    Error::Git {
        op: "cat-file",
        url: None,
        status: None,
        stderr: what.to_owned(),
    }
}

/// Reads `count` answers of `git cat-file --batch`: `ID TYPE SIZE`, a new
/// line, the bytes and a new line, or `ID missing` and a new line.
fn read_batch(
    out: &mut impl BufRead,
    count: usize,
    each: &mut impl FnMut(usize, Option<Vec<u8>>),
) -> Result<(), Error> {
    let mut line = Vec::new();
    for i in 0..count {
        line.clear();
        out.read_until(b'\n', &mut line)
            .map_err(|e| batch_error(&e.to_string()))?;
        let header = String::from_utf8_lossy(&line);
        let parts: Vec<&str> = header.trim_end().split(' ').collect();
        match parts[..] {
            [_, "missing" | "ambiguous"] => each(i, None),
            [_, _, size] => {
                let size: usize = size
                    .parse()
                    .map_err(|_| batch_error(&format!("a bad size in `{}`", header.trim_end())))?;
                let mut bytes = vec![0; size + 1];
                out.read_exact(&mut bytes)
                    .map_err(|e| batch_error(&e.to_string()))?;
                bytes.pop();
                each(i, Some(bytes));
            }
            _ => {
                return Err(batch_error(&format!(
                    "an unknown answer `{}`",
                    header.trim_end()
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_paths_of_a_diff() {
        let a = "1".repeat(40);
        let b = "2".repeat(40);
        let zero = "0".repeat(40);
        let out = format!(
            ":100644 100644 {a} {b} M\0Mathlib/Order/Basic.lean\0\
             :000000 100644 {zero} {b} A\0New.lean\0\
             :100644 000000 {a} {zero} D\0Old file.lean\0\
             :100644 120000 {a} {b} T\0link\0"
        );
        let paths = parse_raw(out.as_bytes());
        let got: Vec<(&str, Change, Option<&str>, Option<&str>)> = paths
            .iter()
            .map(|p| {
                (
                    p.path.as_str(),
                    p.change,
                    p.old.as_deref(),
                    p.new.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                (
                    "Mathlib/Order/Basic.lean",
                    Change::Modified,
                    Some(&*a),
                    Some(&*b)
                ),
                ("New.lean", Change::Added, None, Some(&*b)),
                ("Old file.lean", Change::Deleted, Some(&*a), None),
                ("link", Change::Modified, Some(&*a), Some(&*b)),
            ]
        );
        assert_eq!(parse_raw(b""), []);
    }

    #[test]
    fn the_answers_of_cat_file() {
        let a = "1".repeat(40);
        let b = "2".repeat(40);
        let out = format!("{a} blob 3\nx\ny\n{b} missing\n{a} blob 0\n\n");
        let mut got = Vec::new();
        read_batch(&mut out.as_bytes(), 3, &mut |i, bytes| got.push((i, bytes))).unwrap();
        assert_eq!(
            got,
            [
                (0, Some(b"x\ny".to_vec())),
                (1, None),
                (2, Some(Vec::new()))
            ]
        );
        // The output ends too early.
        let short = format!("{a} blob 9\nx\n");
        assert!(read_batch(&mut short.as_bytes(), 1, &mut |_, _| {}).is_err());
        assert!(read_batch(&mut "what\n".as_bytes(), 1, &mut |_, _| {}).is_err());
    }
}
