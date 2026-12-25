//! The error type of `zan-store`.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use zan_errors::{Code, Diagnostic};

use crate::id::ObjectId;
use crate::tree::TreeError;

/// An error from the store.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// A file system operation failed.
    Io {
        /// The operation, for example `create file`.
        op: &'static str,
        /// The path.
        path: PathBuf,
        /// The cause.
        source: io::Error,
    },
    /// A newer zan made the store, with a layout that this zan cannot read.
    TooNew {
        /// The layout version in the store.
        found: u32,
    },
    /// The `VERSION` file of the store is not a number.
    BadVersion {
        /// The text of the file.
        found: String,
    },
    /// The bytes do not have the object id that the caller expected.
    Mismatch {
        /// The expected id.
        expected: ObjectId,
        /// The id of the bytes.
        actual: ObjectId,
    },
    /// A file in the store does not have the content that its name gives.
    Corrupt {
        /// The file.
        path: PathBuf,
        /// The BLAKE3-256 of the content.
        actual: String,
    },
    /// A tree needs an object that is not in the store.
    MissingObject {
        /// The object.
        object: ObjectId,
        /// Whether the tree needs the executable object.
        exec: bool,
    },
    /// A tree is not valid.
    Tree(TreeError),
    /// A path in a directory is not UTF-8, so it cannot go in a tree.
    NotUtf8(PathBuf),
    /// A directory has an entry that is not a file, a directory or a symlink.
    Special(PathBuf),
    /// The destination of a publish or a checkout exists.
    Exists(PathBuf),
    /// A file system helper failed.
    Fs(zan_fs::Error),
    /// The directory exists, but it has no `VERSION` file or no valid
    /// `CACHEDIR.TAG`, so zan does not take it as a store.
    NotAStore(PathBuf),
    /// The user cannot write in the directory where zan wants to make a new
    /// store.
    NoStore {
        /// The directory of the store.
        root: PathBuf,
        /// The file or the directory that zan could not make.
        source: Box<Error>,
    },
    /// The store lock or the lock of an entry was not free.
    Lock(zan_fs::LockError),
    /// On Windows, zan could not move a directory out of the way, because
    /// another process has a file in it open. Nothing changed.
    InUse {
        /// The directory.
        path: PathBuf,
        /// The last error of the rename.
        source: io::Error,
    },
}

impl Error {
    pub(crate) fn io(op: &'static str, path: impl Into<PathBuf>) -> impl FnOnce(io::Error) -> Self {
        let path = path.into();
        move |source| Error::Io { op, path, source }
    }

    /// The error for a new store at `root`: [`Error::NoStore`] if the user
    /// cannot write there.
    pub(crate) fn of_new_store(self, root: &Path) -> Self {
        if self.code() == Code::PermissionDenied {
            Error::NoStore {
                root: root.to_owned(),
                source: Box::new(self),
            }
        } else {
            self
        }
    }

    /// The zan error code for this error.
    pub fn code(&self) -> Code {
        match self {
            Error::Io { source, .. } => Code::of_io(source),
            Error::NoStore { source, .. } => source.code(),
            Error::Fs(e) | Error::Lock(zan_fs::LockError::Io(e)) => Code::of_io(e.io()),
            Error::Lock(_) => Code::LockTimeout,
            Error::InUse { .. } => Code::DirInUse,
            Error::NotAStore(_) => Code::SettingInvalid,
            Error::TooNew { .. } => Code::StoreTooNew,
            Error::Mismatch { .. } => Code::VerifyFailed,
            Error::Exists(_) => Code::Internal,
            Error::BadVersion { .. }
            | Error::Corrupt { .. }
            | Error::MissingObject { .. }
            | Error::Tree(_)
            | Error::NotUtf8(_)
            | Error::Special(_) => Code::Invariant,
        }
    }

    /// Make a diagnostic with the code, the message, the causes and a hint.
    pub fn to_diagnostic(&self) -> Diagnostic {
        let mut diagnostic = Diagnostic::new(self.code(), self.to_string());
        if let Some(source) = std::error::Error::source(self) {
            diagnostic = diagnostic.cause_chain(source);
        }
        match self {
            Error::TooNew { .. } => diagnostic.hint(
                "Update zan with `zan self update`, or set `ZAN_CACHE_DIR` to a different directory",
            ),
            Error::Corrupt { .. } | Error::MissingObject { .. } => {
                diagnostic.hint("Run `zan cache clean`, then run the command again")
            }
            Error::NotAStore(_) => diagnostic
                .cause("the directory has no `VERSION` file or no valid `CACHEDIR.TAG`")
                .hint("Set `ZAN_CACHE_DIR` or `--cache-dir` to the directory of the store"),
            Error::NoStore { .. } | Error::Lock(zan_fs::LockError::Io(_)) => {
                diagnostic.store_hint()
            }
            Error::Lock(_) => diagnostic.hint(
                "Wait for the other zan process to finish, then run the command again",
            ),
            Error::InUse { path, .. } => diagnostic.hint(zan_errors::in_use_text(path)),
            Error::Fs(e) => diagnostic.in_use_hint(e.path(), e.io()),
            Error::Io { path, source, .. } => diagnostic.in_use_hint(path, source),
            _ => diagnostic,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io { op, path, .. } => write!(f, "failed to {op} `{}`", path.display()),
            Error::TooNew { found } => write!(
                f,
                "the store has layout version {found}, and this zan reads only version {}",
                crate::VERSION
            ),
            Error::BadVersion { found } => {
                write!(f, "the store has a bad layout version {found:?}")
            }
            Error::Mismatch { expected, actual } => write!(
                f,
                "the BLAKE3 of the data is {actual}, but {expected} was expected"
            ),
            Error::Corrupt { path, actual } => write!(
                f,
                "the store file `{}` is corrupt (its BLAKE3 is {actual})",
                path.display()
            ),
            Error::MissingObject { object, exec } => {
                let kind = if *exec { "executable object" } else { "object" };
                write!(f, "the store has no {kind} {object}")
            }
            Error::Tree(e) => e.fmt(f),
            Error::NotUtf8(path) => write!(f, "the path `{}` is not UTF-8", path.display()),
            Error::Special(path) => write!(
                f,
                "`{}` is not a file, a directory or a symlink",
                path.display()
            ),
            Error::Exists(path) => write!(f, "`{}` exists", path.display()),
            Error::Fs(e) => e.fmt(f),
            Error::NotAStore(path) => write!(
                f,
                "`{}` is not a zan store, so zan will not remove data in it",
                path.display()
            ),
            Error::NoStore { root, .. } => {
                write!(f, "cannot make the store of zan at `{}`", root.display())
            }
            Error::Lock(e) => e.fmt(f),
            Error::InUse { path, .. } => write!(
                f,
                "another process uses a file in `{}`, so zan left it in place",
                path.display()
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io { source, .. } | Error::InUse { source, .. } => Some(source),
            Error::Fs(e) => Some(e.io()),
            Error::NoStore { source, .. } => Some(source.as_ref()),
            Error::Lock(e) => e.source(),
            _ => None,
        }
    }
}

impl From<TreeError> for Error {
    fn from(e: TreeError) -> Self {
        Error::Tree(e)
    }
}

impl From<zan_fs::LockError> for Error {
    fn from(e: zan_fs::LockError) -> Self {
        Error::Lock(e)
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
    fn codes() {
        let full = Error::io("write", "/s/x")(io::Error::from(io::ErrorKind::StorageFull));
        assert_eq!(full.code(), Code::DiskFull);
        assert_eq!(full.to_string(), "failed to write `/s/x`");
        assert_eq!(Error::TooNew { found: 2 }.code(), Code::StoreTooNew);
        assert_eq!(
            Error::TooNew { found: 2 }.to_string(),
            "the store has layout version 2, and this zan reads only version 1"
        );
        let missing = Error::MissingObject {
            object: ObjectId([0; 32]),
            exec: true,
        };
        assert_eq!(missing.code(), Code::Invariant);
        assert!(
            missing
                .to_string()
                .starts_with("the store has no executable object 0000")
        );
    }

    #[test]
    fn the_in_use_hint_names_the_permissions_too() {
        let e = Error::InUse {
            path: PathBuf::from("/s/toolchains-v1/x"),
            source: io::Error::from(io::ErrorKind::PermissionDenied),
        };
        assert_eq!(e.code(), Code::DirInUse);
        assert_eq!(
            e.to_diagnostic().hints(),
            [
                "Close the editors and Lean servers and run the command again. If it still fails, check that you may change `/s/toolchains-v1/x`"
            ]
        );
    }
}
