//! The lock of a repository of the store.

use std::path::PathBuf;
use std::process::Stdio;

use zan_fs::{LockFile, LockOptions};

use crate::error::Error;

/// The lock that a command holds while it uses a repository of the store.
#[derive(Debug)]
pub(crate) enum RepoLock {
    /// The command can change the repository.
    Write(LockFile),
    /// zan cannot write the store, for example in a container that mounts
    /// it read-only. The command takes what the repository has. The shared
    /// lock stops a zan that can write the store from a change until then.
    Read {
        /// The lock file.
        path: PathBuf,
        /// `None` if the repository has no lock file, or if the file system
        /// has no locks.
        _file: Option<LockFile>,
    },
}

impl RepoLock {
    /// The lock at `path` in a store that zan cannot write.
    pub(crate) fn to_read(path: PathBuf) -> Result<Self, Error> {
        let file = match LockOptions::shared().lock(&path, |_| {}) {
            Ok(file) => Some(file),
            Err(zan_fs::LockError::Io(_)) => None,
            Err(e) => return Err(e.into()),
        };
        Ok(Self::Read { path, _file: file })
    }

    /// The lock file, or [`Error::ReadOnly`] if the command can only read.
    pub(crate) fn write(&self) -> Result<&LockFile, Error> {
        match self {
            Self::Write(file) => Ok(file),
            Self::Read { path, .. } => Err(Error::ReadOnly { path: path.clone() }),
        }
    }

    /// The standard input of a git that uses the repository. It holds the
    /// lock also after a kill of zan (see [`LockFile::for_child`]). A git
    /// that only reads needs no lock.
    pub(crate) fn for_child(&self) -> Result<Stdio, Error> {
        match self {
            Self::Write(file) => file
                .for_child()
                .map(Stdio::from)
                .map_err(Error::io("open", file.path())),
            Self::Read { .. } => Ok(Stdio::null()),
        }
    }
}
