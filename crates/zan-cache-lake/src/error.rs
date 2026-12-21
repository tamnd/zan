//! The error type of `zan-cache-lake`.

use std::fmt;
use std::io;
use std::path::PathBuf;

use zan_errors::{Code, Diagnostic};
use zan_hash::Hash;

use crate::descr::ArtifactDescr;

/// An error from the Lake cache client.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// A request failed.
    Http(zan_http::Error),
    /// The store of zan failed.
    Store(zan_store::Error),
    /// A file system helper failed.
    Fs(zan_fs::Error),
    /// A file system operation failed.
    Io {
        /// The operation, for example `create directory`.
        op: &'static str,
        /// The path.
        path: PathBuf,
        /// The cause.
        source: io::Error,
    },
    /// A configuration file has an error. The message is Lake's message.
    Config {
        /// The file, as the user sees it.
        file: String,
        /// What is wrong.
        message: String,
    },
    /// No service has this name.
    UnknownService {
        /// The name that the user gave.
        name: String,
        /// The names of the services that zan knows.
        known: Vec<String>,
    },
    /// A file from the service is not in the format that Lake writes.
    BadData {
        /// The file or the URL.
        source: String,
        /// The messages. There is one or more.
        messages: Vec<String>,
    },
    /// A downloaded artifact does not have the Lake hash of its name.
    Mismatch {
        /// The URL, without the query.
        url: String,
        /// The hash in the name.
        expected: Hash,
        /// The hash of the bytes.
        actual: Hash,
    },
    /// An artifact in the Lake cache has the same name as a downloaded
    /// artifact but different bytes. zan does not replace it.
    Collision {
        /// The file in the Lake cache.
        path: PathBuf,
    },
    /// A package name or a revision cannot be used as a file name.
    UnsafeName {
        /// What the name is, for example `revision`.
        what: &'static str,
        /// The name.
        name: String,
    },
    /// Some artifacts did not download. The others are in place.
    Downloads {
        /// The number of artifacts that zan tried to download.
        total: usize,
        /// Each artifact that failed, with its error.
        failed: Vec<(ArtifactDescr, Error)>,
    },
}

impl Error {
    pub(crate) fn io(op: &'static str, path: impl Into<PathBuf>) -> impl FnOnce(io::Error) -> Self {
        let path = path.into();
        move |source| Error::Io { op, path, source }
    }

    pub(crate) fn bad_data(source: impl Into<String>, message: impl Into<String>) -> Self {
        Error::BadData {
            source: source.into(),
            messages: vec![message.into()],
        }
    }

    /// The zan error code for this error.
    pub fn code(&self) -> Code {
        match self {
            Error::Http(e) => e.code(),
            Error::Store(e) => e.code(),
            Error::Fs(e) => io_code(e.kind()),
            Error::Io { source, .. } => io_code(source.kind()),
            Error::Config { .. } | Error::UnknownService { .. } | Error::UnsafeName { .. } => {
                Code::SettingInvalid
            }
            Error::BadData { .. } | Error::Mismatch { .. } => Code::VerifyFailed,
            Error::Collision { .. } => Code::Invariant,
            Error::Downloads { failed, .. } => failed
                .first()
                .map_or(Code::RequestFailed, |(_, e)| e.code()),
        }
    }

    /// Make a diagnostic with the code, the message, the causes and a hint.
    pub fn to_diagnostic(&self) -> Diagnostic {
        match self {
            Error::Http(e) => return e.to_diagnostic(),
            Error::Store(e) => return e.to_diagnostic(),
            _ => {}
        }
        let mut diagnostic = Diagnostic::new(self.code(), self.to_string());
        if let Some(source) = std::error::Error::source(self) {
            diagnostic = diagnostic.cause_chain(source);
        }
        match self {
            Error::BadData { messages, .. } => {
                for message in messages.iter().take(10) {
                    diagnostic = diagnostic.cause(message.clone());
                }
                if messages.len() > 10 {
                    diagnostic = diagnostic.cause(format!("and {} more", messages.len() - 10));
                }
                diagnostic
            }
            Error::UnknownService { known, .. } => diagnostic
                .detail(format!("known services: {}", known.join(", ")))
                .hint("Add a `[[cache.service]]` with this name to ~/.lake/config.toml"),
            Error::Mismatch { .. } => diagnostic
                .hint("Run the command again. If the error stays, report it to the service"),
            Error::Collision { .. } => diagnostic.hint(
                "Two artifacts have the same Lake hash. Report this to zan with the file name",
            ),
            Error::Downloads { failed, .. } => {
                for (descr, error) in failed.iter().take(10) {
                    diagnostic = diagnostic.cause(format!("{descr}: {error}"));
                }
                if failed.len() > 10 {
                    diagnostic = diagnostic.cause(format!("and {} more", failed.len() - 10));
                }
                diagnostic.hint("Run the command again to download the missing artifacts")
            }
            _ => diagnostic,
        }
    }
}

fn io_code(kind: io::ErrorKind) -> Code {
    match kind {
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
            Code::PermissionDenied
        }
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Code::DiskFull,
        _ => Code::Internal,
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Http(e) => e.fmt(f),
            Error::Store(e) => e.fmt(f),
            Error::Fs(e) => e.fmt(f),
            Error::Io { op, path, .. } => write!(f, "failed to {op} `{}`", path.display()),
            Error::Config { file, message } => write!(f, "{file}: {message}"),
            Error::UnknownService { name, .. } => {
                write!(f, "there is no cache service with the name `{name}`")
            }
            Error::BadData { source, messages } => match messages.as_slice() {
                [one] => write!(f, "{source}: {one}"),
                _ => write!(f, "{source}: {} errors in the data", messages.len()),
            },
            Error::Mismatch {
                url,
                expected,
                actual,
            } => write!(
                f,
                "the artifact from {url} has the Lake hash {actual}, not {expected}"
            ),
            Error::Collision { path } => write!(
                f,
                "`{}` exists with different bytes, so zan did not replace it",
                path.display()
            ),
            Error::UnsafeName { what, name } => {
                write!(f, "the {what} `{name}` cannot be used as a file name")
            }
            Error::Downloads { total, failed } => write!(
                f,
                "failed to download {} of {total} artifacts",
                failed.len()
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Http(e) => e.source(),
            Error::Store(e) => e.source(),
            Error::Fs(e) => e.source(),
            Error::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<zan_http::Error> for Error {
    fn from(e: zan_http::Error) -> Self {
        Error::Http(e)
    }
}

impl From<zan_store::Error> for Error {
    fn from(e: zan_store::Error) -> Self {
        Error::Store(e)
    }
}

impl From<zan_fs::Error> for Error {
    fn from(e: zan_fs::Error) -> Self {
        Error::Fs(e)
    }
}
