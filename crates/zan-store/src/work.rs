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
//!
//! A kill can come at any time, also while zan makes or removes a work
//! directory. So a removal first gives the directory a name that starts
//! with `gone.`, with one rename. The next prune then sees that nobody
//! needs it, although the lock file can be gone. A work directory with no
//! lock file is empty, because the lock file is the first file in it.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use zan_fs::{LockError, LockFile, LockOptions};

use crate::error::Error;
use crate::maintain::remove_tree;
use crate::store::{Store, unique};

/// The start of the names of the work directories in `tmp/`.
const WORK: &str = "work.";

/// The start of the names of the work directories that a process removes.
const GONE: &str = "gone.";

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
                // It then renames the directory first, so the lock is of
                // no use, and zan makes another directory.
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
        // Windows does not rename a directory with an open file in it.
        if cfg!(windows) {
            self.lock = None;
        }
        // If the rename fails, the next prune finds the free lock.
        if let Ok(gone) = set_aside(&self.path) {
            let _ = remove_tree(&gone);
        }
    }
}

/// Rename a work directory, so that a removal that stops in the middle
/// does not leave a work directory with no lock file. The result is the new
/// path.
fn set_aside(path: &Path) -> io::Result<PathBuf> {
    let gone = path.with_file_name(unique(GONE));
    zan_fs::rename(path, &gone)?;
    Ok(gone)
}

/// Who has an entry of `tmp/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Claim {
    /// The entry is not a work directory, or it has files but no lock file.
    None,
    /// A process holds the lock of the work directory.
    Held,
    /// No process needs the directory, so it can go. It is at this path
    /// now, or it is gone.
    Free(PathBuf),
}

/// Look if a process has the entry `path` of `tmp/` with the name `name`.
/// If the result is [`Claim::Free`] and this is not a dry run, the
/// directory has another name, and the caller removes it.
pub(crate) fn claim(path: &Path, name: &str, dry_run: bool) -> Result<Claim, Error> {
    if name.starts_with(GONE) {
        return Ok(Claim::Free(path.to_path_buf()));
    }
    if !name.starts_with(WORK) {
        return Ok(Claim::None);
    }
    let file = path.join(LOCK);
    if !file.is_file() {
        // Its process stopped before it made the lock file, or it makes
        // the file now. Then it sees that the directory is gone, and makes
        // another one. A directory that is not empty stays here.
        let empty = if dry_run {
            fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
        } else {
            fs::remove_dir(path).is_ok()
        };
        return Ok(if empty {
            Claim::Free(path.to_path_buf())
        } else {
            Claim::None
        });
    }
    match LockOptions::exclusive().try_lock(&file) {
        Ok(_) if dry_run => Ok(Claim::Free(path.to_path_buf())),
        Ok(lock) => {
            // On Windows the rename needs the file closed. On other systems
            // the lock stays, for a process that opened the file before.
            let _lock = (!cfg!(windows)).then_some(lock);
            match set_aside(path) {
                Ok(gone) => Ok(Claim::Free(gone)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Claim::None),
                // A process has a file in it open.
                Err(e) if zan_fs::is_busy(&e) => Ok(Claim::Held),
                Err(e) => Err(Error::io("rename", path)(e)),
            }
        }
        Err(LockError::WouldBlock { .. } | LockError::Timeout { .. }) => Ok(Claim::Held),
        // Its process removes the directory now.
        Err(LockError::Io(_)) if !path.is_dir() => Ok(Claim::None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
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

    /// Each state that a kill can leave goes at once: a directory with no
    /// lock file yet, one with a free lock, and a removal that stopped.
    #[test]
    fn a_kill_leaves_no_work_directory_that_stays() {
        type Remove = fn(&Store) -> usize;
        let removals: [Remove; 2] = [
            |store| {
                assert_eq!(prune(store, true).tmp, 4);
                let pruned = prune(store, false);
                assert!(pruned.busy.is_empty(), "{:?}", pruned.busy);
                usize::try_from(pruned.tmp).unwrap()
            },
            |store| {
                let lock = store.lock(|_| {}).unwrap();
                let cleaned = store.clean(&lock).unwrap();
                assert!(cleaned.busy.is_empty(), "{:?}", cleaned.busy);
                usize::try_from(cleaned.entries).unwrap()
            },
        ];
        for remove in removals {
            let tmp = tempfile::tempdir().unwrap();
            let store = Store::open(tmp.path().join("store")).unwrap();
            fs::create_dir_all(store.tmp().join("work.t-1-1-1")).unwrap();
            fs::create_dir_all(store.tmp().join("work.t-1-1-2/src")).unwrap();
            fs::write(store.tmp().join("work.t-1-1-2/.lock"), "").unwrap();
            for name in ["with", "without"] {
                let mut work = std::mem::ManuallyDrop::new(store.work_dir("t").unwrap());
                work.lock = None;
                fs::create_dir(work.path().join("src")).unwrap();
                fs::write(work.path().join("src/file"), "x").unwrap();
                let gone = set_aside(work.path()).unwrap();
                assert!(!work.path().exists());
                if name == "without" {
                    zan_fs::remove_file(gone.join(LOCK)).unwrap();
                }
            }
            // This one is not a work directory of zan.
            let other = store.tmp().join("work.other/src");
            fs::create_dir_all(&other).unwrap();

            assert_eq!(remove(&store), 4);
            let left: Vec<_> = fs::read_dir(store.tmp())
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(left, ["work.other"]);
        }
    }

    /// Each removal of a work directory can meet a gc, and two gcs can run
    /// at once. No one fails, and nothing stays.
    #[test]
    fn removals_at_the_same_time() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join("store")).unwrap();
        let end = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    while !end.load(std::sync::atomic::Ordering::Relaxed) {
                        prune(&store, false);
                    }
                });
            }
            let makers = [0, 1].map(|_| {
                scope.spawn(|| {
                    for round in 0..100 {
                        let mut work = store.work_dir("t").unwrap();
                        for i in 0..20 {
                            fs::write(work.path().join(i.to_string()), "x").unwrap();
                        }
                        // The process of each second one was killed.
                        if round % 2 == 0 {
                            work.lock = None;
                            std::mem::forget(work);
                        }
                    }
                })
            });
            let done = makers.map(std::thread::ScopedJoinHandle::join);
            end.store(true, std::sync::atomic::Ordering::Relaxed);
            for result in done {
                result.unwrap();
            }
        });
        prune(&store, false);
        assert_eq!(fs::read_dir(store.tmp()).unwrap().count(), 0);
    }

    /// Windows does not rename a directory while a file in it is open. The
    /// directory then stays whole, with its lock file, for the next prune.
    #[cfg(windows)]
    #[test]
    fn an_open_file_keeps_the_directory_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join("store")).unwrap();
        let work = store.work_dir("t").unwrap();
        let path = work.path().to_path_buf();
        fs::write(path.join("file"), "x").unwrap();
        let open = File::open(path.join("file")).unwrap();
        drop(work);
        assert!(path.join("file").is_file() && path.join(LOCK).is_file());
        let pruned = prune(&store, false);
        assert_eq!((pruned.tmp, pruned.busy), (0, vec![path.clone()]));
        assert!(path.join("file").is_file() && path.join(LOCK).is_file());
        drop(open);
        assert_eq!(prune(&store, false).tmp, 1);
        assert_eq!(fs::read_dir(store.tmp()).unwrap().count(), 0);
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
