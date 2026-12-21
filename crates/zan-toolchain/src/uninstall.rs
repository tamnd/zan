//! Remove a toolchain that zan installed.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use zan_fs::LockOptions;
use zan_store::Store;
use zan_version::Remote;

use crate::{Dirs, Error, Receipt, TOOLCHAINS};

/// A toolchain that [`uninstall`] removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removed {
    /// The directory that zan removed.
    pub path: PathBuf,
    /// The receipt of the toolchain, if it had one.
    pub receipt: Option<Receipt>,
}

/// Remove a toolchain from `toolchains-v1`.
///
/// zan first renames the directory into `tmp/`, so the toolchain is gone at
/// once, and then deletes the files. The objects stay in the store, because
/// other toolchains can use them. zan never removes a toolchain of elan.
pub fn uninstall(store: &Store, dirs: &Dirs, name: &Remote) -> Result<Removed, Error> {
    let toolchains = store.root().join(TOOLCHAINS);
    let dir = name.dir_name();
    let dest = toolchains.join(&dir);
    if fs::symlink_metadata(&dest).is_err() {
        return Err(not_installed(dirs, name));
    }
    let _lock = LockOptions::exclusive().lock(&toolchains.join(format!("{dir}.lock")), |_| {})?;
    if fs::symlink_metadata(&dest).is_err() {
        return Err(not_installed(dirs, name));
    }
    let receipt = Receipt::read(&dest).ok().flatten();
    let staging = store.staging(&format!("uninstall-{dir}"))?;
    let trash = staging.path().join("toolchain");
    fs::rename(&dest, &trash).map_err(Error::io("rename", &dest))?;
    zan_fs::sync_dir(&toolchains)?;
    remove_tree(&trash).map_err(Error::io("remove", &trash))?;
    drop(staging);
    // The usage stamp of the toolchain goes too. `zan gc` removes a stamp
    // that is left, so an error here does not matter.
    let _ = fs::remove_file(toolchains.join(format!("{dir}{}", crate::gc::USED)));
    Ok(Removed {
        path: dest,
        receipt,
    })
}

fn not_installed(dirs: &Dirs, name: &Remote) -> Error {
    Error::NotInstalled {
        name: name.to_string(),
        elan: dirs.elan_toolchain(&name.dir_name()),
    }
}

/// Remove a directory tree with read-only files.
///
/// On Unix the files of a directory can be removed when the directory is
/// writable. Windows refuses to remove a read-only file, so zan clears the
/// flag and tries again.
fn remove_tree(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) if cfg!(windows) => {
            make_writable(path)?;
            fs::remove_dir_all(path).map_err(|_| e)
        }
        Err(e) => Err(e),
    }
}

fn make_writable(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() {
        for entry in fs::read_dir(path)? {
            make_writable(&entry?.path())?;
        }
    }
    let mut permissions = meta.permissions();
    if permissions.readonly() && !meta.file_type().is_symlink() {
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(path, permissions)?;
    }
    Ok(())
}
