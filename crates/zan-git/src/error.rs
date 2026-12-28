//! The error type of `zan-git`.

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use zan_errors::{Code, Diagnostic};

use crate::git::{Git, GitVersion};
use crate::rev::Rev;
use crate::url::{RemoteUrl, Scheme};

/// An error from `zan-git`.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The `git` program could not start.
    GitMissing {
        /// The program.
        program: PathBuf,
        /// The cause.
        source: io::Error,
    },
    /// `git --version` gave text that zan cannot read.
    GitVersion {
        /// The program.
        program: PathBuf,
        /// The start of the output.
        output: String,
    },
    /// The git program is too old: older than
    /// [`MIN_VERSION`](crate::MIN_VERSION), or too old for one command.
    GitTooOld {
        /// The program.
        program: PathBuf,
        /// Its version.
        found: GitVersion,
        /// The oldest version that works.
        needed: GitVersion,
    },
    /// The URL is not a URL that zan can use.
    BadUrl {
        /// The URL with no password.
        url: String,
        /// What is wrong.
        reason: String,
    },
    /// The protocol of the URL is allowed only in a URL that the user
    /// wrote.
    ProtocolRefused {
        /// The URL with no password.
        url: String,
        /// The protocol.
        scheme: Scheme,
    },
    /// A revision is not 40 or 64 hex digits.
    BadRev {
        /// The text.
        rev: String,
    },
    /// A path in a repository is not valid.
    BadPath {
        /// The path.
        path: String,
    },
    /// A path that zan reads with [`Repo::read_file`] is not a file at the
    /// revision.
    ///
    /// [`Repo::read_file`]: crate::Repo::read_file
    NotAFile {
        /// The path.
        path: String,
        /// The revision.
        rev: String,
        /// What is at the path, for example `directory`.
        kind: &'static str,
    },
    /// The store repository of a URL holds another URL. Two URLs have the
    /// same 16 hex digit name, or the repository was changed by hand.
    UrlMismatch {
        /// The store repository.
        path: PathBuf,
        /// The normalized URL in the repository, or empty if it has none.
        stored: String,
        /// The normalized URL that zan wanted.
        wanted: String,
    },
    /// A git command failed.
    Git {
        /// What zan did, for example `fetch`.
        op: &'static str,
        /// The URL with no password, if the command used one.
        url: Option<String>,
        /// The exit code.
        status: Option<i32>,
        /// The end of git's error output.
        stderr: String,
    },
    /// A pack from another person is damaged, or it does not have all
    /// objects of its commit. See [`Quarantine`](crate::Quarantine).
    BadPack {
        /// The commit.
        rev: String,
        /// The check that failed, for example `index-pack`.
        op: &'static str,
        /// The end of git's error output.
        stderr: String,
    },
    /// The fetch ended, but the store does not have the revision.
    NotFetched {
        /// The URL with no password.
        url: String,
        /// The revision.
        rev: String,
    },
    /// zan killed a git command of [`Git::unattended`], or did not start
    /// it, because its work was no longer needed.
    ///
    /// [`Git::unattended`]: crate::Git::unattended
    Stopped {
        /// What zan did, for example `fetch`.
        op: &'static str,
    },
    /// A git command for data that another person made did not end in time,
    /// so zan killed it. See [`Quarantine`](crate::Quarantine).
    TimeLimit {
        /// What zan did, for example `index-pack`.
        op: &'static str,
        /// The limit.
        limit: Duration,
    },
    /// Offline mode is on, and the store does not have the data.
    Offline {
        /// The URL with no password.
        url: String,
        /// What the store does not have.
        missing: NotInStore,
    },
    /// The target directory of a checkout exists.
    Exists {
        /// The directory.
        path: PathBuf,
    },
    /// zan could not take the lock of a store repository.
    Lock(zan_fs::LockError),
    /// zan has to add data to a store repository, and it cannot write the
    /// store.
    ReadOnly {
        /// The lock file of the repository.
        path: PathBuf,
    },
    /// A file operation failed.
    Fs(zan_fs::Error),
    /// The store failed, for example to publish a store tree.
    Store(zan_store::Error),
    /// A file operation failed.
    Io {
        /// The operation, for example `write`.
        op: &'static str,
        /// The path.
        path: PathBuf,
        /// The cause.
        source: io::Error,
    },
}

/// The data of a remote that [`Error::Offline`] is about.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum NotInStore {
    /// The branches and tags.
    Refs,
    /// This commit.
    Commit(String),
    /// The files of this commit, or a part of them.
    Files(String),
    /// The Git LFS files of this commit.
    Lfs(String),
}

/// What git says if it has to ask a remote and no protocol is allowed.
const NO_REMOTE: [&str; 3] = ["not allowed", "promisor remote", "lazy fetching disabled"];

/// What git says if it has to download an LFS file and has no LFS filter.
const NO_LFS: &str = "filter lfs failed";

impl Error {
    /// The error for a git command that failed because offline mode is on
    /// and the store does not have all files of `rev`. Each other error
    /// stays as it is.
    pub(crate) fn or_offline(self, git: &Git, rev: &Rev, from: &RemoteUrl) -> Self {
        if git.is_offline() && self.git_says(&NO_REMOTE) {
            return Error::Offline {
                url: git.shown(from),
                missing: NotInStore::Files(rev.to_string()),
            };
        }
        self.or_lfs_offline(git, rev, from)
    }

    /// Like [`Error::or_offline`], only for the files of Git LFS, which are
    /// not in the objects of `rev`.
    pub(crate) fn or_lfs_offline(self, git: &Git, rev: &Rev, from: &RemoteUrl) -> Self {
        if git.is_offline() && self.git_says(&[NO_LFS]) {
            return Error::Offline {
                url: git.shown(from),
                missing: NotInStore::Lfs(rev.to_string()),
            };
        }
        self
    }

    /// Whether git failed because it was allowed to use no protocol.
    pub(crate) fn has_no_network(&self) -> bool {
        self.git_says(&NO_REMOTE) || self.git_says(&[NO_LFS])
    }

    /// Whether git failed and its output has one of `words`.
    fn git_says(&self, words: &[&str]) -> bool {
        let Error::Git { stderr, .. } = self else {
            return false;
        };
        let text = stderr.to_ascii_lowercase();
        words.iter().any(|w| text.contains(w))
    }

    pub(crate) fn io(op: &'static str, path: impl Into<PathBuf>) -> impl FnOnce(io::Error) -> Self {
        let path = path.into();
        move |source| Error::Io { op, path, source }
    }

    /// Whether zan cannot write the file or directory of this error.
    pub(crate) fn is_not_writable(&self) -> bool {
        match self {
            Error::Lock(e) => e.is_not_writable(),
            Error::Io { source, .. } => matches!(
                source.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
            ),
            _ => false,
        }
    }

    /// The zan error code for this error.
    pub fn code(&self) -> Code {
        match self {
            Error::GitMissing { .. } | Error::GitVersion { .. } | Error::GitTooOld { .. } => {
                Code::GitMissing
            }
            Error::BadUrl { .. }
            | Error::ProtocolRefused { .. }
            | Error::BadRev { .. }
            | Error::BadPath { .. } => Code::SettingInvalid,
            Error::UrlMismatch { .. } => Code::Invariant,
            Error::BadPack { .. } | Error::TimeLimit { .. } => Code::VerifyFailed,
            Error::Git { stderr, .. } => git_code(stderr),
            Error::NotFetched { .. } | Error::NotAFile { .. } => Code::GitNotFound,
            Error::Exists { .. } | Error::Stopped { .. } => Code::Internal,
            Error::Offline { .. } => Code::OfflineMissing,
            Error::Lock(zan_fs::LockError::Io(e)) | Error::Fs(e) => Code::of_io(e.io()),
            Error::Lock(_) => Code::LockTimeout,
            Error::ReadOnly { .. } => Code::PermissionDenied,
            Error::Io { source, .. } => Code::of_io(source),
            Error::Store(e) => e.code(),
        }
    }

    /// The remote answered, but it does not have the object that zan
    /// asked for.
    pub(crate) fn is_missing_object(&self) -> bool {
        match self {
            Error::NotFetched { .. } => true,
            Error::Git {
                op: "fetch",
                stderr,
                ..
            } => {
                let text = stderr.to_ascii_lowercase();
                [
                    "not our ref",
                    "unadvertised object",
                    "couldn't find remote ref",
                    "no such remote ref",
                ]
                .iter()
                .any(|w| text.contains(w))
            }
            _ => false,
        }
    }

    /// Makes a diagnostic with the code, the message, the details and a
    /// hint.
    pub fn to_diagnostic(&self) -> Diagnostic {
        let mut diagnostic = Diagnostic::new(self.code(), self.to_string());
        if let Some(source) = std::error::Error::source(self) {
            diagnostic = diagnostic.cause_chain(source);
        }
        match self {
            Error::GitMissing { .. } => {
                diagnostic.hint("Install git, or put the directory of git on PATH")
            }
            Error::GitTooOld { found, needed, .. } => diagnostic
                .detail(format!("zan needs git {needed} or newer, and found {found}"))
                .hint("Install a newer git"),
            Error::ProtocolRefused { scheme, .. } => diagnostic
                .detail(format!(
                    "zan uses {scheme} only when the URL is in your own lakefile or manifest, not when a dependency names it"
                ))
                .hint("Use the https:// or ssh URL of the repository"),
            Error::UrlMismatch { path, .. } => diagnostic.hint(format!(
                "Remove `{}`. zan fetches it again",
                path.display()
            )),
            Error::Git { stderr, .. } | Error::BadPack { stderr, .. } if !stderr.is_empty() => {
                for line in stderr.lines() {
                    diagnostic = diagnostic.detail(line.to_owned());
                }
                diagnostic
            }
            Error::Offline { .. } => {
                diagnostic.hint("Run the same command once without --offline")
            }
            Error::Lock(zan_fs::LockError::Io(_)) => diagnostic.store_hint(),
            Error::ReadOnly { .. } => diagnostic
                .hint("Run `zan sync` in this project once as a user that can write the store")
                .store_hint(),
            Error::Lock(_) => {
                diagnostic.hint("Another zan process, or a git that a stopped zan left, fetches from this repository. Wait for it, or set ZAN_LOCK_TIMEOUT")
            }
            Error::Fs(e) => diagnostic.in_use_hint(e.path(), e.io()),
            Error::Store(e) => e.to_diagnostic(),
            Error::Io { path, source, .. } => diagnostic.in_use_hint(path, source),
            _ => diagnostic,
        }
    }
}

/// A code from git's error output.
fn git_code(stderr: &str) -> Code {
    let text = stderr.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| text.contains(w));
    if has(&["not allowed"]) {
        Code::SettingInvalid
    } else if has(&[
        "authentication failed",
        "could not read username",
        "could not read password",
        "permission denied",
        "terminal prompts disabled",
    ]) {
        Code::AuthRequired
    } else if has(&[
        "could not resolve host",
        "connection refused",
        "connection timed out",
        "network is unreachable",
        "failed to connect",
    ]) {
        Code::HostUnreachable
    } else if has(&[
        "not our ref",
        "couldn't find remote ref",
        "no such remote ref",
        "repository not found",
        "does not appear to be a git repository",
        "not found",
        "unadvertised object",
        "bad object",
    ]) {
        Code::GitNotFound
    } else {
        Code::RequestFailed
    }
}

impl NotInStore {
    /// Writes what the store does not have of the repository `url`.
    fn fmt_of(&self, url: &str, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NotInStore::Refs => write!(f, "zan has no saved refs of {url}"),
            NotInStore::Commit(rev) => {
                write!(f, "the commit {rev} of {url} is not in the store")
            }
            NotInStore::Files(rev) => write!(
                f,
                "the store does not have all files of the commit {rev} of {url}"
            ),
            NotInStore::Lfs(rev) => write!(
                f,
                "the store does not have the Git LFS files of the commit {rev} of {url}"
            ),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::GitMissing { program, .. } => {
                write!(f, "zan could not run `{}`", program.display())
            }
            Error::GitVersion { program, output } => write!(
                f,
                "`{} --version` gave `{output}`, which is not a git version",
                program.display()
            ),
            Error::GitTooOld {
                program,
                found,
                needed,
            } => write!(
                f,
                "`{}` is git {found}, and zan needs git {needed} or newer",
                program.display()
            ),
            Error::BadUrl { url, reason } => write!(f, "`{url}` is not a valid git URL: {reason}"),
            Error::ProtocolRefused { url, scheme } => write!(
                f,
                "a dependency uses the URL `{url}`, and zan does not fetch {scheme} URLs from dependencies"
            ),
            Error::BadRev { rev } => {
                write!(f, "`{rev}` is not a git commit id (40 or 64 hex digits)")
            }
            Error::BadPath { path } => write!(f, "`{path}` is not a valid path in a repository"),
            Error::NotAFile { path, rev, kind } => {
                write!(f, "`{path}` at {rev} is a {kind}, not a file")
            }
            Error::UrlMismatch {
                path,
                stored,
                wanted,
            } => {
                if stored.is_empty() {
                    write!(
                        f,
                        "the store repository `{}` has no URL, and zan wanted {wanted}",
                        path.display()
                    )
                } else {
                    write!(
                        f,
                        "the store repository `{}` is for {stored}, and zan wanted {wanted}",
                        path.display()
                    )
                }
            }
            Error::Git {
                op, url, status, ..
            } => {
                write!(f, "git {op}")?;
                if let Some(url) = url {
                    write!(f, " from {url}")?;
                }
                match status {
                    Some(code) => write!(f, " failed with exit code {code}"),
                    None => write!(f, " was stopped by a signal"),
                }
            }
            Error::BadPack { rev, op, .. } => {
                write!(f, "git {op} did not accept the pack of the commit {rev}")
            }
            Error::NotFetched { url, rev } => {
                write!(f, "git fetch from {url} did not give the commit {rev}")
            }
            Error::Stopped { op } => write!(f, "zan stopped git {op}"),
            Error::TimeLimit { op, limit } => write!(
                f,
                "zan stopped git {op}, because it did not end in {} minutes",
                limit.as_secs().div_ceil(60)
            ),
            Error::Offline { url, missing } => {
                missing.fmt_of(url, f)?;
                f.write_str(", and offline mode is on")
            }
            Error::Exists { path } => write!(f, "`{}` exists", path.display()),
            Error::Lock(e) => e.fmt(f),
            Error::ReadOnly { path } => write!(
                f,
                "the store does not have all of this package, and zan cannot write `{}`",
                path.display()
            ),
            Error::Fs(e) => e.fmt(f),
            Error::Store(e) => e.fmt(f),
            Error::Io { op, path, .. } => write!(f, "failed to {op} `{}`", path.display()),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::GitMissing { source, .. } | Error::Io { source, .. } => Some(source),
            Error::Lock(e) => std::error::Error::source(e),
            Error::Fs(e) => std::error::Error::source(e),
            Error::Store(e) => std::error::Error::source(e),
            _ => None,
        }
    }
}

impl From<zan_fs::Error> for Error {
    fn from(e: zan_fs::Error) -> Self {
        Error::Fs(e)
    }
}

impl From<zan_store::Error> for Error {
    fn from(e: zan_store::Error) -> Self {
        Error::Store(e)
    }
}

impl From<zan_fs::LockError> for Error {
    fn from(e: zan_fs::LockError) -> Self {
        Error::Lock(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_errors_get_codes() {
        assert_eq!(
            git_code("fatal: transport 'file' not allowed"),
            Code::SettingInvalid
        );
        assert_eq!(
            git_code(
                "fatal: could not read Username for 'https://github.com': terminal prompts disabled"
            ),
            Code::AuthRequired
        );
        assert_eq!(
            git_code("fatal: unable to access 'https://x/': Could not resolve host: x"),
            Code::HostUnreachable
        );
        assert_eq!(
            git_code("fatal: remote error: upload-pack: not our ref 0123"),
            Code::GitNotFound
        );
        assert_eq!(
            git_code("error: Server does not allow request for unadvertised object 0123"),
            Code::GitNotFound
        );
        assert_eq!(git_code("fatal: early EOF"), Code::RequestFailed);
    }

    #[test]
    fn each_error_has_a_message_and_a_code() {
        let errors = [
            Error::GitTooOld {
                program: "git".into(),
                found: GitVersion {
                    major: 2,
                    minor: 17,
                    patch: 1,
                },
                needed: crate::MIN_VERSION,
            },
            Error::ProtocolRefused {
                url: "http://h/a".into(),
                scheme: Scheme::Http,
            },
            Error::UrlMismatch {
                path: "/s/git-v1/0123456789abcdef".into(),
                stored: "https://h/a".into(),
                wanted: "https://h/b".into(),
            },
            Error::Git {
                op: "fetch",
                url: Some("https://h/a".into()),
                status: Some(128),
                stderr: "fatal: not our ref".into(),
            },
            Error::NotAFile {
                path: "lakefile.toml".into(),
                rev: "0123".into(),
                kind: "directory",
            },
        ];
        let text: Vec<String> = errors
            .iter()
            .map(|e| {
                let d = e.to_diagnostic();
                format!("{d} {d:?}")
            })
            .collect();
        assert!(text[0].contains("git 2.17.1"), "{}", text[0]);
        assert!(text[0].contains("Z0312"), "{}", text[0]);
        assert!(text[1].contains("Z0309"), "{}", text[1]);
        assert!(text[2].contains("Z0903"), "{}", text[2]);
        assert!(
            text[3].contains("Z0109") && text[3].contains("not our ref"),
            "{}",
            text[3]
        );
        assert!(
            text[4].contains("Z0109") && text[4].contains("`lakefile.toml` at 0123 is a directory"),
            "{}",
            text[4]
        );
    }
}
