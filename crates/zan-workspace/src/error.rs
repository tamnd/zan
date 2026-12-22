//! The errors of the crate.

use std::fmt;
use std::io;
use std::path::PathBuf;

use zan_errors::{Code, Diagnostic};

use crate::config::ReadError;

/// A failure to find or to load a workspace.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// No directory from the start directory up to the root of the file
    /// system has a lakefile.
    NoProject {
        /// The start directory.
        start: PathBuf,
    },
    /// The directory of `--project` has no lakefile.
    NotAProject {
        /// The directory.
        dir: PathBuf,
    },
    /// A file or a directory cannot be read.
    Io {
        /// What zan did, for example `read`.
        action: &'static str,
        /// The file or the directory.
        path: PathBuf,
        /// The error of the system.
        source: io::Error,
    },
    /// The manifest of the root cannot be read.
    Manifest {
        /// The manifest.
        file: PathBuf,
        /// Why.
        source: zan_manifest::Error,
    },
    /// The lakefile of the root cannot be read.
    Config {
        /// The lakefile.
        file: PathBuf,
        /// Why.
        source: ReadError,
    },
    /// A manifest entry has a path that leaves its directory, or a part
    /// that zan refuses (see [`zan_resolver::entry_dir`]).
    UnsafePath(zan_resolver::Error),
}

impl Error {
    /// A closure that makes an [`Error::Io`], for `map_err`.
    pub(crate) fn io(
        action: &'static str,
        path: impl Into<PathBuf>,
    ) -> impl FnOnce(io::Error) -> Self {
        let path = path.into();
        move |source| Error::Io {
            action,
            path,
            source,
        }
    }

    /// The zan code of the error.
    pub fn code(&self) -> Code {
        match self {
            Error::NoProject { .. } | Error::NotAProject { .. } => Code::NoProject,
            Error::Io { source, .. } => io_code(source.kind()),
            Error::Manifest { source, .. } => source.code(),
            Error::Config { source, .. } => source.code(),
            Error::UnsafePath(e) => e.code(),
        }
    }

    /// Make a diagnostic with the code, the message, the causes and a
    /// hint.
    pub fn to_diagnostic(&self) -> Diagnostic {
        match self {
            Error::NoProject { .. } => Diagnostic::new(self.code(), self.to_string())
                .hint("Run `zan new` to make a project, or give its directory with `-C <dir>`"),
            Error::NotAProject { .. } => Diagnostic::new(self.code(), self.to_string())
                .hint("Give a directory with lakefile.lean or lakefile.toml"),
            Error::Io { source, .. } => {
                Diagnostic::new(self.code(), self.to_string()).cause(source.to_string())
            }
            Error::Manifest { file, source } => source.to_diagnostic(&file.display().to_string()),
            // The error of `zan-lakefile` has the path of the file.
            Error::Config {
                source: source @ ReadError::Lakefile(_),
                ..
            } => source.to_diagnostic(),
            Error::Config { file, source } => {
                let inner = source.to_diagnostic();
                let mut diagnostic = Diagnostic::new(
                    inner.code(),
                    format!("{}: {}", file.display(), inner.message()),
                );
                for detail in inner.details() {
                    diagnostic = diagnostic.detail(detail.clone());
                }
                for cause in inner.causes() {
                    diagnostic = diagnostic.cause(cause.clone());
                }
                for hint in inner.hints() {
                    diagnostic = diagnostic.hint(hint.clone());
                }
                diagnostic
            }
            Error::UnsafePath(e) => e.to_diagnostic(),
        }
    }
}

/// The code of an I/O error.
pub(crate) fn io_code(kind: io::ErrorKind) -> Code {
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
            Error::NoProject { start } => write!(
                f,
                "no lakefile.lean or lakefile.toml in {} or in a parent directory",
                start.display()
            ),
            Error::NotAProject { dir } => {
                write!(f, "{} has no lakefile.lean or lakefile.toml", dir.display())
            }
            Error::Io { action, path, .. } => {
                write!(f, "could not {action} {}", path.display())
            }
            Error::Manifest { file, source } => write!(f, "{}: {source}", file.display()),
            Error::Config {
                source: source @ ReadError::Lakefile(_),
                ..
            } => source.fmt(f),
            Error::Config { file, source } => write!(f, "{}: {source}", file.display()),
            Error::UnsafePath(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io { source, .. } => Some(source),
            Error::Manifest { source, .. } => Some(source),
            Error::Config { source, .. } => Some(source),
            Error::UnsafePath(e) => Some(e),
            Error::NoProject { .. } | Error::NotAProject { .. } => None,
        }
    }
}
