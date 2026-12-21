//! Disk accounting: the bytes that the store uses on disk.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::error::Error;
use crate::maintain::disk_bytes;
use crate::{OBJECTS, TMP, TREES};

/// The disk use of one top-level directory of the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BucketUsage {
    /// The directory name, for example `toolchains-v1`.
    pub name: String,
    /// The disk bytes of the files that zan did not count in an earlier
    /// bucket.
    pub bytes: u64,
    /// The number of those files.
    pub files: u64,
    /// The number of direct subdirectories, for example the number of
    /// toolchains in `toolchains-v1`.
    pub dirs: u64,
}

/// The disk use of a store.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Usage {
    /// The root of the store.
    pub root: PathBuf,
    /// Whether the store exists.
    pub exists: bool,
    /// The disk bytes of all files and directories, each one counted once.
    pub bytes: u64,
    /// The top-level directories, in the order that zan counted them.
    pub buckets: Vec<BucketUsage>,
}

/// Measure the disk use of the store at `root`. The function reads only
/// and does not make a store.
///
/// zan counts the allocated blocks, not the length, so small files count at
/// their real cost. On Unix each inode counts once, so a hard link is
/// never counted twice. A file that is in a toolchain and in `objects-v1`
/// counts in `toolchains-v1`, because zan counts that bucket first. Then
/// come the other buckets in name order, then `objects-v1`, `trees-v1` and
/// `tmp/`. Symlinks are not followed.
pub fn disk_usage(root: &Path) -> Result<Usage, Error> {
    let mut usage = Usage {
        root: root.to_path_buf(),
        ..Usage::default()
    };
    let top = match fs::read_dir(root) {
        Ok(iter) => iter,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(usage),
        Err(e) => return Err(Error::io("read directory", root)(e)),
    };
    usage.exists = true;
    let mut seen = HashSet::new();
    let mut dirs = Vec::new();
    for entry in top {
        let entry = entry.map_err(Error::io("read directory", root))?;
        let path = entry.path();
        let Some(meta) = metadata(&path)? else {
            continue;
        };
        if meta.is_dir() {
            dirs.push(entry.file_name().to_string_lossy().into_owned());
        } else if first_time(&mut seen, &meta) {
            usage.bytes += disk_bytes(&meta);
        }
    }
    dirs.sort_by_key(|name| (rank(name), name.clone()));
    for name in dirs {
        let bucket = measure(&root.join(&name), name, &mut seen)?;
        usage.bytes += bucket.bytes;
        usage.buckets.push(bucket);
    }
    Ok(usage)
}

/// The order of the buckets: toolchains first, the shared objects late.
fn rank(name: &str) -> u8 {
    match name {
        "toolchains-v1" => 0,
        OBJECTS => 2,
        TREES => 3,
        TMP => 4,
        _ => 1,
    }
}

fn measure(dir: &Path, name: String, seen: &mut HashSet<(u64, u64)>) -> Result<BucketUsage, Error> {
    let mut bucket = BucketUsage {
        name,
        bytes: 0,
        files: 0,
        dirs: 0,
    };
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    while let Some((path, depth)) = stack.pop() {
        let Some(meta) = metadata(&path)? else {
            continue;
        };
        if !first_time(seen, &meta) {
            continue;
        }
        bucket.bytes += disk_bytes(&meta);
        if !meta.is_dir() {
            bucket.files += 1;
            continue;
        }
        if depth == 1 {
            bucket.dirs += 1;
        }
        let iter = match fs::read_dir(&path) {
            Ok(iter) => iter,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(Error::io("read directory", path)(e)),
        };
        for entry in iter {
            let entry = entry.map_err(Error::io("read directory", &path))?;
            stack.push((entry.path(), depth + 1));
        }
    }
    Ok(bucket)
}

/// The metadata of a path, or `None` if another process removed it.
fn metadata(path: &Path) -> Result<Option<fs::Metadata>, Error> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io("read the metadata of", path)(e)),
    }
}

/// Whether zan sees this inode for the first time. Other systems than Unix
/// have no stable inode number in std, so each path counts.
#[cfg(unix)]
fn first_time(seen: &mut HashSet<(u64, u64)>, meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (meta.nlink() < 2 && !meta.is_dir()) || seen.insert((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn first_time(_seen: &mut HashSet<(u64, u64)>, _meta: &fs::Metadata) -> bool {
    true
}
