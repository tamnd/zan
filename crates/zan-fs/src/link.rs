//! Link modes: put a file from the store at a project path.
//!
//! zan tries three modes in this order: `clone` (copy-on-write, data blocks
//! are shared), `hardlink` (the inode is shared) and `copy` (full data). A
//! [`Linker`] probes with the first file. The first mode that works is the
//! committed mode for all later files. After the commit, a `clone` that fails
//! for one file falls back to a copy of that file, because some file systems
//! refuse to clone some files. A failure in `hardlink` or `copy` mode after the
//! commit is a real error.

use std::fmt;
use std::fs;
use std::io;
use std::path::Path;
use std::str::FromStr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use crate::error::{Context, Result};

/// A way to put a store file at a project path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LinkMode {
    /// A copy-on-write clone: `FICLONE` on Linux, `clonefile` on macOS and
    /// block cloning on Windows.
    Clone,
    /// A hard link to the same inode.
    Hardlink,
    /// A full copy of the data.
    Copy,
}

impl LinkMode {
    /// All modes, in the order that the probe tries them.
    pub const ALL: [Self; 3] = [Self::Clone, Self::Hardlink, Self::Copy];

    /// The name of the mode, as in the `link-mode` setting.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Clone => "clone",
            Self::Hardlink => "hardlink",
            Self::Copy => "copy",
        }
    }

    /// Puts `src` at `dst` with this mode only. `dst` must not exist.
    pub fn link(self, src: &Path, dst: &Path) -> Result<()> {
        match self {
            Self::Clone => clone_new(src, dst).at("clone", src),
            Self::Hardlink => hard_link(src, dst).at("hard link", src),
            Self::Copy => copy_new(src, dst),
        }
    }

    fn from_u8(n: u8) -> Option<Self> {
        match n {
            1 => Some(Self::Clone),
            2 => Some(Self::Hardlink),
            3 => Some(Self::Copy),
            _ => None,
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            Self::Clone => 1,
            Self::Hardlink => 2,
            Self::Copy => 3,
        }
    }
}

impl fmt::Display for LinkMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The error for an unknown link mode name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownLinkMode(pub String);

impl fmt::Display for UnknownLinkMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unknown link mode `{}` (expected clone, hardlink or copy)",
            self.0
        )
    }
}

impl std::error::Error for UnknownLinkMode {}

impl FromStr for LinkMode {
    type Err = UnknownLinkMode;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "clone" => Ok(Self::Clone),
            "hardlink" => Ok(Self::Hardlink),
            "copy" => Ok(Self::Copy),
            other => Err(UnknownLinkMode(other.to_owned())),
        }
    }
}

/// Puts files at project paths with one committed link mode.
///
/// A `Linker` is for one operation, for example one `zan sync`. It is `Sync`,
/// so many threads can link files at the same time. Only one thread probes.
#[derive(Debug)]
pub struct Linker {
    first: LinkMode,
    committed: AtomicU8,
    probe: Mutex<()>,
    clone_fell_back: AtomicBool,
}

impl Linker {
    /// Makes a linker that starts the probe at `first`. Use
    /// [`LinkMode::Clone`] to try all modes. Use [`LinkMode::Copy`] to always copy.
    pub fn new(first: LinkMode) -> Self {
        Self {
            first,
            committed: AtomicU8::new(0),
            probe: Mutex::new(()),
            clone_fell_back: AtomicBool::new(false),
        }
    }

    /// The committed mode, or `None` before the first link.
    pub fn committed(&self) -> Option<LinkMode> {
        LinkMode::from_u8(self.committed.load(Ordering::Acquire))
    }

    /// The first mode and the committed mode, if the probe had to use a
    /// worse mode than the first. The caller prints one warning for this.
    pub fn downgraded(&self) -> Option<(LinkMode, LinkMode)> {
        self.committed()
            .filter(|&mode| mode != self.first)
            .map(|mode| (self.first, mode))
    }

    /// Returns `true` if one or more files were copied because a clone failed
    /// after the commit.
    pub fn clone_fell_back(&self) -> bool {
        self.clone_fell_back.load(Ordering::Relaxed)
    }

    /// Puts `src` at `dst`. `dst` must not exist. Returns the mode that was used.
    pub fn link(&self, src: &Path, dst: &Path) -> Result<LinkMode> {
        if let Some(mode) = self.committed() {
            return self.link_committed(mode, src, dst);
        }
        let _guard = self
            .probe
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(mode) = self.committed() {
            return self.link_committed(mode, src, dst);
        }
        let mode = link_or_copy(self.first, src, dst)?;
        self.committed.store(mode.to_u8(), Ordering::Release);
        Ok(mode)
    }

    fn link_committed(&self, mode: LinkMode, src: &Path, dst: &Path) -> Result<LinkMode> {
        match mode.link(src, dst) {
            Ok(()) => Ok(mode),
            Err(err) if mode == LinkMode::Clone && !is_caller_error(err.kind()) => {
                copy_new(src, dst)?;
                self.clone_fell_back.store(true, Ordering::Relaxed);
                Ok(LinkMode::Copy)
            }
            Err(err) => Err(err),
        }
    }
}

/// Puts `src` at `dst` with `first` or, if that fails, with the next mode
/// in [`LinkMode::ALL`]. `dst` must not exist. Returns the mode that was
/// used.
///
/// Each error that another mode can solve moves on to the next mode, for
/// example `EXDEV` between two file systems, `EPERM` on a file system with
/// no hard links, `EMLINK` when the file has too many links (1,024 on
/// NTFS), or a network drive that refuses links. A missing `src` or an
/// existing `dst` stops at once. With [`LinkMode::Copy`] last, only an
/// error of the copy is an error.
pub fn link_or_copy(first: LinkMode, src: &Path, dst: &Path) -> Result<LinkMode> {
    let mut last = None;
    for mode in LinkMode::ALL.into_iter().filter(|&m| m >= first) {
        match mode.link(src, dst) {
            Ok(()) => return Ok(mode),
            Err(err) if is_caller_error(err.kind()) => return Err(err),
            Err(err) => last = Some(err),
        }
    }
    Err(last.expect("the loop tries one or more modes"))
}

/// Puts `src` at `dst` as a clone, or as a copy if the file system refuses
/// the clone. `dst` must not exist. Returns the mode that was used.
///
/// This never makes a hard link, so `dst` is a separate inode with one
/// name. zan uses it on macOS for the files that dyld loads (see
/// [`crate::loaded_by_dyld`]).
pub fn clone_or_copy(src: &Path, dst: &Path) -> Result<LinkMode> {
    match LinkMode::Clone.link(src, dst) {
        Ok(()) => Ok(LinkMode::Clone),
        Err(err) if is_caller_error(err.kind()) => Err(err),
        Err(_) => copy_new(src, dst).map(|()| LinkMode::Copy),
    }
}

/// How many times [`hard_link`] tries again. A try takes microseconds, and
/// a process that replaces the file without a pause can win many times in a
/// row: with 20, a test with such a process failed on a CI runner.
const LINK_RETRIES: u32 = 1000;

/// Makes `dst` a hard link to `src`. `dst` must not exist.
///
/// Another process can rename a new file over `src` at the same time, for
/// example when two installs add the same object. If that takes away the
/// last name of the old file between the lookup and the link, Linux gives
/// `ENOENT`, but `src` is there. Then this function tries again with the new
/// file.
pub fn hard_link(src: &Path, dst: &Path) -> io::Result<()> {
    let mut left = LINK_RETRIES;
    loop {
        match fs::hard_link(src, dst) {
            Err(e)
                if e.kind() == io::ErrorKind::NotFound
                    && left > 0
                    && fs::symlink_metadata(src).is_ok() =>
            {
                left -= 1;
            }
            result => return result,
        }
    }
}

/// Errors that are the same for each mode: the source is missing or the
/// target exists. The probe stops on these and does not try the next mode.
fn is_caller_error(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::NotFound | io::ErrorKind::AlreadyExists | io::ErrorKind::IsADirectory
    )
}

/// Clones `src` to a new file `dst`. It fails if `dst` exists.
///
/// `dst` has no data until it has the mode of `src`. So a process that a
/// kill stops here leaves an empty file or a whole clone, and never a
/// whole clone with another mode.
#[cfg(target_os = "linux")]
fn clone_new(src: &Path, dst: &Path) -> io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let from = fs::File::open(src)?;
    let meta = from.metadata()?;
    if !meta.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let permissions = meta.permissions();
    let to = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(permissions.mode())
        .open(dst)?;
    // The umask can take bits away from the mode of a new file.
    let done = to
        .set_permissions(permissions)
        .and_then(|()| reflink_copy::reflink_file(&from, &to));
    if done.is_err() {
        crate::clean_file(dst);
    }
    done
}

/// Clones `src` to a new file `dst`. It fails if `dst` exists. On macOS
/// this is one `clonefile` call, which also gives `dst` the mode of `src`.
#[cfg(not(target_os = "linux"))]
fn clone_new(src: &Path, dst: &Path) -> io::Result<()> {
    reflink_copy::reflink(src, dst)
}

/// Copies `src` to a new file `dst`. It fails if `dst` exists.
fn copy_new(src: &Path, dst: &Path) -> Result<()> {
    if fs::symlink_metadata(dst).is_ok() {
        return Err(io::Error::from(io::ErrorKind::AlreadyExists)).at("copy to", dst);
    }
    match fs::copy(src, dst) {
        Ok(_) => Ok(()),
        Err(err) => {
            crate::clean_file(dst);
            Err(err).at("copy", src)
        }
    }
}
