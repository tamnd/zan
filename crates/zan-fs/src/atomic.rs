//! Atomic writes: write to a temporary file in the same directory, sync it,
//! then rename it into place.
//!
//! A reader sees the old file or the new file, never a part of the new file.
//! If the process stops before the rename, the temporary file stays behind
//! with a name that starts with `.` and ends with `.tmp`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{Context, Result};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Writes `data` to `path` atomically, with default options.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let mut file = AtomicFile::create(path)?;
    file.write_all(data).at("write", file.temp_path())?;
    file.commit()
}

/// Options for an [`AtomicFile`].
#[derive(Debug, Clone)]
pub struct AtomicOptions {
    mode: Option<u32>,
    sync: bool,
    sync_dir: bool,
    staging: Option<PathBuf>,
}

impl Default for AtomicOptions {
    fn default() -> Self {
        Self {
            mode: None,
            sync: true,
            sync_dir: true,
            staging: None,
        }
    }
}

impl AtomicOptions {
    /// Makes new options: sync the file, sync the directory, keep the default mode.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the Unix permission bits of the file before the rename. On other
    /// platforms, a mode without a write bit makes the file read-only.
    #[must_use]
    pub fn mode(mut self, mode: u32) -> Self {
        self.mode = Some(mode);
        self
    }

    /// Syncs the file data before the rename. The default is `true`.
    #[must_use]
    pub fn sync(mut self, sync: bool) -> Self {
        self.sync = sync;
        self
    }

    /// Syncs the parent directory after the rename. The default is `true`.
    /// The store turns this off and syncs each directory once for a batch.
    #[must_use]
    pub fn sync_dir(mut self, sync_dir: bool) -> Self {
        self.sync_dir = sync_dir;
        self
    }

    /// Writes the temporary file in `dir` and not in the target directory.
    /// `dir` must be on the same file system as the target.
    #[must_use]
    pub fn staging(mut self, dir: impl Into<PathBuf>) -> Self {
        self.staging = Some(dir.into());
        self
    }

    /// Creates an [`AtomicFile`] for `path` with these options.
    pub fn create(&self, path: &Path) -> Result<AtomicFile> {
        AtomicFile::with_options(path, self.clone())
    }
}

/// A file that appears at its path only when [`AtomicFile::commit`] is called.
///
/// If the value is dropped before the commit, the temporary file is removed.
#[derive(Debug)]
pub struct AtomicFile {
    file: Option<File>,
    temp: PathBuf,
    target: PathBuf,
    options: AtomicOptions,
}

impl AtomicFile {
    /// Creates a temporary file next to `path`, with default options.
    pub fn create(path: &Path) -> Result<Self> {
        Self::with_options(path, AtomicOptions::default())
    }

    fn with_options(path: &Path, options: AtomicOptions) -> Result<Self> {
        let dir = match &options.staging {
            Some(dir) => dir.clone(),
            None => parent(path).to_path_buf(),
        };
        let name = path
            .file_name()
            .map_or_else(|| "file".into(), |name| name.to_string_lossy().into_owned());
        loop {
            let temp = dir.join(temp_name(&name));
            match OpenOptions::new().write(true).create_new(true).open(&temp) {
                Ok(file) => {
                    return Ok(Self {
                        file: Some(file),
                        temp,
                        target: path.to_path_buf(),
                        options,
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err).at("create", &temp),
            }
        }
    }

    /// The path of the temporary file.
    pub fn temp_path(&self) -> &Path {
        &self.temp
    }

    /// The path that the file gets at the commit.
    pub fn target(&self) -> &Path {
        &self.target
    }

    /// The open temporary file.
    pub fn file(&self) -> &File {
        self.file.as_ref().expect("the file is open until commit")
    }

    /// Syncs the file, sets its mode and renames it over the target.
    pub fn commit(mut self) -> Result<()> {
        let file = self.file.take().expect("the file is open until commit");
        if self.options.sync {
            file.sync_all().at("sync", &self.temp)?;
        }
        if let Some(mode) = self.options.mode {
            set_mode(&file, mode).at("set permissions of", &self.temp)?;
        }
        drop(file);
        fs::rename(&self.temp, &self.target).at("rename", &self.temp)?;
        self.temp = PathBuf::new();
        if self.options.sync_dir {
            sync_dir(parent(&self.target))?;
        }
        Ok(())
    }
}

impl Write for AtomicFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file
            .as_mut()
            .expect("the file is open until commit")
            .write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file
            .as_mut()
            .expect("the file is open until commit")
            .flush()
    }
}

impl Drop for AtomicFile {
    fn drop(&mut self) {
        drop(self.file.take());
        if !self.temp.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.temp);
        }
    }
}

/// Syncs a directory, so that a rename into it is durable. This does nothing
/// on Windows, where a directory cannot be opened for a sync.
pub fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)
            .and_then(|d| d.sync_all())
            .at("sync directory", dir)?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Write all data of the file system that has `path` to the disk.
///
/// One call is much faster than one `fsync` for each of many new files: a
/// toolchain has about 19,000 files, and their `fsync` calls take minutes
/// on a slow disk. Linux has `syncfs` for this. On other platforms the
/// function does nothing and returns `false`, and the caller must sync each
/// file.
pub fn sync_filesystem(path: &Path) -> Result<bool> {
    #[cfg(target_os = "linux")]
    {
        let dir = File::open(path).at("open", path)?;
        rustix::fs::syncfs(&dir)
            .map_err(std::io::Error::from)
            .at("sync the file system of", path)?;
        Ok(true)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        Ok(false)
    }
}

/// Ask the kernel to start to write the data of the file at `path` to the
/// disk, and do not wait for it.
///
/// A program that writes many files and then syncs the file system, as a
/// toolchain install does, otherwise waits for most of the data at the
/// sync: the kernel starts the write-back late. On Linux one background
/// thread calls `sync_file_range` with `SYNC_FILE_RANGE_WRITE` for each
/// file. That call can block when the queue of the disk is full, so the
/// caller does not make it. This is only a hint: it does not make the data
/// durable, and errors are ignored. On other platforms it does nothing.
///
/// The caller must close its own descriptor of the file first. zan opens
/// the file again read-only and gives that descriptor to the thread. While
/// a writable descriptor of a file is open, Linux refuses to run the file
/// ("Text file busy"), and the thread can be behind: a proxy that installs
/// a toolchain and then runs `lean` at once must not see that error. Up to
/// 256 descriptors wait for the thread. When the queue is full, or the
/// file does not open, zan drops the request.
pub fn start_write(path: &Path) {
    #[cfg(target_os = "linux")]
    {
        use std::sync::OnceLock;
        use std::sync::mpsc::{SyncSender, sync_channel};
        static QUEUE: OnceLock<Option<SyncSender<File>>> = OnceLock::new();
        let queue = QUEUE.get_or_init(|| {
            let (tx, rx) = sync_channel::<File>(256);
            std::thread::Builder::new()
                .name("zan-start-write".into())
                .spawn(move || {
                    for file in rx {
                        write_back(&file);
                    }
                })
                .ok()
                .map(|_| tx)
        });
        if let Some(queue) = queue
            && let Ok(file) = File::open(path)
        {
            let _ = queue.try_send(file);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = path;
}

/// Start the write-back of all of `file`.
#[cfg(target_os = "linux")]
fn write_back(file: &File) {
    use std::os::fd::AsRawFd;
    // SAFETY: `file` keeps the descriptor open for the whole call, and the
    // call reads no memory of this process.
    #[allow(unsafe_code, reason = "rustix has no sync_file_range")]
    unsafe {
        libc::sync_file_range(file.as_raw_fd(), 0, 0, libc::SYNC_FILE_RANGE_WRITE);
    }
}

/// Whether [`sync_filesystem`] reports a failed write-back. Linux does so
/// from 5.8. Before 5.8, `syncfs` returned 0 also when the kernel could not
/// write some data, and only an `fsync` of the file reported the error.
/// Other platforms have no `syncfs`, so the result is `false`.
pub fn syncfs_reports_errors() -> bool {
    linux_at_least((5, 8))
}

/// Whether an `fsync` reports a failed write-back of the file that happened
/// before the file was opened, if no other descriptor saw the error. Linux
/// does so from 4.17. A `syncfs` does not mark the error as seen, so an
/// `fsync` of each file after a [`sync_filesystem`] finds the errors that
/// `syncfs` before 5.8 does not report. The result is `false` off Linux.
pub fn fsync_reports_earlier_errors() -> bool {
    linux_at_least((4, 17))
}

/// Whether this is Linux, at least version `min`.
fn linux_at_least(min: (u32, u32)) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::sync::OnceLock;
        static RELEASE: OnceLock<String> = OnceLock::new();
        let release = RELEASE.get_or_init(|| {
            rustix::system::uname()
                .release()
                .to_string_lossy()
                .into_owned()
        });
        kernel_at_least(release, min)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = min;
        false
    }
}

/// Whether a Linux release such as `6.8.0-1017-azure` is at least `min`.
/// A release that zan cannot read counts as older.
#[cfg_attr(
    not(any(target_os = "linux", test)),
    expect(dead_code, reason = "only Linux has syncfs")
)]
fn kernel_at_least(release: &str, min: (u32, u32)) -> bool {
    let mut parts = release.split(|c: char| !c.is_ascii_digit());
    let major = parts.next().and_then(|p| p.parse::<u32>().ok());
    let minor = parts.next().and_then(|p| p.parse::<u32>().ok());
    match (major, minor) {
        (Some(major), Some(minor)) => (major, minor) >= min,
        _ => false,
    }
}

/// Returns `true` if `name` is the name of a temporary file from this module.
#[allow(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "zan writes the suffix in lower case"
)]
pub fn is_temp_name(name: &str) -> bool {
    name.starts_with('.') && name.ends_with(".tmp")
}

fn temp_name(name: &str) -> String {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!(".{name}.{}-{n}.tmp", std::process::id())
}

fn parent(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

#[cfg(unix)]
fn set_mode(file: &File, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(file: &File, mode: u32) -> io::Result<()> {
    let mut perms = file.metadata()?.permissions();
    perms.set_readonly(mode & 0o222 == 0);
    file.set_permissions(perms)
}

#[cfg(test)]
mod tests {
    use super::kernel_at_least;

    #[test]
    fn kernel_releases() {
        assert!(kernel_at_least("5.8.0", (5, 8)));
        assert!(kernel_at_least("6.8.0-1017-azure", (5, 8)));
        assert!(kernel_at_least("5.15.0-125-generic", (5, 8)));
        assert!(kernel_at_least("7.0.0-1024-azure", (5, 8)));
        assert!(!kernel_at_least("5.4.0-200-generic", (5, 8)));
        assert!(!kernel_at_least("4.18.0-553.el8_10.x86_64", (5, 8)));
        assert!(!kernel_at_least("", (5, 8)));
        assert!(!kernel_at_least("six", (5, 8)));
        assert!(kernel_at_least("4.18.0-553.el8_10.x86_64", (4, 17)));
        assert!(kernel_at_least("5.4.0-200-generic", (4, 17)));
        assert!(!kernel_at_least("4.15.0-213-generic", (4, 17)));
        assert!(!kernel_at_least("3.10.0-1160.el7.x86_64", (4, 17)));
    }
}
