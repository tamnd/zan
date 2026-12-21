//! List the installed toolchains.

use std::cmp::Ordering;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use zan_version::LeanRelease;

use crate::dirs::has_lean;
use crate::{Dirs, Error, Receipt};

/// Which tool installed a toolchain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// zan installed it into the store.
    Zan,
    /// elan installed it. zan uses it, and never changes or removes it.
    Elan,
    /// The name is a directory. zan uses it, and never changes or removes it.
    Path,
}

/// A toolchain on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledToolchain {
    /// The canonical name.
    pub name: String,
    /// The directory of the toolchain.
    pub path: PathBuf,
    /// Which tool installed it.
    pub source: Source,
    /// The receipt, for a toolchain that zan installed.
    pub receipt: Option<Receipt>,
}

/// List the toolchains of zan and of elan, by origin, newest first.
///
/// If zan and elan both have a toolchain, the list has zan's copy only.
pub fn installed(dirs: &Dirs) -> Result<Vec<InstalledToolchain>, Error> {
    let mut list = Vec::new();
    for (dir_name, path) in subdirs(&dirs.toolchains())? {
        let receipt = Receipt::read(&path).map_err(Error::io("read", &path))?;
        let name = receipt
            .as_ref()
            .map_or_else(|| zan_version::from_dir_name(&dir_name), |r| r.name.clone());
        list.push(InstalledToolchain {
            name,
            path,
            source: Source::Zan,
            receipt,
        });
    }
    if let Some(elan) = dirs.elan_toolchains() {
        for (dir_name, path) in subdirs(&elan)? {
            let name = zan_version::from_dir_name(&dir_name);
            if has_lean(&path) && !list.iter().any(|t| t.name == name) {
                list.push(InstalledToolchain {
                    name,
                    path,
                    source: Source::Elan,
                    receipt: None,
                });
            }
        }
    }
    list.sort_by(|a, b| compare(&a.name, &b.name));
    Ok(list)
}

/// The order of the list: by origin, then the newest release first.
fn compare(a: &str, b: &str) -> Ordering {
    let split = |s: &str| -> (String, String) {
        match s.split_once(':') {
            Some((origin, release)) => (origin.to_owned(), release.to_owned()),
            None => (String::new(), s.to_owned()),
        }
    };
    let (origin_a, release_a) = split(a);
    let (origin_b, release_b) = split(b);
    origin_a.cmp(&origin_b).then_with(|| {
        LeanRelease::parse(&release_b)
            .partial_cmp(&LeanRelease::parse(&release_a))
            .unwrap_or_else(|| release_b.cmp(&release_a))
    })
}

/// The subdirectories of `dir`, and symlinks to directories. Names that
/// start with `.` are skipped. A missing `dir` has no subdirectories.
fn subdirs(dir: &Path) -> Result<Vec<(String, PathBuf)>, Error> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Error::io("read directory", dir)(e)),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.map_err(Error::io("read directory", dir))?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let path = entry.path();
        if !name.starts_with('.') && path.is_dir() {
            out.push((name, path));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order() {
        let mut names = vec![
            "leanprover/lean4:v4.9.0",
            "leanprover/lean4-nightly:nightly-2026-12-01",
            "leanprover/lean4:v4.37.1",
            "leanprover/lean4:v4.38.0-rc2",
            "leanprover/lean4-nightly:nightly-2026-12-20",
            "leanprover/lean4:v4.38.0",
        ];
        names.sort_by(|a, b| compare(a, b));
        assert_eq!(
            names,
            [
                "leanprover/lean4:v4.38.0",
                "leanprover/lean4:v4.38.0-rc2",
                "leanprover/lean4:v4.37.1",
                "leanprover/lean4:v4.9.0",
                "leanprover/lean4-nightly:nightly-2026-12-20",
                "leanprover/lean4-nightly:nightly-2026-12-01",
            ]
        );
    }
}
