//! The linked toolchains of elan. `elan toolchain link <name> <dir>` makes
//! `$ELAN_HOME/toolchains/<name>` a symlink to `<dir>`. A link can point
//! into `toolchains-v1` of zan, so garbage collection keeps the target and
//! an uninstall refuses to remove it.

use std::fs;
use std::path::{Path, PathBuf};

use zan_version::ToolchainName;

use crate::{Dirs, Error};

/// A link in the toolchains of elan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElanLink {
    /// The name of the link, for example `mybuild`.
    pub name: String,
    /// The link.
    pub path: PathBuf,
    /// The target. A relative target is joined to the directory of the
    /// link.
    pub target: PathBuf,
}

/// The links in the toolchains of elan, sorted by name. A missing
/// directory has no links.
pub fn elan_links(dirs: &Dirs) -> Vec<ElanLink> {
    let Some(dir) = dirs.elan_toolchains() else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut links: Vec<ElanLink> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let path = entry.path();
            link(&dir, name, path)
        })
        .collect();
    links.sort_by(|a, b| a.name.cmp(&b.name));
    links
}

fn link(dir: &Path, name: String, path: PathBuf) -> Option<ElanLink> {
    if name.starts_with('.') || !fs::symlink_metadata(&path).ok()?.file_type().is_symlink() {
        return None;
    }
    let target = dir.join(fs::read_link(&path).ok()?);
    Some(ElanLink { name, path, target })
}

/// The directory name in `toolchains-v1` that a link points to, if it
/// points into the store of zan.
pub(crate) fn store_dir(dirs: &Dirs, link: &ElanLink) -> Option<String> {
    let parent = fs::canonicalize(link.target.parent()?).ok()?;
    if parent != fs::canonicalize(dirs.toolchains()).ok()? {
        return None;
    }
    link.target
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_owned)
}

/// The links of elan that point to `toolchains-v1/<dir>`.
pub fn links_to(dirs: &Dirs, dir: &str) -> Vec<PathBuf> {
    elan_links(dirs)
        .into_iter()
        .filter(|link| store_dir(dirs, link).as_deref() == Some(dir))
        .map(|link| link.path)
        .collect()
}

/// The error for a toolchain that is not on this machine and that zan
/// cannot install. For a linked toolchain of elan whose target is missing,
/// the error says so. Else the name is not a release.
pub fn not_found(dirs: &Dirs, name: &ToolchainName) -> Error {
    if let ToolchainName::Local(local) = name
        && let Some(link) = elan_links(dirs).into_iter().find(|l| l.name == *local)
    {
        let release = store_dir(dirs, &link).map(|dir| zan_version::from_dir_name(&dir));
        return Error::BrokenLink {
            name: local.clone(),
            exists: fs::symlink_metadata(&link.target).is_ok(),
            link: link.path,
            target: link.target,
            release,
        };
    }
    Error::NotRelease(name.to_string())
}
