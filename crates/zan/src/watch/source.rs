//! Where `zan watch` learns that files changed: the file events of the
//! system, or a look at the files each second.
//!
//! zan uses the events of the system only on a file system where they are
//! known to work: ext4, XFS, Btrfs, tmpfs, ZFS, F2FS, bcachefs and
//! overlayfs on Linux, APFS and HFS+ on macOS, and a fixed disk on
//! Windows. On a network disk, on the Windows disks of WSL and on other
//! systems, zan looks at the files each second.
//!
//! On macOS, `FSEvents` watches the root and all that is under it at no
//! cost. On Linux, each directory costs one inotify watch, so zan watches
//! the root alone and each directory in it that zan does not skip. The
//! build directory `.lake` then costs no watch. Windows uses the same
//! layout, so the writes of Lake do not fill the event buffer.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

use notify::{Config, Event, EventKindMask, PathOp, RecommendedWatcher, RecursiveMode, Watcher};
use zan_errors::{Code, Diagnostic};

use super::files;

/// The events of the system, or a look at the files at a fixed interval.
#[derive(Debug)]
pub(super) enum Source {
    /// The file events of the system.
    Events {
        /// The watcher. On macOS it is large, so it is in a box.
        watcher: Box<RecommendedWatcher>,
        /// The directories in the root that have a watch of their own.
        dirs: BTreeSet<PathBuf>,
    },
    /// No events: zan looks at the files each second.
    Poll,
}

/// The tool of the system that gives the file events.
const BACKEND: &str = if cfg!(target_os = "macos") {
    "FSEvents"
} else if cfg!(windows) {
    "ReadDirectoryChangesW"
} else {
    "inotify"
};

/// Whether the system watches the root and all that is under it with one
/// watch.
const ONE_WATCH: bool = cfg!(target_os = "macos");

impl Source {
    /// Watch `root`, and send its events to `events`. If zan cannot use
    /// the events of the system, the result is [`Source::Poll`] with the
    /// warning that says why.
    pub(super) fn open(
        root: &Path,
        events: Sender<notify::Result<Event>>,
    ) -> (Self, Option<Diagnostic>) {
        if let Err(why) = trusted(root) {
            return (Self::Poll, Some(poll_warning(&why)));
        }
        let config = Config::default().with_event_kinds(EventKindMask::CORE);
        let mut watcher = match RecommendedWatcher::new(events, config) {
            Ok(watcher) => watcher,
            Err(e) => return (Self::Poll, Some(poll_warning(&reason(&e)))),
        };
        let mut dirs = BTreeSet::new();
        let ops = if ONE_WATCH {
            vec![PathOp::watch_recursive(root)]
        } else {
            let mut ops = vec![PathOp::watch_non_recursive(root)];
            for dir in top_dirs(root) {
                ops.push(PathOp::watch_recursive(&dir));
                dirs.insert(dir);
            }
            ops
        };
        match watcher.update_paths(ops) {
            Ok(()) => (
                Self::Events {
                    watcher: Box::new(watcher),
                    dirs,
                },
                None,
            ),
            Err(e) => {
                let e: notify::Error = e.into();
                (Self::Poll, Some(poll_warning(&reason(&e))))
            }
        }
    }

    /// The name of the source, for `-v`.
    pub(super) fn name(&self) -> &'static str {
        match self {
            Self::Events { .. } => BACKEND,
            Self::Poll => "a look each second",
        }
    }

    /// Whether zan looks at the files each second.
    pub(super) fn polls(&self) -> bool {
        matches!(self, Self::Poll)
    }

    /// After an event for `path`: if it is a new directory in `root`, give
    /// it a watch. If the system has no more watches, zan looks at the
    /// files each second from now on, and the result is the warning.
    pub(super) fn saw(&mut self, root: &Path, path: &Path) -> Option<Diagnostic> {
        let Self::Events { watcher, dirs } = self else {
            return None;
        };
        if ONE_WATCH
            || path.parent() != Some(root)
            || dirs.contains(path)
            || files::skipped(Path::new(path.file_name()?))
            || !path.is_dir()
        {
            return None;
        }
        match watcher.watch(path, RecursiveMode::Recursive) {
            Ok(()) => {
                dirs.insert(path.to_path_buf());
                None
            }
            Err(e) => self.fail(&e),
        }
    }

    /// After an error of the watcher: if the system has no more watches,
    /// zan looks at the files each second from now on, and the result is
    /// the warning. zan keeps the watcher after other errors.
    pub(super) fn fail(&mut self, e: &notify::Error) -> Option<Diagnostic> {
        if !matches!(e.kind, notify::ErrorKind::MaxFilesWatch) || self.polls() {
            return None;
        }
        *self = Self::Poll;
        Some(poll_warning(&reason(e)))
    }
}

/// The directories in `root` that zan does not skip.
fn top_dirs(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| !files::skipped(Path::new(&entry.file_name())))
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    dirs
}

/// The words for an error of the watcher.
fn reason(e: &notify::Error) -> String {
    match &e.kind {
        notify::ErrorKind::MaxFilesWatch if cfg!(target_os = "linux") => {
            "the system has no more inotify watches (`fs.inotify.max_user_watches`)".to_owned()
        }
        notify::ErrorKind::MaxFilesWatch => "the system has no more file watches".to_owned(),
        notify::ErrorKind::Io(io) => format!("the file watcher failed: {io}"),
        notify::ErrorKind::Generic(text) => format!("the file watcher failed: {text}"),
        _ => format!("the file watcher failed: {e}"),
    }
}

/// The warning Z0214 when zan looks at the files each second.
fn poll_warning(why: &str) -> Diagnostic {
    let diagnostic = Diagnostic::new(
        Code::WatchLimit,
        "zan cannot use the file events of the system, so it looks at the files each second",
    )
    .cause(why.to_owned());
    if why.contains("max_user_watches") {
        diagnostic.hint(
            "Raise the limit, for example with `sudo sysctl -w fs.inotify.max_user_watches=524288`",
        )
    } else {
        diagnostic
    }
}

/// Whether zan trusts the file events of the file system of `root`. The
/// error says why not.
#[cfg(target_os = "linux")]
fn trusted(root: &Path) -> Result<(), String> {
    use std::os::unix::ffi::OsStrExt as _;
    let Ok(path) = std::ffi::CString::new(root.as_os_str().as_bytes()) else {
        return Err("the path of the project has a zero byte".to_owned());
    };
    #[allow(unsafe_code, reason = "libc has no safe wrapper for statfs")]
    // SAFETY: `statfs` is plain data, so all zeros is a valid value, and
    // the call writes only into it. `path` ends with a zero byte.
    let kind = unsafe {
        let mut stat: libc::statfs = std::mem::zeroed();
        if libc::statfs(path.as_ptr(), &raw mut stat) != 0 {
            return Err(format!(
                "zan cannot read the file system of the project: {}",
                std::io::Error::last_os_error()
            ));
        }
        stat.f_type
    };
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::unnecessary_cast,
        reason = "the type of a file system is a 32-bit number, in a field of another size on some systems"
    )]
    let kind = kind as u32;
    match linux_fs_name(kind) {
        Some(_) => Ok(()),
        None => Err(format!(
            "the file system of the project (type {kind:#x}) may not give file events"
        )),
    }
}

/// The name of a Linux file system whose events zan trusts.
#[cfg(any(target_os = "linux", test))]
fn linux_fs_name(kind: u32) -> Option<&'static str> {
    Some(match kind {
        0xEF53 => "ext4",
        0x5846_5342 => "xfs",
        0x9123_683E => "btrfs",
        0x0102_1994 => "tmpfs",
        0x2FC1_2FC1 => "zfs",
        0xF2F5_2010 => "f2fs",
        0xCA45_1A4E => "bcachefs",
        0x794C_7630 => "overlayfs",
        _ => return None,
    })
}

/// Whether zan trusts the file events of the file system of `root`. The
/// error says why not.
#[cfg(target_os = "macos")]
fn trusted(root: &Path) -> Result<(), String> {
    use std::os::unix::ffi::OsStrExt as _;
    let Ok(path) = std::ffi::CString::new(root.as_os_str().as_bytes()) else {
        return Err("the path of the project has a zero byte".to_owned());
    };
    #[allow(unsafe_code, reason = "libc has no safe wrapper for statfs")]
    // SAFETY: `statfs` is plain data, so all zeros is a valid value, and
    // the call writes only into it. `path` ends with a zero byte.
    let stat = unsafe {
        let mut stat: libc::statfs = std::mem::zeroed();
        if libc::statfs(path.as_ptr(), &raw mut stat) != 0 {
            return Err(format!(
                "zan cannot read the file system of the project: {}",
                std::io::Error::last_os_error()
            ));
        }
        stat
    };
    let name: Vec<u8> = stat
        .f_fstypename
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c.cast_unsigned())
        .collect();
    let name = String::from_utf8_lossy(&name);
    if matches!(&*name, "apfs" | "hfs") {
        Ok(())
    } else {
        Err(format!(
            "the file system of the project ({name}) may not give file events"
        ))
    }
}

/// Whether zan trusts the file events of the disk of `root`: a fixed
/// disk with a drive letter. The error says why not.
#[cfg(windows)]
fn trusted(root: &Path) -> Result<(), String> {
    use std::path::{Component, Prefix};
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    use windows_sys::Win32::System::WindowsProgramming::DRIVE_FIXED;
    let letter = match root.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => letter,
            _ => return Err("the project is on a network share".to_owned()),
        },
        _ => return Err("the path of the project has no drive".to_owned()),
    };
    let drive: Vec<u16> = format!("{}:\\", char::from(letter))
        .encode_utf16()
        .chain(Some(0))
        .collect();
    #[allow(unsafe_code, reason = "the file API of Windows has no safe wrapper")]
    // SAFETY: `drive` is a string that ends with a zero.
    let kind = unsafe { GetDriveTypeW(drive.as_ptr()) };
    if kind == DRIVE_FIXED {
        Ok(())
    } else {
        Err(format!(
            "the project is on the drive {}:, which is not a fixed disk",
            char::from(letter)
        ))
    }
}

/// Other systems: zan looks at the files each second.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn trusted(_root: &Path) -> Result<(), String> {
    Err("zan uses file events only on Linux, macOS and Windows".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_linux_table_has_the_local_file_systems() {
        assert_eq!(linux_fs_name(0xEF53), Some("ext4"));
        assert_eq!(linux_fs_name(0x9123_683E), Some("btrfs"));
        // NFS, SMB and the 9p disks of WSL are not in the table.
        for kind in [0x6969, 0xFE53_4D42, 0x0102_1997] {
            assert_eq!(linux_fs_name(kind), None, "{kind:#x}");
        }
    }

    #[test]
    fn the_warning_for_the_inotify_limit_tells_how_to_raise_it() {
        let limit = notify::Error::new(notify::ErrorKind::MaxFilesWatch);
        let warning = poll_warning(&reason(&limit));
        assert_eq!(warning.code(), Code::WatchLimit);
        assert_eq!(warning.hints().is_empty(), !cfg!(target_os = "linux"));
    }

    #[test]
    fn only_the_inotify_limit_turns_the_events_off() {
        let mut source = Source::Poll;
        let limit = notify::Error::new(notify::ErrorKind::MaxFilesWatch);
        // zan already looks at the files, so there is no second warning.
        assert!(source.fail(&limit).is_none());
        assert!(source.polls());
    }

    #[test]
    fn the_top_dirs_leave_out_the_skipped_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        for dir in ["Demo", "Tests", ".lake", ".git", "build"] {
            std::fs::create_dir(tmp.path().join(dir)).unwrap();
        }
        std::fs::write(tmp.path().join("Demo.lean"), "").unwrap();
        let names: Vec<_> = top_dirs(tmp.path())
            .iter()
            .map(|dir| dir.file_name().unwrap().to_owned())
            .collect();
        assert_eq!(names, ["Demo", "Tests"]);
    }
}
