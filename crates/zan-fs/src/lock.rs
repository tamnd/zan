//! Advisory file locks.
//!
//! A lock is a file that one process holds open with an OS lock (`flock` on
//! Unix, `LockFileEx` on Windows). The OS releases the lock when the process
//! stops, so a crash never leaves a stale lock. An exclusive holder writes its
//! process id into the file, so that a waiting process can say who holds it,
//! as elan does. A child process with a handle of [`LockFile::for_child`]
//! keeps the lock when the holder stops before it. zan never deletes a lock
//! file, because a delete can race with a new holder.

use std::ffi::OsStr;
use std::fmt;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::error::{Context, Error};

/// The default time to wait for a lock: 10 minutes. `ZAN_LOCK_TIMEOUT`
/// changes it.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_mins(10);

/// The environment variable that sets the time to wait for a lock.
pub const TIMEOUT_VAR: &str = "ZAN_LOCK_TIMEOUT";

/// The time to wait for a lock: the value of `ZAN_LOCK_TIMEOUT`, or
/// [`DEFAULT_TIMEOUT`] if the variable is not set or not valid.
/// [`LockOptions::exclusive`] and [`LockOptions::shared`] use it, so it
/// applies to all locks of zan that wait.
pub fn wait_time() -> Duration {
    std::env::var_os(TIMEOUT_VAR)
        .and_then(|value| parse_timeout(&value))
        .unwrap_or(DEFAULT_TIMEOUT)
}

/// Reads a value of `ZAN_LOCK_TIMEOUT`: a number of seconds, or a number
/// with `s`, `m` or `h`. `0` does not wait. The empty value and other text
/// give `None`.
///
/// ```
/// use std::ffi::OsStr;
/// use std::time::Duration;
/// use zan_fs::parse_timeout;
///
/// assert_eq!(parse_timeout(OsStr::new("90")), Some(Duration::from_secs(90)));
/// assert_eq!(parse_timeout(OsStr::new("30m")), Some(Duration::from_secs(1800)));
/// assert_eq!(parse_timeout(OsStr::new("soon")), None);
/// ```
pub fn parse_timeout(value: &OsStr) -> Option<Duration> {
    let value = value.to_str()?.trim();
    let (number, unit) = match value.find(|c: char| !c.is_ascii_digit()) {
        Some(at) => value.split_at(at),
        None => (value, "s"),
    };
    let seconds = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        _ => return None,
    };
    let number: u64 = number.parse().ok()?;
    number.checked_mul(seconds).map(Duration::from_secs)
}

const FIRST_POLL: Duration = Duration::from_millis(5);
const MAX_POLL: Duration = Duration::from_millis(200);

/// The kind of a lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockKind {
    /// Many holders at the same time. No exclusive holder.
    Shared,
    /// One holder only.
    Exclusive,
}

/// An error from [`LockFile`].
#[derive(Debug)]
pub enum LockError {
    /// The lock was not free before the timeout.
    Timeout {
        /// The lock file.
        path: PathBuf,
        /// The process id in the lock file, if it has one.
        holder: Option<u32>,
        /// The time that we waited.
        waited: Duration,
    },
    /// The lock was not free, and the caller did not want to wait.
    WouldBlock {
        /// The lock file.
        path: PathBuf,
        /// The process id in the lock file, if it has one.
        holder: Option<u32>,
    },
    /// An I/O error.
    Io(Error),
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout { path, holder, .. } | Self::WouldBlock { path, holder } => {
                write!(f, "the lock `{}` is held", path.display())?;
                if let Some(pid) = holder {
                    write!(f, " by process {pid}")?;
                }
                Ok(())
            }
            Self::Io(err) => err.fmt(f),
        }
    }
}

impl LockError {
    /// Whether the lock failed because the user cannot write the lock file
    /// or its directory.
    pub fn is_not_writable(&self) -> bool {
        matches!(self, Self::Io(e) if not_writable(e.io()))
    }
}

impl std::error::Error for LockError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<Error> for LockError {
    fn from(err: Error) -> Self {
        Self::Io(err)
    }
}

/// Options to take a lock.
#[derive(Debug, Clone, Copy)]
pub struct LockOptions {
    kind: LockKind,
    timeout: Option<Duration>,
}

impl LockOptions {
    /// An exclusive lock that waits up to [`wait_time`].
    pub fn exclusive() -> Self {
        Self {
            kind: LockKind::Exclusive,
            timeout: Some(wait_time()),
        }
    }

    /// A shared lock that waits up to [`wait_time`].
    pub fn shared() -> Self {
        Self {
            kind: LockKind::Shared,
            timeout: Some(wait_time()),
        }
    }

    /// Sets the time to wait. `None` waits with no limit. A zero duration does not wait.
    #[must_use]
    pub fn timeout(mut self, timeout: Option<Duration>) -> Self {
        self.timeout = timeout;
        self
    }

    /// Takes the lock. If the lock is held, this calls `on_wait` one time with
    /// the process id of the holder, then waits.
    pub fn lock(
        self,
        path: &Path,
        on_wait: impl FnOnce(Option<u32>),
    ) -> Result<LockFile, LockError> {
        LockFile::acquire(path, self, None, on_wait)
    }

    /// Takes the lock as [`lock`](Self::lock) does, but the wait ends when
    /// `stop` becomes true. Then the result is [`LockError::WouldBlock`],
    /// because the caller does not want to wait any more.
    pub fn lock_until(
        self,
        path: &Path,
        stop: &AtomicBool,
        on_wait: impl FnOnce(Option<u32>),
    ) -> Result<LockFile, LockError> {
        LockFile::acquire(path, self, Some(stop), on_wait)
    }

    /// Takes the lock if it is free now. It does not wait.
    pub fn try_lock(self, path: &Path) -> Result<LockFile, LockError> {
        LockFile::acquire(path, self.timeout(Some(Duration::ZERO)), None, |_| {})
    }
}

/// A held lock. The lock is released when this value is dropped.
#[derive(Debug)]
pub struct LockFile {
    file: File,
    path: PathBuf,
    kind: LockKind,
}

impl LockFile {
    fn acquire(
        path: &Path,
        options: LockOptions,
        stop: Option<&AtomicBool>,
        on_wait: impl FnOnce(Option<u32>),
    ) -> Result<Self, LockError> {
        let file = open(path, options.kind).at("open lock", path)?;
        let start = Instant::now();
        let mut on_wait = Some(on_wait);
        let mut poll = FIRST_POLL;
        loop {
            let attempt = match options.kind {
                LockKind::Exclusive => file.try_lock(),
                LockKind::Shared => file.try_lock_shared(),
            };
            match attempt {
                Ok(()) if child_has(path) => file.unlock().at("unlock", path)?,
                Ok(()) => break,
                Err(TryLockError::Error(err)) => return Err(Error::new("lock", path, err).into()),
                Err(TryLockError::WouldBlock) => {}
            }
            let waited = start.elapsed();
            // A caller that does not wait, or does not want to wait any
            // more, gets the error at once.
            let stopped = stop.is_some_and(|stop| stop.load(Ordering::Acquire));
            if stopped || options.timeout.is_some_and(|limit| limit.is_zero()) {
                return Err(LockError::WouldBlock {
                    path: path.to_path_buf(),
                    holder: read_holder(&file),
                });
            }
            if let Some(limit) = options.timeout
                && waited >= limit
            {
                return Err(LockError::Timeout {
                    path: path.to_path_buf(),
                    holder: read_holder(&file),
                    waited,
                });
            }
            if let Some(f) = on_wait.take() {
                f(read_holder(&file));
            }
            std::thread::sleep(poll);
            poll = (poll * 2).min(MAX_POLL);
        }
        let mut lock = Self {
            file,
            path: path.to_path_buf(),
            kind: options.kind,
        };
        if lock.kind == LockKind::Exclusive {
            lock.write_holder().at("write lock", path)?;
        }
        Ok(lock)
    }

    /// The path of the lock file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The kind of the lock.
    pub fn kind(&self) -> LockKind {
        self.kind
    }

    /// A handle for a child process that writes what the lock protects,
    /// for example as its standard input. A kill of this process does not
    /// stop the child. While the child has the handle, no other process
    /// gets the lock, so the child never writes next to a new holder.
    ///
    /// The child must not read or write the handle. Only an exclusive lock
    /// gives one.
    ///
    /// On Unix the child gets the lock itself. A drop of this value frees
    /// the lock at once, also if the child still runs. On Windows, the
    /// system frees a lock when its process stops, so there the handle
    /// does not let others delete the file, and [`LockOptions::lock`]
    /// looks for such a handle.
    pub fn for_child(&self) -> io::Result<File> {
        debug_assert_eq!(self.kind, LockKind::Exclusive);
        #[cfg(not(windows))]
        {
            self.file.try_clone()
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;

            const FILE_SHARE_READ: u32 = 1;
            const FILE_SHARE_WRITE: u32 = 2;
            OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .open(&self.path)
        }
    }

    /// Let the program that replaces this process (`exec`) keep the lock.
    /// This value must live until then. The system frees the lock when the
    /// program stops, and also each child that the program leaves behind.
    #[cfg(unix)]
    pub fn keep_over_exec(&self) -> io::Result<()> {
        use std::os::fd::AsRawFd as _;

        let fd = self.file.as_raw_fd();
        #[allow(unsafe_code, reason = "std has no way to change this flag")]
        // SAFETY: `fd` is open while `self` lives, and `F_GETFD` and
        // `F_SETFD` only read and write the flags of this descriptor.
        let done = unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            flags != -1 && libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) != -1
        };
        if done {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn write_holder(&mut self) -> io::Result<()> {
        self.file.set_len(0)?;
        self.file.seek(SeekFrom::Start(0))?;
        writeln!(self.file, "{}", std::process::id())
    }
}

impl Drop for LockFile {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Opens the lock file, and makes it if it is missing.
///
/// A shared holder writes nothing into the file. So when the user cannot
/// write it, for example in the store of another user or on a read-only
/// file system, a shared lock opens the file only to read. The OS lock is
/// on the file and not on the handle, so an exclusive holder of the same
/// file still waits for it. If the file is missing too, there is nothing
/// to lock, and this gives the first error.
fn open(path: &Path, kind: LockKind) -> io::Result<File> {
    let opened = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path);
    match opened {
        Err(e) if kind == LockKind::Shared && not_writable(&e) => File::open(path).map_err(|_| e),
        opened => opened,
    }
}

/// Whether the error says that the user cannot write the file.
fn not_writable(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
    )
}

/// Whether a child of an earlier holder still has a handle of
/// [`LockFile::for_child`]. The caller has the OS lock.
///
/// Windows opens a file for a delete only if each open handle lets others
/// delete it. All other handles of zan do. This deletes nothing.
#[cfg(windows)]
fn child_has(path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;

    const DELETE: u32 = 0x0001_0000;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    OpenOptions::new()
        .access_mode(DELETE)
        .open(path)
        .is_err_and(|e| e.raw_os_error() == Some(ERROR_SHARING_VIOLATION))
}

/// On Unix, the child of an earlier holder has the OS lock itself.
#[cfg(not(windows))]
fn child_has(_: &Path) -> bool {
    false
}

/// Reads the process id from a lock file. This works without the lock: the
/// holder writes the id after it takes the lock.
pub fn holder(path: &Path) -> Option<u32> {
    File::open(path).ok().as_ref().and_then(read_holder)
}

fn read_holder(file: &File) -> Option<u32> {
    let mut text = String::new();
    let mut reader = file;
    reader.seek(SeekFrom::Start(0)).ok()?;
    reader.take(32).read_to_string(&mut text).ok()?;
    text.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeouts() {
        let parse = |value: &str| parse_timeout(OsStr::new(value));
        assert_eq!(parse("90"), Some(Duration::from_secs(90)));
        assert_eq!(parse(" 90s "), Some(Duration::from_secs(90)));
        assert_eq!(parse("10m"), Some(Duration::from_mins(10)));
        assert_eq!(parse("2h"), Some(Duration::from_hours(2)));
        assert_eq!(parse("0"), Some(Duration::ZERO));
        for bad in ["", "m", "1.5m", "-1", "5 m", "10d", "ten"] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }
}
