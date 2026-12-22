//! Remove a toolchain that zan installed.

use std::fs;
use std::path::PathBuf;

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
/// zan releases the directory with [`Store::release`], so the toolchain is
/// gone at once. The objects stay in the store, because other toolchains
/// can use them. The next prune frees the objects that no other toolchain
/// uses. zan never removes a toolchain of elan, and it refuses to remove a
/// toolchain that an elan link points to.
pub fn uninstall(store: &Store, dirs: &Dirs, name: &Remote) -> Result<Removed, Error> {
    let toolchains = store.root().join(TOOLCHAINS);
    let dir = name.dir_name();
    let dest = toolchains.join(&dir);
    if fs::symlink_metadata(&dest).is_err() {
        return Err(not_installed(dirs, name));
    }
    let links = crate::links_to(dirs, &dir);
    if !links.is_empty() {
        return Err(Error::Linked {
            name: name.to_string(),
            links,
        });
    }
    let _lock = LockOptions::exclusive().lock(&toolchains.join(format!("{dir}.lock")), |_| {})?;
    let receipt = Receipt::read(&dest).ok().flatten();
    if store.release(&dest)?.is_none() {
        return Err(not_installed(dirs, name));
    }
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
