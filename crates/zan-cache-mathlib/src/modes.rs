//! The permissions of the files that `leantar` unpacks.
//!
//! `leantar` writes each file under a temporary name and renames it. The
//! temporary files are only for their user (mode 0600), and the rename
//! keeps that. Then a build that someone else must read does not work, for
//! example in a container image or in a shared directory. Lake and `lean`
//! write files with the usual mode, so zan gives the unpacked files that
//! mode too.

use std::fs::{self, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use zan_imports::Name;

use crate::hash::module_path;
use crate::project::LIB_DIR;
use crate::unchecked::EXTENSIONS;
use crate::verify::IR_DIR;

/// The mode of a temporary file.
const PRIVATE: u32 = 0o600;

/// Give each build file of `modules` that has the mode of a temporary file
/// the mode of a new file. A module is the directory of its package and its
/// name.
///
/// zan looks at the trace of a module first, and at the other files only if
/// the trace has the mode 0600. A `leantar` that writes files with the usual
/// mode costs one look for each module.
///
/// This gives no error: the build files are good for this user as they are,
/// and some file systems have no modes.
pub(crate) fn open(root: &Path, modules: impl Iterator<Item = (PathBuf, String)>) {
    let mut usual = None;
    for (package, module) in modules {
        let name = Name::parse(&module);
        let trace = package.join(LIB_DIR).join(module_path(&name, "trace"));
        if !is_private(&trace) {
            continue;
        }
        let mode = match usual {
            Some(mode) => mode,
            None => match new_file_mode(root) {
                Ok(mode) => *usual.insert(mode),
                Err(_) => return,
            },
        };
        if mode == PRIVATE {
            return;
        }
        for ext in EXTENSIONS {
            for build in [LIB_DIR, IR_DIR] {
                let file = package.join(build).join(module_path(&name, ext));
                if !file.is_file() {
                    continue;
                }
                let mut hash = file.clone().into_os_string();
                hash.push(".hash");
                for path in [file, PathBuf::from(hash)] {
                    if is_private(&path) {
                        let _ = fs::set_permissions(&path, Permissions::from_mode(mode));
                    }
                }
            }
        }
        let _ = fs::set_permissions(&trace, Permissions::from_mode(mode));
    }
}

/// `path` is a file, not a link, and only its user can read it.
fn is_private(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o7777 == PRIVATE)
}

/// The mode that a new file gets in the `.lake` of `root`. The system takes
/// the umask of the user off 0666. A program can only read its umask by
/// changing it for all its threads, so zan makes a file and looks.
fn new_file_mode(root: &Path) -> io::Result<u32> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = root.join(".lake");
    fs::create_dir_all(&dir)?;
    let probe = dir.join(format!(".zan-mode.{}-{n}.tmp", std::process::id()));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o666)
        .open(&probe)?;
    let mode = file.metadata().map(|meta| meta.permissions().mode());
    zan_fs::clean_file(&probe);
    Ok(mode? & 0o777)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Write a file with `mode` and its directories.
    fn write(path: &Path, mode: u32) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "x").unwrap();
        fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn unpacked_files_get_the_mode_of_a_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let plain = root.join("plain");
        fs::write(&plain, "x").unwrap();
        let usual = mode(&plain);

        let package = root.join(".lake/packages/a");
        let (lib, ir) = (package.join(LIB_DIR), package.join(IR_DIR));
        let private = [
            lib.join("A/B.trace"),
            lib.join("A/B.olean"),
            lib.join("A/B.olean.hash"),
            lib.join("A/B.olean.private"),
            lib.join("A/B.ilean"),
            ir.join("A/B.c"),
            ir.join("A/B.c.hash"),
        ];
        for path in &private {
            write(path, 0o600);
        }
        // A file with another mode, and a module that zan did not unpack.
        let read_only = lib.join("A/B.ir");
        write(&read_only, 0o400);
        let other = lib.join("A/C.trace");
        write(&other, 0o600);

        open(root, std::iter::once((package.clone(), "A.B".to_owned())));

        for path in &private {
            assert_eq!(mode(path), usual, "{}", path.display());
        }
        assert_eq!(mode(&read_only), 0o400);
        assert_eq!(mode(&other), 0o600);
        // The file that zan made to learn the mode is gone.
        let left: Vec<_> = fs::read_dir(root.join(".lake"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["packages"]);
    }
}
