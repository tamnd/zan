//! The clones of packages in a project, as Lake or zan left them.
//!
//! zan reads and changes these clones only with local git commands. A
//! command never fetches: the commands allow no network protocol. Only
//! [`Git::clone_state`] reads a plain clone from its files, as git reads
//! them, because it runs for each clone in each `zan sync`.

use std::fs;
use std::path::Path;
use std::process::{Output, Stdio};

use crate::config;
use crate::error::Error;
use crate::git::{Git, clean_stderr};
use crate::rev::Rev;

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
        let mut cmd = self.local();
        if let Some(index) = index {
            cmd.env("GIT_INDEX_FILE", index);
        }
        cmd.env("GIT_NO_LAZY_FETCH", "1")
            .args(["-c", "core.fsmonitor=false", "-C"])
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
