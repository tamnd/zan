//! The error type of `zan-fetch`.

use std::fmt;
use std::io;
use std::path::PathBuf;

use zan_errors::{Code, Diagnostic};

use crate::rules::Unsafe;
use crate::tar::{TarError, TarErrorKind};
use crate::verify::Sha256;

/// Which limit an archive went past.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitKind {
    /// The number of entries.
    Entries,
    /// The size of one file.
    EntrySize,
    /// The sum of all file sizes.
    UnpackedSize,
}

/// An error from a download, a check or an extraction.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The request failed.
    Http(zan_http::Error),
    /// The download is an HTML page, not an archive.
    Html,
    /// The download does not start with the zstd magic.
    NotZstd {
        /// The first bytes, as hex.
        start: String,
    },
    /// The download could not be read or decompressed.
    Read(io::Error),
    /// The archive is not a valid tar file, or it has an entry type that
    /// zan does not install.
    Tar(TarError),
    /// An entry breaks a path rule.
    Unsafe(Unsafe),
    /// The archive went past a limit.
    Limit {
        /// The limit.
        kind: LimitKind,
        /// The value of the limit.
        limit: u64,
        /// The entry that went past the limit.
        path: String,
    },
    /// The download is larger than the expected size.
    TooLarge {
        /// The expected size in bytes.
        limit: u64,
    },
    /// The download size is not the expected size.
    SizeMismatch {
        /// The expected size in bytes.
        expected: u64,
        /// The size that zan received.
        actual: u64,
    },
    /// The SHA-256 of the download is not the expected digest.
    Sha256Mismatch {
        /// The expected digest.
        expected: Sha256,
        /// The digest of the bytes that zan received.
        actual: Sha256,
    },
    /// The destination directory exists and is not empty.
    DestNotEmpty(PathBuf),
    /// A file system operation failed.
    Io {
        /// The operation, for example `create file`.
        op: &'static str,
        /// The path.
        path: PathBuf,
        /// The cause.
        source: io::Error,
    },
}

impl Error {
    /// The zan error code for this error.
    pub fn code(&self) -> Code {
        match self {
            Error::Http(e) => e.code(),
            Error::Html
            | Error::NotZstd { .. }
            | Error::Read(_)
            | Error::TooLarge { .. }
            | Error::SizeMismatch { .. } => Code::VerifyFailed,
            Error::Tar(e) => match e.kind() {
                TarErrorKind::Truncated
                | TarErrorKind::BadChecksum
                | TarErrorKind::BadMagic
                | TarErrorKind::BadNumber(_)
                | TarErrorKind::TrailingData
                | TarErrorKind::Io(_) => Code::VerifyFailed,
                _ => Code::UnsafeArchive,
            },
            Error::Unsafe(_) | Error::Limit { .. } => Code::UnsafeArchive,
            Error::Sha256Mismatch { .. } => Code::ChecksumMismatch,
            Error::DestNotEmpty(_) => Code::Internal,
            Error::Io { source, .. } => Code::of_io(source),
        }
    }

    /// Make a diagnostic with the code, the message and the causes.
    pub fn to_diagnostic(&self) -> Diagnostic {
        if let Error::Http(e) = self {
            return e.to_diagnostic();
        }
        let mut diagnostic = Diagnostic::new(self.code(), self.to_string());
        if let Some(source) = std::error::Error::source(self) {
            diagnostic = diagnostic.cause_chain(source);
        }
        match self {
            Error::Html => diagnostic.hint("Check the proxy settings, or set `HTTPS_PROXY`"),
            Error::Sha256Mismatch { .. } | Error::SizeMismatch { .. } | Error::TooLarge { .. } => {
                diagnostic.hint("Run the command again. If the error stays, report it")
            }
            Error::Io { path, source, .. } => diagnostic.in_use_hint(path, source),
            _ => diagnostic,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Http(e) => e.fmt(f),
            Error::Html => {
                f.write_str("received HTML instead of an archive; is a proxy intercepting?")
            }
            Error::NotZstd { start } if start.is_empty() => f.write_str("the download is empty"),
            Error::NotZstd { start } => {
                write!(
                    f,
                    "the download is not a zstd archive (it starts with {start})"
                )
            }
            Error::Read(_) => f.write_str("failed to read or decompress the archive"),
            Error::Tar(e) => e.fmt(f),
            Error::Unsafe(e) => e.fmt(f),
            Error::Limit { kind, limit, path } => match kind {
                LimitKind::Entries => write!(f, "the archive has more than {limit} entries"),
                LimitKind::EntrySize => {
                    write!(f, "the archive entry `{path}` is larger than {limit} bytes")
                }
                LimitKind::UnpackedSize => {
                    write!(f, "the archive unpacks to more than {limit} bytes")
                }
            },
            Error::TooLarge { limit } => {
                write!(f, "the download is larger than the expected {limit} bytes")
            }
            Error::SizeMismatch { expected, actual } => write!(
                f,
                "the download has {actual} bytes, but {expected} bytes were expected"
            ),
            Error::Sha256Mismatch { expected, actual } => write!(
                f,
                "the SHA-256 of the download is {actual}, but {expected} was expected"
            ),
            Error::DestNotEmpty(path) => {
                write!(f, "the directory `{}` is not empty", path.display())
            }
            Error::Io { op, path, .. } => write!(f, "failed to {op} `{}`", path.display()),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Read(e) | Error::Io { source: e, .. } => Some(e),
            Error::Tar(e) => e.source(),
            Error::Http(e) => e.source(),
            _ => None,
        }
    }
}

impl Error {
    /// Whether a server gave no answer or an answer such as 503, so another
    /// server with the same file can help.
    pub fn is_outage(&self) -> bool {
        matches!(self, Error::Http(e) if e.kind().is_transient())
    }

    /// Take out an HTTP error that came through a read. The body of a
    /// response gives its errors as I/O errors, and the reader of the
    /// archive keeps them in [`Error::Read`].
    pub(crate) fn lift(self) -> Self {
        match self {
            Error::Read(io) => match zan_http::Error::from_io(io) {
                Ok(http) => Error::Http(http),
                Err(io) => Error::Read(io),
            },
            other => other,
        }
    }

    /// Whether a second download can fix this error.
    pub(crate) fn download_again_helps(&self) -> bool {
        match self {
            Error::Http(e) => e.kind().needs_restart(),
            _ => matches!(self.code(), Code::VerifyFailed | Code::ChecksumMismatch),
        }
    }
}

impl From<TarError> for Error {
    fn from(e: TarError) -> Self {
        let offset = e.offset();
        match e.into_kind() {
            TarErrorKind::Io(io) => Error::Read(io),
            kind => Error::Tar(TarError::new(offset, kind)),
        }
    }
}

impl From<Unsafe> for Error {
    fn from(e: Unsafe) -> Self {
        Error::Unsafe(e)
    }
}
