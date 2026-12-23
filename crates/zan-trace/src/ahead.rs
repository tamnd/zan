//! Read-ahead for `trace_workspace`.
//!
//! The evaluation goes in the order of the imports and reads one file at
//! a time, so on a cold disk each read waits for the device. While the
//! evaluation runs, a few threads read the same files ahead of it, in the
//! same order, so that the kernel has them in its page cache when the
//! evaluation reads them.
//!
//! The threads keep nothing. The evaluation reads each file itself, so it
//! sees the disk as it is at that moment, and a read that fails here only
//! means that one file is not read ahead. The threads end before [`ahead`]
//! returns. When the first modules are all fast to read, the page cache
//! has the files already, and the threads end early, so that they do not
//! take the cores of the evaluation.
//!
//! The graph reads the sources of one level of imports at a time with
//! [`map`].

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// The count of threads that read ahead. They wait for the device most of
/// the time, so there can be more of them than cores.
const THREADS: usize = 16;

/// The count of first modules that tell if the page cache has the files.
const SAMPLE: usize = 64;

/// The most modules of the sample that may be slow when the page cache
/// has the files. A thread can lose its core in the middle of a module,
/// so one slow module does not mean a cold disk.
const SLOW_IN_WARM: usize = SAMPLE / 4;

/// A module whose files take less time than this is in the page cache.
const FAST: Duration = Duration::from_micros(250);

/// [`map`] gives each thread at least this many paths.
const MIN_PER_THREAD: usize = 16;

/// The files of one module that the evaluation reads, and the paths that
/// it looks for.
#[derive(Debug, Default, Clone)]
pub(crate) struct Files {
    /// The files that the evaluation reads.
    pub(crate) reads: Vec<PathBuf>,
    /// The paths that the evaluation looks for.
    pub(crate) stats: Vec<PathBuf>,
}

/// How far the evaluation and the threads are.
#[derive(Debug, Default)]
pub(crate) struct Progress {
    /// The first module that the evaluation has not started.
    at: AtomicUsize,
    /// The next module for a thread.
    next: AtomicUsize,
    /// The count of modules of the sample that are done or skipped.
    sampled: AtomicUsize,
    /// The count of modules of the sample that were slow to read.
    slow: AtomicUsize,
    /// The threads must end.
    stop: AtomicBool,
}

impl Progress {
    /// The evaluation starts the module `i`, so the threads skip it and
    /// the modules before it.
    pub(crate) fn start(&self, i: usize) {
        self.at.fetch_max(i + 1, Ordering::Relaxed);
    }

    /// Count `n` modules of the sample, `slow` of them slow. When the
    /// sample is full and few were slow, the page cache has the files, so
    /// the threads end.
    fn sample(&self, n: usize, slow: usize) {
        if n == 0 {
            return;
        }
        // A thread counts its slow module before the module itself, so
        // the thread that fills the sample sees all the slow ones.
        self.slow.fetch_add(slow, Ordering::SeqCst);
        let before = self.sampled.fetch_add(n, Ordering::SeqCst);
        if before < SAMPLE
            && before + n >= SAMPLE
            && self.slow.load(Ordering::SeqCst) <= SLOW_IN_WARM
        {
            self.stop.store(true, Ordering::Relaxed);
        }
    }
}

/// Sets the stop flag when it is dropped, also in a panic.
struct Stop<'a>(&'a AtomicBool);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Run `work` while threads read the files of the modules `0..count`
/// ahead of it, in that order. `job` gives the files of a module. `work`
/// tells the threads with [`Progress::start`] which module it evaluates.
/// If the system cannot make a thread, fewer threads read ahead. The
/// threads end before this returns.
pub(crate) fn ahead<R>(
    count: usize,
    job: impl Fn(usize) -> Files + Sync,
    work: impl FnOnce(&Progress) -> R,
) -> R {
    let progress = Progress::default();
    std::thread::scope(|scope| {
        for _ in 0..THREADS.min(count) {
            // With fewer threads, or none, the check works the same.
            let thread = std::thread::Builder::new()
                .spawn_scoped(scope, || read_ahead(count, &job, &progress));
            if thread.is_err() {
                break;
            }
        }
        let _stop = Stop(&progress.stop);
        work(&progress)
    })
}

/// One thread: read the files of the next module that the evaluation has
/// not started, until the modules end or the threads must stop.
fn read_ahead(count: usize, job: &(impl Fn(usize) -> Files + Sync), progress: &Progress) {
    let mut buf = vec![0; 1 << 16];
    while !progress.stop.load(Ordering::Relaxed) {
        // Skip the modules that the evaluation has started. Those of the
        // sample count as fast: the evaluation was there first.
        let at = progress.at.load(Ordering::Relaxed);
        let before = progress.next.fetch_max(at, Ordering::Relaxed);
        progress.sample(at.min(SAMPLE).saturating_sub(before), 0);
        let i = progress.next.fetch_add(1, Ordering::Relaxed);
        if i >= count {
            return;
        }
        let files = job(i);
        let start = Instant::now();
        for path in &files.reads {
            // The evaluation reads the file itself and reports the error.
            let _ = read(path, &mut buf);
        }
        for path in &files.stats {
            let _ = path.exists();
        }
        if i < SAMPLE {
            progress.sample(1, usize::from(start.elapsed() >= FAST));
        }
    }
}

/// `f` of each path, in the order of the paths, with up to [`THREADS`]
/// threads, this one included. With few paths, or if the system cannot
/// make a thread, this thread does them all.
pub(crate) fn map<T: Send>(paths: &[PathBuf], f: impl Fn(&Path) -> T + Sync) -> Vec<T> {
    map_each(paths, |path| f(path))
}

/// `f` of each item, in the order of the items, as [`map`] does it.
pub(crate) fn map_each<I: Sync, T: Send>(paths: &[I], f: impl Fn(&I) -> T + Sync) -> Vec<T> {
    let threads = THREADS.min(paths.len().div_ceil(MIN_PER_THREAD));
    if threads <= 1 {
        return paths.iter().map(&f).collect();
    }
    let next = AtomicUsize::new(0);
    let work = || {
        let mut mine = Vec::new();
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(path) = paths.get(i) else {
                return mine;
            };
            mine.push((i, f(path)));
        }
    };
    let parts: Vec<Vec<(usize, T)>> = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 1..threads {
            match std::thread::Builder::new().spawn_scoped(scope, work) {
                Ok(handle) => handles.push(handle),
                Err(_) => break,
            }
        }
        // This thread works too, so all the paths are done even if the
        // system cannot make a thread.
        let mut parts = vec![work()];
        for handle in handles {
            parts.push(
                handle
                    .join()
                    .unwrap_or_else(|e| std::panic::resume_unwind(e)),
            );
        }
        parts
    });
    let mut out: Vec<Option<T>> = (0..paths.len()).map(|_| None).collect();
    for (i, value) in parts.into_iter().flatten() {
        out[i] = Some(value);
    }
    out.into_iter().flatten().collect()
}

/// Read a file into `buf` and drop the bytes. The file is closed at once.
fn read(path: &Path, buf: &mut [u8]) -> io::Result<()> {
    let mut file = open(path)?;
    while file.read(buf)? > 0 {}
    Ok(())
}

/// Open a file to read, so that other processes can still write, rename
/// and delete it.
#[cfg(windows)]
fn open(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    const FILE_SHARE_WRITE: u32 = 2;
    const FILE_SHARE_DELETE: u32 = 4;
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(path)
}

/// Open a file to read.
#[cfg(not(windows))]
fn open(path: &Path) -> io::Result<File> {
    File::open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_work_runs_once_and_the_threads_end() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let mut jobs = Vec::new();
        for i in 0..200_usize {
            let path = dir.path().join(format!("f{i}"));
            // Some files are not there: the threads go on.
            if !i.is_multiple_of(3) {
                std::fs::write(&path, format!("{i}")).unwrap_or_else(|e| panic!("{e}"));
            }
            jobs.push(Files {
                reads: vec![path.clone(), dir.path().to_path_buf()],
                stats: vec![path],
            });
        }
        let mut seen = Vec::new();
        let n = ahead(
            jobs.len(),
            |i| jobs[i].clone(),
            |progress| {
                for (i, job) in jobs.iter().enumerate() {
                    progress.start(i);
                    seen.push(std::fs::read(&job.reads[0]).is_ok());
                }
                seen.len()
            },
        );
        assert_eq!(n, 200);
        let want: Vec<bool> = (0..200_usize).map(|i| !i.is_multiple_of(3)).collect();
        assert_eq!(seen, want);
        assert_eq!(ahead(0, |_| Files::default(), |_| 7), 7);
    }

    #[test]
    fn a_full_sample_with_few_slow_modules_stops_the_threads() {
        let progress = Progress::default();
        progress.sample(SAMPLE - SLOW_IN_WARM, 0);
        assert!(!progress.stop.load(Ordering::Relaxed));
        progress.sample(SLOW_IN_WARM, SLOW_IN_WARM);
        assert!(progress.stop.load(Ordering::Relaxed));
        let cold = Progress::default();
        cold.sample(SAMPLE - 1, SLOW_IN_WARM);
        cold.sample(1, 1);
        assert!(!cold.stop.load(Ordering::Relaxed));
        // More modules after the sample change nothing.
        cold.sample(5, 0);
        assert!(!cold.stop.load(Ordering::Relaxed));
    }

    #[test]
    fn a_read_ahead_reads_the_whole_file_or_fails() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("big");
        std::fs::write(&path, vec![7_u8; 200_000]).unwrap_or_else(|e| panic!("{e}"));
        let mut buf = vec![0; 1 << 16];
        assert!(read(&path, &mut buf).is_ok());
        assert_eq!(buf[0], 7);
        // The file is closed again, so it can be written at once.
        std::fs::write(&path, b"new").unwrap_or_else(|e| panic!("{e}"));
        assert!(read(&dir.path().join("none"), &mut buf).is_err());
    }

    #[test]
    fn map_keeps_the_order_of_the_paths() {
        let paths: Vec<PathBuf> = (0..500_usize)
            .map(|i| PathBuf::from(i.to_string()))
            .collect();
        let want: Vec<String> = (0..500_usize).map(|i| i.to_string()).collect();
        let got = map(&paths, |p| p.to_string_lossy().into_owned());
        assert_eq!(got, want);
        assert_eq!(
            map(&paths[..3], |p| p.to_string_lossy().into_owned()),
            want[..3].to_vec()
        );
    }
}
