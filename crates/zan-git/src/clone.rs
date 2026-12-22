//! The clones of packages in a project, as Lake or zan left them.
//!
//! zan reads and changes these clones only with local git commands. A
//! command never fetches: the commands allow no network protocol.

use std::path::Path;
use std::process::{Output, Stdio};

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
    /// # Errors
    ///
    /// git cannot start, or it cannot read the clone.
    pub fn clone_state(&self, dir: &Path) -> Result<Option<CloneState>, Error> {
        if std::fs::symlink_metadata(dir.join(".git")).is_err() {
            return Ok(None);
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
    fn in_clone(&self, dir: &Path, args: &[&str]) -> Result<Output, Error> {
        let mut cmd = self.local();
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

/// The error of a local git command that failed.
fn failed(op: &'static str, output: &Output) -> Error {
    Error::Git {
        op,
        url: None,
        status: output.status.code(),
        stderr: clean_stderr(&output.stderr, None),
    }
}
