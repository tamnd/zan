//! Hash and write the files of an archive on a few threads.
//!
//! One thread reads the archive and calls [`Writers::write`] for each file.
//! The data goes to the writers in buffers. Their number is fixed, so a
//! slow disk holds back the reader and not the memory of the machine.

use std::fs::File;
use std::io::{self, Write};
use std::num::NonZero;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, Scope, ScopedJoinHandle};
use std::time::SystemTime;

use crate::error::Error;
use crate::extract::io_error;

/// The largest number of threads that write files. The threads that read
/// and decode need two cores.
const MAX_WRITERS: usize = 2;

/// The size of one buffer in bytes.
const BUFFER: usize = 256 * 1024;

/// The number of buffers. Together they have 32 MiB.
const BUFFERS: usize = 128;

/// The execute bit and the write bit of a file.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Mode {
    #[cfg_attr(
        not(unix),
        expect(dead_code, reason = "Windows has no execute bit in the file mode")
    )]
    pub(crate) exec: bool,
    pub(crate) read_only: bool,
}

/// A file to write.
#[derive(Debug)]
pub(crate) struct Task {
    pub(crate) path: PathBuf,
    pub(crate) mtime: SystemTime,
    pub(crate) mode: Mode,
}

/// A part of a file: a buffer and the number of its bytes that count.
type Part = (Vec<u8>, usize);

/// A file for a writer, with its place in the archive.
struct Job {
    index: usize,
    task: Task,
    parts: Receiver<Part>,
}

/// What one writer returns: the digests of its files, and its first error.
/// Each has the place of the file in the archive.
type Written = (Vec<(usize, [u8; 32])>, Option<(usize, Error)>);

/// The threads that write files.
pub(crate) struct Writers<'scope> {
    jobs: Sender<Job>,
    free: Receiver<Vec<u8>>,
    /// Buffers that no thread used yet.
    unused: usize,
    failed: Arc<AtomicBool>,
    threads: Vec<ScopedJoinHandle<'scope, Written>>,
    files: usize,
}

impl<'scope> Writers<'scope> {
    /// Start the threads. With `start_write`, each file goes to
    /// [`zan_fs::start_write`] when it is complete.
    pub(crate) fn start(scope: &'scope Scope<'scope, '_>, start_write: bool) -> Self {
        Self::start_with(scope, move |task, parts, give_back| {
            let digest = write_file(task, parts, give_back)?;
            // `write_file` closed its writable descriptor, so the file can
            // run at once (see `zan_fs::start_write`).
            if start_write {
                zan_fs::start_write(&task.path);
            }
            Ok(digest)
        })
    }

    /// Start the threads with `write` as the function that writes a file.
    fn start_with(scope: &'scope Scope<'scope, '_>, write: impl WriteFile + 'scope) -> Self {
        let (jobs, next) = channel::<Job>();
        let (give_back, free) = channel();
        let next = Arc::new(Mutex::new(next));
        let failed = Arc::new(AtomicBool::new(false));
        let count = thread::available_parallelism()
            .map_or(1, NonZero::get)
            .clamp(1, MAX_WRITERS);
        let threads = (0..count)
            .map(|_| {
                let (next, give_back) = (Arc::clone(&next), give_back.clone());
                let failed = Arc::clone(&failed);
                let write = write.clone();
                scope.spawn(move || run(&next, &give_back, &failed, &write))
            })
            .collect();
        Self {
            jobs,
            free,
            unused: BUFFERS,
            failed,
            threads,
            files: 0,
        }
    }

    /// Give a file of `size` bytes to the writers. `fill` reads the next
    /// bytes of the file into a buffer. The result is `false` if a writer
    /// failed, and then the caller stops. [`Writers::finish`] has the error.
    pub(crate) fn write(
        &mut self,
        task: Task,
        size: u64,
        fill: &mut dyn FnMut(&mut [u8]) -> Result<(), Error>,
    ) -> Result<bool, Error> {
        let (parts, receiver) = channel();
        let mut job = Some(Job {
            index: self.files,
            task,
            parts: receiver,
        });
        self.files += 1;
        let mut left = size;
        while left > 0 {
            if self.failed.load(Ordering::Relaxed) {
                return Ok(false);
            }
            let Some(mut buffer) = self.buffer() else {
                return Ok(false);
            };
            let len = usize::try_from(left).map_or(BUFFER, |n| n.min(BUFFER));
            fill(&mut buffer[..len])?;
            left -= len as u64;
            // A writer that failed still takes all parts of its file, so an
            // error here is a panic of the writer.
            if parts.send((buffer, len)).is_err() {
                return Ok(false);
            }
            if let Some(job) = job.take() {
                let _ = self.jobs.send(job);
            }
        }
        if let Some(job) = job {
            let _ = self.jobs.send(job);
        }
        Ok(true)
    }

    /// A buffer that no writer uses. This waits for a writer if all buffers
    /// have data. A writer waits only for the file that the caller sends
    /// now, and it gives back each buffer, so one becomes free. The result
    /// is `None` after a panic of a writer.
    fn buffer(&mut self) -> Option<Vec<u8>> {
        let buffer = match self.free.try_recv() {
            Ok(buffer) => buffer,
            Err(_) if self.unused > 0 => {
                self.unused -= 1;
                vec![0; BUFFER]
            }
            Err(_) => self.free.recv().ok()?,
        };
        (!buffer.is_empty()).then_some(buffer)
    }

    /// Wait for the writers. The result has the BLAKE3 of each file in the
    /// order of the calls of [`Writers::write`]. If some files failed, the
    /// error is the one of the first of them.
    pub(crate) fn finish(self) -> Result<Vec<[u8; 32]>, Error> {
        drop(self.jobs);
        let mut digests = Vec::with_capacity(self.files);
        let mut first: Option<(usize, Error)> = None;
        for thread in self.threads {
            let (done, error) = thread.join().expect("a writer does not panic");
            digests.extend(done);
            if let Some((index, error)) = error
                && first.as_ref().is_none_or(|(i, _)| index < *i)
            {
                first = Some((index, error));
            }
        }
        if let Some((_, error)) = first {
            return Err(error);
        }
        digests.sort_unstable_by_key(|(index, _)| *index);
        Ok(digests.into_iter().map(|(_, digest)| digest).collect())
    }
}

/// Write a file from its parts, give back the buffers, and return the
/// BLAKE3 of the file.
trait WriteFile:
    Fn(&Task, &Receiver<Part>, &Sender<Vec<u8>>) -> Result<[u8; 32], Error> + Clone + Send
{
}

impl<F> WriteFile for F where
    F: Fn(&Task, &Receiver<Part>, &Sender<Vec<u8>>) -> Result<[u8; 32], Error> + Clone + Send
{
}

/// Stops the reader when a writer panics. The buffers of that writer are
/// lost, so the reader could wait for them without an end. An empty buffer
/// wakes it up.
struct StopOnPanic<'a> {
    give_back: &'a Sender<Vec<u8>>,
    failed: &'a AtomicBool,
}

impl Drop for StopOnPanic<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.failed.store(true, Ordering::Relaxed);
            let _ = self.give_back.send(Vec::new());
        }
    }
}

/// Write files until there are no more. After an error of any writer, take
/// the parts and drop them, so that the reader never waits for a buffer.
fn run(
    next: &Mutex<Receiver<Job>>,
    give_back: &Sender<Vec<u8>>,
    failed: &AtomicBool,
    write: &impl WriteFile,
) -> Written {
    let _stop = StopOnPanic { give_back, failed };
    let mut done = Vec::new();
    let mut error = None;
    loop {
        let job = next.lock().unwrap_or_else(PoisonError::into_inner).recv();
        let Ok(job) = job else { break };
        if !failed.load(Ordering::Relaxed) {
            match write(&job.task, &job.parts, give_back) {
                Ok(digest) => done.push((job.index, digest)),
                Err(e) => {
                    failed.store(true, Ordering::Relaxed);
                    error = Some((job.index, e));
                }
            }
        }
        for (buffer, _) in job.parts {
            let _ = give_back.send(buffer);
        }
    }
    (done, error)
}

fn write_file(
    task: &Task,
    parts: &Receiver<Part>,
    give_back: &Sender<Vec<u8>>,
) -> Result<[u8; 32], Error> {
    let path = task.path.as_path();
    let mut hasher = blake3::Hasher::new();
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(io_error("create file", path))?;
    for (buffer, len) in parts {
        hasher.update(&buffer[..len]);
        let written = file.write_all(&buffer[..len]);
        let _ = give_back.send(buffer);
        written.map_err(io_error("write", path))?;
    }
    file.set_modified(task.mtime)
        .map_err(io_error("set the time of", path))?;
    set_mode(&file, task.mode).map_err(io_error("set the permissions of", path))?;
    Ok(*hasher.finalize().as_bytes())
}

#[cfg(unix)]
fn set_mode(file: &File, mode: Mode) -> io::Result<()> {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    let bits = match (mode.exec, mode.read_only) {
        (true, true) => 0o555,
        (false, true) => 0o444,
        (true, false) => 0o755,
        (false, false) => 0o644,
    };
    file.set_permissions(Permissions::from_mode(bits))
}

#[cfg(not(unix))]
fn set_mode(file: &File, mode: Mode) -> io::Result<()> {
    let mut permissions = file.metadata()?.permissions();
    permissions.set_readonly(mode.read_only);
    file.set_permissions(permissions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::path::Path;

    /// Give 40 files of `size` bytes to writers that use `write`. The first
    /// value is the number of files that the reader gave before it stopped.
    fn write_all(size: u64, write: impl WriteFile) -> (usize, Result<Vec<[u8; 32]>, Error>) {
        thread::scope(|scope| {
            let mut writers = Writers::start_with(scope, write);
            let mut given = 0;
            for i in 0..40 {
                let task = Task {
                    path: PathBuf::from(format!("f{i}")),
                    mtime: SystemTime::UNIX_EPOCH,
                    mode: Mode {
                        exec: false,
                        read_only: true,
                    },
                };
                let go_on = writers.write(task, size, &mut |buf| {
                    buf.fill(1);
                    Ok(())
                });
                if !go_on.unwrap() {
                    break;
                }
                given += 1;
            }
            (given, writers.finish())
        })
    }

    /// More data in one file than all buffers have.
    const LARGE: u64 = (BUFFER * (BUFFERS + 10)) as u64;

    /// The disk is full in the middle of the file `f3`.
    #[test]
    fn a_full_disk_stops_the_reader() {
        let (given, result) = write_all(LARGE, |task, parts, give_back| {
            for (i, (buffer, _)) in parts.iter().enumerate() {
                let _ = give_back.send(buffer);
                if i == 5 && task.path == Path::new("f3") {
                    let full = io::Error::from(io::ErrorKind::StorageFull);
                    return Err(io_error("write", &task.path)(full));
                }
            }
            Ok([0; 32])
        });
        // The reader can finish `f3` and give a few files after it.
        assert!((3..40).contains(&given), "{given}");
        match result.unwrap_err() {
            Error::Io { op, path, source } => {
                assert_eq!((op, path), ("write", PathBuf::from("f3")));
                assert_eq!(source.kind(), io::ErrorKind::StorageFull);
            }
            e => panic!("{e:?}"),
        }
    }

    /// A panic of a writer that has all buffers ends the reader and the
    /// other writers, and it comes out of the scope.
    #[test]
    fn a_panic_of_a_writer_ends_all_threads() {
        for size in [10, LARGE] {
            let panic = catch_unwind(AssertUnwindSafe(|| {
                write_all(size, |task, parts, give_back| {
                    if task.path == Path::new("f3") {
                        // Now the reader waits for a buffer.
                        thread::sleep(std::time::Duration::from_millis(100));
                        panic!("a test panic");
                    }
                    for (buffer, _) in parts {
                        let _ = give_back.send(buffer);
                    }
                    Ok([0; 32])
                })
            }));
            assert!(panic.is_err());
        }
    }
}
