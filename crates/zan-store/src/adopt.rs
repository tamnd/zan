//! Adopt: turn a directory into objects and a tree without a second copy.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::num::NonZero;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;

use zan_fs::crash_point;

use crate::error::Error;
use crate::id::ObjectId;
use crate::store::{State, Step, Store, hash_reader, hook, refresh, remove_file, unique};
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
    /// hard link to the object, or a clone of it (see [`Store::adopt`]), and
    /// the data is on disk one time only.
    pub shared: u64,
    /// The sum of the sizes of the shared files.
    pub shared_bytes: u64,
    /// The number of files that zan copied, because the file system refused
    /// a hard link or a clone.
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
    /// The object id, if the caller knows it.
    known: Option<ObjectId>,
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
    /// - A file whose object was changed by another program, for example an
    ///   editor, replaces the object. The other links to the old object keep
    ///   the change.
    /// - If the file system refuses hard links, zan copies the data.
    ///
    /// On macOS a file that dyld loads ([`zan_fs::loaded_by_dyld`]) is a
    /// clone of its object, not a hard link. A clone shares the data blocks
    /// but is a separate inode, so the program has no second name in
    /// `objects-v1`. If the file system refuses the clone, zan copies the
    /// file. It never makes a hard link for such a file.
    ///
    /// Directories and symlinks stay as they are. On Unix a file is
    /// executable if any execute bit is set. On other platforms no file is
    /// executable. Use [`Store::publish`] to move `dir` into its place.
    pub fn adopt(&self, dir: &Path) -> Result<Adopted, Error> {
        self.adopt_hashed(dir, &HashMap::new())
    }

    /// [`Store::adopt`] with the BLAKE3 of some files, so that zan does not
    /// read them again. The keys are paths relative to `dir` with `/`
    /// separators. An extraction computes the digests while it writes the
    /// files, and a toolchain of 3.4 GiB is then read from disk one time
    /// fewer.
    ///
    /// The caller must make sure that no file changed after it computed the
    /// digest. A wrong digest puts a bad object into the store.
    pub fn adopt_hashed(
        &self,
        dir: &Path,
        known: &HashMap<String, ObjectId>,
    ) -> Result<Adopted, Error> {
        let (mut entries, mut jobs) = walk(dir)?;
        for job in &mut jobs {
            job.known = known.get(&job.rel).copied();
        }
        let results = self.adopt_files(dir, &jobs)?;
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

    /// Adopt the files in three steps, each on up to [`MAX_THREADS`]
    /// threads. The results are in the order of `jobs`.
    ///
    /// 1. Find the object id of each file. A file that becomes a new object
    ///    becomes read-only. Off Linux, and on Linux before 4.17, zan also
    ///    syncs the file here.
    /// 2. On Linux 4.17 and later, sync the file system one time. An `fsync`
    ///    for each of 19,000 files takes minutes on a slow disk, and one
    ///    `syncfs` takes a second. Before 5.8, `syncfs` does not report a
    ///    failed write-back (see [`zan_fs::syncfs_reports_errors`]), so zan
    ///    then opens each new file again and syncs it. After the `syncfs`
    ///    the file has no data to write, so the `fsync` is fast, but it
    ///    still reports an earlier failed write of the file (see
    ///    [`zan_fs::fsync_reports_earlier_errors`]). On a server this took
    ///    about 3 s for a toolchain, and an `fsync` of each file in step 1
    ///    took about 70 s.
    /// 3. Link each file into `objects-v1`, or replace it with a link to the
    ///    object that is there.
    ///
    /// So the data of each object is on the disk before its name is in
    /// `objects-v1`. A store without sync (see [`Store::sync`]) skips the
    /// syncs of steps 1 and 2, and keeps the order.
    fn adopt_files(
        &self,
        dir: &Path,
        jobs: &[FileJob],
    ) -> Result<Vec<(ObjectId, u64, Outcome)>, Error> {
        let each = self.syncs() && !zan_fs::fsync_reports_earlier_errors();
        let prepared = parallel(jobs, |job| self.prepare_file(job, each))?;
        if self.syncs() && !each && prepared.iter().any(|p| p.ready) {
            zan_fs::sync_filesystem(dir)?;
            if !zan_fs::syncfs_reports_errors() {
                let new: Vec<&Path> = jobs
                    .iter()
                    .zip(&prepared)
                    .filter(|(_, p)| p.ready)
                    .map(|(job, _)| job.path.as_path())
                    .collect();
                parallel(&new, |&path| {
                    File::open(path)
                        .and_then(|f| f.sync_all())
                        .map_err(Error::io("sync", path))
                })?;
            }
        }
        let work: Vec<(&FileJob, Prepared)> = jobs.iter().zip(prepared).collect();
        parallel(&work, |(job, prepared)| self.link_file(job, *prepared))
    }

    /// Step 1 of [`Store::adopt_files`].
    fn prepare_file(&self, job: &FileJob, sync: bool) -> Result<Prepared, Error> {
        let (path, exec) = (job.path.as_path(), job.exec);
        let file = File::open(path).map_err(Error::io("open", path))?;
        let (id, size) = match job.known {
            Some(id) => {
                let size = file
                    .metadata()
                    .map_err(Error::io("read the metadata of", path))?
                    .len();
                (id, size)
            }
            None => hash_reader(&file).map_err(Error::io("read", path))?,
        };
        let state = self.object_state(&id, exec, size)?;
        if state == State::Good {
            return Ok(Prepared {
                id,
                size,
                ready: false,
                damaged: false,
            });
        }
        set_read_only_path(path, exec)?;
        if sync && cfg!(unix) {
            file.sync_all().map_err(Error::io("sync", path))?;
        }
        Ok(Prepared {
            id,
            size,
            ready: true,
            damaged: state == State::Damaged,
        })
    }

    /// Step 3 of [`Store::adopt_files`].
    ///
    /// A prune can delete the object between the check and the link. Then
    /// zan links the file as a new object. If another writer was faster, zan
    /// tries again, up to 3 times, and then copies the file. On Windows the
    /// new link, and on all systems a new clone, holds the prune lock until
    /// it is young (see [`Store::name_lock`]).
    fn link_file(
        &self,
        job: &FileJob,
        prepared: Prepared,
    ) -> Result<(ObjectId, u64, Outcome), Error> {
        let (path, exec) = (job.path.as_path(), job.exec);
        let clone = clones(&job.rel, exec);
        let Prepared {
            id,
            size,
            mut ready,
            damaged,
        } = prepared;
        let target = self.object_path(&id, exec);
        if damaged {
            if self.replace_object(path, &target, clone)? {
                return Ok((id, size, Outcome::Added));
            }
            return self.copy_file(path, id, size, exec);
        }
        for _ in 0..3 {
            if target.is_file()
                && let Some(outcome) = self.link_existing(&target, path, exec, clone)?
            {
                return Ok((id, size, outcome));
            }
            if !ready {
                // The object was in the store in step 1, and now it is not,
                // for example because `gc` removed it. Prepare the file the
                // slow way.
                set_read_only_path(path, exec)?;
                if self.syncs() && cfg!(unix) {
                    File::open(path)
                        .and_then(|f| f.sync_all())
                        .map_err(Error::io("sync", path))?;
                }
                ready = true;
            }
            let shard = self.shard(&target)?;
            let linked = {
                // A clone is a new file, but it can keep the times of the
                // file, so it needs the lock and a new time on Unix too.
                let _lock = if clone {
                    self.keep_lock()?
                } else {
                    self.name_lock()?
                };
                hook(Step::Name, &target);
                let linked = share(path, &target, clone);
                if linked.is_ok() {
                    crash_point("adopt-linked");
                    hook(Step::Refresh, &target);
                    if clone {
                        refresh(&target);
                    } else {
                        crate::store::new_name(&target);
                    }
                }
                linked
            };
            match linked {
                Ok(()) => {
                    self.mark_dirty(shard);
                    return Ok((id, size, Outcome::Added));
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(_) => break,
            }
        }
        self.copy_file(path, id, size, exec)
    }

    /// Add a copy of `path` as the object. The file stays as it is.
    fn copy_file(
        &self,
        path: &Path,
        id: ObjectId,
        size: u64,
        exec: bool,
    ) -> Result<(ObjectId, u64, Outcome), Error> {
        let file = File::open(path).map_err(Error::io("open", path))?;
        self.put_reader(file, exec, Some(id))?;
        Ok((id, size, Outcome::Copied))
    }

    /// Replace the file at `path`, which another program changed, with a
    /// link to the object. zan first reads the object. If the store does not
    /// have it, or it is damaged too, the result is `false`, and the file
    /// stays as it is.
    ///
    /// The file changes with one rename. `path` must not be a file that dyld
    /// loads, because that file cannot be a hard link.
    pub fn restore_file(&self, path: &Path, id: &ObjectId, exec: bool) -> Result<bool, Error> {
        match self.verify_object(id, exec) {
            Ok(()) => {}
            Err(Error::Corrupt { .. }) => return Ok(false),
            Err(Error::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                return Ok(false);
            }
            Err(e) => return Err(e),
        }
        let target = self.object_path(id, exec);
        if self.link_existing(&target, path, exec, false)?.is_none() {
            return Ok(false);
        }
        set_read_only_path(path, exec)?;
        Ok(true)
    }

    /// Replace the damaged object at `target` with a link to `path`, or with
    /// a clone. The other links to the damaged file keep it. The result is
    /// `false` if the file system refuses the link or the rename.
    fn replace_object(&self, path: &Path, target: &Path, clone: bool) -> Result<bool, Error> {
        let shard = self.shard(target)?;
        let temp = self.tmp().join(unique("object"));
        if share(path, &temp, clone).is_err() {
            return Ok(false);
        }
        let mut guard = RemoveTemp(Some(temp.clone()));
        let _lock = if clone {
            self.keep_lock()?
        } else {
            self.name_lock()?
        };
        #[allow(
            clippy::disallowed_methods,
            reason = "the caller tries again, and not with the name lock"
        )]
        if fs::rename(&temp, target).is_err() {
            return Ok(false);
        }
        guard.0 = None;
        if clone {
            refresh(target);
        } else {
            crate::store::new_name(target);
        }
        self.mark_dirty(shard);
        Ok(true)
    }

    /// Replace the file at `path` with a hard link to the object at
    /// `target`, or with a clone of it if `clone` is set. No handle to
    /// `path` can be open, because Windows keeps the name of an open file
    /// after a delete.
    ///
    /// zan links the object to a new name next to `path` and renames that
    /// name over `path`, so the data of `path` stays if the object is gone.
    /// The link holds the prune lock shared, so a prune cannot delete the
    /// object between the check and the link. The result is `None` if the
    /// object is not in the store. With `clone`, a hard link of the object
    /// at `path` is replaced too.
    fn link_existing(
        &self,
        target: &Path,
        path: &Path,
        exec: bool,
        clone: bool,
    ) -> Result<Option<Outcome>, Error> {
        if !clone && same_file(path, target) {
            return Ok(Some(Outcome::Shared));
        }
        let temp = path.with_file_name(unique("link"));
        let outcome = {
            let _lock = self.keep_lock()?;
            if !target.is_file() {
                return Ok(None);
            }
            if share(target, &temp, clone).is_ok() {
                // A new link sets the status time on Unix. Windows needs a
                // new creation time. A clone does not change the object.
                if cfg!(windows) || clone {
                    refresh(target);
                }
                Outcome::Shared
            } else {
                // The file system refuses links. The copy is not a link
                // of the object, so the object must be young.
                fs::copy(target, &temp).map_err(Error::io("copy", target))?;
                refresh(target);
                Outcome::Copied
            }
        };
        let mut guard = RemoveTemp(Some(temp.clone()));
        #[cfg(windows)]
        {
            // Windows does not replace a read-only file. This file is not an
            // object, so its attribute can change.
            let mut permissions = fs::metadata(path)
                .map_err(Error::io("read the metadata of", path))?
                .permissions();
            #[expect(
                clippy::permissions_set_readonly_false,
                reason = "the file is about to be replaced"
            )]
            permissions.set_readonly(false);
            fs::set_permissions(path, permissions)
                .map_err(Error::io("set the permissions of", path))?;
        }
        zan_fs::rename(&temp, path).map_err(Error::io("rename", &temp))?;
        guard.0 = None;
        if outcome == Outcome::Copied {
            set_read_only_path(path, exec)?;
        }
        Ok(Some(outcome))
    }
}

/// Whether zan clones the file `rel` instead of a hard link: on macOS, if
/// dyld loads it.
///
/// dyld finds the libraries of a program relative to the path of the
/// program (`@executable_path` and `@loader_path`). If a file of a
/// toolchain and its object are one inode, macOS can give the object path
/// for it. Then dyld looks for the libraries in `objects-v1`. A clone is a
/// separate inode with one name.
fn clones(rel: &str, exec: bool) -> bool {
    cfg!(target_os = "macos") && zan_fs::loaded_by_dyld(rel, exec)
}

/// Give the new name `dst` the data of `src` without a copy: a clone if
/// `clone` is set, else a hard link.
fn share(src: &Path, dst: &Path, clone: bool) -> io::Result<()> {
    if clone {
        zan_fs::LinkMode::Clone
            .link(src, dst)
            .map_err(|e| io::Error::new(e.kind(), e.to_string()))
    } else {
        zan_fs::hard_link(src, dst)
    }
}

/// Deletes a temporary file on drop, unless the path was taken.
struct RemoveTemp(Option<PathBuf>);

impl Drop for RemoveTemp {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = remove_file(&path);
        }
    }
}

/// The result of step 1 of [`Store::adopt_files`].
#[derive(Debug, Clone, Copy)]
struct Prepared {
    id: ObjectId,
    size: u64,
    /// The file is read-only, and synced or waiting for the one `syncfs`.
    ready: bool,
    /// The store has the object, but with another content.
    damaged: bool,
}

/// Run `f` on each item on up to [`MAX_THREADS`] threads. The results are
/// in the order of `items`. After the first error the threads stop.
fn parallel<T: Sync, U: Send>(
    items: &[T],
    f: impl Fn(&T) -> Result<U, Error> + Sync,
) -> Result<Vec<U>, Error> {
    let threads = thread::available_parallelism()
        .map_or(1, NonZero::get)
        .clamp(1, MAX_THREADS)
        .min(items.len().max(1));
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let parts = thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    while !stop.load(Ordering::Relaxed) {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(i) else { break };
                        match f(item) {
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
    let mut results: Vec<Option<U>> = std::iter::repeat_with(|| None).take(items.len()).collect();
    for part in parts {
        for (i, result) in part? {
            results[i] = Some(result);
        }
    }
    Ok(results
        .into_iter()
        .map(|r| r.expect("each item has a result"))
        .collect())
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
pub(crate) fn set_read_only_path(path: &Path, exec: bool) -> Result<(), Error> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if exec { 0o555 } else { 0o444 };
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(Error::io("set the permissions of", path))
}

#[cfg(not(unix))]
pub(crate) fn set_read_only_path(path: &Path, _exec: bool) -> Result<(), Error> {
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
                jobs.push(FileJob {
                    rel,
                    path,
                    exec,
                    known: None,
                });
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
