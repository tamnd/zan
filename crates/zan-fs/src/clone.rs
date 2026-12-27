//! Clone groups: files that share their data through copy-on-write clones.
//!
//! On APFS a clone is a new inode that shares the data blocks of another
//! file. The link count does not show it, so a size count that counts each
//! inode would count the shared data two times. APFS gives each group of
//! clones one clone id, and it counts the files in the group. zan reads
//! these with `getattrlist`.

use std::path::Path;

/// The data that a file shares with its clones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CloneGroup {
    /// The clone id. Files on one device with the same clone id share
    /// their data.
    pub id: u64,
    /// The number of inodes that share the data, this file included.
    pub files: u64,
    /// The disk bytes that only this file uses. A delete of the file frees
    /// these bytes.
    pub private: u64,
}

/// Whether dyld on macOS can load the file `name`: a program (an execute
/// bit is set) or a library (`.dylib` or `.so`). `name` is a file name or
/// a relative path.
///
/// dyld finds the libraries of such a file relative to the path of the
/// file (`@executable_path`, `@loader_path`). So on macOS zan never gives
/// such a file a second name by a hard link: a store object of it is a
/// clone or a copy. Other files keep their hard links.
pub fn loaded_by_dyld(name: &str, exec: bool) -> bool {
    exec || {
        let ext = Path::new(name).extension().unwrap_or_default();
        ext.eq_ignore_ascii_case("dylib") || ext.eq_ignore_ascii_case("so")
    }
}

/// The clone group of the file at `path`. Symlinks are not followed.
///
/// The result is `None` if no other inode shares the data of the file, if
/// the file does not exist, or if the file system does not tell. On
/// systems other than macOS the result is always `None`.
#[cfg(target_os = "macos")]
pub fn clone_group(path: &Path) -> Option<CloneGroup> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    /// `ATTR_CMNEXT_CLONE_REFCNT` of `<sys/attr.h>`, which libc does not
    /// have.
    const CLONE_REFCNT: libc::attrgroup_t = 0x0000_1000;
    let wanted = libc::ATTR_CMNEXT_PRIVATESIZE | libc::ATTR_CMNEXT_CLONEID | CLONE_REFCNT;

    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut list = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_RETURNED_ATTRS,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: wanted,
    };
    let mut buf = [0u8; 64];
    #[allow(unsafe_code, reason = "libc has no safe wrapper for getattrlist")]
    // SAFETY: `path` is a valid C string, `list` is a valid `attrlist`, and
    // the kernel writes at most `buf.len()` bytes into `buf`.
    let done = unsafe {
        libc::getattrlist(
            path.as_ptr(),
            (&raw mut list).cast(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            libc::FSOPT_NOFOLLOW | libc::FSOPT_ATTR_CMN_EXTENDED,
        )
    };
    if done != 0 {
        return None;
    }
    // The buffer has the length (u32), the returned attributes
    // (`attribute_set_t`, five u32), and then the values in the order of
    // their bits: the private size (off_t), the clone id (u64) and the
    // reference count (u32).
    let returned = read_u32(&buf, 20)?;
    if returned & wanted != wanted {
        return None;
    }
    let private = read_u64(&buf, 24)?;
    let id = read_u64(&buf, 32)?;
    let files = u64::from(read_u32(&buf, 40)?);
    (files > 1).then_some(CloneGroup { id, files, private })
}

/// The clone group of the file at `path`. This system has no clone ids.
#[cfg(not(target_os = "macos"))]
pub fn clone_group(_path: &Path) -> Option<CloneGroup> {
    None
}

/// Clone the directory `src` with all its entries to the new path `dst`
/// with one `clonefile` call. This is for APFS on macOS. The entries keep
/// their modes and times, and they belong to the caller. `dst` must not
/// exist. Other systems give [`std::io::ErrorKind::Unsupported`].
///
/// The call ends only when the whole tree is cloned, also after a kill
/// signal. If the process stops in another way, `dst` can be half made, so
/// clone to a temporary name and rename it into place.
#[cfg(target_os = "macos")]
pub fn clone_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    /// `CLONE_NOFOLLOW` and `CLONE_NOOWNERCOPY` of `<sys/clonefile.h>`,
    /// which libc does not have.
    const NOFOLLOW: u32 = 0x0001;
    const NOOWNERCOPY: u32 = 0x0002;
    let to_c = |path: &Path| {
        CString::new(path.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))
    };
    let (src, dst) = (to_c(src)?, to_c(dst)?);
    #[allow(unsafe_code, reason = "libc has no safe wrapper for clonefile")]
    // SAFETY: `src` and `dst` are valid C strings that live for the call.
    let done = unsafe { libc::clonefile(src.as_ptr(), dst.as_ptr(), NOFOLLOW | NOOWNERCOPY) };
    if done == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Clone a directory with one call. This system cannot do that.
#[cfg(not(target_os = "macos"))]
pub fn clone_dir(_src: &Path, _dst: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// The file belongs to the user that runs this process. On Windows and
/// other systems with no owner in [`std::fs::Metadata`], each file does.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn is_mine(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    #[allow(unsafe_code, reason = "libc has no safe wrapper for geteuid")]
    // SAFETY: geteuid has no arguments and cannot fail.
    let euid = unsafe { libc::geteuid() };
    meta.uid() == euid
}

/// Each file belongs to the user on this system.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn is_mine(_meta: &std::fs::Metadata) -> bool {
    true
}

/// The `f_type` of XFS in `statfs`.
#[cfg(target_os = "linux")]
const XFS_MAGIC: u32 = 0x5846_5342;

/// The `f_type` of btrfs in `statfs`.
#[cfg(target_os = "linux")]
const BTRFS_MAGIC: u32 = 0x9123_683E;

/// The directory at `path` is on XFS or btrfs. On these file systems a
/// clone of a Mathlib build tree is faster than an unpack, so zan clones
/// by default. On APFS an unpack is faster, and other file systems cannot
/// clone. The result is `false` if zan cannot read the file system, and
/// always `false` on systems other than Linux.
#[cfg(target_os = "linux")]
pub fn clones_by_default(path: &Path) -> bool {
    let Ok(st) = rustix::fs::statfs(path) else {
        return false;
    };
    // `f_type` is signed or unsigned, 32 or 64 bits, by the target. The
    // magic numbers fit in 32 bits.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::unnecessary_cast,
        reason = "the type of f_type differs by target"
    )]
    let kind = st.f_type as u32;
    kind == XFS_MAGIC || kind == BTRFS_MAGIC
}

/// zan clones by default only on XFS and btrfs, on Linux.
#[cfg(not(target_os = "linux"))]
pub fn clones_by_default(_path: &Path) -> bool {
    false
}

#[cfg(target_os = "macos")]
fn read_u32(buf: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(buf.get(at..at + 4)?.try_into().ok()?))
}

#[cfg(target_os = "macos")]
fn read_u64(buf: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_ne_bytes(buf.get(at..at + 8)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_without_clones_has_no_group() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        std::fs::write(&path, vec![7u8; 100_000]).unwrap();
        assert_eq!(clone_group(&path), None);
        assert_eq!(clone_group(&dir.path().join("missing")), None);
    }

    #[test]
    fn a_missing_directory_does_not_clone_by_default() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!clones_by_default(&dir.path().join("missing")));
    }

    #[test]
    fn programs_and_libraries_are_loaded_by_dyld() {
        assert!(loaded_by_dyld("bin/lake", true));
        assert!(loaded_by_dyld("bin/leanmake", true));
        assert!(loaded_by_dyld("lib/lean/libleanshared.dylib", false));
        assert!(loaded_by_dyld("lib/libfoo.so", false));
        assert!(loaded_by_dyld("lib/libfoo.DYLIB", false));
        assert!(!loaded_by_dyld("lib/lean/Init.olean", false));
        assert!(!loaded_by_dyld("lib/lean/libInit.a", false));
        assert!(!loaded_by_dyld("include/lean/lean.h", false));
        assert!(!loaded_by_dyld("lib/.so", false));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn clones_share_one_group() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::write(&a, vec![7u8; 100_000]).unwrap();
        if crate::LinkMode::Clone.link(&a, &b).is_err() {
            // Not APFS, so there are no clones to test.
            return;
        }
        let ga = clone_group(&a).unwrap();
        let gb = clone_group(&b).unwrap();
        assert_eq!(ga.id, gb.id);
        assert_eq!((ga.files, gb.files), (2, 2));
        assert_eq!((ga.private, gb.private), (0, 0));
        std::fs::remove_file(&a).unwrap();
        assert_eq!(clone_group(&b), None);
    }
}
