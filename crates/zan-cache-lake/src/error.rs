//! The error type of `zan-cache-lake`.

use std::fmt;
use std::io;
use std::path::PathBuf;

use zan_errors::{Code, Diagnostic};
use zan_hash::Hash;

use crate::descr::ArtifactDescr;
use crate::stage::Problem;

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
    /// A file of a staging directory cannot be used.
    BadFile {
        /// The file.
        path: PathBuf,
        /// What is wrong.
        problem: Problem,
    },
    /// Some artifacts were not copied to or from a staging directory.
    Staging {
        /// `true` for `stage`, `false` for `unstage`.
        to_staging: bool,
        /// The number of artifacts that zan tried to copy.
        total: usize,
        /// Each file that failed, with the reason.
        failed: Vec<(PathBuf, Problem)>,
    },
    /// The cache key would go over plain HTTP to another computer.
    PlainHttp {
        /// The URL, without the query.
        url: String,
    },
    /// The service answered with a status that zan does not accept.
    Upload {
        /// The URL, without the query.
        url: String,
        /// The HTTP status.
        status: u16,
        /// The S3 error code from the body, if there is one, without the
        /// credentials.
        code: Option<String>,
        /// The S3 error message from the body, if there is one, without
        /// the credentials.
        message: Option<String>,
    },
    /// The service answered with a redirect. zan does not send a signed
    /// request to another URL.
    Redirect {
        /// The URL, without the query.
        url: String,
        /// The HTTP status.
        status: u16,
    },
    /// The service answered 409 (Conflict) to each attempt, and then it did
    /// not have the object.
    Conflict {
        /// The URL, without the query.
        url: String,
    },
    /// Some artifacts are missing or cannot be read. zan uploaded nothing.
    Unreadable {
        /// The number of artifacts to upload.
        total: usize,
        /// Each file that failed, with the reason.
        failed: Vec<(PathBuf, Problem)>,
    },
    /// Some artifacts did not upload, so zan did not upload the mappings.
    Uploads {
        /// The number of artifacts to upload.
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
            Error::Fs(e) => Code::of_io(e.io()),
            Error::Io { source, .. } => Code::of_io(source),
            Error::Config { .. }
            | Error::UnknownService { .. }
            | Error::UnsafeName { .. }
            | Error::PlainHttp { .. } => Code::SettingInvalid,
            Error::Upload { status, .. } => match status {
                401 | 403 => Code::AuthRequired,
                429 => Code::RateLimited,
                _ => Code::RequestFailed,
            },
            Error::Redirect { .. } | Error::Conflict { .. } => Code::RequestFailed,
            Error::Uploads { failed, .. } => failed
                .first()
                .map_or(Code::RequestFailed, |(_, e)| e.code()),
            Error::BadData { .. } | Error::Mismatch { .. } => Code::VerifyFailed,
            Error::Collision { .. } => Code::Invariant,
            Error::Downloads { failed, .. } => failed
                .first()
                .map_or(Code::RequestFailed, |(_, e)| e.code()),
            Error::BadFile { problem, .. } => problem.code(),
            Error::Staging { failed, .. } | Error::Unreadable { failed, .. } => failed
                .iter()
                .map(|(_, problem)| problem.code())
                .min_by_key(|code| match code {
                    Code::VerifyFailed => 0,
                    Code::UnsafeArchive => 1,
                    _ => 2,
                })
                .unwrap_or(Code::ArtifactMissing),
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
            Error::Staging {
                to_staging, failed, ..
            } => {
                for (path, problem) in failed.iter().take(10) {
                    diagnostic = diagnostic.cause(format!("`{}`: {problem}", path.display()));
                }
                if failed.len() > 10 {
                    diagnostic = diagnostic.cause(format!("and {} more", failed.len() - 10));
                }
                if *to_staging {
                    diagnostic
                        .hint("Build the project again, so that the Lake cache has each artifact")
                } else {
                    diagnostic
                        .detail("zan wrote no outputs files, so Lake does not use these artifacts")
                        .hint("Stage the artifacts again in the job that built them")
                }
            }
            Error::Fs(e) => diagnostic.in_use_hint(e.path(), e.io()),
            Error::Io { path, source, .. } => diagnostic.in_use_hint(path, source),
            _ => self.upload_details(diagnostic),
        }
    }

    /// The details and hints of the upload errors.
    fn upload_details(&self, mut diagnostic: Diagnostic) -> Diagnostic {
        match self {
            Error::PlainHttp { .. } => diagnostic
                .detail("zan sends the cache key and the session token only over HTTPS, or over plain HTTP to this computer")
                .hint("Use an https:// URL for the service"),
            Error::Upload {
                status,
                code,
                message,
                ..
            } => {
                if let Some(code) = code {
                    diagnostic = diagnostic.cause(format!("S3 error code: {code}"));
                }
                if let Some(message) = message {
                    diagnostic = diagnostic.cause(format!("S3 error message: {message}"));
                }
                match status {
                    401 | 403 => diagnostic.hint("Check LAKE_CACHE_KEY and LAKE_CACHE_SESSION_TOKEN"),
                    _ => diagnostic,
                }
            }
            Error::Redirect { .. } => diagnostic
                .detail("zan does not send a signed request to another URL")
                .hint("Use the URL that the service redirects to"),
            Error::Conflict { .. } => diagnostic
                .detail("another upload to the same name was in progress, and the object is not there")
                .hint("Run the command again"),
            Error::Unreadable { failed, .. } => {
                for (path, problem) in failed.iter().take(10) {
                    diagnostic = diagnostic.cause(format!("`{}`: {problem}", path.display()));
                }
                if failed.len() > 10 {
                    diagnostic = diagnostic.cause(format!("and {} more", failed.len() - 10));
                }
                diagnostic.hint("Build the project again, or stage the artifacts again")
            }
            Error::Uploads { failed, .. } => {
                for (descr, error) in failed.iter().take(10) {
                    diagnostic = diagnostic.cause(format!("{descr}: {error}"));
                }
                if failed.len() > 10 {
                    diagnostic = diagnostic.cause(format!("and {} more", failed.len() - 10));
                }
                // The S3 error of the first failure, which often is the
                // error of each.
                if let Some((_, first @ Error::Upload { .. })) = failed.first() {
                    diagnostic = first.upload_details(diagnostic);
                }
                diagnostic.hint("Run the command again. zan uploads the mappings only after all artifacts")
            }
            _ => diagnostic,
        }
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
            Error::BadFile { path, problem } => write!(f, "`{}`: {problem}", path.display()),
            Error::Staging {
                to_staging,
                total,
                failed,
            } => write!(
                f,
                "failed to copy {} of {total} artifacts {} the staging directory",
                failed.len(),
                if *to_staging { "to" } else { "from" }
            ),
            Error::PlainHttp { url } => write!(
                f,
                "zan does not send the cache key to {url}, because it is not an HTTPS URL"
            ),
            Error::Upload { url, status, .. } => write!(f, "{url} returned HTTP {status}"),
            Error::Redirect { url, status } => write!(
                f,
                "{url} answered with a redirect (HTTP {status}), and zan does not follow it"
            ),
            Error::Conflict { url } => write!(
                f,
                "{url} answered 409 (Conflict) to each attempt, and the object is not there"
            ),
            Error::Unreadable { total, failed } => write!(
                f,
                "{} of {total} artifacts are missing or cannot be read, so zan uploaded nothing",
                failed.len()
            ),
            Error::Uploads { total, failed } => write!(
                f,
                "failed to upload {} of {total} artifacts, so zan did not upload the mappings",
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
            Error::Io { source, .. }
            | Error::BadFile {
                problem: Problem::Io { source, .. },
                ..
            } => Some(source),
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
