//! The store root, objects, trees and staging directories.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use zan_fs::{AtomicOptions, LockFile, LockOptions, crash_point};

use crate::adopt::set_read_only_path;
use crate::error::Error;
use crate::id::{ObjectId, TreeId};
use crate::tree::{Node, Tree};
use crate::{OBJECTS, PRUNE_LOCK, TMP, TREES, VERSION};

/// The modification time of an object that zan wrote from a stream, in
/// seconds after the Unix epoch: 2000-01-01T00:00:00Z. No tool can take a
/// fixed time as a sign of change.
pub const OBJECT_MTIME: u64 = 946_684_800;

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// An open store.
///
/// A `Store` is `Sync`. Many threads can add objects at the same time. Many
/// processes can use one store at the same time, because each object and
/// each tree appears with one rename and never changes after that.
#[derive(Debug)]
pub struct Store {
    root: PathBuf,
    objects: PathBuf,
    trees: PathBuf,
    tmp: PathBuf,
    dirty: Mutex<BTreeSet<PathBuf>>,
    sync: bool,
}

/// An object in the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Object {
    /// The BLAKE3-256 of the bytes.
    pub id: ObjectId,
    /// Whether the object is executable.
    pub exec: bool,
    /// The size in bytes.
    pub size: u64,
    /// Whether this call added the object. It is `false` if the object was
    /// in the store before.
    pub added: bool,
}

impl Store {
    /// Open the store at `root`. If there is no store, make one.
    ///
    /// A new store gets `CACHEDIR.TAG`, a `.gitignore` with `*`, an empty
    /// `.git` file that stops directory walkers, the lock files `.lock` and
    /// `.prune.lock`, the `tmp/`, `objects-v1/` and `trees-v1/` directories
    /// and, last, the `VERSION` file. If a store has a higher version, the
    /// result is [`Error::TooNew`].
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, Error> {
        let root = root.into();
        let version = root.join("VERSION");
        match fs::read_to_string(&version) {
            Ok(text) => check_version(&text)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                init(&root).map_err(|e| e.of_new_store(&root))?;
            }
            Err(e) => return Err(Error::io("read", version)(e)),
        }
        Ok(Self {
            objects: root.join(OBJECTS),
            trees: root.join(TREES),
            tmp: root.join(TMP),
            root,
            dirty: Mutex::new(BTreeSet::new()),
            sync: true,
        })
    }

    /// Whether [`Store::adopt`], [`Store::put_tree`] and [`Store::publish`]
    /// wait until the data is on the disk. The default is `true`.
    ///
    /// With `false`, zan does not sync the files, the directories or the
    /// file system. The hash checks and the order of the renames do not
    /// change, and readers see the same data, from the page cache. This is
    /// only for a machine that nobody uses after the job, such as a CI
    /// runner: after a power loss the store can have damaged files, and
    /// `zan doctor --deep` finds them.
    #[must_use]
    pub fn sync(mut self, sync: bool) -> Self {
        self.sync = sync;
        self
    }

    /// Whether this store syncs. See [`Store::sync`].
    pub fn syncs(&self) -> bool {
        self.sync
    }

    /// The root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The `tmp/` directory. It is on the same file system as the store.
    pub fn tmp(&self) -> &Path {
        &self.tmp
    }

    /// The path of an object: `objects-v1/<first 2 digits>/<id>`, with the
    /// suffix `.x` for an executable object. A hard link shares the mode of
    /// the file, so the executable and the plain copy of the same bytes are
    /// two objects.
    pub fn object_path(&self, id: &ObjectId, exec: bool) -> PathBuf {
        let hex = id.to_hex();
        let name = if exec {
            format!("{hex}.x")
        } else {
            hex.clone()
        };
        self.objects.join(&hex[..2]).join(name)
    }

    /// The path of a tree: `trees-v1/<id>.tree`.
    pub fn tree_path(&self, id: &TreeId) -> PathBuf {
        self.trees.join(format!("{id}.tree"))
    }

    /// Whether the store has the object.
    pub fn has_object(&self, id: &ObjectId, exec: bool) -> bool {
        fs::symlink_metadata(self.object_path(id, exec)).is_ok_and(|m| m.is_file())
    }

    /// Whether the store has the tree.
    pub fn has_tree(&self, id: &TreeId) -> bool {
        fs::symlink_metadata(self.tree_path(id)).is_ok_and(|m| m.is_file())
    }

    /// Add the bytes as an object.
    pub fn put_bytes(&self, bytes: &[u8], exec: bool) -> Result<Object, Error> {
        let id = ObjectId::of(bytes);
        if self.reuse_object(&id, exec, bytes.len() as u64)? {
            return Ok(Object {
                id,
                exec,
                size: bytes.len() as u64,
                added: false,
            });
        }
        self.put_reader(bytes, exec, Some(id))
    }

    /// Add the bytes of a reader as an object.
    ///
    /// zan writes the bytes to a new file in `tmp/` and computes the BLAKE3
    /// in the same pass. If `expect` is set and the id is different, zan
    /// deletes the file and returns [`Error::Mismatch`]. Otherwise zan syncs
    /// the file, makes it read-only, sets its time to [`OBJECT_MTIME`] and
    /// renames it into `objects-v1`. Call [`Store::flush`] before a tree that
    /// uses the object becomes visible.
    pub fn put_reader<R: Read>(
        &self,
        mut reader: R,
        exec: bool,
        expect: Option<ObjectId>,
    ) -> Result<Object, Error> {
        let (file, part) = self.part_file()?;
        let mut guard = Remove(Some(part.clone()));
        // Locals drop in the reverse order, so after an error the file
        // closes before the guard deletes the part. On Windows a delete of
        // an open file leaves it "delete pending", and a prune of another
        // process can then not open or remove it.
        let mut file = file;
        let mut hasher = blake3::Hasher::new();
        let mut buf = vec![0u8; 256 * 1024];
        let mut size = 0u64;
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(Error::io("read the data for", &part)(e)),
            };
            hasher.update(&buf[..n]);
            file.write_all(&buf[..n])
                .map_err(Error::io("write", &part))?;
            size += n as u64;
        }
        let id = ObjectId::from(hasher.finalize());
        if let Some(expected) = expect
            && expected != id
        {
            drop(file);
            return Err(Error::Mismatch {
                expected,
                actual: id,
            });
        }
        if self.reuse_object(&id, exec, size)? {
            drop(file);
            return Ok(Object {
                id,
                exec,
                size,
                added: false,
            });
        }
        file.sync_all().map_err(Error::io("sync", &part))?;
        file.set_modified(UNIX_EPOCH + Duration::from_secs(OBJECT_MTIME))
            .map_err(Error::io("set the time of", &part))?;
        set_read_only(&file, exec).map_err(Error::io("set the permissions of", &part))?;
        drop(file);
        crash_point("object-written");
        let added = self.commit_object(&part, &id, exec, size)?;
        guard.0 = None;
        Ok(Object {
            id,
            exec,
            size,
            added,
        })
    }

    /// If the store has the object, make it young (see [`refresh`]) and
    /// return `true`. A prune keeps each object whose status changed in its
    /// grace period, so the object stays while the caller links it into a
    /// new tree. The check and the refresh hold the prune lock shared, so a
    /// prune cannot delete the object between them. A new object needs no
    /// lock. The result is also `false` for a damaged object (see
    /// [`Store::object_state`]), and the caller then replaces it.
    fn reuse_object(&self, id: &ObjectId, exec: bool, size: u64) -> Result<bool, Error> {
        if self.object_state(id, exec, size)? != State::Good {
            return Ok(false);
        }
        let _lock = self.keep_lock()?;
        if self.has_object(id, exec) {
            let path = self.object_path(id, exec);
            hook(Step::Refresh, &path);
            refresh(&path);
            return Ok(true);
        }
        Ok(false)
    }

    /// Whether the store has the object, and whether another program changed
    /// it. `size` is the size of the content of `id`.
    ///
    /// Each object is read-only. An editor that saves a file of a toolchain
    /// makes it writable first, and the file is a hard link to the object. So
    /// zan reads an object again only if it is writable or has another size.
    /// If the content is right, zan makes the object read-only again.
    pub(crate) fn object_state(
        &self,
        id: &ObjectId,
        exec: bool,
        size: u64,
    ) -> Result<State, Error> {
        let path = self.object_path(id, exec);
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => meta,
            _ => return Ok(State::Missing),
        };
        let mut permissions = meta.permissions();
        if permissions.readonly() && meta.len() == size {
            return Ok(State::Good);
        }
        match self.verify_object(id, exec) {
            Ok(()) => {
                // An object of another user stays writable, and the next
                // install reads it again.
                let _ = set_read_only_path(&path, exec);
                Ok(State::Good)
            }
            Err(Error::Corrupt { .. }) => {
                // Windows does not replace a read-only file.
                if cfg!(windows) && permissions.readonly() {
                    #[expect(
                        clippy::permissions_set_readonly_false,
                        reason = "the object is about to be replaced"
                    )]
                    permissions.set_readonly(false);
                    fs::set_permissions(&path, permissions)
                        .map_err(Error::io("set the permissions of", &path))?;
                }
                Ok(State::Damaged)
            }
            Err(Error::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                Ok(State::Missing)
            }
            Err(e) => Err(e),
        }
    }

    /// [`Store::reuse_object`] for a tree at `path`.
    fn reuse_tree(&self, path: &Path) -> Result<bool, Error> {
        if !path.is_file() {
            return Ok(false);
        }
        let _lock = self.keep_lock()?;
        if path.is_file() {
            hook(Step::Refresh, path);
            refresh(path);
            return Ok(true);
        }
        Ok(false)
    }

    /// Take the prune lock shared. While a writer holds it, no prune deletes
    /// an object or a tree. Hold it only for a check and a refresh or a
    /// link, because a prune waits for it.
    ///
    /// The result is `None` if the user cannot write the store and the store
    /// has no lock file. Then no prune of this user can delete from it
    /// either.
    pub(crate) fn keep_lock(&self) -> Result<Option<LockFile>, Error> {
        match LockOptions::shared().lock(&self.root.join(PRUNE_LOCK), |_| {}) {
            Ok(lock) => Ok(Some(lock)),
            Err(e) if e.is_not_writable() => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Take the prune lock shared for a new name in the store, on Windows
    /// only. Windows can give a new name an old creation time (see
    /// [`new_name`]), and zan sets a new time only after the rename or the
    /// link. While the lock is held, a prune cannot see the old time and
    /// delete the object. On Unix the rename or the link itself sets a new
    /// status time, so the result there is `None`.
    pub(crate) fn name_lock(&self) -> Result<Option<LockFile>, Error> {
        if cfg!(windows) {
            self.keep_lock()
        } else {
            Ok(None)
        }
    }

    /// Move a finished file to its object path. The file must have the
    /// content of `id` and must be read-only. Returns `false` if the object
    /// was in the store before, and then the file is deleted. In both cases
    /// the object is young when this returns. A damaged object is replaced.
    fn commit_object(
        &self,
        file: &Path,
        id: &ObjectId,
        exec: bool,
        size: u64,
    ) -> Result<bool, Error> {
        let target = self.object_path(id, exec);
        let shard = self.shard(&target)?;
        let mut waits = zan_fs::BusyWait::new();
        loop {
            let renamed = {
                let _lock = self.name_lock()?;
                hook(Step::Name, &target);
                #[allow(
                    clippy::disallowed_methods,
                    reason = "this loop waits, but not with the name lock"
                )]
                let renamed = fs::rename(file, &target);
                if renamed.is_ok() {
                    crash_point("object-named");
                    hook(Step::Refresh, &target);
                    new_name(&target);
                }
                renamed
            };
            let error = match renamed {
                Ok(()) => {
                    self.mark_dirty(shard);
                    return Ok(true);
                }
                Err(e) => e,
            };
            // On Windows a rename onto a read-only file fails. The object is
            // there, and its content is the same.
            if self.reuse_object(id, exec, size)? {
                remove_file(file)?;
                return Ok(false);
            }
            // The object is gone. On Windows its name stays until each
            // process that has it open closes it, and a rename onto it then
            // fails. Try again for a short time.
            if !zan_fs::is_busy(&error) || !waits.wait() {
                return Err(Error::io("rename", file)(error));
            }
        }
    }

    /// Make the shard directory of an object path, and return it.
    pub(crate) fn shard<'p>(&self, target: &'p Path) -> Result<&'p Path, Error> {
        let shard = target.parent().expect("an object path has a shard");
        match fs::create_dir(shard) {
            Ok(()) => self.mark_dirty(&self.objects),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(shard).map_err(Error::io("create directory", shard))?;
                self.mark_dirty(&self.objects);
            }
            Err(e) => return Err(Error::io("create directory", shard)(e)),
        }
        Ok(shard)
    }

    /// Remember that a directory has a new entry and must be synced.
    pub(crate) fn mark_dirty(&self, dir: &Path) {
        let mut dirty = self
            .dirty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !dirty.contains(dir) {
            dirty.insert(dir.to_path_buf());
        }
    }

    /// Sync each directory that got a new object since the last flush. One
    /// sync for each directory is enough for many objects.
    pub fn flush(&self) -> Result<(), Error> {
        let dirs = std::mem::take(
            &mut *self
                .dirty
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for dir in &dirs {
            zan_fs::sync_dir(dir)?;
        }
        Ok(())
    }

    /// Write a tree to `trees-v1/<id>.tree`, if it is not there.
    pub fn put_tree(&self, tree: &Tree) -> Result<TreeId, Error> {
        let id = tree.id();
        let path = self.tree_path(&id);
        if !self.reuse_tree(&path)? {
            self.write_tree(tree, &path)?;
        }
        Ok(id)
    }

    /// Write a tree to `path`. The tree is young when this returns, also if
    /// another writer put it first.
    fn write_tree(&self, tree: &Tree, path: &Path) -> Result<(), Error> {
        fs::create_dir_all(&self.trees).map_err(Error::io("create directory", &self.trees))?;
        let mut file = AtomicOptions::new()
            .mode(0o444)
            .sync(self.sync)
            .sync_dir(self.sync)
            .staging(&self.tmp)
            .create(path)?;
        file.write_all(&tree.encode())
            .map_err(Error::io("write", file.temp_path()))?;
        let committed = {
            let _lock = self.name_lock()?;
            hook(Step::Name, path);
            crash_point("tree-written");
            let committed = file.commit();
            if committed.is_ok() {
                crash_point("tree-named");
                hook(Step::Refresh, path);
                new_name(path);
            }
            committed
        };
        match committed {
            Ok(()) => Ok(()),
            // On Windows a rename onto a read-only file fails. Another
            // writer put the same tree first.
            Err(_) if self.reuse_tree(path)? => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Read a tree and check that its content has the BLAKE3 of its name.
    pub fn tree(&self, id: &TreeId) -> Result<Tree, Error> {
        let path = self.tree_path(id);
        let bytes = fs::read(&path).map_err(Error::io("read", &path))?;
        let actual = TreeId::of(&bytes);
        if actual != *id {
            return Err(Error::Corrupt {
                path,
                actual: actual.to_hex(),
            });
        }
        Ok(Tree::decode(&bytes)?)
    }

    /// Read an object again and check that its content has the BLAKE3 of its
    /// name.
    pub fn verify_object(&self, id: &ObjectId, exec: bool) -> Result<(), Error> {
        let path = self.object_path(id, exec);
        let file = File::open(&path).map_err(Error::io("open", &path))?;
        let (actual, _) = hash_reader(file).map_err(Error::io("read", &path))?;
        if actual == *id {
            Ok(())
        } else {
            Err(Error::Corrupt {
                path,
                actual: actual.to_hex(),
            })
        }
    }

    /// Make a new empty directory in `tmp/`. The directory is deleted when
    /// the value is dropped, unless it was published.
    pub fn staging(&self, name: &str) -> Result<Staging, Error> {
        fs::create_dir_all(&self.tmp).map_err(Error::io("create directory", &self.tmp))?;
        loop {
            let path = self.tmp.join(unique(name));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Staging::new(path)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(Error::io("create directory", path)(e)),
            }
        }
    }

    /// Make the staging directory appear at `dest` with one rename.
    ///
    /// zan first makes the names of the new objects and the directories of
    /// the staging tree durable (see `Store::sync_names`), so that after
    /// the rename the tree and all its objects are on disk (unless the store
    /// does not sync, see [`Store::sync`]). If `dest` exists, the result is
    /// [`Error::Exists`] and the staging directory is deleted. `dest` must be
    /// on the same file system as the store.
    pub fn publish(&self, staging: Staging, dest: &Path) -> Result<(), Error> {
        self.publish_with(staging, dest, None)
    }

    /// Make the staging directory appear at `dest` with one rename, and keep
    /// `tree` and its objects in the store until then.
    ///
    /// The tree of the staging directory has no root until `dest` exists.
    /// The syncs of [`Store::publish`] can take longer than the grace period
    /// of a prune, and then a prune can delete the tree or an object that
    /// has no other hard link. So after the syncs zan takes the prune lock
    /// shared, makes the tree and each object of it young again, puts back
    /// what a prune deleted from the files in the staging directory, and
    /// renames the directory before it releases the lock.
    pub fn publish_tree(&self, staging: Staging, dest: &Path, tree: &Tree) -> Result<(), Error> {
        self.publish_with(staging, dest, Some(tree))
    }

    fn publish_with(
        &self,
        staging: Staging,
        dest: &Path,
        tree: Option<&Tree>,
    ) -> Result<(), Error> {
        let path = staging.path().to_path_buf();
        if self.sync {
            self.sync_names(&path)?;
        }
        crash_point("publish-synced");
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(Error::io("create directory", parent))?;
        }
        let lock = match tree {
            Some(tree) => {
                let lock = self.keep_lock()?;
                if self.renew(tree, &path)? && self.sync {
                    self.flush()?;
                }
                lock
            }
            None => None,
        };
        if fs::symlink_metadata(dest).is_ok() {
            return Err(Error::Exists(dest.to_path_buf()));
        }
        crash_point("publish-renewed");
        let renamed = zan_fs::rename(&path, dest);
        drop(lock);
        match renamed {
            Ok(()) => {
                crash_point("publish-renamed");
                staging.keep();
                if let Some(parent) = dest.parent().filter(|_| self.sync) {
                    zan_fs::sync_dir(parent)?;
                }
                Ok(())
            }
            Err(_) if fs::symlink_metadata(dest).is_ok() => Err(Error::Exists(dest.to_path_buf())),
            Err(e) => Err(Error::io("rename", path)(e)),
        }
    }

    /// Make the new names durable before the rename of `staging`: the names
    /// of the new objects, and the files and directories of `staging`.
    ///
    /// On Linux 5.8 and later, zan runs one `syncfs` for each file system
    /// (usually one), in place of one `fsync` for each directory. A
    /// toolchain has about 900 directories, and their `fsync` calls take
    /// seconds on a slow or busy disk. On other systems, on older kernels
    /// (where `syncfs` does not report a failed write-back) and when a
    /// `syncfs` fails, zan syncs each directory.
    ///
    /// The order of an install, and why a crash at each step is safe:
    ///
    /// 1. zan extracts the files into `staging`. Nothing in `objects-v1`,
    ///    `trees-v1` or `toolchains-v1` has a new name yet.
    /// 2. [`Store::adopt`] syncs the data of the files (one `syncfs` on
    ///    Linux) and only then links each file into `objects-v1`. So each
    ///    name in `objects-v1` points to data that is on the disk. After a
    ///    crash a new name can be missing, but it is never there with
    ///    damaged data.
    /// 3. [`Store::put_tree`] writes the tree with its own syncs. A tree
    ///    whose objects lost their names after a crash is not damaged: a
    ///    later install puts the objects back.
    /// 4. This function makes the names of step 2 and the directories of
    ///    `staging` durable. With `syncfs` it also writes the data of the
    ///    files that came after step 2, such as the receipt.
    /// 5. The rename makes `staging` appear at its destination, and zan
    ///    syncs the parent. After a crash before this sync, the destination
    ///    is missing or complete.
    fn sync_names(&self, staging: &Path) -> Result<(), Error> {
        let dirs = std::mem::take(
            &mut *self
                .dirty
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        if sync_file_systems(staging, &dirs) {
            return Ok(());
        }
        for dir in &dirs {
            zan_fs::sync_dir(dir)?;
        }
        sync_tree(staging)
    }

    /// Make `tree` and each of its objects young, and put back the tree or
    /// an object that is not in the store. `dir` has the files of the tree.
    /// The caller holds the prune lock shared. The result is `true` if an
    /// object came back, so that the caller syncs its directory.
    fn renew(&self, tree: &Tree, dir: &Path) -> Result<bool, Error> {
        let mut added = false;
        for entry in tree.entries() {
            let Node::File { object, exec } = entry.node else {
                continue;
            };
            let path = self.object_path(&object, exec);
            if path.is_file() {
                refresh(&path);
                continue;
            }
            let source = crate::checkout::join(dir, &entry.path);
            let file = File::open(&source).map_err(Error::io("open", &source))?;
            added |= self.put_reader(file, exec, Some(object))?.added;
        }
        let path = self.tree_path(&tree.id());
        if path.is_file() {
            refresh(&path);
        } else {
            self.write_tree(tree, &path)?;
        }
        Ok(added)
    }

    fn part_file(&self) -> Result<(File, PathBuf), Error> {
        loop {
            let path = self.tmp.join(format!("{}.part", unique("object")));
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            match options.open(&path) {
                Ok(file) => return Ok((file, path)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir_all(&self.tmp)
                        .map_err(Error::io("create directory", &self.tmp))?;
                }
                Err(e) => return Err(Error::io("create file", path)(e)),
            }
        }
    }
}

/// A directory in `tmp/` that is deleted on drop.
#[derive(Debug)]
pub struct Staging {
    path: Option<PathBuf>,
}

impl Staging {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    /// The path of the directory.
    pub fn path(&self) -> &Path {
        self.path.as_deref().expect("the path is set until drop")
    }

    /// Do not delete the directory on drop.
    pub fn keep(mut self) -> PathBuf {
        self.path.take().expect("the path is set until drop")
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            zan_fs::clean_dir(path);
        }
    }
}

/// Deletes a file on drop, unless the path was taken.
struct Remove(Option<PathBuf>);

impl Drop for Remove {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            zan_fs::clean_file(path);
        }
    }
}

fn init(root: &Path) -> Result<(), Error> {
    fs::create_dir_all(root).map_err(Error::io("create directory", root))?;
    zan_fs::ensure_cachedir_tag(root)?;
    create_file(&root.join(".gitignore"), b"*\n")?;
    create_file(&root.join(".git"), b"")?;
    create_file(&root.join(".lock"), b"")?;
    create_file(&root.join(PRUNE_LOCK), b"")?;
    for name in [TMP, OBJECTS, TREES] {
        let dir = root.join(name);
        match fs::create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(Error::io("create directory", dir)(e)),
        }
    }
    same_device(root, &root.join(TMP))?;
    zan_fs::write_atomic(&root.join("VERSION"), format!("{VERSION}\n").as_bytes())?;
    Ok(())
}

fn check_version(text: &str) -> Result<(), Error> {
    match text.trim().parse::<u32>() {
        Ok(found) if found > VERSION => Err(Error::TooNew { found }),
        Ok(_) => Ok(()),
        Err(_) => Err(Error::BadVersion {
            found: text.to_owned(),
        }),
    }
}

/// Make a file with the content, unless it exists.
fn create_file(path: &Path, content: &[u8]) -> Result<(), Error> {
    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut file) => file.write_all(content).map_err(Error::io("write", path)),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(Error::io("create file", path)(e)),
    }
}

/// Check that `tmp/` is not a mount of a different file system, because a
/// publish must be one rename.
#[cfg(unix)]
fn same_device(root: &Path, tmp: &Path) -> Result<(), Error> {
    use std::os::unix::fs::MetadataExt;
    let a = fs::metadata(root).map_err(Error::io("read the metadata of", root))?;
    let b = fs::metadata(tmp).map_err(Error::io("read the metadata of", tmp))?;
    if a.dev() == b.dev() {
        Ok(())
    } else {
        Err(Error::io("use", tmp)(io::Error::new(
            io::ErrorKind::CrossesDevices,
            "tmp/ is on a different file system than the store",
        )))
    }
}

#[cfg(not(unix))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "the Unix version can fail, and std has no stable device number on Windows"
)]
fn same_device(_root: &Path, _tmp: &Path) -> Result<(), Error> {
    Ok(())
}

pub(crate) fn unique(name: &str) -> String {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    format!("{name}-{}-{n}-{nanos:08x}", std::process::id())
}

pub(crate) fn hash_reader<R: Read>(mut reader: R) -> io::Result<(ObjectId, u64)> {
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut size = 0u64;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buf[..n]);
                size += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok((ObjectId::from(hasher.finalize()), size))
}

/// The result of [`Store::object_state`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    /// The store does not have the object.
    Missing,
    /// The object is there.
    Good,
    /// The file is there with another content.
    Damaged,
}

#[cfg(unix)]
pub(crate) fn set_read_only(file: &File, exec: bool) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if exec { 0o555 } else { 0o444 };
    file.set_permissions(fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
pub(crate) fn set_read_only(file: &File, _exec: bool) -> io::Result<()> {
    let mut permissions = file.metadata()?.permissions();
    permissions.set_readonly(true);
    file.set_permissions(permissions)
}

pub(crate) fn remove_file(path: &Path) -> Result<(), Error> {
    match zan_fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::io("remove", path)(e)),
    }
}

/// Run `syncfs` one time for each file system of `staging` and `dirs`. The
/// result is `false` if zan must sync each directory instead: on systems
/// other than Linux, on Linux before 5.8, and when a `syncfs` fails.
fn sync_file_systems(staging: &Path, dirs: &BTreeSet<PathBuf>) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        if !zan_fs::syncfs_reports_errors() {
            return false;
        }
        let mut done: Vec<u64> = Vec::new();
        for dir in std::iter::once(staging).chain(dirs.iter().map(PathBuf::as_path)) {
            let Ok(meta) = fs::metadata(dir) else {
                return false;
            };
            if done.contains(&meta.dev()) {
                continue;
            }
            if !matches!(zan_fs::sync_filesystem(dir), Ok(true)) {
                return false;
            }
            done.push(meta.dev());
        }
        true
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (staging, dirs);
        false
    }
}

/// Sync each directory under `root`, and `root`.
pub(crate) fn sync_tree(root: &Path) -> Result<(), Error> {
    if !cfg!(unix) {
        return Ok(());
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).map_err(Error::io("read directory", &dir))? {
            let entry = entry.map_err(Error::io("read directory", &dir))?;
            if entry
                .file_type()
                .map_err(Error::io("read the type of", entry.path()))?
                .is_dir()
            {
                stack.push(entry.path());
            }
        }
        zan_fs::sync_dir(&dir)?;
    }
    Ok(())
}

/// Make a file young for prune: set the time that prune reads to now.
/// Errors are ignored, because the file is there.
///
/// On Unix prune reads the status time (ctime), and a `chmod` to the same
/// mode sets it.
#[cfg(unix)]
pub(crate) fn refresh(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path) {
        let _ = fs::set_permissions(path, meta.permissions());
    }
}

/// Make a file young for prune: set the time that prune reads to now.
/// Errors are ignored, because the file is there.
///
/// On Windows prune reads the creation time, so zan sets it. The read-only
/// attribute does not stop a change of the times.
#[cfg(windows)]
pub(crate) fn refresh(path: &Path) {
    use std::os::windows::fs::{FileTimesExt, OpenOptionsExt};
    const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
    let Ok(file) = OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .open(path)
    else {
        return;
    };
    let _ = file.set_times(fs::FileTimes::new().set_created(SystemTime::now()));
}

/// Make a file young for prune. This system has no time that zan can set.
#[cfg(not(any(unix, windows)))]
pub(crate) fn refresh(_path: &Path) {}

/// Make a new name in the store young on Windows.
///
/// NTFS gives a new name the creation time of a file that had the same name
/// in the last seconds ("tunneling"). After a prune deleted an object, a new
/// copy of it could then look old, and the next prune could delete it while
/// a writer links it. A new name on Unix has a new status time.
pub(crate) fn new_name(path: &Path) {
    if cfg!(windows) {
        refresh(path);
    }
}

/// A step of a new name in the store, for the hooks of the tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// zan is about to rename or link a file to the name.
    Name,
    /// The name is there, and zan is about to make it young.
    Refresh,
}

/// A hook of a test, with the directory of its paths.
#[cfg(test)]
type Hook = (PathBuf, Box<dyn FnMut(Step, &Path) + Send>);

#[cfg(test)]
static HOOKS: Mutex<Vec<Hook>> = Mutex::new(Vec::new());

/// Call `hook` at each step of a new name under `dir`, in each thread.
#[cfg(test)]
pub(crate) fn set_hook(dir: &Path, hook: impl FnMut(Step, &Path) + Send + 'static) {
    HOOKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((dir.to_path_buf(), Box::new(hook)));
}

/// Call the test hooks for `path`. Outside the tests this does nothing.
pub(crate) fn hook(step: Step, path: &Path) {
    #[cfg(test)]
    {
        let mut hooks = HOOKS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (dir, hook) in hooks.iter_mut() {
            if path.starts_with(dir) {
                hook(step, path);
            }
        }
    }
    #[cfg(not(test))]
    let _ = (step, path);
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;
    use crate::tree::Entry;
    use crate::{PruneOptions, Pruned};

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("store")).unwrap();
        (dir, store)
    }

    fn prune(store: &Store, dry_run: bool) -> Pruned {
        let lock = store.lock(|_| {}).unwrap();
        let mut options = PruneOptions::new(Vec::new());
        options.dry_run = dry_run;
        store.prune(&lock, &options).unwrap()
    }

    /// Make a file look two hours old to prune. On Windows this is the
    /// creation time that NTFS can give a new name. Unix has no way to set
    /// the status time.
    fn make_old(path: &Path) {
        #[cfg(windows)]
        {
            use std::os::windows::fs::{FileTimesExt, OpenOptionsExt};
            const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
            let old = SystemTime::now() - Duration::from_hours(2);
            OpenOptions::new()
                .access_mode(FILE_WRITE_ATTRIBUTES)
                .open(path)
                .unwrap()
                .set_times(fs::FileTimes::new().set_created(old))
                .unwrap();
        }
        #[cfg(not(windows))]
        let _ = path;
    }

    const PUT: &[u8] = b"a new object\n";
    const ADOPTED: &[u8] = b"an adopted object\n";

    /// The names that [`put_each`] makes, with their content.
    fn names(store: &Store) -> Vec<(PathBuf, Vec<u8>)> {
        let tree = |name: &str, bytes| {
            let tree = Tree::new(vec![Entry::file(name, ObjectId::of(bytes), false)]).unwrap();
            (store.tree_path(&tree.id()), tree.encode())
        };
        vec![
            (store.object_path(&ObjectId::of(PUT), false), PUT.to_vec()),
            tree("a", PUT),
            (
                store.object_path(&ObjectId::of(ADOPTED), false),
                ADOPTED.to_vec(),
            ),
            tree("b", ADOPTED),
        ]
    }

    /// Put an object and a tree, and adopt a directory with one file. This
    /// makes the four new names of [`names`].
    fn put_each(store: &Store) {
        let object = store.put_bytes(PUT, false).unwrap();
        let tree = Tree::new(vec![Entry::file("a", object.id, false)]).unwrap();
        store.put_tree(&tree).unwrap();
        let staging = store.staging("adopt").unwrap();
        fs::write(staging.path().join("b"), ADOPTED).unwrap();
        store.adopt(staging.path()).unwrap();
    }

    /// The state just after the rename or the link, before the refresh: on
    /// Windows the new name can have an old creation time. A prune must not
    /// delete the name then, and after the put it must keep it.
    #[test]
    fn a_prune_does_not_see_a_new_name_before_its_refresh() {
        let (_dir, store) = store();
        let root = store.root().to_path_buf();
        let steps = Arc::new(AtomicU32::new(0));
        let seen = Arc::clone(&steps);
        set_hook(store.root(), move |step, path| {
            if step != Step::Refresh {
                return;
            }
            seen.fetch_add(1, Ordering::Relaxed);
            make_old(path);
            if cfg!(windows) {
                let lock = LockOptions::exclusive().try_lock(&root.join(PRUNE_LOCK));
                assert!(lock.is_err(), "a prune can delete {}", path.display());
            } else {
                let store = Store::open(&root).unwrap();
                let pruned = prune(&store, true);
                assert_eq!(pruned.objects + pruned.trees, 0, "{}", path.display());
            }
        });
        put_each(&store);
        assert_eq!(steps.load(Ordering::Relaxed), 4);
        let pruned = prune(&store, false);
        assert_eq!(pruned.objects + pruned.trees, 0);
        for (path, _) in names(&store) {
            assert!(path.is_file(), "{}", path.display());
        }
    }

    /// Another writer puts the same object or tree just before the rename
    /// or the link, and on Windows it has an old creation time. The put
    /// must make it young.
    #[test]
    fn a_name_that_another_writer_made_first_becomes_young() {
        let (_dir, store) = store();
        let made = Arc::new(AtomicU32::new(0));
        let count = Arc::clone(&made);
        let names = names(&store);
        let contents = names.clone();
        set_hook(store.root(), move |step, path| {
            if step != Step::Name || path.exists() {
                return;
            }
            count.fetch_add(1, Ordering::Relaxed);
            let (_, bytes) = contents.iter().find(|(p, _)| p == path).unwrap();
            fs::write(path, bytes).unwrap();
            let mut permissions = fs::metadata(path).unwrap().permissions();
            permissions.set_readonly(true);
            fs::set_permissions(path, permissions).unwrap();
            make_old(path);
        });
        put_each(&store);
        assert_eq!(made.load(Ordering::Relaxed), 4);
        let pruned = prune(&store, false);
        assert_eq!(pruned.objects + pruned.trees, 0);
        for (path, _) in names {
            assert!(path.is_file(), "{}", path.display());
        }
    }
}
