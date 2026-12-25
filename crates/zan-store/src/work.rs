//! Work directories: a directory in `tmp/` for work that a child process
//! does, for example a build of Lake.
//!
//! Each work directory has a name of its own and a lock file `.lock` in
//! it. The process that made it holds the lock, and gives a handle of it
//! to its child ([`WorkDir::for_child`]). When zan is killed, the child can
//! go on for some time. It then writes only into this directory, and a
//! later try has another one. [`Store::prune`] and [`Store::clean`] keep a
//! work directory while a process holds its lock. When the lock is free,
//! they remove the directory at once, whatever its age.

use std::fs::File;
use std::path::{Path, PathBuf};

use zan_fs::{LockError, LockFile, LockOptions};

use crate::error::Error;
use crate::maintain::remove_tree;
use crate::store::Store;

/// The start of the names of the work directories in `tmp/`.
const WORK: &str = "work.";

/// The lock file in a work directory.
const LOCK: &str = ".lock";

/// A work directory with its lock. Dropping it removes the directory.
#[derive(Debug)]
pub struct WorkDir {
    path: PathBuf,
    lock: Option<LockFile>,
}

impl Store {
    /// Make a new work directory in `tmp/`. `name` is a part of its name,
    /// for people who look into `tmp/`.
    pub fn work_dir(&self, name: &str) -> Result<WorkDir, Error> {
        loop {
            let staging = self.staging(&format!("{WORK}{name}"))?;
            let path = staging.path().join(LOCK);
            match LockOptions::exclusive().try_lock(&path) {
                // A prune can find the lock file before zan has the lock.
                // It then removes the file first, so the lock is of no
                // use, and zan makes another directory.
                Ok(lock) if path.is_file() => {
                    return Ok(WorkDir {
                        path: staging.keep(),
                        lock: Some(lock),
                    });
                }
                Ok(_) | Err(LockError::WouldBlock { .. } | LockError::Timeout { .. }) => {}
                Err(LockError::Io(_)) if !staging.path().is_dir() => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
}

impl WorkDir {
    /// The directory. It is empty apart from the lock file `.lock`.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A handle of the lock for a child process, for example as its stdin
    /// (see [`LockFile::for_child`]). The directory then stays while the
    /// child runs, also if this process is killed.
    pub fn for_child(&self) -> Result<File, Error> {
        let lock = self.lock.as_ref().expect("the lock is held until drop");
        lock.for_child()
            .map_err(Error::io("open lock", lock.path()))
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        // Windows does not delete an open file in time.
        if cfg!(windows) {
            self.lock = None;
        }
        let _ = remove_tree(&self.path);
    }
}

/// Who has an entry of `tmp/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Claim {
    /// The entry is not a work directory, or it has no lock file.
    None,
    /// A process holds the lock of the work directory.
    Held,
    /// No process holds the lock, so the directory can go.
    Free,
}

/// Look if a process has the entry `path` of `tmp/` with the name `name`.
/// If the result is [`Claim::Free`] and this is not a dry run, the lock
/// file is gone.
pub(crate) fn claim(path: &Path, name: &str, dry_run: bool) -> Result<Claim, Error> {
    let file = path.join(LOCK);
    if !name.starts_with(WORK) || !file.is_file() {
        return Ok(Claim::None);
    }
    match LockOptions::exclusive().try_lock(&file) {
        Ok(_lock) => {
            if !dry_run {
                match zan_fs::remove_file(&file) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(Error::io("remove", &file)(e)),
                }
            }
            Ok(Claim::Free)
        }
        Err(LockError::WouldBlock { .. } | LockError::Timeout { .. }) => Ok(Claim::Held),
        // Its process removes the directory now.
        Err(LockError::Io(_)) if !path.is_dir() => Ok(Claim::None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::{PruneOptions, TOOL_RUNS};

    fn prune(store: &Store, dry_run: bool) -> crate::Pruned {
        let lock = store.lock(|_| {}).unwrap();
        let mut options = PruneOptions::new(Vec::new());
        options.dry_run = dry_run;
        store.prune(&lock, &options).unwrap()
    }

    #[test]
    fn a_work_directory_stays_only_while_its_lock_is_held() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join("store")).unwrap();
        let first = store.work_dir("t").unwrap();
        let second = store.work_dir("t").unwrap();
        assert_ne!(first.path(), second.path());
        fs::write(first.path().join("file"), "x").unwrap();
        let path = first.path().to_path_buf();

        let pruned = prune(&store, false);
        assert_eq!((pruned.tmp, pruned.busy.len()), (0, 2));
        let lock = store.lock(|_| {}).unwrap();
        assert_eq!(store.clean(&lock).unwrap().busy.len(), 2);
        drop(lock);
        assert!(path.join("file").is_file());

        // A process that was killed frees the lock and removes nothing.
        let mut first = std::mem::ManuallyDrop::new(first);
        first.lock = None;
        assert_eq!(prune(&store, true).tmp, 1);
        assert!(path.join("file").is_file());
        let pruned = prune(&store, false);
        assert_eq!((pruned.tmp, pruned.busy.len()), (1, 1));
        assert!(!path.exists());

        let path = second.path().to_path_buf();
        drop(second);
        assert!(!path.exists());
    }

    #[test]
    fn clean_keeps_a_tool_that_a_process_uses() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join("store")).unwrap();
        let bucket = format!("{TOOL_RUNS}/leanprover--lean4---v4.36.0");
        let make = |name: &str| {
            let dir = store.shared_dir(&bucket, name);
            let lock = dir.lock_exclusive(|_| {}).unwrap();
            let build = dir.build(&store, &lock).unwrap();
            fs::write(build.path().join("exe"), "x").unwrap();
            build.seal().unwrap();
            build.publish(b"{}").unwrap();
            dir
        };
        let used = make("used");
        let free = make("free");
        let _reader = used.lock_shared(|_| {}).unwrap();
        let lock = store.lock(|_| {}).unwrap();
        let cleaned = store.clean(&lock).unwrap();
        assert!(used.is_complete());
        assert!(!free.is_complete() && !free.path().exists());
        assert!(cleaned.busy.contains(&used.path().to_path_buf()));
    }
}
