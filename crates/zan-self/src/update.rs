//! `zan self update`.

use std::path::{Path, PathBuf};

use zan_http::Client;

use crate::replace::install_binary;
use crate::{Error, Source, TARGET, Version, load_receipt, lock};

/// The options of [`update`].
#[derive(Debug, Clone, Default)]
pub struct UpdateOptions {
    /// Install this version, even if it is older. Without it, zan installs
    /// the newest release.
    pub version: Option<Version>,
    /// Find the version, but do not download or change anything.
    pub dry_run: bool,
}

/// What [`update`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    /// The version before the update.
    pub from: Version,
    /// The version after the update. It is the same as `from` if zan is up
    /// to date.
    pub to: Version,
    /// The binary that zan replaced, or would replace in a dry run.
    pub binary: PathBuf,
    /// The proxies that zan linked to the new binary.
    pub relinked: Vec<PathBuf>,
    /// The proxies that zan did not change.
    pub kept: Vec<PathBuf>,
    /// The archive that zan downloaded. It is empty if zan did not download.
    pub asset: String,
    /// The SHA-256 of the archive. It is empty if zan did not download.
    pub sha256: String,
    /// The mirror that gave the release, if GitHub did not answer.
    pub mirror: Option<String>,
    /// The run was a dry run.
    pub dry_run: bool,
}

impl Update {
    /// The new version is older than the old one.
    pub fn is_downgrade(&self) -> bool {
        self.to < self.from
    }

    /// zan changed nothing, because the installed version is the wanted one.
    pub fn is_up_to_date(&self) -> bool {
        self.to == self.from
    }
}

/// Update the zan that runs as `exe` and that has its receipt in `home`.
///
/// `current` is the version of the running zan. zan asks `source` for the
/// newest release, or uses `options.version`. It downloads the archive,
/// checks its SHA-256, checks that the new binary runs, and then replaces the
/// binary and its proxies. At the end it writes the new version in the
/// receipt.
pub fn update(
    client: &Client,
    source: &Source,
    home: &Path,
    exe: &Path,
    current: &Version,
    options: &UpdateOptions,
) -> Result<Update, Error> {
    let target = TARGET.ok_or(Error::UnsupportedTarget)?;
    let _lock = lock(home)?;
    let (mut receipt, receipt_path) = load_receipt(home, exe, false)?;
    let to = match &options.version {
        Some(version) => version.clone(),
        None => source.latest(client, target, current)?,
    };
    let mut update = Update {
        from: current.clone(),
        to: to.clone(),
        binary: receipt.binary_path(),
        relinked: Vec::new(),
        kept: Vec::new(),
        asset: String::new(),
        sha256: String::new(),
        mirror: None,
        dry_run: options.dry_run,
    };
    if options.dry_run || to == *current {
        return Ok(update);
    }
    let release = source.download(client, &to, target)?;
    let replaced = install_binary(&receipt, &release.binary, &to)?;
    receipt.version = to.to_string();
    receipt.save(&receipt_path)?;
    update.relinked = replaced.relinked;
    update.kept = replaced.kept;
    update.asset = release.asset;
    update.sha256 = release.sha256.to_string();
    update.mirror = release.mirror;
    Ok(update)
}
