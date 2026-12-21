//! Adopt: turn a directory into objects and a tree without a second copy.

use std::fs::{self, File};
use std::io;
use std::num::NonZero;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;

use crate::error::Error;
use crate::id::ObjectId;
use crate::store::{Store, hash_reader, remove_file};
use crate::tree::{Entry, Tree};

/// The largest number of threads that hash files.
const MAX_THREADS: usize = 8;

/// The result of [`Store::adopt`].
#[derive(Debug, Clone)]
pub struct Adopted {
    /// The tree of the directory. It is in the store.
    pub tree: Tree,
    /// The number of regular files.
    pub files: u64,
    /// The sum of the file sizes in bytes.
    pub bytes: u64,
    /// The number of files that became new objects.
    pub new_objects: u64,
    /// The sum of the sizes of the new objects.
    pub new_bytes: u64,
    /// The number of files that were in the store before. Each one is now a
    /// hard link to the object, and the data is on disk one time only.
    pub shared: u64,
    /// The sum of the sizes of the shared files.
    pub shared_bytes: u64,
    /// The number of files that zan copied, because the file system refused
    /// a hard link.
    pub copies: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Added,
    Shared,
    Copied,
}

struct FileJob {
    rel: String,
    path: PathBuf,
    exec: bool,
}

impl Store {
    /// Make each file of `dir` an object, and write the tree of `dir`.
    ///
    /// `dir` must be on the same file system as the store, for example a
    /// [`crate::Staging`] directory with an extracted archive. zan takes
    /// ownership of the files:
    ///
    /// - A file whose object is not in the store becomes read-only and is
    ///   hard-linked into `objects-v1`. The object keeps the time of the file.
    /// - A file whose object is in the store is replaced with a hard link to
    ///   the object, so the data is on disk one time only.
    /// - If the file system refuses hard links, zan copies the data.
    ///
    /// Directories and symlinks stay as they are. On Unix a file is
    /// executable if any execute bit is set. On other platforms no file is
    /// executable. Use [`Store::publish`] to move `dir` into its place.
    pub fn adopt(&self, dir: &Path) -> Result<Adopted, Error> {
        let (mut entries, jobs) = walk(dir)?;
        let results = self.adopt_files(&jobs)?;
        let mut adopted = Adopted {
            tree: Tree::new(Vec::new())?,
            files: 0,
            bytes: 0,
            new_objects: 0,
            new_bytes: 0,
            shared: 0,
            shared_bytes: 0,
            copies: 0,
        };
        for (job, (id, size, outcome)) in jobs.iter().zip(results) {
            entries.push(Entry::file(job.rel.clone(), id, job.exec));
            adopted.files += 1;
            adopted.bytes += size;
            match outcome {
                Outcome::Added => {
                    adopted.new_objects += 1;
                    adopted.new_bytes += size;
                }
                Outcome::Shared => {
                    adopted.shared += 1;
                    adopted.shared_bytes += size;
                }
                Outcome::Copied => adopted.copies += 1,
            }
        }
        adopted.tree = Tree::new(entries)?;
        self.put_tree(&adopted.tree)?;
        Ok(adopted)
    }

    /// Adopt the files on up to [`MAX_THREADS`] threads. The results are in
    /// the order of `jobs`.
    fn adopt_files(&self, jobs: &[FileJob]) -> Result<Vec<(ObjectId, u64, Outcome)>, Error> {
        let threads = thread::available_parallelism()
            .map_or(1, NonZero::get)
            .clamp(1, MAX_THREADS)
            .min(jobs.len().max(1));
        let next = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let mut results = vec![None; jobs.len()];
        let parts = thread::scope(|scope| {
            let handles: Vec<_> = (0..threads)
                .map(|_| {
                    scope.spawn(|| {
                        let mut done = Vec::new();
                        while !stop.load(Ordering::Relaxed) {
                            let i = next.fetch_add(1, Ordering::Relaxed);
                            let Some(job) = jobs.get(i) else { break };
                            match self.adopt_file(&job.path, job.exec) {
                                Ok(result) => done.push((i, result)),
                                Err(e) => {
                                    stop.store(true, Ordering::Relaxed);
                                    return Err(e);
                                }
                            }
                        }
                        Ok(done)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("an adopt thread does not panic"))
                .collect::<Vec<_>>()
        });
        for part in parts {
            for (i, result) in part? {
                results[i] = Some(result);
            }
        }
        Ok(results
            .into_iter()
            .map(|r| r.expect("each job has a result"))
            .collect())
    }

    fn adopt_file(&self, path: &Path, exec: bool) -> Result<(ObjectId, u64, Outcome), Error> {
        let file = File::open(path).map_err(Error::io("open", path))?;
        let (id, size) = hash_reader(&file).map_err(Error::io("read", path))?;
        let target = self.object_path(&id, exec);
        if target.is_file() {
            drop(file);
            return Ok((id, size, link_existing(&target, path, exec)?));
        }
        set_read_only_path(path, exec)?;
        #[cfg(unix)]
        file.sync_all().map_err(Error::io("sync", path))?;
        drop(file);
        let shard = self.shard(&target)?;
        match fs::hard_link(path, &target) {
            Ok(()) => {
                self.mark_dirty(shard);
                Ok((id, size, Outcome::Added))
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                Ok((id, size, link_existing(&target, path, exec)?))
            }
            Err(_) => {
                let file = File::open(path).map_err(Error::io("open", path))?;
                self.put_reader(file, exec, Some(id))?;
                Ok((id, size, Outcome::Copied))
            }
        }
    }
}

/// Replace the file at `path` with a hard link to the object at `target`.
/// No handle to `path` can be open, because Windows keeps the name of an
/// open file after a delete.
fn link_existing(target: &Path, path: &Path, exec: bool) -> Result<Outcome, Error> {
    if same_file(path, target) {
        return Ok(Outcome::Shared);
    }
    #[cfg(windows)]
    {
        // Windows does not delete a read-only file. This file is not an
        // object, so its attribute can change.
        let mut permissions = fs::metadata(path)
            .map_err(Error::io("read the metadata of", path))?
            .permissions();
        #[expect(
            clippy::permissions_set_readonly_false,
            reason = "the file is about to be deleted"
        )]
        permissions.set_readonly(false);
        fs::set_permissions(path, permissions)
            .map_err(Error::io("set the permissions of", path))?;
    }
    remove_file(path)?;
    if fs::hard_link(target, path).is_ok() {
        return Ok(Outcome::Shared);
    }
    fs::copy(target, path).map_err(Error::io("copy", target))?;
    set_read_only_path(path, exec)?;
    Ok(Outcome::Copied)
}

#[cfg(unix)]
fn same_file(path: &Path, target: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(path), fs::metadata(target)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_file(_path: &Path, _target: &Path) -> bool {
    false
}

#[cfg(unix)]
fn set_read_only_path(path: &Path, exec: bool) -> Result<(), Error> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if exec { 0o555 } else { 0o444 };
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(Error::io("set the permissions of", path))
}

#[cfg(not(unix))]
fn set_read_only_path(path: &Path, _exec: bool) -> Result<(), Error> {
    let mut permissions = fs::metadata(path)
        .map_err(Error::io("read the metadata of", path))?
        .permissions();
    permissions.set_readonly(true);
    fs::set_permissions(path, permissions).map_err(Error::io("set the permissions of", path))
}

/// List the directories, the symlinks and the files under `root`.
fn walk(root: &Path) -> Result<(Vec<Entry>, Vec<FileJob>), Error> {
    let mut entries = Vec::new();
    let mut jobs = Vec::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        for item in fs::read_dir(&dir).map_err(Error::io("read directory", &dir))? {
            let item = item.map_err(Error::io("read directory", &dir))?;
            let path = item.path();
            let name = item
                .file_name()
                .into_string()
                .map_err(|_| Error::NotUtf8(path.clone()))?;
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            let kind = item
                .file_type()
                .map_err(Error::io("read the type of", &path))?;
            if kind.is_dir() {
                entries.push(Entry::dir(rel.clone()));
                stack.push((path, rel));
            } else if kind.is_symlink() {
                let target = fs::read_link(&path).map_err(Error::io("read the symlink", &path))?;
                let target = target
                    .into_os_string()
                    .into_string()
                    .map_err(|_| Error::NotUtf8(path.clone()))?;
                entries.push(Entry::symlink(rel, target.replace('\\', "/")));
            } else if kind.is_file() {
                let exec = is_exec(&item).map_err(Error::io("read the metadata of", &path))?;
                jobs.push(FileJob { rel, path, exec });
            } else {
                return Err(Error::Special(path));
            }
        }
    }
    Ok((entries, jobs))
}

#[cfg(unix)]
fn is_exec(item: &fs::DirEntry) -> io::Result<bool> {
    use std::os::unix::fs::PermissionsExt;
    Ok(item.metadata()?.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "the Unix version reads the metadata and can fail"
)]
fn is_exec(_item: &fs::DirEntry) -> io::Result<bool> {
    Ok(false)
}
