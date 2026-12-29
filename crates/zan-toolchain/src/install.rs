//! Install a toolchain into the store.

use std::collections::HashMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use zan_fetch::{Expected, ExtractOptions, Limits, Sha256};
use zan_fs::{LockOptions, crash_point};
use zan_store::{Adopted, ObjectId, Staging, Store, TreeId};

use crate::changed::{ChangedSource, changed_sources, restore};
use crate::{Error, RECEIPT, Receipt, TOOLCHAINS, Target};

/// Something that happens during an install, for progress output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// Another process installs the same toolchain. zan waits for it.
    Waiting {
        /// The process id of the other process, if zan knows it.
        pid: Option<u32>,
    },
    /// zan starts the download.
    Downloading,
    /// The first server does not answer, and zan asks the second one.
    SecondServer,
    /// Bytes of the archive arrived.
    Progress(zan_http::Progress),
    /// The download is complete, and zan adds the files to the store.
    Storing,
}

/// A toolchain that zan installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    /// The directory of the toolchain.
    pub path: PathBuf,
    /// The receipt in the toolchain directory.
    pub receipt: Receipt,
    /// The SHA-256 of the archive.
    pub sha256: [u8; 32],
    /// The size of the archive in bytes.
    pub download_size: u64,
    /// The bytes of the files that were in the store before.
    pub shared_bytes: u64,
    /// The bytes of the files that became new objects.
    pub new_bytes: u64,
    /// The number of files that zan copied, because a hard link failed.
    pub copies: u64,
    /// The time from the start of the download to the end of the install.
    pub elapsed: Duration,
}

/// The result of [`install`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// zan installed the toolchain.
    Installed(Installed),
    /// The toolchain was installed before. The value is its directory.
    Present(PathBuf),
    /// The toolchain was installed before, and an editor had changed source
    /// files of Lean in it. They have the right content again.
    Repaired {
        /// The directory of the toolchain.
        path: PathBuf,
        /// The files that zan replaced.
        files: Vec<PathBuf>,
    },
}

/// Where the archive of the toolchain is.
#[derive(Clone, Copy)]
enum Archive<'a> {
    /// At the URL of the target.
    Url(&'a zan_http::Client),
    /// In this file.
    File(&'a Path),
}

/// Install a toolchain into the store.
///
/// zan takes the lock `toolchains-v1/<dir>.lock`, so that two processes do
/// not download the same toolchain. Then it downloads the archive, checks
/// the size and the SHA-256 while it reads, and extracts the files into a
/// staging directory. The files become store objects, and the directory
/// moves to `toolchains-v1/<dir>` with one rename. If the catalogue has the
/// tree of the release, the extracted files must have the same tree.
///
/// If the toolchain is there, zan looks for changed source files (see
/// [`changed_sources`]) and puts the right content back. The content comes
/// from the store. If the object of a file is damaged too, zan downloads the
/// archive again, and each other file of the toolchain stays as it is.
///
/// On an error nothing new is in `toolchains-v1`.
pub fn install(
    store: &Store,
    client: &zan_http::Client,
    target: &Target<'_>,
    on_event: &mut dyn FnMut(Event),
) -> Result<Outcome, Error> {
    install_until(store, client, target, &AtomicBool::new(false), on_event)
}

/// The same as [`install`], but the install stops when `stop` becomes
/// true. Then the result is [`Error::Stopped`].
///
/// zan looks at `stop` while it waits for the lock, before each read of
/// the download, before it adds the files to the store, and before the
/// rename. The staging directory is deleted, and the lock is free when
/// this returns, so a process that waits for the lock installs the
/// toolchain itself.
pub fn install_until(
    store: &Store,
    client: &zan_http::Client,
    target: &Target<'_>,
    stop: &AtomicBool,
    on_event: &mut dyn FnMut(Event),
) -> Result<Outcome, Error> {
    install_from(store, Archive::Url(client), target, stop, on_event)
}

/// The same as [`install`], but the archive is in the file `archive`, for
/// example from a bundle of `zan pack`, and zan uses no network. The checks
/// are the same: the size and the SHA-256 of the catalogue, and the tree of
/// the release if the catalogue has it.
pub fn install_file(
    store: &Store,
    archive: &Path,
    target: &Target<'_>,
    on_event: &mut dyn FnMut(Event),
) -> Result<Outcome, Error> {
    let from = Archive::File(archive);
    install_from(store, from, target, &AtomicBool::new(false), on_event)
}

fn install_from(
    store: &Store,
    from: Archive<'_>,
    target: &Target<'_>,
    stop: &AtomicBool,
    on_event: &mut dyn FnMut(Event),
) -> Result<Outcome, Error> {
    let stopped = |e: Error| {
        if stop.load(Ordering::Acquire) {
            Error::Stopped(target.name.to_string())
        } else {
            e
        }
    };
    let toolchains = store.root().join(TOOLCHAINS);
    fs::create_dir_all(&toolchains).map_err(Error::io("create directory", &toolchains))?;
    let dir = target.dir_name();
    let dest = toolchains.join(&dir);
    let lock = toolchains.join(format!("{dir}.lock"));
    let _lock = LockOptions::exclusive()
        .lock_until(&lock, stop, |pid| on_event(Event::Waiting { pid }))
        .map_err(|e| stopped(Error::store_lock(e)))?;
    if fs::symlink_metadata(&dest).is_ok() {
        return repair(store, from, target, dest, stop, on_event).map_err(stopped);
    }

    let start = Instant::now();
    let (staging, adopted) = fetch(store, from, target, stop, on_event).map_err(stopped)?;
    if stop.load(Ordering::Acquire) {
        return Err(Error::Stopped(target.name.to_string()));
    }
    crash_point("install-adopted");
    let receipt = Receipt {
        name: target.name.to_string(),
        tree: adopted.tree.id(),
        files: adopted.files,
        bytes: adopted.bytes,
    };
    let path = staging.path().join(RECEIPT);
    fs::write(&path, receipt.encode()).map_err(Error::io("write", &path))?;
    crash_point("install-receipt");
    store.publish_tree(staging, &dest, &adopted.tree)?;
    crate::gc::mark_used_in(&toolchains, &dir);

    Ok(Outcome::Installed(Installed {
        path: dest,
        receipt,
        sha256: target.sha256,
        download_size: target.asset.size,
        shared_bytes: adopted.shared_bytes,
        new_bytes: adopted.new_bytes,
        copies: adopted.copies,
        elapsed: start.elapsed(),
    }))
}

/// Put the right content back at the changed source files of the toolchain
/// in `dest`. The caller holds the lock of the toolchain.
fn repair(
    store: &Store,
    from: Archive<'_>,
    target: &Target<'_>,
    dest: PathBuf,
    stop: &AtomicBool,
    on_event: &mut dyn FnMut(Event),
) -> Result<Outcome, Error> {
    let (tree, changed) = changed_in(store, &dest);
    if changed.is_empty() {
        return Ok(Outcome::Present(dest));
    }
    let files = changed.iter().map(|file| file.path.clone()).collect();
    let left = restore(store, changed)?;
    if !left.is_empty() {
        // The download replaces the damaged objects.
        let (_staging, adopted) = fetch(store, from, target, stop, on_event)?;
        if store.syncs() {
            store.flush()?;
        }
        if !restore(store, left)?.is_empty() {
            return Err(Error::TreeMismatch {
                name: target.name.to_string(),
                expected: tree,
                actual: adopted.tree.id().to_hex(),
            });
        }
    }
    Ok(Outcome::Repaired { path: dest, files })
}

/// The tree in the receipt of the toolchain in `dir`, and its changed
/// source files. A toolchain with no receipt or no tree has none.
fn changed_in(store: &Store, dir: &Path) -> (String, Vec<ChangedSource>) {
    let Ok(Some(receipt)) = Receipt::read(dir) else {
        return Default::default();
    };
    let changed = store
        .tree(&receipt.tree)
        .map_or_else(|_| Vec::new(), |tree| changed_sources(dir, &tree));
    (receipt.tree.to_hex(), changed)
}

/// Unpack the archive into a staging directory, and make its files store
/// objects. When `stop` becomes true, the result is an error.
fn fetch(
    store: &Store,
    from: Archive<'_>,
    target: &Target<'_>,
    stop: &AtomicBool,
    on_event: &mut dyn FnMut(Event),
) -> Result<(Staging, Adopted), Error> {
    let staging = store.staging(&format!("install-{}", target.dir_name()))?;
    let expected = Expected {
        sha256: Some(Sha256(target.sha256)),
        size: Some(target.asset.size),
    };
    // A store that syncs does so before it links the files, so the disk
    // can write each file while the next ones unpack.
    let mut options = ExtractOptions {
        start_write: store.syncs(),
        ..ExtractOptions::default()
    };
    if let Some(unpacked) = target.asset.unpacked {
        // The limit counts the top-level directory of the archive too.
        options.limits = Limits::exact(u64::from(unpacked.entries) + 1, unpacked.size);
    } else {
        options.limits = Limits::for_archive(target.asset.size);
    }
    if let Archive::Url(_) = from {
        on_event(Event::Downloading);
    }
    let unpacked = match from {
        Archive::Url(client) => target.on_a_server(client, |url| {
            if url != target.url {
                on_event(Event::SecondServer);
            }
            zan_fetch::download_until(
                client,
                url,
                staging.path(),
                &expected,
                &options,
                stop,
                &mut |progress| on_event(Event::Progress(progress)),
            )
        })?,
        Archive::File(archive) => {
            let file = File::open(archive).map_err(Error::io("open", archive))?;
            zan_fetch::unpack(file, staging.path(), &expected, &options)?
        }
    };
    if stop.load(Ordering::Acquire) {
        return Err(Error::Stopped(target.name.to_string()));
    }

    crash_point("install-unpacked");

    on_event(Event::Storing);
    let known: HashMap<String, ObjectId> = unpacked
        .summary
        .blake3
        .into_iter()
        .map(|(path, digest)| (path, ObjectId(digest)))
        .collect();
    let adopted = store.adopt_hashed(staging.path(), &known)?;
    let tree = adopted.tree.id();
    if let Some(unpacked) = target.asset.unpacked
        && tree != TreeId(unpacked.tree)
    {
        return Err(Error::TreeMismatch {
            name: target.name.to_string(),
            expected: TreeId(unpacked.tree).to_hex(),
            actual: tree.to_hex(),
        });
    }
    Ok((staging, adopted))
}
