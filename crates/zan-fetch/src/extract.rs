//! Write the entries of a tar stream into a new directory.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::error::{Error, LimitKind};
use crate::rules::Checker;
use crate::tar::{Kind, Reader, TarError, TarErrorKind};

/// 1980-01-01T00:00:00Z, the earliest time that zan sets on a file.
pub const MIN_MTIME: u64 = 315_532_800;

/// The limits for one archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The maximum number of entries, including the top-level directory.
    pub max_entries: u64,
    /// The maximum size of one file in bytes.
    pub max_entry_size: u64,
    /// The maximum sum of all file sizes in bytes.
    pub max_unpacked_size: u64,
}

impl Limits {
    /// The size limit for one file when there is no catalogue data.
    pub const DEFAULT_ENTRY_SIZE: u64 = 4 << 30;

    /// Limits from catalogue data. The archive fails as soon as it has more
    /// entries or more bytes than the catalogue says.
    pub fn exact(entries: u64, unpacked_size: u64) -> Self {
        Self {
            max_entries: entries,
            max_entry_size: unpacked_size,
            max_unpacked_size: unpacked_size,
        }
    }

    /// Limits from the size of the compressed archive, when there is no
    /// catalogue data: 16 times the archive size, and at most 4 GiB for
    /// one file.
    pub fn for_archive(size: u64) -> Self {
        let unpacked = size.saturating_mul(16);
        Self {
            max_entries: (unpacked / 512).max(65_536),
            max_entry_size: unpacked.min(Self::DEFAULT_ENTRY_SIZE),
            max_unpacked_size: unpacked,
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_entries: 10_000_000,
            max_entry_size: Self::DEFAULT_ENTRY_SIZE,
            max_unpacked_size: 64 << 30,
        }
    }
}

/// The options for an extraction.
#[derive(Debug, Clone)]
pub struct ExtractOptions {
    /// The size and count limits.
    pub limits: Limits,
    /// Reject paths that are the same after case folding and NFC. The
    /// default is on for macOS and Windows.
    pub case_insensitive: bool,
    /// Make files read-only. The default is on.
    pub read_only: bool,
    /// The current time, used to clamp file times.
    pub now: SystemTime,
}

impl Default for ExtractOptions {
    fn default() -> Self {
        Self {
            limits: Limits::default(),
            case_insensitive: cfg!(any(windows, target_os = "macos")),
            read_only: true,
            now: SystemTime::now(),
        }
    }
}

/// What an extraction wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Summary {
    /// The top-level directory of the archive, which is not written.
    pub top: Option<String>,
    /// The number of entries in the archive, including the top-level directory.
    pub entries: u64,
    /// The number of regular files.
    pub files: u64,
    /// The number of directories, not counting the top-level directory.
    pub dirs: u64,
    /// The number of symlinks.
    pub symlinks: u64,
    /// The sum of all file sizes in bytes.
    pub unpacked_size: u64,
    /// The BLAKE3 of each regular file, by its path relative to `dest`
    /// with `/` separators. zan computes it while it writes the file, so a
    /// store can adopt the files without reading them again.
    pub blake3: Vec<(String, [u8; 32])>,
}

/// Extract a tar stream into `dest`.
///
/// `dest` must not exist, or it must be an empty directory. The first path
/// component of each entry is removed. Each entry is checked against the
/// rules in [`crate::rules`] before zan writes it. Symlinks are made after
/// all files, so that no file is ever written through a symlink.
///
/// On an error, `dest` can contain a part of the archive. The caller must
/// delete it. [`crate::unpack`] does this.
pub fn extract<R: Read>(input: R, dest: &Path, options: &ExtractOptions) -> Result<Summary, Error> {
    prepare(dest)?;
    extract_into(input, dest, options)
}

/// Make sure that `dest` is an empty directory.
pub(crate) fn prepare(dest: &Path) -> Result<(), Error> {
    match fs::create_dir(dest) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let mut entries = fs::read_dir(dest).map_err(io_error("read directory", dest))?;
            if entries.next().is_some() {
                Err(Error::DestNotEmpty(dest.to_path_buf()))
            } else {
                Ok(())
            }
        }
        Err(e) => Err(io_error("create directory", dest)(e)),
    }
}

pub(crate) fn extract_into<R: Read>(
    input: R,
    dest: &Path,
    options: &ExtractOptions,
) -> Result<Summary, Error> {
    let limits = options.limits;
    let (min_time, max_time) = time_bounds(options.now);
    let mut reader = Reader::new(input);
    let mut checker = Checker::new(options.case_insensitive);
    let mut summary = Summary::default();
    let mut dirs_made: HashSet<String> = HashSet::new();
    let mut buf = vec![0u8; 128 * 1024];

    while let Some(header) = reader.next_entry()? {
        summary.entries += 1;
        if summary.entries > limits.max_entries {
            return Err(Error::Limit {
                kind: LimitKind::Entries,
                limit: limits.max_entries,
                path: header.path,
            });
        }
        if header.size > limits.max_entry_size {
            return Err(Error::Limit {
                kind: LimitKind::EntrySize,
                limit: limits.max_entry_size,
                path: header.path,
            });
        }
        if summary.unpacked_size + header.size > limits.max_unpacked_size {
            return Err(Error::Limit {
                kind: LimitKind::UnpackedSize,
                limit: limits.max_unpacked_size,
                path: header.path,
            });
        }
        let Some(rel) = checker.check(&header)? else {
            continue;
        };
        let path = join(dest, &rel);
        match header.kind {
            Kind::Dir => {
                fs::create_dir_all(&path).map_err(io_error("create directory", &path))?;
                dirs_made.insert(rel);
                summary.dirs += 1;
            }
            Kind::File => {
                make_parent(dest, &rel, &mut dirs_made)?;
                let mtime = clamp_time(header.mtime, min_time, max_time);
                let mode = Mode {
                    exec: header.is_executable(),
                    read_only: options.read_only,
                };
                let offset = reader.offset();
                let digest = write_file(
                    &mut reader,
                    header.size,
                    &path,
                    &mut buf,
                    mtime,
                    mode,
                    offset,
                )?;
                summary.blake3.push((rel, digest));
                summary.files += 1;
                summary.unpacked_size += header.size;
            }
            Kind::Symlink => summary.symlinks += 1,
        }
    }

    checker.finish()?;
    for (rel, target) in checker.symlinks() {
        make_parent(dest, rel, &mut dirs_made)?;
        let path = join(dest, rel);
        symlink(target, &path).map_err(io_error("create symlink", &path))?;
    }
    summary.top = checker.top().map(str::to_owned);
    Ok(summary)
}

#[derive(Debug, Clone, Copy)]
struct Mode {
    #[cfg_attr(
        not(unix),
        expect(dead_code, reason = "Windows has no execute bit in the file mode")
    )]
    exec: bool,
    read_only: bool,
}

fn write_file<R: Read>(
    reader: &mut Reader<R>,
    size: u64,
    path: &Path,
    buf: &mut [u8],
    mtime: SystemTime,
    mode: Mode,
    offset: u64,
) -> Result<[u8; 32], Error> {
    let mut hasher = blake3::Hasher::new();
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(io_error("create file", path))?;
    let mut data = reader.data();
    let mut left = size;
    let mut started = 0u64;
    while left > 0 {
        let want = usize::try_from(left).map_or(buf.len(), |n| n.min(buf.len()));
        let n = match data.read(&mut buf[..want]) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                return Err(Error::Tar(TarError::new(offset, TarErrorKind::Truncated)));
            }
            Err(e) => return Err(Error::Read(e)),
        };
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n]).map_err(io_error("write", path))?;
        left -= n as u64;
        if let Mode2::Chunk(step) = start_mode() {
            let done = size - left;
            if done - started >= step {
                zan_fs::start_write(&file, started, done - started);
                started = done;
            }
        }
    }
    match start_mode() {
        Mode2::Off => {}
        Mode2::Min(min) if size < min => {}
        Mode2::Chunk(_) => zan_fs::start_write(&file, started, 0),
        Mode2::Min(_) => zan_fs::start_write(&file, 0, 0),
        Mode2::Later(min) if size < min => {}
        Mode2::Later(_) => zan_fs::start_write_later(&file),
    }
    file.set_modified(mtime)
        .map_err(io_error("set the time of", path))?;
    set_mode(&file, mode).map_err(io_error("set the permissions of", path))?;
    Ok(*hasher.finalize().as_bytes())
}

#[cfg(unix)]
fn set_mode(file: &File, mode: Mode) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let bits = match (mode.exec, mode.read_only) {
        (true, true) => 0o555,
        (false, true) => 0o444,
        (true, false) => 0o755,
        (false, false) => 0o644,
    };
    file.set_permissions(fs::Permissions::from_mode(bits))
}

#[cfg(not(unix))]
fn set_mode(file: &File, mode: Mode) -> io::Result<()> {
    let mut permissions = file.metadata()?.permissions();
    permissions.set_readonly(mode.read_only);
    file.set_permissions(permissions)
}

#[cfg(unix)]
fn symlink(target: &str, path: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, path)
}

#[cfg(windows)]
fn symlink(target: &str, path: &Path) -> io::Result<()> {
    let target = target.replace('/', "\\");
    let resolved = path.parent().map(|p| p.join(&target));
    if resolved.is_some_and(|p| p.is_dir()) {
        std::os::windows::fs::symlink_dir(&target, path)
    } else {
        std::os::windows::fs::symlink_file(&target, path)
    }
}

/// Make the parent directory of `rel`, and remember it.
fn make_parent(dest: &Path, rel: &str, dirs_made: &mut HashSet<String>) -> Result<(), Error> {
    let Some((parent, _)) = rel.rsplit_once('/') else {
        return Ok(());
    };
    if dirs_made.contains(parent) {
        return Ok(());
    }
    let path = join(dest, parent);
    fs::create_dir_all(&path).map_err(io_error("create directory", &path))?;
    dirs_made.insert(parent.to_owned());
    Ok(())
}

/// Join a relative path with `/` separators to `dest`.
fn join(dest: &Path, rel: &str) -> PathBuf {
    let mut path = dest.to_path_buf();
    path.extend(rel.split('/'));
    path
}

fn time_bounds(now: SystemTime) -> (SystemTime, SystemTime) {
    let min = UNIX_EPOCH + Duration::from_secs(MIN_MTIME);
    let max = now + Duration::from_hours(24);
    (min, max.max(min))
}

fn clamp_time(mtime: i64, min: SystemTime, max: SystemTime) -> SystemTime {
    let time = u64::try_from(mtime).map_or(min, |secs| UNIX_EPOCH + Duration::from_secs(secs));
    time.clamp(min, max)
}

fn io_error(op: &'static str, path: &Path) -> impl FnOnce(io::Error) -> Error {
    let path = path.to_path_buf();
    move |source| Error::Io { op, path, source }
}

// EXPERIMENT ONLY, not for merge: pick the form of `start_write` for an A/B.
#[derive(Clone, Copy)]
enum Mode2 {
    Off,
    Min(u64),
    Chunk(u64),
    Later(u64),
}

fn start_mode() -> Mode2 {
    static MODE: std::sync::OnceLock<Mode2> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("ZAN_START_WRITE").as_deref() {
        Ok("each") => Mode2::Min(0),
        Ok("big") => Mode2::Min(1 << 20),
        Ok("chunk") => Mode2::Chunk(8 << 20),
        Ok("later") => Mode2::Later(0),
        Ok("laterbig") => Mode2::Later(1 << 20),
        _ => Mode2::Off,
    })
}
