//! The build lock: `.lake/zan/build.lock` under the workspace root.
//!
//! The engine takes it exclusive for the whole build. A Lake that zan
//! starts for `zan build` takes it shared, so two such Lakes run at the
//! same time, as two plain Lakes do, but a Lake does not run while the
//! engine writes the same files. The engine releases the lock before it
//! gives the build to Lake.
//!
//! The lock does not touch Lake's own lock files. A Lake that zan does not
//! start does not take this lock.

use std::path::{Path, PathBuf};

use zan_fs::{LockError, LockFile, LockOptions};

use crate::Error;

/// The lock file of the workspace at `root`.
pub fn lock_path(root: &Path) -> PathBuf {
    root.join(".lake").join("zan").join("build.lock")
}

/// Take the build lock of the workspace. `options` give the kind of lock
/// and the time to wait: exclusive for the engine, shared for a Lake run
/// that zan starts. `on_wait` gets the process id of the holder, if the
/// lock is held, before the wait.
///
/// # Errors
///
/// [`Error::Io`] if the directory of the lock cannot be made, and
/// [`Error::Lock`] if the lock is not free in time or the file system
/// cannot lock files ([`is_unsupported`]).
pub fn take(
    root: &Path,
    options: LockOptions,
    on_wait: impl FnOnce(Option<u32>),
) -> Result<LockFile, Error> {
    let path = lock_path(root);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| Error::io("create", dir, e))?;
    }
    options.lock(&path, on_wait).map_err(Error::Lock)
}

/// Whether the file system cannot lock files. The engine is then off, and
/// Lake builds with no lock.
pub fn is_unsupported(error: &Error) -> bool {
    match error {
        Error::Lock(LockError::Io(e)) => e.kind() == std::io::ErrorKind::Unsupported,
        _ => false,
    }
}

/// Whether the user cannot write the lock file, for example in a project
/// that is read-only. The engine is then off: Lake builds nothing either,
/// but it can say that all is up to date.
pub fn is_not_writable(error: &Error) -> bool {
    match error {
        Error::Lock(e) => e.is_not_writable(),
        Error::Io { source, .. } => matches!(
            source.kind(),
            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn the_engine_lock_keeps_out_a_shared_lock() {
        let dir = tempfile::tempdir().unwrap();
        let held = take(dir.path(), LockOptions::exclusive(), |_| {}).unwrap();
        let shared = LockOptions::shared().timeout(Some(Duration::ZERO));
        let err = take(dir.path(), shared, |_| {}).unwrap_err();
        assert!(matches!(
            err,
            Error::Lock(LockError::Timeout { .. } | LockError::WouldBlock { .. })
        ));
        assert!(!is_unsupported(&err));
        drop(held);
        let first = take(dir.path(), shared, |_| {}).unwrap();
        let second = take(dir.path(), shared, |_| {}).unwrap();
        drop((first, second));
    }
}
