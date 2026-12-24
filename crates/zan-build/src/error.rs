//! The error type of `zan-build`.
//!
//! A module that Lean fails to build is not an error of this type. It is a
//! result of the build, as in Lake (see [`crate::Outcome`]). An error here
//! stops the engine: a file that it cannot read or write, or a lock that it
//! cannot take.

use std::fmt;
use std::io;
use std::path::PathBuf;

use zan_errors::{Code, Diagnostic};

/// An error that stops the build engine.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// A file operation failed.
    Io {
        /// What the engine did, for example "write".
        op: &'static str,
        /// The file or the directory.
        path: PathBuf,
        /// The error of the system.
        source: io::Error,
    },
    /// Another `zan build` holds the build lock for too long.
    Lock(zan_fs::LockError),
}

impl Error {
    /// An error of the file system at `path`.
    pub(crate) fn io(op: &'static str, path: impl Into<PathBuf>, source: io::Error) -> Error {
        Error::Io {
            op,
            path: path.into(),
            source,
        }
    }

    /// The zan error code for this error.
    pub fn code(&self) -> Code {
        match self {
            Error::Io { source, .. } => Code::of_io(source),
            Error::Lock(zan_fs::LockError::Io(e)) => Code::of_io(e.io()),
            Error::Lock(_) => Code::LockTimeout,
        }
    }

    /// Make a diagnostic with the code, the message and a hint.
    pub fn to_diagnostic(&self) -> Diagnostic {
        let diagnostic = Diagnostic::new(self.code(), self.to_string());
        match self {
            Error::Io { path, source, .. } => diagnostic.in_use_hint(path, source),
            Error::Lock(zan_fs::LockError::Io(_)) => diagnostic,
            Error::Lock(_) => diagnostic.hint(
                "Wait for the other `zan build` to stop, or set ZAN_LOCK_TIMEOUT to wait longer",
            ),
        }
    }
}

impl From<zan_fs::Error> for Error {
    fn from(e: zan_fs::Error) -> Self {
        Error::Io {
            op: e.op(),
            path: e.path().to_path_buf(),
            source: io::Error::new(e.kind(), e.io().to_string()),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io { op, path, source } => {
                write!(f, "zan cannot {op} {}: {source}", path.display())
            }
            Error::Lock(e) => write!(f, "zan cannot take the build lock: {e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io { source, .. } => Some(source),
            Error::Lock(e) => Some(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_disk_has_its_code() {
        let e = Error::io("write", "/x/A.olean", io::ErrorKind::StorageFull.into());
        assert_eq!(e.code(), Code::DiskFull);
        assert!(e.to_string().starts_with("zan cannot write /x/A.olean: "));
    }

    #[test]
    fn a_lock_that_stays_held_is_a_lock_timeout() {
        let e = Error::Lock(zan_fs::LockError::WouldBlock {
            path: "/w/.lake/zan/build.lock".into(),
            holder: Some(7),
        });
        assert_eq!(e.code(), Code::LockTimeout);
        assert_eq!(e.to_diagnostic().hints().len(), 1);
    }
}
