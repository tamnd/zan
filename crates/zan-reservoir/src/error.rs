//! The error type of `zan-reservoir`.

use std::fmt;
use std::io;
use std::path::PathBuf;

use zan_errors::{Code, Diagnostic};

use crate::api::ApiError;

/// An error from a Reservoir lookup.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The request failed.
    Http {
        /// The package, for example `leanprover-community/batteries`.
        package: String,
        /// The cause.
        source: Box<zan_http::Error>,
    },
    /// Offline mode is on and the cache has no answer for this URL.
    Offline {
        /// The package.
        package: String,
        /// The URL that zan did not request.
        url: String,
    },
    /// Reservoir answered with an error object.
    Api {
        /// The package.
        package: String,
        /// The error object.
        error: ApiError,
    },
    /// The answer is not JSON in the format of Reservoir, or a value in
    /// it did not pass the checks of [`crate::check`].
    BadData {
        /// The URL of the answer.
        url: String,
        /// What is wrong.
        message: String,
    },
    /// A write to the cache failed.
    Fs(zan_fs::Error),
    /// A read from the cache failed.
    Io {
        /// The operation, for example `write`.
        op: &'static str,
        /// The path.
        path: PathBuf,
        /// The cause.
        source: io::Error,
    },
}

impl Error {
    pub(crate) fn io(op: &'static str, path: impl Into<PathBuf>) -> impl FnOnce(io::Error) -> Self {
        let path = path.into();
        move |source| Error::Io { op, path, source }
    }

    /// The zan error code for this error.
    pub fn code(&self) -> Code {
        match self {
            Error::Http { source, .. } => source.code(),
            Error::Offline { .. } => Code::OfflineMissing,
            Error::Api { .. } => Code::RequestFailed,
            Error::BadData { .. } => Code::VerifyFailed,
            Error::Fs(e) => io_code(e.kind()),
            Error::Io { source, .. } => io_code(source.kind()),
        }
    }

    /// Make a diagnostic with the code, the message, the causes and a hint.
    pub fn to_diagnostic(&self) -> Diagnostic {
        let mut diagnostic = Diagnostic::new(self.code(), self.to_string());
        if let Some(source) = std::error::Error::source(self) {
            diagnostic = diagnostic.cause_chain(source);
        }
        match self {
            Error::Http { source, .. } => {
                for hint in source.to_diagnostic().hints() {
                    diagnostic = diagnostic.hint(hint.clone());
                }
                diagnostic
            }
            Error::Offline { url, .. } => diagnostic
                .detail(format!("zan has no saved answer for {url}"))
                .hint("Run the same command once without --offline"),
            Error::BadData { .. } => diagnostic.hint(
                "Run the command again later. If the error stays, report it to the Reservoir maintainers",
            ),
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
            Error::Http { package, .. } => write!(f, "{package}: Reservoir lookup failed"),
            Error::Offline { package, .. } => write!(
                f,
                "{package}: offline mode is on and zan has no saved Reservoir answer"
            ),
            Error::Api { package, error } => {
                write!(f, "{package}: Reservoir lookup failed: {error}")
            }
            Error::BadData { url, message } => {
                write!(f, "the Reservoir answer from {url} is not valid: {message}")
            }
            Error::Fs(e) => e.fmt(f),
            Error::Io { op, path, .. } => write!(f, "failed to {op} `{}`", path.display()),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Http { source, .. } => Some(&**source),
            Error::Fs(e) => std::error::Error::source(e),
            Error::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<zan_fs::Error> for Error {
    fn from(e: zan_fs::Error) -> Self {
        Error::Fs(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_and_messages() {
        let e = Error::Offline {
            package: "o/p".into(),
            url: "https://r/api/v1/packages/o/p".into(),
        };
        assert_eq!(e.code(), Code::OfflineMissing);
        let d = e.to_diagnostic();
        assert_eq!(
            d.message(),
            "o/p: offline mode is on and zan has no saved Reservoir answer"
        );
        assert_eq!(d.hints(), ["Run the same command once without --offline"]);

        let e = Error::Api {
            package: "o/p".into(),
            error: ApiError {
                status: "500".into(),
                message: "down".into(),
            },
        };
        assert_eq!(e.code(), Code::RequestFailed);
        assert_eq!(
            e.to_string(),
            "o/p: Reservoir lookup failed: Reservoir error (status code: 500): down"
        );

        let e = Error::BadData {
            url: "u".into(),
            message: "m".into(),
        };
        assert_eq!(e.code(), Code::VerifyFailed);

        let e = Error::io("write", "/x")(io::Error::from(io::ErrorKind::PermissionDenied));
        assert_eq!(e.code(), Code::PermissionDenied);
    }
}
