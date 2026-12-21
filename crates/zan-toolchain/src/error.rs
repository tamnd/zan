//! Errors of the toolchain commands.

use std::fmt;
use std::io;
use std::path::PathBuf;

use zan_catalogue::Platform;
use zan_errors::{Code, Diagnostic};
use zan_version::{Channel, NameError};

/// An error of a toolchain command.
#[derive(Debug)]
pub enum Error {
    /// zan found no home directory. The value is the variable that is not set.
    NoHome(&'static str),
    /// The name does not follow the grammar of toolchain names.
    Name(NameError),
    /// The name is a path or a linked toolchain, not a release.
    NotRelease(String),
    /// The catalogue has no such origin.
    UnknownOrigin(String),
    /// The catalogue has no such release.
    UnknownRelease(String),
    /// zan cannot resolve this channel for the origin.
    Channel {
        /// The origin.
        origin: String,
        /// The channel.
        channel: Channel,
    },
    /// The release has no archive for the platform.
    NoPlatformBuild {
        /// The canonical toolchain name.
        name: String,
        /// The platform.
        platform: Platform,
    },
    /// The catalogue has no SHA-256 for the archive.
    NoChecksum {
        /// The canonical toolchain name.
        name: String,
        /// The file name of the archive.
        asset: String,
    },
    /// The extracted toolchain is not the tree in the catalogue.
    TreeMismatch {
        /// The canonical toolchain name.
        name: String,
        /// The tree in the catalogue.
        expected: String,
        /// The tree of the extracted files.
        actual: String,
    },
    /// zan did not install this toolchain.
    NotInstalled {
        /// The canonical toolchain name.
        name: String,
        /// The directory of the toolchain in elan's home, if elan has it.
        elan: Option<PathBuf>,
    },
    /// A lock was not free.
    Lock(zan_fs::LockError),
    /// The download or the extraction failed.
    Fetch(zan_fetch::Error),
    /// The store failed.
    Store(zan_store::Error),
    /// A file operation failed.
    Io {
        /// The operation, for example "read directory".
        op: &'static str,
        /// The path.
        path: PathBuf,
        /// The error.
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
            Error::NoHome(_) | Error::Io { .. } => Code::Internal,
            Error::Name(_)
            | Error::NotRelease(_)
            | Error::UnknownOrigin(_)
            | Error::UnknownRelease(_)
            | Error::Channel { .. }
            | Error::NotInstalled { .. } => Code::UnknownToolchain,
            Error::NoPlatformBuild { .. } => Code::NoPlatformBuild,
            Error::NoChecksum { .. } => Code::ChecksumMismatch,
            Error::TreeMismatch { .. } => Code::VerifyFailed,
            Error::Lock(zan_fs::LockError::Io(e)) => match e.kind() {
                io::ErrorKind::PermissionDenied => Code::PermissionDenied,
                _ => Code::Internal,
            },
            Error::Lock(_) => Code::LockTimeout,
            Error::Fetch(e) => e.code(),
            Error::Store(e) => e.code(),
        }
    }

    /// Make a diagnostic with the code, the message, the causes and a hint.
    pub fn to_diagnostic(&self) -> Diagnostic {
        match self {
            Error::Fetch(e) => return e.to_diagnostic(),
            Error::Store(e) => return e.to_diagnostic(),
            _ => {}
        }
        let mut diagnostic = Diagnostic::new(self.code(), self.to_string());
        if let Some(source) = std::error::Error::source(self) {
            diagnostic = diagnostic.cause_chain(source);
        }
        match self {
            Error::NoHome(_) => diagnostic.hint("Set `ZAN_CACHE_DIR` to the directory of the store"),
            Error::UnknownRelease(_) | Error::UnknownOrigin(_) => diagnostic
                .cause("this zan knows the releases of `leanprover/lean4` and the nightly builds of the last 120 days")
                .hint("Run `zan toolchain list` to see the newest releases. A newer zan knows newer releases"),
            Error::NoChecksum { .. } => diagnostic
                .cause("GitHub publishes no SHA-256 for releases before v4.20.0, so zan cannot verify the download")
                .hint("Use v4.20.0 or a newer release"),
            Error::TreeMismatch { .. } => {
                diagnostic.hint("Run the command again. If it fails again, report it")
            }
            Error::NotInstalled { elan: Some(_), name } => diagnostic
                .cause("elan installed this toolchain, and zan does not remove the toolchains of elan")
                .hint(format!("Run `elan toolchain uninstall {name}`")),
            Error::NotInstalled { elan: None, .. } => {
                diagnostic.hint("Run `zan toolchain list` to see the installed toolchains")
            }
            Error::Lock(zan_fs::LockError::Timeout { .. }) => {
                diagnostic.hint("Wait for the other zan process, or set `ZAN_LOCK_TIMEOUT`")
            }
            _ => diagnostic,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NoHome(var) => write!(f, "cannot find the store, because `{var}` is not set"),
            Error::Name(e) => e.fmt(f),
            Error::NotRelease(name) => {
                write!(
                    f,
                    "`{name}` is not a release, so zan cannot install or remove it"
                )
            }
            Error::UnknownOrigin(origin) => {
                write!(f, "zan cannot install toolchains from `{origin}` yet")
            }
            Error::UnknownRelease(name) => write!(f, "`{name}` is not a known release"),
            Error::Channel { origin, channel } => {
                write!(f, "zan cannot find a `{channel}` release of `{origin}`")
            }
            Error::NoPlatformBuild { name, platform } => {
                write!(f, "`{name}` has no build for `{platform}`")
            }
            Error::NoChecksum { name, asset } => {
                write!(f, "`{name}` has no published SHA-256 for `{asset}`")
            }
            Error::TreeMismatch {
                name,
                expected,
                actual,
            } => write!(
                f,
                "the files of `{name}` have tree {actual}, but the catalogue has tree {expected}"
            ),
            Error::NotInstalled { name, .. } => write!(f, "zan did not install `{name}`"),
            Error::Lock(e) => e.fmt(f),
            Error::Fetch(e) => e.fmt(f),
            Error::Store(e) => e.fmt(f),
            Error::Io { op, path, .. } => write!(f, "failed to {op} `{}`", path.display()),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Lock(e) => e.source(),
            Error::Fetch(e) => e.source(),
            Error::Store(e) => e.source(),
            Error::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<zan_fetch::Error> for Error {
    fn from(e: zan_fetch::Error) -> Self {
        Error::Fetch(e)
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

impl From<zan_fs::Error> for Error {
    fn from(e: zan_fs::Error) -> Self {
        Error::Store(zan_store::Error::Fs(e))
    }
}
