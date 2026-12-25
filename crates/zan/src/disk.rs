//! The free space of a disk, so that a command that writes many gigabytes
//! can stop before it starts.

use std::path::Path;

use zan_errors::{Code, Diagnostic};
use zan_output::format;

/// The space that zan leaves free on a disk.
const SLACK: u64 = 256 << 20;

/// The error if the disk of the directory `dir` has not `need` bytes and a
/// little more for this user. `what` needs the space, for example `the
/// bundle`. If the system does not say how much is free, zan goes on.
pub(crate) fn check(dir: &Path, need: u64, what: &str) -> Result<(), Diagnostic> {
    match free(dir) {
        Some(free) => compare(dir, free, need, what),
        None => Ok(()),
    }
}

fn compare(dir: &Path, free: u64, need: u64, what: &str) -> Result<(), Diagnostic> {
    let need = need.saturating_add(SLACK);
    if free >= need {
        return Ok(());
    }
    Err(Diagnostic::new(
        Code::DiskFull,
        format!(
            "{what} needs {} of free disk space, and the disk of `{}` has {}",
            format::bytes(need),
            dir.display(),
            format::bytes(free)
        ),
    )
    .hint("Make space on the disk, or use another one"))
}

/// The bytes that this user can write on the disk of `dir`.
#[cfg(unix)]
fn free(dir: &Path) -> Option<u64> {
    let stat = rustix::fs::statvfs(dir).ok()?;
    stat.f_bavail.checked_mul(stat.f_frsize)
}

/// The bytes that this user can write on the disk of `dir`.
#[cfg(windows)]
fn free(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let dir: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free = 0u64;
    #[allow(unsafe_code, reason = "the file API of Windows has no safe wrapper")]
    // SAFETY: `dir` is a string that ends with a zero, `free` is valid for a
    // write, and the function allows null for the other two.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            dir.as_ptr(),
            &raw mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_small_and_a_huge_need() {
        let dir = std::env::temp_dir();
        let free = free(&dir).unwrap();
        assert!(free > 0);
        assert!(check(&dir, u64::MAX, "the test").is_err());
        // A disk that is not there gives no error.
        check(&dir.join("not-there"), u64::MAX, "the test").unwrap();
    }

    #[test]
    fn the_error_has_both_sizes() {
        let dir = Path::new("/data");
        compare(dir, SLACK + 5, 5, "the bundle").unwrap();
        let e = compare(dir, 1 << 30, 3 << 30, "the bundle").unwrap_err();
        assert_eq!(e.code(), Code::DiskFull);
        assert!(e.message().contains("the bundle needs 3.3 GiB"), "{e}");
        assert!(e.message().contains("has 1 GiB"), "{e}");
    }
}
