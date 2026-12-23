//! Disk accounting: the bytes that the store uses on disk.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use crate::error::Error;
use crate::maintain::disk_bytes;
use crate::share::{Groups, sharing};
use crate::{OBJECTS, TMP, TOOLCHAINS, TREES};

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
    /// The part of `bytes` in files that also have a hard link or a clone
    /// outside the store, for example Lake artifacts that a project links.
    /// A removal of the bucket does not free these bytes.
    pub shared: u64,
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
    /// The part of `bytes` in files that also have a hard link or a clone
    /// outside the store.
    pub shared: u64,
    /// The top-level directories, in the order that zan counted them.
    pub buckets: Vec<BucketUsage>,
}

/// The disk use of a directory outside the store, for example a project.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DirUsage {
    /// The directory.
    pub path: PathBuf,
    /// Whether the directory exists.
    pub exists: bool,
    /// The disk bytes of the files and directories that are not in the
    /// store, each one counted once.
    pub own: u64,
    /// The disk bytes of the files that are also in the store: hard links
    /// of store files, and on macOS clones of the files that dyld loads.
    /// A removal of the directory does not free these bytes.
    pub shared: u64,
}

/// Measure the disk use of the store at `root`. The function reads only
/// and does not make a store.
///
/// zan counts the allocated blocks, not the length, so small files count at
/// their real cost. On Unix each inode counts once, so a hard link is
/// never counted twice. On macOS a clone group counts once too, for the
/// files that can be clones (see [`Store::adopt`](crate::Store::adopt)).
/// A file that is in a toolchain and in `objects-v1`
/// counts in `toolchains-v1`, because zan counts that bucket first. Then
/// come the other buckets in name order, then `objects-v1`, `trees-v1` and
/// `tmp/`. Symlinks are not followed.
///
/// A file has a link outside the store if its link count is higher than
/// the number of its links in the store. Its bytes are in `shared`. On
/// systems other than Unix, std gives no link count, so each path counts
/// and `shared` is 0.
pub fn disk_usage(root: &Path) -> Result<Usage, Error> {
    Ok(measure_store(root)?.0)
}

/// The disk use of a store, with the data that the store shares. With it,
/// zan can measure other directories against the store after it has shown
/// the store. [`store_usage`] makes it.
#[derive(Debug)]
pub struct StoreUsage {
    /// The disk use of the store, as [`disk_usage`] gives it.
    pub usage: Usage,
    seen: Seen,
}

/// Measure the store at `root` as [`disk_usage`] does, and keep what
/// [`StoreUsage::measure`] needs to measure other directories.
pub fn store_usage(root: &Path) -> Result<StoreUsage, Error> {
    let (usage, seen) = measure_store(root)?;
    Ok(StoreUsage { usage, seen })
}

impl StoreUsage {
    /// Measure each directory in `dirs`, for example the projects that use
    /// the store. The result is in the order of `dirs`. After each
    /// directory, zan calls `done` with the number of directories done.
    ///
    /// In a directory, a file that is also in the store counts as shared,
    /// and each other file and directory counts as its own. zan does not
    /// follow symlinks, and skips the store if it is in the directory. A
    /// part of the directory that zan cannot read counts as zero bytes. On
    /// macOS zan sees a clone of a store file only for the files that dyld
    /// loads. On systems other than Unix, `shared` is 0.
    pub fn measure(&self, dirs: &[PathBuf], done: &(dyn Fn(usize) + Sync)) -> Vec<DirUsage> {
        // One thread for each directory, up to the number of CPUs.
        let threads = thread::available_parallelism()
            .map_or(1, usize::from)
            .min(dirs.len());
        let next = AtomicUsize::new(0);
        let finished = AtomicUsize::new(0);
        let mut measured: Vec<(usize, DirUsage)> = thread::scope(|scope| {
            let workers: Vec<_> = (0..threads)
                .map(|_| {
                    scope.spawn(|| {
                        let mut measured = Vec::new();
                        loop {
                            let index = next.fetch_add(1, Ordering::Relaxed);
                            let Some(dir) = dirs.get(index) else {
                                return measured;
                            };
                            measured.push((index, measure_dir(dir, &self.usage.root, &self.seen)));
                            done(finished.fetch_add(1, Ordering::Relaxed) + 1);
                        }
                    })
                })
                .collect();
            workers
                .into_iter()
                .flat_map(|worker| {
                    worker
                        .join()
                        .unwrap_or_else(|e| std::panic::resume_unwind(e))
                })
                .collect()
        });
        measured.sort_by_key(|(index, _)| *index);
        measured.into_iter().map(|(_, dir)| dir).collect()
    }
}

fn measure_store(root: &Path) -> Result<(Usage, Seen), Error> {
    let mut usage = Usage {
        root: root.to_path_buf(),
        ..Usage::default()
    };
    let top = match fs::read_dir(root) {
        Ok(iter) => iter,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((usage, Seen::default())),
        Err(e) => return Err(Error::io("read directory", root)(e)),
    };
    usage.exists = true;
    let mut seen = Seen::default();
    let mut dirs = Vec::new();
    for entry in top {
        let entry = entry.map_err(Error::io("read directory", root))?;
        let path = entry.path();
        let Some(meta) = metadata(&path, false)? else {
            continue;
        };
        if meta.is_dir() {
            dirs.push(entry.file_name().to_string_lossy().into_owned());
        } else if seen.first_time(&path, &meta, None, false) {
            usage.bytes += disk_bytes(&meta);
        }
    }
    dirs.sort_by_key(|name| (rank(name), name.clone()));
    for name in dirs {
        let index = usage.buckets.len();
        let bucket = measure(&root.join(&name), name, index, &mut seen)?;
        usage.bytes += bucket.bytes;
        usage.buckets.push(bucket);
    }
    for group in seen.groups.values() {
        if group.here < group.names {
            let (bucket, bytes) = group.value;
            usage.shared += bytes;
            if let Some(bucket) = bucket {
                usage.buckets[bucket].shared += bytes;
            }
        }
    }
    Ok((usage, seen))
}

/// Measure a directory outside the store. `seen` holds the shared data of
/// the store. A store inside the directory does not count.
fn measure_dir(dir: &Path, store: &Path, seen: &Seen) -> DirUsage {
    let mut usage = DirUsage {
        path: dir.to_path_buf(),
        ..DirUsage::default()
    };
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return usage;
    };
    usage.exists = true;
    if dir == store {
        return usage;
    }
    let mut here = Groups::<()>::default();
    add_entry(&mut usage, &mut here, seen, dir, &meta);
    if !meta.is_dir() {
        return usage;
    }
    // The metadata of an entry comes from the open directory, so the
    // kernel does not look up the full path again for each file.
    let mut stack = vec![dir.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(iter) = fs::read_dir(&path) else {
            continue;
        };
        for entry in iter.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let path = entry.path();
            if meta.is_dir() {
                if path == store {
                    continue;
                }
                add_entry(&mut usage, &mut here, seen, &path, &meta);
                stack.push(path);
            } else {
                add_entry(&mut usage, &mut here, seen, &path, &meta);
            }
        }
    }
    usage
}

/// Add one entry of a directory outside the store to `usage`. Data with
/// more than one name counts once.
fn add_entry(
    usage: &mut DirUsage,
    here: &mut Groups<()>,
    seen: &Seen,
    path: &Path,
    meta: &fs::Metadata,
) {
    let bytes = disk_bytes(meta);
    match sharing(path, meta, false) {
        Some(sharing) => {
            if !here.add(&sharing, || ()).0 {
                return;
            }
            if seen.groups.get(&sharing).is_some() {
                usage.shared += bytes;
            } else {
                usage.own += bytes;
            }
        }
        None => usage.own += bytes,
    }
}

/// The order of the buckets: toolchains first, the shared objects late.
fn rank(name: &str) -> u8 {
    match name {
        TOOLCHAINS => 0,
        OBJECTS => 2,
        TREES => 3,
        TMP => 4,
        _ => 1,
    }
}

fn measure(dir: &Path, name: String, index: usize, seen: &mut Seen) -> Result<BucketUsage, Error> {
    let mut bucket = BucketUsage {
        name,
        bytes: 0,
        files: 0,
        dirs: 0,
        shared: 0,
    };
    let objects = bucket.name == OBJECTS;
    let tmp = bucket.name == TMP;
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    while let Some((path, depth)) = stack.pop() {
        let Some(meta) = metadata(&path, tmp)? else {
            continue;
        };
        if !seen.first_time(&path, &meta, Some(index), objects) {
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
            Err(e) if tmp && zan_fs::is_busy(&e) => continue,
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
///
/// On Windows a stat of a file that another process deletes at the same
/// time can fail with "access denied" (see [`zan_fs::symlink_metadata`]).
/// zan tries again. In `tmp/` (`tmp` is true) such a file is a temporary
/// file that is about to go, so it counts as gone at once.
fn metadata(path: &Path, tmp: bool) -> Result<Option<fs::Metadata>, Error> {
    let result = if tmp {
        fs::symlink_metadata(path)
    } else {
        zan_fs::symlink_metadata(path)
    };
    match result {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) if tmp && zan_fs::is_busy(&e) => Ok(None),
        Err(e) => Err(Error::io("read the metadata of", path)(e)),
    }
}

/// The shared data that zan saw: inodes with more than one hard link, and
/// clone groups. The value is the bucket that counted the data, or `None`
/// for the top level, and the disk bytes.
#[derive(Debug, Default)]
struct Seen {
    groups: Groups<(Option<usize>, u64)>,
}

impl Seen {
    /// Record a path, and give whether zan sees its data for the first
    /// time. `objects` tells that the path is in `objects-v1`. Other
    /// systems than Unix have no stable inode number in std, so each path
    /// counts there.
    fn first_time(
        &mut self,
        path: &Path,
        meta: &fs::Metadata,
        bucket: Option<usize>,
        objects: bool,
    ) -> bool {
        match sharing(path, meta, objects) {
            Some(sharing) => self.groups.add(&sharing, || (bucket, disk_bytes(meta))).0,
            None => true,
        }
    }
}
