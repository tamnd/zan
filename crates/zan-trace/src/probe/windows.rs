//! The fingerprints on Windows.
//!
//! `std` gives neither the file ID nor the time of the last change of the
//! file record (`ChangeTime`), so zan asks the system for both
//! (`FILE_STAT_INFORMATION`). The time of the last write alone is not
//! enough: a program can set it back.
//!
//! The entries of a directory list also have these values, but NTFS keeps
//! them there late: after a write through another hard link, the list has
//! the old size and time. So zan asks for each file, by its name in an
//! open directory. This does not open the file, which is the slow part on
//! Windows.

#![allow(unsafe_code, reason = "std has no call for these values")]

use std::ffi::c_void;
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::AsRawHandle as _;
use std::path::{Path, PathBuf};
use std::ptr::null;

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_STAT_INFORMATION, FileStatInformation, NtQueryInformationByName, NtQueryInformationFile,
};
use windows_sys::Win32::Foundation::{
    NTSTATUS, OBJ_CASE_INSENSITIVE, RtlNtStatusToDosError, STATUS_NO_SUCH_FILE,
    STATUS_OBJECT_NAME_NOT_FOUND, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES, FILE_REMOTE_PROTOCOL_INFO, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, FileRemoteProtocolInfo,
    GetFileInformationByHandle, GetFileInformationByHandleEx, GetVolumeInformationByHandleW,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use super::{Fp, Seen};

/// The ticks of 100 nanoseconds from 1601, the first year of Windows, to
/// 1970.
const EPOCH: i64 = 116_444_736_000_000_000;

/// The ticks of one second.
const SECOND: i64 = 10_000_000;

/// The size of a value, as the calls of the system take it.
fn bytes_of<T>() -> u32 {
    u32::try_from(std::mem::size_of::<T>()).unwrap_or(u32::MAX)
}

/// The error of a call of the NT layer.
fn error(status: NTSTATUS) -> io::Error {
    // SAFETY: the call takes any number.
    let code = unsafe { RtlNtStatusToDosError(status) };
    io::Error::from_raw_os_error(code.cast_signed())
}

/// The fingerprint in an answer of the system. A file system that keeps no
/// `ChangeTime` (FAT) gives an error: a change can stay hidden there.
fn fp(info: &FILE_STAT_INFORMATION, dev: u64) -> Seen {
    if info.ChangeTime == 0 {
        return Seen::Error(0);
    }
    let time = |ticks: i64| {
        let since = ticks.saturating_sub(EPOCH);
        (since.div_euclid(SECOND), since.rem_euclid(SECOND) * 100)
    };
    // The size of a directory is the size of its list. It says nothing
    // that the times do not say.
    let size = if info.FileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
        info.EndOfFile.cast_unsigned()
    } else {
        0
    };
    Seen::Here(Fp {
        dev,
        ino: info.FileId.cast_unsigned(),
        mode: info.FileAttributes,
        size,
        mtime: time(info.LastWriteTime),
        ctime: time(info.ChangeTime),
    })
}

/// The serial number of the volume of an open file.
fn volume(file: &File) -> io::Result<u64> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle is open, and `info` has room for the answer.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &raw mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(u64::from(info.dwVolumeSerialNumber))
}

/// The fingerprint of an open file.
fn of_open(file: &File) -> io::Result<Seen> {
    let dev = volume(file)?;
    let mut io = IO_STATUS_BLOCK::default();
    let mut info = FILE_STAT_INFORMATION::default();
    // SAFETY: the handle is open and synchronous, as std opens it, and
    // `io` and `info` have room for the answer.
    let status = unsafe {
        NtQueryInformationFile(
            file.as_raw_handle(),
            &raw mut io,
            (&raw mut info).cast::<c_void>(),
            bytes_of::<FILE_STAT_INFORMATION>(),
            FileStatInformation,
        )
    };
    if status < 0 {
        return Err(error(status));
    }
    Ok(fp(&info, dev))
}

fn seen(result: io::Result<Seen>) -> Seen {
    result.unwrap_or_else(|e| match e.kind() {
        ErrorKind::NotFound => Seen::Absent,
        _ => Seen::Error(e.raw_os_error().unwrap_or(0)),
    })
}

/// Open a file or a directory to ask for its values, following links.
/// Other programs can still write, rename and delete it.
fn open(path: &Path, access: u32) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(access)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

/// `stat` of an open file.
pub(crate) fn stat_open(file: &File) -> Seen {
    seen(of_open(file))
}

/// `stat` of a path, following symbolic links and junctions.
pub(crate) fn stat(path: &Path) -> Seen {
    seen(open(path, FILE_READ_ATTRIBUTES).and_then(|file| of_open(&file)))
}

/// `std::fs::metadata`, with the fingerprint from before it.
pub(super) fn stat_with(path: &Path) -> (io::Result<Metadata>, Seen) {
    let seen = stat(path);
    (std::fs::metadata(path), seen)
}

/// An open directory, to look at its entries.
#[derive(Debug)]
pub(crate) struct OpenDir {
    path: PathBuf,
    file: File,
    dev: u64,
}

impl OpenDir {
    pub(crate) fn open(dir: &Path) -> io::Result<OpenDir> {
        let file = open(dir, FILE_READ_ATTRIBUTES | FILE_TRAVERSE)?;
        let dev = volume(&file)?;
        Ok(OpenDir {
            path: dir.to_path_buf(),
            file,
            dev,
        })
    }

    /// [`stat`] of the entry `name`, and in the usual case without an open
    /// file. `name` must be [`plain`].
    pub(crate) fn stat(&self, name: &str) -> Seen {
        let mut wide: Vec<u16> = name.encode_utf16().collect();
        let Ok(length) = u16::try_from(wide.len() * 2) else {
            return stat(&self.path.join(name));
        };
        let object = UNICODE_STRING {
            Length: length,
            MaximumLength: length,
            Buffer: wide.as_mut_ptr(),
        };
        let attributes = OBJECT_ATTRIBUTES {
            Length: bytes_of::<OBJECT_ATTRIBUTES>(),
            RootDirectory: self.file.as_raw_handle(),
            ObjectName: &raw const object,
            Attributes: OBJ_CASE_INSENSITIVE,
            SecurityDescriptor: null(),
            SecurityQualityOfService: null(),
        };
        let mut io = IO_STATUS_BLOCK::default();
        let mut info = FILE_STAT_INFORMATION::default();
        // SAFETY: `attributes`, the name in it and the handle live until
        // the call is done, and `io` and `info` have room for the answer.
        let status = unsafe {
            NtQueryInformationByName(
                &raw const attributes,
                &raw mut io,
                (&raw mut info).cast::<c_void>(),
                bytes_of::<FILE_STAT_INFORMATION>(),
                FileStatInformation,
            )
        };
        match status {
            0 if info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 => fp(&info, self.dev),
            STATUS_OBJECT_NAME_NOT_FOUND | STATUS_NO_SUCH_FILE => Seen::Absent,
            // A link, an error, or a file system or an old Windows that
            // does not know the call.
            _ => stat(&self.path.join(name)),
        }
    }
}

/// Whether the usual calls and the NT layer mean the same file by `name`.
/// The usual calls drop dots and spaces at the end, and take a name such
/// as `NUL` or `con.lean` for a device.
pub(crate) fn plain(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    // `COM1`, and also `COM¹`.
    let numbered = |s: &str| {
        let (head, rest) = s.split_at_checked(3).unwrap_or_default();
        (head.eq_ignore_ascii_case("com") || head.eq_ignore_ascii_case("lpt"))
            && rest.chars().count() == 1
            && rest.contains(|c: char| c.is_numeric())
    };
    let device = ["con", "prn", "aux", "nul", "conin$", "conout$"]
        .iter()
        .any(|d| stem.eq_ignore_ascii_case(d))
        || numbered(stem);
    !name.is_empty()
        && !name.ends_with(['.', ' '])
        && !name.contains(['/', '\\', ':', '\0'])
        && !device
}

/// The kind of file system of `dir` if the index is off there: a network
/// drive, or a file system other than NTFS and `ReFS`. `None` if zan
/// cannot tell.
pub(crate) fn remote(dir: &Path) -> Option<String> {
    let file = open(dir, FILE_READ_ATTRIBUTES).ok()?;
    let mut protocol = FILE_REMOTE_PROTOCOL_INFO::default();
    // SAFETY: the handle is open, and `protocol` has room for the answer.
    let on_network = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileRemoteProtocolInfo,
            (&raw mut protocol).cast::<c_void>(),
            bytes_of::<FILE_REMOTE_PROTOCOL_INFO>(),
        )
    } != 0;
    if on_network {
        return Some("a network drive".to_owned());
    }
    let mut name = [0_u16; 64];
    // SAFETY: the handle is open, `name` has room for 64 units, and the
    // call takes null for the values that zan does not want.
    let told = unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            name.as_mut_ptr(),
            64,
        )
    } != 0;
    let end = name.iter().position(|&u| u == 0).unwrap_or(name.len());
    let name = String::from_utf16_lossy(&name[..end]);
    (told && name != "NTFS" && name != "ReFS").then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn must<T>(r: io::Result<T>) -> T {
        r.unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn a_stat_from_the_directory_is_the_stat_of_the_path() {
        let dir = must(tempfile::tempdir());
        let at = |name: &str| dir.path().join(name);
        must(std::fs::write(at("f"), b"x"));
        must(std::fs::create_dir(at("d")));
        must(std::fs::write(at("Größe ∀.lean"), b"x"));
        must(std::fs::hard_link(at("f"), at("h")));
        // A link needs a right that not each user has.
        let linked = std::os::windows::fs::symlink_file(at("f"), at("l")).is_ok()
            && std::os::windows::fs::symlink_file(at("none"), at("dangling")).is_ok();
        let open = must(OpenDir::open(dir.path()));
        for name in ["f", "F", "d", "h", "Größe ∀.lean", "l", "dangling", "none"] {
            assert_eq!(open.stat(name), stat(&at(name)), "{name}");
        }
        for name in ["f", "d", "Größe ∀.lean"] {
            assert!(matches!(open.stat(name), Seen::Here(_)), "{name}");
        }
        assert_eq!(open.stat("none"), Seen::Absent);
        if linked {
            assert_eq!(open.stat("l"), open.stat("f"));
            assert_eq!(open.stat("dangling"), Seen::Absent);
        }
        assert_eq!(stat_open(&must(File::open(at("f")))), stat(&at("f")));
        assert_eq!(stat(&at("none").join("deep")), Seen::Absent);
    }

    /// Each change that the index must see changes the fingerprint, also a
    /// write of the same size that sets the time of the last write back,
    /// and a write through another hard link.
    #[test]
    fn a_change_changes_the_fingerprint() {
        let dir = must(tempfile::tempdir());
        let file = dir.path().join("f");
        must(std::fs::write(&file, b"one"));
        must(std::fs::hard_link(&file, dir.path().join("h")));
        let open = must(OpenDir::open(dir.path()));
        let tick = || std::thread::sleep(std::time::Duration::from_millis(50));
        let mut last = open.stat("f");
        let mut changed = |what: &str| {
            let now = open.stat("f");
            assert_ne!(now, last, "{what}");
            assert_eq!(now, stat(&file), "{what}");
            last = now;
            tick();
        };
        tick();
        let time = must(must(std::fs::metadata(&file)).modified());
        must(std::fs::write(&file, b"two"));
        let handle = must(OpenOptions::new().write(true).open(&file));
        must(handle.set_modified(time));
        drop(handle);
        changed("a write with the old time");
        must(std::fs::write(dir.path().join("h"), b"six"));
        changed("a write through a hard link");
        must(std::fs::write(dir.path().join("n"), b"six"));
        must(zan_fs::rename(dir.path().join("n"), &file));
        changed("another file in its place");
    }

    #[test]
    fn a_new_deleted_or_renamed_entry_changes_the_directory() {
        let dir = must(tempfile::tempdir());
        let sub = dir.path().join("d");
        must(std::fs::create_dir(&sub));
        let mut last = stat(&sub);
        let mut changed = |what: &str| {
            let now = stat(&sub);
            assert_ne!(now, last, "{what}");
            last = now;
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        std::thread::sleep(std::time::Duration::from_millis(50));
        must(std::fs::write(sub.join("a"), b""));
        changed("a new file");
        must(zan_fs::rename(sub.join("a"), sub.join("b")));
        changed("another name");
        must(zan_fs::remove_file(sub.join("b")));
        changed("no file");
        must(std::fs::create_dir(sub.join("c")));
        changed("a new directory");
    }

    #[test]
    fn a_name_with_another_meaning_is_not_plain() {
        for name in [
            "a",
            "a.lean",
            "Common.olean",
            "Comp.lean",
            "lpt",
            "auxiliary.c",
            ".x",
        ] {
            assert!(plain(name), "{name}");
        }
        for name in [
            "",
            "a.",
            "a ",
            "a:b",
            "a/b",
            "NUL",
            "con.lean",
            "Aux.olean",
            "COM1",
            "lpt9.c",
        ] {
            assert!(!plain(name), "{name}");
        }
    }
}
