//! Install a toolchain into the store.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use zan_fetch::{Expected, ExtractOptions, Limits, Sha256};
use zan_fs::LockOptions;
use zan_store::{ObjectId, Store, TreeId};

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
/// On an error nothing is left in `toolchains-v1`.
pub fn install(
    store: &Store,
    client: &zan_http::Client,
    target: &Target<'_>,
    on_event: &mut dyn FnMut(Event),
) -> Result<Outcome, Error> {
    let toolchains = store.root().join(TOOLCHAINS);
    fs::create_dir_all(&toolchains).map_err(Error::io("create directory", &toolchains))?;
    let dir = target.dir_name();
    let dest = toolchains.join(&dir);
    let _lock = LockOptions::exclusive().lock(&toolchains.join(format!("{dir}.lock")), |pid| {
        on_event(Event::Waiting { pid });
    })?;
    if fs::symlink_metadata(&dest).is_ok() {
        return Ok(Outcome::Present(dest));
    }

    let start = Instant::now();
    let staging = store.staging(&format!("install-{dir}"))?;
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
    on_event(Event::Downloading);
    let unpacked = zan_fetch::download_with_progress(
        client,
        &target.url,
        staging.path(),
        &expected,
        &options,
        &mut |progress| on_event(Event::Progress(progress)),
    )?;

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
    let receipt = Receipt {
        name: target.name.to_string(),
        tree,
        files: adopted.files,
        bytes: adopted.bytes,
    };
    let path = staging.path().join(RECEIPT);
    fs::write(&path, receipt.encode()).map_err(Error::io("write", &path))?;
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
