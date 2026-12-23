//! Renames and deletes that wait for a file that another process holds
//! open on Windows.

use std::fs;
use std::io;
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// About how long one operation waits for a busy file before it gives up.
pub const BUSY_WAIT: Duration = Duration::from_secs(5);

/// About how long all operations that give up wait together. After that, a
/// busy file is an error at once, until no operation gave up for one
/// minute. So a tree with many files that Windows never lets go costs this
/// time once, and not [`BUSY_WAIT`] for each file.
pub const BUSY_LIMIT: Duration = Duration::from_secs(10);

/// The time without a failure after which [`BUSY_LIMIT`] starts again. A
/// process that runs for hours needs this, for example `zan serve`.
const QUIET: Duration = Duration::from_mins(1);

/// Whether the error says that another process holds the file, or a file
/// in the directory, open.
///
/// On Windows a delete or a rename then fails with "access denied" (5), a
/// sharing violation (32) or a lock violation (33). A virus scanner that
/// reads a new file causes this too, for a short time. On other systems
/// the result is always `false`, because an open file does not stop a
/// delete or a rename there.
pub fn is_busy(e: &io::Error) -> bool {
    cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33))
}

/// The waits between the tries of one operation on a busy file.
///
/// The first wait is 10 ms, and each wait is two times the one before, up
/// to 500 ms, for about [`BUSY_WAIT`] in total. All operations of the
/// process share [`BUSY_LIMIT`]. A wait that ends in success does not
/// count, because the work goes on.
#[derive(Debug)]
pub struct BusyWait {
    failed: &'static Failed,
    next: Duration,
    waited: Duration,
}

impl BusyWait {
    /// The waits of a new operation.
    pub fn new() -> Self {
        static FAILED: Failed = Failed::new();
        Self::with(&FAILED)
    }

    fn with(failed: &'static Failed) -> Self {
        Self {
            failed,
            next: Duration::from_millis(10),
            waited: Duration::ZERO,
        }
    }

    /// Wait before the next try. The result is `false`, with no wait, if
    /// the operation must give up. Do not call this again after `false`.
    pub fn wait(&mut self) -> bool {
        let Some(wait) = self.step(Instant::now()) else {
            return false;
        };
        thread::sleep(wait);
        true
    }

    /// The time of the next wait, or `None` to give up.
    fn step(&mut self, now: Instant) -> Option<Duration> {
        if self.waited >= BUSY_WAIT || self.waited + self.failed.time(now) >= BUSY_LIMIT {
            self.failed.add(self.waited, now);
            return None;
        }
        let wait = self.next;
        self.waited += wait;
        self.next = (wait * 2).min(Duration::from_millis(500));
        Some(wait)
    }
}

impl Default for BusyWait {
    fn default() -> Self {
        Self::new()
    }
}

/// The time of the waits that ended in a failure, and when the last one
/// ended.
#[derive(Debug)]
struct Failed(Mutex<(Duration, Option<Instant>)>);

impl Failed {
    const fn new() -> Self {
        Self(Mutex::new((Duration::ZERO, None)))
    }

    fn time(&self, now: Instant) -> Duration {
        let (time, last) = *self.0.lock().unwrap_or_else(PoisonError::into_inner);
        match last {
            Some(last) if now.saturating_duration_since(last) < QUIET => time,
            _ => Duration::ZERO,
        }
    }

    fn add(&self, waited: Duration, now: Instant) {
        let time = self.time(now) + waited;
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = (time, Some(now));
    }
}

/// Run `op`, and run it again while it fails with a busy error (see
/// [`is_busy`]). [`BusyWait`] gives the waits. The result is the last
/// result of `op`.
pub fn retry_busy<T>(op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    retry(BusyWait::new(), op, is_busy)
}

fn retry<T>(
    mut waits: BusyWait,
    mut op: impl FnMut() -> io::Result<T>,
    again: impl Fn(&io::Error) -> bool,
) -> io::Result<T> {
    loop {
        match op() {
            Err(e) if again(&e) && waits.wait() => {}
            result => return result,
        }
    }
}

/// Rename a file or a directory, as [`std::fs::rename`] does.
///
/// On Windows zan tries again while another process has the file, or a
/// file in the directory, open (see [`BusyWait`]). If `to` is a directory
/// or a read-only file, Windows never does the rename, so the error comes
/// back at once.
#[allow(clippy::disallowed_methods, reason = "this adds the waits")]
pub fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<()> {
    let (from, to) = (from.as_ref(), to.as_ref());
    retry(
        BusyWait::new(),
        || fs::rename(from, to),
        |e| is_busy(e) && !refused(e, to),
    )
}

/// Remove a file, as [`std::fs::remove_file`] does.
///
/// On Windows zan tries again while another process has the file open (see
/// [`BusyWait`]). If `path` is a directory, or a read-only file that
/// Windows does not delete, the error comes back at once.
#[allow(clippy::disallowed_methods, reason = "this adds the waits")]
pub fn remove_file(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    retry(
        BusyWait::new(),
        || fs::remove_file(path),
        |e| is_busy(e) && !refused(e, path),
    )
}

/// Remove a directory and all under it, as [`std::fs::remove_dir_all`]
/// does.
///
/// zan tries again (see [`BusyWait`]) while another process makes files in
/// the directory, for example a git that outlives a killed zan. On Windows
/// it also tries again while another process has a file in it open. The
/// delete stops at the first such file, so a tree with many of them waits
/// once.
#[allow(clippy::disallowed_methods, reason = "this adds the waits")]
pub fn remove_dir_all(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    retry(
        BusyWait::new(),
        || fs::remove_dir_all(path),
        // The delete removes each file that it sees, so a directory that
        // is not empty got a new one. On Windows, a file that is "delete
        // pending" is still in its directory too.
        |e| is_busy(e) || e.kind() == io::ErrorKind::DirectoryNotEmpty,
    )
}

/// Read the metadata of a path, as [`std::fs::symlink_metadata`] does.
///
/// On Windows a file that a process deleted while another process still
/// has it open is "delete pending" until the last handle closes. Each open
/// of it fails with "access denied". The standard library then reads the
/// entry of the directory, but if the last handle closes between these two
/// steps, the name is gone and the stat fails with "access denied". zan
/// tries again (see [`BusyWait`]), and the next try gives "not found". If
/// the path is still busy, the error comes back, and the caller decides if
/// it can skip the entry.
pub fn symlink_metadata(path: impl AsRef<Path>) -> io::Result<fs::Metadata> {
    let path = path.as_ref();
    retry_busy(|| fs::symlink_metadata(path))
}

/// Remove a temporary file with one try and no error. This is for work
/// that is complete, or that failed with another error. If the file is in
/// use, it stays, and the next zan or `zan gc` removes it.
#[allow(clippy::disallowed_methods, reason = "this does not wait")]
pub fn clean_file(path: impl AsRef<Path>) {
    let _ = fs::remove_file(path);
}

/// Remove a temporary directory as [`clean_file`] removes a file.
#[allow(clippy::disallowed_methods, reason = "this does not wait")]
pub fn clean_dir(path: impl AsRef<Path>) {
    let _ = fs::remove_dir_all(path);
}

/// Whether "access denied" comes from `path` itself and not from another
/// process: Windows never replaces or deletes a directory or a read-only
/// file this way. For a missing permission the result is `false`, because
/// Windows gives no other error for it.
fn refused(e: &io::Error, path: &Path) -> bool {
    e.raw_os_error() == Some(5)
        && fs::symlink_metadata(path)
            .is_ok_and(|meta| is_directory(&meta) || meta.permissions().readonly())
}

/// Whether Windows sees a directory. A symlink to a directory and a
/// junction are directories too.
#[cfg(windows)]
fn is_directory(meta: &fs::Metadata) -> bool {
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    std::os::windows::fs::MetadataExt::file_attributes(meta) & FILE_ATTRIBUTE_DIRECTORY != 0
}

#[cfg(not(windows))]
fn is_directory(meta: &fs::Metadata) -> bool {
    meta.is_dir()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shared time of one test.
    fn failed() -> &'static Failed {
        Box::leak(Box::new(Failed::new()))
    }

    /// The time that an operation waits before it gives up at `now`.
    fn give_up(failed: &'static Failed, now: Instant) -> Duration {
        let mut waits = BusyWait::with(failed);
        while waits.step(now).is_some() {}
        waits.waited
    }

    #[test]
    fn an_error_that_is_not_busy_returns_at_once() {
        let mut calls = 0;
        let result: io::Result<()> = retry_busy(|| {
            calls += 1;
            Err(io::Error::from(io::ErrorKind::NotFound))
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(calls, 1);
    }

    #[test]
    fn a_busy_error_is_tried_again() {
        let mut calls = 0;
        let result = retry_busy(|| {
            calls += 1;
            if calls < 3 {
                Err(io::Error::from_raw_os_error(32))
            } else {
                Ok(calls)
            }
        });
        if cfg!(windows) {
            assert_eq!(result.unwrap(), 3);
        } else {
            assert_eq!(result.unwrap_err().raw_os_error(), Some(32));
        }
    }

    #[test]
    fn many_busy_files_share_one_limit() {
        let failed = failed();
        let now = Instant::now();
        let step = Duration::from_millis(500);
        let first = give_up(failed, now);
        assert!(first >= BUSY_WAIT && first <= BUSY_WAIT + step, "{first:?}");
        let rest: Duration = (0..10_000).map(|_| give_up(failed, now)).sum();
        let total = first + rest;
        assert!(
            total >= BUSY_LIMIT && total <= BUSY_LIMIT + step,
            "{total:?}"
        );
        assert_eq!(give_up(failed, now), Duration::ZERO);
        // The limit starts again after a time with no failure.
        assert_eq!(give_up(failed, now + QUIET), first);
    }

    #[test]
    fn a_wait_that_ends_in_success_does_not_count() {
        let failed = failed();
        let now = Instant::now();
        for _ in 0..100 {
            let mut waits = BusyWait::with(failed);
            for _ in 0..5 {
                assert!(waits.step(now).is_some());
            }
        }
        assert_eq!(failed.time(now), Duration::ZERO);
    }

    #[test]
    fn the_operations_work_as_in_the_standard_library() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        fs::write(&a, b"x").unwrap();
        rename(&a, &b).unwrap();
        assert_eq!(rename(&a, &b).unwrap_err().kind(), io::ErrorKind::NotFound);
        remove_file(&b).unwrap();
        assert_eq!(remove_file(&b).unwrap_err().kind(), io::ErrorKind::NotFound);
        fs::create_dir_all(a.join("c")).unwrap();
        fs::write(a.join("c/d"), b"x").unwrap();
        remove_dir_all(&a).unwrap();
        assert!(!a.exists());
    }

    #[test]
    fn a_directory_that_gets_new_files_is_removed_when_they_stop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("busy");
        fs::create_dir(&path).unwrap();
        let (started, first) = std::sync::mpsc::channel();
        let writer = thread::spawn({
            let path = path.clone();
            move || {
                let start = Instant::now();
                // The write fails after the delete of the directory.
                for n in 0.. {
                    let done = fs::write(path.join(format!("f{}", n % 500)), b"");
                    let _ = started.send(());
                    if done.is_err() && !path.exists()
                        || start.elapsed() > Duration::from_millis(300)
                    {
                        break;
                    }
                }
            }
        });
        first.recv().unwrap();
        remove_dir_all(&path).unwrap();
        writer.join().unwrap();
        assert!(!path.exists());
    }

    #[cfg(windows)]
    mod windows {
        use super::*;
        use std::os::windows::fs::OpenOptionsExt;

        const FILE_SHARE_READ: u32 = 1;

        /// Make a file and hold it open, so that no process may delete it.
        fn held(path: &Path) -> fs::File {
            fs::write(path, b"x").unwrap();
            fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(path)
                .unwrap()
        }

        /// Close the file after a short time, as a virus scanner does.
        fn close_later(file: fs::File) -> thread::JoinHandle<()> {
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(300));
                drop(file);
            })
        }

        /// Open a file with the access to delete it.
        fn open_for_delete(path: &Path) -> io::Result<fs::File> {
            const DELETE: u32 = 0x0001_0000;
            const FILE_SHARE_ALL: u32 = 7;
            fs::OpenOptions::new()
                .access_mode(DELETE)
                .share_mode(FILE_SHARE_ALL)
                .open(path)
        }

        /// Mark an open file for delete with the old Windows rule. The
        /// file is then "delete pending" until the handle closes.
        fn mark_for_delete(file: &fs::File) {
            use std::os::windows::io::AsRawHandle;
            const FILE_DISPOSITION_INFO: i32 = 4;
            #[allow(unsafe_code, reason = "std has no call that marks a file for delete")]
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn SetFileInformationByHandle(
                    file: *mut std::ffi::c_void,
                    class: i32,
                    info: *const std::ffi::c_void,
                    size: u32,
                ) -> i32;
            }
            let delete: u8 = 1;
            #[allow(unsafe_code, reason = "std has no call that marks a file for delete")]
            // SAFETY: `file` keeps the handle open for the call, and
            // `delete` is a FILE_DISPOSITION_INFO, one byte, that lives for
            // the call.
            let done = unsafe {
                SetFileInformationByHandle(
                    file.as_raw_handle(),
                    FILE_DISPOSITION_INFO,
                    (&raw const delete).cast(),
                    1,
                )
            };
            assert_ne!(done, 0, "{}", io::Error::last_os_error());
        }

        #[test]
        fn a_delete_pending_file_cannot_be_opened_but_has_metadata() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("pending.part");
            fs::write(&path, b"x").unwrap();
            let file = open_for_delete(&path).unwrap();
            mark_for_delete(&file);
            let e = fs::File::open(&path).unwrap_err();
            assert_eq!(e.raw_os_error(), Some(5), "{e:?}");
            // The standard library reads the entry of the directory.
            assert_eq!(symlink_metadata(&path).unwrap().len(), 1);
            drop(file);
            let e = symlink_metadata(&path).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e:?}");
        }

        /// Another process makes a file and deletes it while it has it
        /// open, again and again. A stat of the standard library can then
        /// fail with "access denied": the open fails while the file is
        /// delete pending, and the name is gone when std reads the
        /// directory. A stat of zan gives the metadata or "not found".
        #[test]
        #[allow(clippy::print_stderr, reason = "the CI log shows how often std failed")]
        fn a_stat_of_a_file_that_goes_away_is_not_busy() {
            use std::sync::Arc;
            use std::sync::atomic::{AtomicBool, Ordering};
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("pending.part");
            let stop = Arc::new(AtomicBool::new(false));
            let maker = thread::spawn({
                let (path, stop) = (path.clone(), Arc::clone(&stop));
                move || {
                    let mut made = 0u32;
                    while !stop.load(Ordering::Relaxed) {
                        // A stat can keep the old file open for a moment.
                        if fs::write(&path, b"x").is_err() {
                            continue;
                        }
                        let Ok(file) = open_for_delete(&path) else {
                            continue;
                        };
                        mark_for_delete(&file);
                        thread::yield_now();
                        drop(file);
                        made += 1;
                    }
                    made
                }
            });
            let start = Instant::now();
            let (mut stats, mut std_busy) = (0u32, 0u32);
            while start.elapsed() < Duration::from_secs(2) {
                if fs::symlink_metadata(&path).is_err_and(|e| is_busy(&e)) {
                    std_busy += 1;
                }
                if let Err(e) = symlink_metadata(&path) {
                    assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e:?}");
                }
                stats += 1;
            }
            stop.store(true, Ordering::Relaxed);
            let made = maker.join().unwrap();
            eprintln!(
                "{made} files, {stats} stats, {std_busy} busy errors of std::fs::symlink_metadata"
            );
        }

        #[test]
        fn a_delete_waits_for_the_other_process() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("held");
            let file = held(&path);
            assert!(is_busy(&fs::remove_file(&path).unwrap_err()));
            let closer = close_later(file);
            remove_file(&path).unwrap();
            closer.join().unwrap();
            assert!(!path.exists());
        }

        #[test]
        fn a_rename_waits_for_the_other_process() {
            let dir = tempfile::tempdir().unwrap();
            let (new, path) = (dir.path().join("new"), dir.path().join("held"));
            let file = held(&path);
            fs::write(&new, b"new").unwrap();
            assert!(is_busy(&fs::rename(&new, &path).unwrap_err()));
            let closer = close_later(file);
            rename(&new, &path).unwrap();
            closer.join().unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"new");
        }

        #[test]
        fn a_directory_waits_for_the_file_in_it() {
            let dir = tempfile::tempdir().unwrap();
            let (from, to) = (dir.path().join("from"), dir.path().join("to"));
            fs::create_dir(&from).unwrap();
            let file = held(&from.join("held"));
            assert!(is_busy(&fs::rename(&from, &to).unwrap_err()));
            let closer = close_later(file);
            rename(&from, &to).unwrap();
            closer.join().unwrap();

            let closer = close_later(held(&to.join("held")));
            remove_dir_all(&to).unwrap();
            closer.join().unwrap();
            assert!(!to.exists());
        }

        /// The files stay open for the whole test. Each delete fails, and
        /// all of them together stay near [`BUSY_LIMIT`]. The test has its
        /// own limit, so it does not use up the one of the other tests.
        #[test]
        fn a_tree_with_many_busy_files_waits_once() {
            let dir = tempfile::tempdir().unwrap();
            let files: Vec<_> = (0..200)
                .map(|n| {
                    let path = dir.path().join(format!("f{n}"));
                    (held(&path), path)
                })
                .collect();
            let failed = failed();
            let start = Instant::now();
            for (_, path) in &files {
                let waits = BusyWait::with(failed);
                let e = retry(waits, || fs::remove_file(path), is_busy).unwrap_err();
                assert!(is_busy(&e), "{e:?}");
            }
            let time = start.elapsed();
            assert!(time < BUSY_LIMIT * 2, "{time:?}");
            assert!(files.iter().all(|(_, path)| path.exists()));
        }

        #[test]
        fn a_refused_rename_fails_at_once() {
            let dir = tempfile::tempdir().unwrap();
            let new = dir.path().join("new");
            fs::write(&new, b"new").unwrap();
            let sub = dir.path().join("sub");
            fs::create_dir(&sub).unwrap();
            let file = dir.path().join("file");
            fs::write(&file, b"old").unwrap();
            let mut permissions = fs::metadata(&file).unwrap().permissions();
            permissions.set_readonly(true);
            fs::set_permissions(&file, permissions).unwrap();

            let start = Instant::now();
            for to in [&sub, &file] {
                let e = rename(&new, to).unwrap_err();
                assert_eq!(e.raw_os_error(), Some(5), "{e:?}");
            }
            let time = start.elapsed();
            assert!(time < Duration::from_secs(1), "{time:?}");
        }
    }
}
