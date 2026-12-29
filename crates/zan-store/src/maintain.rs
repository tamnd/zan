//! Maintenance of the store: the store lock, prune and clean.
//!
//! Readers and writers of the store take no store lock. Only prune, clean
//! and garbage collection take `.lock`, and they take it exclusively, so
//! that two of them never run at the same time. Because writers do not
//! wait, prune keeps each object and tree that is newer than a grace
//! period: an install that started before the prune keeps its data.
//!
//! Prune reads the age of an object from its status time (ctime). Each new
//! hard link and each removal of a hard link sets the ctime to now. So zan
//! never deletes the files of a removed toolchain before the prune that
//! frees their objects. [`Store::release`] moves the directory into a trash
//! entry of `tmp/`, and the prune counts the hard links in the trash as
//! gone. Only a writer can then make an object young.
//!
//! A writer that finds an object or a tree in the store makes it young or
//! links it while it holds the prune lock (`.prune.lock`) shared. Prune
//! holds that lock exclusively from the last stat of an object or a tree to
//! its delete. So a prune never deletes an object or a tree that a writer
//! just found: the writer either sees it gone and writes it again, or makes
//! it young before the stat of the prune.
//!
//! A new toolchain has no root until its directory moves into
//! `toolchains-v1`. [`Store::publish_tree`] makes its tree and objects young
//! under the same shared lock just before that move, so a slow sync before
//! it does not let a prune delete them.
//!
//! One limit stays: the delete of a trash entry sets the ctime of each
//! object that a kept toolchain shares with the removed one. If the kept
//! toolchain goes in the next hour, its shared objects go one hour later.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use zan_fs::{LockError, LockFile, LockOptions, crash_point};

use crate::error::Error;
use crate::id::{ObjectId, TreeId};
use crate::share::{DataKey, Groups, Sharing, sharing};
use crate::store::Store;
use crate::tree::Node;
use crate::work::{Claim, claim};
use crate::{
    COMPILED, INDEX, LAKE, LAKE_PROXY, MATHLIB, MATHLIB_CLONE_TREES, MATHLIB_TREES, OBJECTS,
    PRUNE_LOCK, SHARED_MARKER_EXT, TMP, TOOL_RUNS, TOOLCHAINS, TOOLS, TREES,
};

/// The buckets of the current layout: each directory that zan can make at
/// the top level of the store. Each name ends with the version of the
/// format of the bucket. `zan doctor` reports other names as unknown.
pub const BUCKETS: [&str; 16] = [
    "builds-v1",
    "catalogue-v1",
    COMPILED,
    "git-v1",
    INDEX,
    LAKE_PROXY,
    LAKE,
    MATHLIB_CLONE_TREES,
    MATHLIB_TREES,
    MATHLIB,
    OBJECTS,
    "sources-v1",
    TMP,
    TOOLCHAINS,
    TOOLS,
    TREES,
];

/// The files at the top level of a store. Clean keeps them.
pub const MARKERS: [&str; 6] = [
    ".git",
    ".gitignore",
    ".lock",
    ".prune.lock",
    "CACHEDIR.TAG",
    "VERSION",
];

/// The default grace period: prune keeps objects and trees that are newer.
pub const GRACE: Duration = Duration::from_hours(1);

/// The default age of a `tmp/` entry that prune removes.
pub const TMP_AGE: Duration = Duration::from_hours(24);

/// The prefix of the directories in `tmp/` that prune and clean fill with
/// data to delete. Only a holder of the store lock makes them.
const TRASH: &str = "trash";

/// The exclusive store lock. Prune and clean need it.
#[derive(Debug)]
pub struct StoreLock {
    _file: LockFile,
}

/// The options of [`Store::prune`].
#[derive(Debug, Clone)]
pub struct PruneOptions {
    /// The trees to keep. Each object of these trees stays.
    pub roots: Vec<TreeId>,
    /// Directories that the caller will release, for example the
    /// toolchains that garbage collection removes. Their hard links do not
    /// keep an object. Use this in a dry run: in a real run, the caller
    /// first moves the directories into the trash with [`Store::release`],
    /// and prune counts the trash itself.
    pub released: Vec<PathBuf>,
    /// Keep objects and trees whose status changed less than this time ago.
    pub grace: Duration,
    /// Remove `tmp/` entries that changed more than this time ago.
    pub tmp_age: Duration,
    /// The time from which the ages are measured.
    pub now: SystemTime,
    /// Measure only. Do not remove anything.
    pub dry_run: bool,
}

impl PruneOptions {
    /// Options with the default grace period and `tmp/` age.
    pub fn new(roots: Vec<TreeId>) -> Self {
        Self {
            roots,
            released: Vec::new(),
            grace: GRACE,
            tmp_age: TMP_AGE,
            now: SystemTime::now(),
            dry_run: false,
        }
    }
}

/// What [`Store::prune`] removed, or would remove in a dry run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pruned {
    /// The number of objects that no kept tree uses.
    pub objects: u64,
    /// The disk bytes of these objects.
    pub object_bytes: u64,
    /// The number of trees that are not roots.
    pub trees: u64,
    /// The disk bytes of these trees.
    pub tree_bytes: u64,
    /// The number of entries of `tmp/`: the old entries and the trash
    /// entries.
    pub tmp: u64,
    /// The disk bytes of the old entries. The bytes of the trash entries
    /// are in `released_bytes`.
    pub tmp_bytes: u64,
    /// The number of compiled files that no build used for
    /// [`crate::COMPILED_AGE`].
    pub compiled: u64,
    /// The disk bytes of these files.
    pub compiled_bytes: u64,
    /// The old bucket versions.
    pub buckets: Vec<String>,
    /// The disk bytes of the old buckets.
    pub bucket_bytes: u64,
    /// Objects that no kept tree uses, but that have another hard link or
    /// a clone, for example in a project. Prune keeps them.
    pub linked: u64,
    /// Objects and trees that no root uses, but that are newer than the
    /// grace period, and the objects of such trees. Prune keeps them.
    pub young: u64,
    /// The disk bytes of the young objects and trees.
    pub young_bytes: u64,
    /// The time when the last young object or tree gets older than the
    /// grace period. After that time a prune removes them, if nothing uses
    /// them again. `None` if nothing is young.
    pub young_until: Option<SystemTime>,
    /// The disk bytes of the trash entries and of the released directories
    /// that are not objects: the directories, and the files that no object
    /// shares.
    pub released_bytes: u64,
    /// The objects that prune removed, with their disk bytes.
    pub removed: HashMap<(ObjectId, bool), u64>,
    /// The entries of `tmp/` that another process still had open on
    /// Windows, for example the part file of a download that failed a
    /// moment ago. zan could not read or remove them. Also the work
    /// directories (see [`crate::WorkDir`]) that a process still uses.
    /// Prune keeps them, and they are not in `tmp`. The next prune tries
    /// again.
    pub busy: Vec<PathBuf>,
}

impl Pruned {
    /// The sum of the disk bytes.
    pub fn bytes(&self) -> u64 {
        self.object_bytes
            + self.tree_bytes
            + self.tmp_bytes
            + self.compiled_bytes
            + self.bucket_bytes
            + self.released_bytes
    }
}

/// What [`Store::clean`] removed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cleaned {
    /// The number of entries that zan removed from the buckets.
    pub entries: u64,
    /// The disk bytes that the removal freed. A file with a hard link
    /// outside the store, for example in a project, frees nothing.
    pub bytes: u64,
    /// The entries that another process holds a lock on, with the work
    /// directories (see [`crate::WorkDir`]) in `tmp/`, and the entries of
    /// `tmp/` that another process still had open on Windows. Clean keeps
    /// them.
    pub busy: Vec<PathBuf>,
}

impl Store {
    /// Open the store at `root` if it exists. Do not make a store.
    ///
    /// Returns `None` if `root` does not exist. If `root` exists but has no
    /// `VERSION` file or no valid `CACHEDIR.TAG`, it is not a store, and the
    /// result is [`Error::NotAStore`]. Commands that delete data use this
    /// function, so that they never delete outside a store.
    pub fn open_existing(root: impl Into<PathBuf>) -> Result<Option<Self>, Error> {
        let root = root.into();
        match fs::symlink_metadata(&root) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::io("read the metadata of", root)(e)),
        }
        if !root.join("VERSION").is_file() || !zan_fs::is_cachedir(&root)? {
            return Err(Error::NotAStore(root));
        }
        Self::open(root).map(Some)
    }

    /// Take the exclusive store lock, `.lock`. If another process holds it,
    /// call `on_wait` one time with its process id, then wait.
    pub fn lock(&self, on_wait: impl FnOnce(Option<u32>)) -> Result<StoreLock, Error> {
        let file = LockOptions::exclusive().lock(&self.root().join(".lock"), on_wait)?;
        Ok(StoreLock { _file: file })
    }

    /// Take the prune lock exclusively before a delete, see the module
    /// documentation. A dry run deletes nothing and needs no lock.
    fn delete_lock(&self, options: &PruneOptions) -> Result<Option<LockFile>, Error> {
        if options.dry_run {
            return Ok(None);
        }
        let file = LockOptions::exclusive().lock(&self.root().join(PRUNE_LOCK), |_| {})?;
        Ok(Some(file))
    }

    /// Remove the data that no root uses.
    ///
    /// - An object stays if a root tree uses it, if a young tree uses it,
    ///   if it has more than one hard link, if it has a clone that does not
    ///   go with this prune (macOS), or if its status changed in the grace
    ///   period. The status time changes when the object is published and
    ///   when it gets a new hard link. Other objects go.
    /// - A tree stays if it is a root or if it is young.
    /// - An entry of `tmp/` goes if nobody touched it for `tmp_age`. The
    ///   hard links of a trash entry do not keep an object. A trash entry
    ///   goes, but the links of young objects in it stay until the objects
    ///   get old, so that their delete does not make the objects young
    ///   again. A trash entry that appears during the prune stays for the
    ///   next prune.
    /// - A compiled file goes if no build used it for
    ///   [`crate::COMPILED_AGE`].
    /// - An old version of a bucket goes, for example `objects-v0`. A newer
    ///   or unknown bucket stays, because a newer zan can use the store.
    ///
    /// A root without a tree file is skipped. If a root tree cannot be read
    /// or is corrupt, nothing is removed and the result is the error.
    pub fn prune(&self, _lock: &StoreLock, options: &PruneOptions) -> Result<Pruned, Error> {
        let cutoff = options
            .now
            .checked_sub(options.grace)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let roots: HashSet<TreeId> = options.roots.iter().copied().collect();
        let mut marked = HashSet::new();
        for id in &roots {
            // A root without a tree file has no objects to keep here. Its
            // files keep their own hard links.
            if self.has_tree(id) {
                mark(&self.tree(id)?, &mut marked);
            }
        }
        let mut pruned = Pruned::default();
        let mut young = Young {
            cutoff,
            files: Vec::new(),
            restarted: HashSet::new(),
        };

        // The hard links that go away with this prune, and the inodes in
        // each trash entry and each released directory.
        let mut released = Released::default();
        let trash: Vec<PathBuf> = entries(self.tmp())?
            .into_iter()
            .filter(|(_, name)| name.starts_with(TRASH))
            .map(|(path, _)| path)
            .collect();
        let mut held = Vec::new();
        for path in trash.iter().chain(&options.released) {
            held.push(released.scan(path)?);
        }

        // Trees. A young tree is in use by a running command, so its objects
        // stay too.
        let mut in_young = HashSet::new();
        let mut dead_trees = Vec::new();
        for (path, name) in files(&self.root().join(TREES))? {
            let Some(id) = name
                .strip_suffix(".tree")
                .and_then(|hex| hex.parse::<TreeId>().ok())
            else {
                continue;
            };
            if roots.contains(&id) {
                continue;
            }
            let Some(meta) = stat(&path)? else { continue };
            if changed(&meta) > cutoff {
                young.add(&path, None, &mut pruned);
                if let Ok(tree) = self.tree(&id) {
                    mark(&tree, &mut in_young);
                }
                continue;
            }
            dead_trees.push(path);
        }

        // Objects.
        for (shard, _) in dirs(&self.root().join(OBJECTS))? {
            let mut old = Vec::new();
            for (path, name) in files(&shard)? {
                let (hex, exec) = match name.strip_suffix(".x") {
                    Some(hex) => (hex, true),
                    None => (name.as_str(), false),
                };
                let Ok(id) = hex.parse::<ObjectId>() else {
                    continue;
                };
                if marked.contains(&(id, exec)) {
                    continue;
                }
                let Some(meta) = stat(&path)? else { continue };
                let used = in_young.contains(&(id, exec));
                if !keep(&path, &meta, used, &released, &mut young, &mut pruned) {
                    old.push((path, (id, exec)));
                }
            }
            if old.is_empty() {
                continue;
            }
            // A writer can use an old object again after the stat above.
            // A second stat under the lock sees its new link or refresh.
            let _lock = self.delete_lock(options)?;
            for (path, key) in old {
                let Some(meta) = stat(&path)? else { continue };
                if keep(&path, &meta, false, &released, &mut young, &mut pruned) {
                    continue;
                }
                if !options.dry_run {
                    remove_read_only(&path)?;
                    crash_point("prune-object");
                }
                pruned.objects += 1;
                pruned.object_bytes += disk_bytes(&meta);
                pruned.removed.insert(key, disk_bytes(&meta));
            }
        }

        self.prune_trees(dead_trees, options, &mut young, &mut pruned)?;

        let kept = Self::prune_trash(&trash, &held, options, &mut young, &mut pruned)?;
        pruned.released_bytes = released.bytes().saturating_sub(kept);
        pruned.young_bytes += kept;
        self.prune_tmp(options, &mut pruned)?;
        self.prune_compiled(options, &mut pruned)?;
        self.prune_buckets(options, &mut pruned)?;
        pruned.buckets.sort();
        young.measure(options, &mut pruned)?;
        Ok(pruned)
    }

    /// Remove the trees that were old in the scan of [`Store::prune`].
    ///
    /// A writer can use an old tree again after the scan, so each tree gets
    /// a second stat under the lock. The objects of such a tree are young or
    /// linked, because the writer put or linked them before the tree.
    fn prune_trees(
        &self,
        dead: Vec<PathBuf>,
        options: &PruneOptions,
        young: &mut Young,
        pruned: &mut Pruned,
    ) -> Result<(), Error> {
        if dead.is_empty() {
            return Ok(());
        }
        let _lock = self.delete_lock(options)?;
        for path in dead {
            let Some(meta) = stat(&path)? else { continue };
            if changed(&meta) > young.cutoff {
                young.add(&path, None, pruned);
                continue;
            }
            if !options.dry_run {
                remove_read_only(&path)?;
                crash_point("prune-tree");
            }
            pruned.trees += 1;
            pruned.tree_bytes += disk_bytes(&meta);
        }
        Ok(())
    }

    /// Remove the trash entries, but keep the hard links of young objects.
    ///
    /// The delete of a hard link sets the status time of its object to now.
    /// If prune deleted the link of a young object in the trash, the object
    /// would stay young for one more grace period, and the next prune would
    /// keep it again. So a trash entry with such links stays, with only these
    /// links and their directories in it. A later prune frees the objects
    /// when they get old, and then removes the entry. An entry that is older
    /// than `tmp_age` goes in any case, so no entry stays for ever.
    ///
    /// `held` has the inodes of each trash entry and then of each released
    /// directory. A dry run counts a released directory as a new trash
    /// entry, because a real run moves it into the trash first. The result
    /// is the disk bytes of the directories that stay.
    fn prune_trash(
        trash: &[PathBuf],
        held: &[HashSet<(u64, u64)>],
        options: &PruneOptions,
        young: &mut Young,
        pruned: &mut Pruned,
    ) -> Result<u64, Error> {
        let links = young.links();
        let tmp_cutoff = options
            .now
            .checked_sub(options.tmp_age)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let mut kept = 0;
        for (i, (path, inodes)) in trash.iter().chain(&options.released).zip(held).enumerate() {
            let in_trash = i < trash.len();
            let holds = !inodes.is_disjoint(&links);
            let old = in_trash && trash_stat(path)?.is_none_or(|meta| touched(&meta) <= tmp_cutoff);
            if holds && !old {
                match thin(path, &links, options.dry_run || !in_trash) {
                    Ok(bytes) => kept += bytes.unwrap_or(0),
                    // The next prune removes the rest.
                    Err(Error::Io { source, .. }) if busy_in_trash(&source) => {}
                    Err(e) => return Err(e),
                }
                continue;
            }
            if !in_trash {
                continue;
            }
            // The delete makes these objects young again.
            young.restarted.extend(inodes.intersection(&links));
            if !options.dry_run {
                match remove_tree_once(path) {
                    Ok(()) => crash_point("prune-trash"),
                    // The next prune removes the rest.
                    Err(e) if busy_in_trash(&e) => continue,
                    Err(e) => return Err(Error::io("remove", path)(e)),
                }
            }
            pruned.tmp += 1;
        }
        Ok(kept)
    }

    /// Remove the old entries of `tmp/` that are not trash, and each work
    /// directory whose process stopped.
    fn prune_tmp(&self, options: &PruneOptions, pruned: &mut Pruned) -> Result<(), Error> {
        let tmp_cutoff = options
            .now
            .checked_sub(options.tmp_age)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        for (path, name) in entries(self.tmp())? {
            if name.starts_with(TRASH) {
                continue;
            }
            let Some(meta) = tmp_stat(&path, &mut pruned.busy)? else {
                continue;
            };
            let path = match claim(&path, &name, options.dry_run)? {
                Claim::Held => {
                    pruned.busy.push(path);
                    continue;
                }
                Claim::None if touched(&meta) > tmp_cutoff => continue,
                Claim::None => path,
                Claim::Free(now) => now,
            };
            let bytes = tree_bytes(&path)?;
            if !options.dry_run && !remove_tmp(&path, &mut pruned.busy)? {
                continue;
            }
            crash_point("prune-tmp");
            pruned.tmp += 1;
            pruned.tmp_bytes += bytes;
        }
        Ok(())
    }

    /// Release a directory, for example a toolchain that zan removes.
    ///
    /// zan moves the directory into a new trash entry of `tmp/` with one
    /// rename, so it is gone at once. Then zan deletes each file that has no
    /// other hard link, because no object shares it. The other files stay in
    /// the trash until the next prune. A delete of such a file would make
    /// its object young (see [`Store::prune`]), and the prune would keep the
    /// object for the grace period. The prune counts the hard links in the
    /// trash as gone, frees the objects, and deletes the trash. It keeps the
    /// links of the young objects until these objects get old.
    ///
    /// If no file has another hard link, the trash entry goes at once. The
    /// result is the disk bytes that zan freed now, or `None` if `path`
    /// does not exist. On systems other than Unix zan cannot count hard
    /// links, and it deletes all files at once. There a delete does not
    /// change the time that prune reads.
    ///
    /// On Windows a directory does not move while another process has a
    /// file in it open. zan tries again for about [`zan_fs::BUSY_WAIT`] and
    /// then returns [`Error::InUse`]. The directory then stays as it was.
    /// After the move, a file in the trash that another process still has
    /// open stays there for the next prune.
    pub fn release(&self, path: &Path) -> Result<Option<u64>, Error> {
        fs::create_dir_all(self.tmp()).map_err(Error::io("create directory", self.tmp()))?;
        let trash = self.tmp().join(crate::store::unique(TRASH));
        // On Windows a directory with an open file in it does not move. A
        // virus scanner can hold a file for a short time, so zan tries again
        // for some time.
        match zan_fs::rename(path, &trash) {
            Ok(()) => crash_point("release-renamed"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) if zan_fs::is_busy(&source) => {
                return Err(Error::InUse {
                    path: path.to_path_buf(),
                    source,
                });
            }
            Err(e) => return Err(Error::io("rename", path)(e)),
        }
        if let Some(parent) = path.parent() {
            zan_fs::sync_dir(parent)?;
        }
        let mut freed = 0;
        match empty_trash(&trash, &mut freed) {
            Ok(()) => Ok(Some(freed)),
            // The directory is gone from its place, so the release is done.
            // The next prune removes the rest of the trash.
            Err(Error::Io { source, .. }) if busy_in_trash(&source) => Ok(Some(freed)),
            Err(e) => Err(e),
        }
    }

    /// Remove the old versions of the known buckets, for example `objects-v0`.
    fn prune_buckets(&self, options: &PruneOptions, pruned: &mut Pruned) -> Result<(), Error> {
        for (path, name) in dirs(self.root())? {
            if !is_old_bucket(&name) {
                continue;
            }
            pruned.bucket_bytes += tree_bytes(&path)?;
            if !options.dry_run {
                self.discard(&path)?;
            }
            pruned.buckets.push(name);
        }
        Ok(())
    }

    /// Remove all data from the store. The marker files at the top level,
    /// the bucket directories and the lock files stay.
    ///
    /// For each entry `<name>` of a bucket that has a lock file
    /// `<name>.lock` next to it, zan first takes that lock without a wait.
    /// If another process holds it, for example during an install of a
    /// toolchain, the entry stays and is in [`Cleaned::busy`]. The marker
    /// `<name>.ok` of a shared directory has the same lock. Each removed
    /// entry first moves into `tmp/` with one rename, so readers see the
    /// entry or nothing. In `tmp/`, entries that are newer than the grace
    /// period stay, because a running download can own them. A work
    /// directory (see [`crate::WorkDir`]) stays only while its process
    /// runs.
    pub fn clean(&self, _lock: &StoreLock) -> Result<Cleaned, Error> {
        let mut cleaned = Cleaned::default();
        for (path, name) in dirs(self.root())? {
            if name != TMP {
                self.clear_dir(&path, &mut cleaned)?;
            }
        }
        let cutoff = SystemTime::now()
            .checked_sub(GRACE)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        for (path, name) in entries(self.tmp())? {
            let Some(meta) = tmp_stat(&path, &mut cleaned.busy)? else {
                continue;
            };
            let path = match claim(&path, &name, false)? {
                Claim::Held => {
                    cleaned.busy.push(path);
                    continue;
                }
                Claim::Free(path) => path,
                Claim::None if name.starts_with(TRASH) || touched(&meta) <= cutoff => path,
                Claim::None => continue,
            };
            let bytes = tree_bytes(&path)?;
            if remove_tmp(&path, &mut cleaned.busy)? {
                cleaned.bytes += bytes;
                cleaned.entries += 1;
            }
        }
        Ok(cleaned)
    }

    /// Remove all entries of one bucket, with the lock rule of
    /// [`Store::clean`]. A bucket that does not exist has nothing to remove.
    pub fn clear_bucket(&self, _lock: &StoreLock, bucket: &str) -> Result<Cleaned, Error> {
        let mut cleaned = Cleaned::default();
        self.clear_dir(&self.root().join(bucket), &mut cleaned)?;
        Ok(cleaned)
    }

    fn clear_dir(&self, dir: &Path, cleaned: &mut Cleaned) -> Result<(), Error> {
        let list = entries(dir)?;
        let names: HashSet<&str> = list.iter().map(|(_, n)| n.as_str()).collect();
        for (path, name) in &list {
            if Path::new(name).extension().is_some_and(|e| e == "lock") {
                continue;
            }
            // Each directory in it is a bucket with locks of its own.
            if *path == self.root().join(TOOL_RUNS) {
                for (bucket, _) in dirs(path)? {
                    self.clear_dir(&bucket, cleaned)?;
                }
                continue;
            }
            // The marker of a shared directory has the lock of the directory.
            let base = name
                .strip_suffix(&format!(".{SHARED_MARKER_EXT}"))
                .filter(|base| names.contains(format!("{base}.lock").as_str()))
                .unwrap_or(name);
            let _entry_lock = if names.contains(format!("{base}.lock").as_str()) {
                match LockOptions::exclusive().try_lock(&dir.join(format!("{base}.lock"))) {
                    Ok(held) => Some(held),
                    Err(LockError::WouldBlock { .. } | LockError::Timeout { .. }) => {
                        cleaned.busy.push(path.clone());
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                }
            } else {
                None
            };
            cleaned.bytes += tree_bytes(path)?;
            cleaned.entries += 1;
            self.discard(path)?;
        }
        Ok(())
    }

    /// Move a path into a new trash directory in `tmp/` with one rename,
    /// then delete it. A path that does not exist is not an error.
    pub(crate) fn discard(&self, path: &Path) -> Result<(), Error> {
        let staging = self.staging(TRASH)?;
        let trash = staging.path().join("entry");
        match zan_fs::rename(path, &trash) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(Error::io("rename", path)(e)),
        }
        let dir = staging.keep();
        remove_tree(&dir).map_err(Error::io("remove", &dir))
    }
}

/// The disk bytes that a removal of these paths frees: the directories,
/// the symlinks, and each file whose hard links are all under these paths.
/// A file with a link elsewhere, for example an object in `objects-v1` or
/// an artifact that Lake also linked into a project, frees nothing. Each
/// file counts once. A missing path gives 0.
///
/// On macOS a file that dyld loads is a clone of its object (see
/// [`Store::adopt`]). A clone counts as a hard link does: its data counts
/// only if all files of its clone group are under these paths.
///
/// zan reads the link count on Unix only. On other systems each file
/// counts as if it had one link.
pub fn own_bytes(paths: &[PathBuf]) -> Result<u64, Error> {
    let mut released = Released::default();
    for path in paths {
        released.scan(path)?;
    }
    Ok(released.bytes())
}

/// The hard links and the clones in the trash entries and in the released
/// directories.
#[derive(Debug, Default)]
struct Released {
    /// For each inode with more than one link: the links in these
    /// directories, the links in all, and the disk bytes. The bytes are 0
    /// for an inode in a clone group, because its group counts them.
    inodes: HashMap<(u64, u64), (u64, u64, u64)>,
    /// The clone groups, with the disk bytes of each.
    clones: Groups<u64>,
    /// The disk bytes of the directories, the symlinks and the files that
    /// have one link and no clone.
    own_bytes: u64,
}

impl Released {
    /// Count the entries under `path`. Symlinks are not followed. On
    /// Windows an entry that another process deleted but still has open
    /// counts as gone (see [`busy_in_trash`]). The result is the inodes of
    /// the files under `path` that have more than one link.
    fn scan(&mut self, path: &Path) -> Result<HashSet<(u64, u64)>, Error> {
        let mut here = HashSet::new();
        let mut stack = vec![path.to_path_buf()];
        while let Some(path) = stack.pop() {
            let Some(meta) = trash_stat(&path)? else {
                continue;
            };
            if meta.is_dir() {
                self.own_bytes += disk_bytes(&meta);
                stack.extend(trash_entries(&path)?.into_iter().map(|(p, _)| p));
                continue;
            }
            let clone = clone_of(&path, &meta, false);
            if let Some(clone) = &clone {
                self.clones.add(clone, || disk_bytes(&meta));
            }
            match inode(&meta) {
                Some(key) if links(&meta) > 1 => {
                    let bytes = if clone.is_some() {
                        0
                    } else {
                        disk_bytes(&meta)
                    };
                    let entry = self.inodes.entry(key).or_insert((0, links(&meta), bytes));
                    entry.0 += 1;
                    here.insert(key);
                }
                _ if clone.is_some() => {}
                _ => self.own_bytes += disk_bytes(&meta),
            }
        }
        Ok(here)
    }

    /// The files of the clone group of `clone` that are in these
    /// directories.
    fn clones(&self, clone: &Sharing) -> u64 {
        self.clones.get(clone).map_or(0, |group| group.here)
    }

    /// The links of a file that are in these directories.
    fn links(&self, meta: &fs::Metadata) -> u64 {
        inode(meta)
            .and_then(|key| self.inodes.get(&key))
            .map_or(0, |entry| entry.0)
    }

    /// The bytes that the removal of these directories frees, apart from
    /// the objects: the own bytes, each inode whose links are all here,
    /// and each clone group whose files are all here.
    fn bytes(&self) -> u64 {
        self.own_bytes
            + self
                .inodes
                .values()
                .filter(|(here, all, _)| here >= all)
                .map(|(_, _, bytes)| bytes)
                .sum::<u64>()
            + self
                .clones
                .values()
                .filter(|group| group.here >= group.names)
                .map(|group| group.value)
                .sum::<u64>()
    }
}

/// The clone group of the file at `path`, or `None` if the file has no
/// clone. Only macOS makes clones (see [`Store::adopt`]), and zan asks
/// only for the files that can be clones. `object` tells that the file is
/// in `objects-v1`.
fn clone_of(path: &Path, meta: &fs::Metadata, object: bool) -> Option<Sharing> {
    sharing(path, meta, object).filter(|s| matches!(s.key, DataKey::Clones(..)))
}

/// The device and inode numbers of a file. Other systems than Unix give
/// `None`.
#[cfg(unix)]
#[allow(
    clippy::unnecessary_wraps,
    reason = "the same signature as on other systems"
)]
fn inode(meta: &fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn inode(_meta: &fs::Metadata) -> Option<(u64, u64)> {
    None
}

/// Whether prune keeps an object that no root uses: if it is not a file,
/// if it has a hard link or a clone that does not go with this prune, if a
/// young tree uses it (`used`), or if its status changed after the cutoff.
/// Each kept file counts in `pruned`, and each young one goes into
/// `young`.
///
/// A clone in another place, for example a library in the Lake cache,
/// keeps the data on disk. So a delete of its object frees nothing, and
/// the object stays, as an object with a hard link does.
fn keep(
    path: &Path,
    meta: &fs::Metadata,
    used: bool,
    released: &Released,
    young: &mut Young,
    pruned: &mut Pruned,
) -> bool {
    if !meta.is_file() {
        return true;
    }
    if links(meta).saturating_sub(released.links(meta)) > 1 {
        pruned.linked += 1;
        return true;
    }
    if let Some(clone) = clone_of(path, meta, true)
        && clone.names.saturating_sub(released.clones(&clone)) > 1
    {
        pruned.linked += 1;
        return true;
    }
    if used || changed(meta) > young.cutoff {
        let link = if released.links(meta) > 0 {
            inode(meta)
        } else {
            None
        };
        young.add(path, link, pruned);
        return true;
    }
    false
}

/// The objects and trees that prune keeps because they are young.
#[derive(Debug)]
struct Young {
    /// A file whose status changed after this time is young.
    cutoff: SystemTime,
    /// The young files. A file with a hard link in the trash or in the
    /// released directories has its inode here.
    files: Vec<(PathBuf, Option<(u64, u64)>)>,
    /// The young files whose hard link in the trash the prune deletes.
    restarted: HashSet<(u64, u64)>,
}

impl Young {
    /// Keep a young file.
    fn add(&mut self, path: &Path, link: Option<(u64, u64)>, pruned: &mut Pruned) {
        pruned.young += 1;
        self.files.push((path.to_path_buf(), link));
    }

    /// The inodes of the young files that have a hard link in the trash or
    /// in the released directories.
    fn links(&self) -> HashSet<(u64, u64)> {
        self.files.iter().filter_map(|(_, link)| *link).collect()
    }

    /// Count the disk bytes of the young files and find the time when the
    /// last one gets old.
    ///
    /// Call this after the last delete of the prune. The delete of a hard
    /// link sets the status time of the file to now, so the file is young
    /// again. A dry run deletes nothing, so for a file whose link in the
    /// trash a real prune deletes, it uses `now`.
    fn measure(&self, options: &PruneOptions, pruned: &mut Pruned) -> Result<(), Error> {
        for (path, link) in &self.files {
            let Some(meta) = stat(path)? else { continue };
            pruned.young_bytes += disk_bytes(&meta);
            let mut since = changed(&meta);
            if options.dry_run && link.is_some_and(|key| self.restarted.contains(&key)) {
                since = since.max(options.now);
            }
            let until = since.checked_add(options.grace).unwrap_or(since);
            pruned.young_until = Some(pruned.young_until.map_or(until, |t| t.max(until)));
        }
        Ok(())
    }
}

/// Add the file objects of a tree to the set.
fn mark(tree: &crate::Tree, marked: &mut HashSet<(ObjectId, bool)>) {
    for entry in tree.entries() {
        if let Node::File { object, exec } = entry.node {
            marked.insert((object, exec));
        }
    }
}

/// Whether a top-level name is an older version of a current bucket.
fn is_old_bucket(name: &str) -> bool {
    let Some((base, version)) = name.rsplit_once("-v") else {
        return false;
    };
    let Ok(version) = version.parse::<u32>() else {
        return false;
    };
    BUCKETS.iter().any(|bucket| {
        bucket
            .rsplit_once("-v")
            .and_then(|(b, v)| Some((b, v.parse::<u32>().ok()?)))
            .is_some_and(|(b, current)| b == base && version < current)
    })
}

/// The entries of a directory, with their names. A missing directory has
/// no entries. Names that are not UTF-8 are skipped.
fn entries(dir: &Path) -> Result<Vec<(PathBuf, String)>, Error> {
    let iter = match fs::read_dir(dir) {
        Ok(iter) => iter,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Error::io("read directory", dir)(e)),
    };
    let mut out = Vec::new();
    for entry in iter {
        let entry = entry.map_err(Error::io("read directory", dir))?;
        if let Ok(name) = entry.file_name().into_string() {
            out.push((entry.path(), name));
        }
    }
    out.sort();
    Ok(out)
}

/// The subdirectories of a directory. Symlinks are not followed.
pub(crate) fn dirs(dir: &Path) -> Result<Vec<(PathBuf, String)>, Error> {
    let mut out = entries(dir)?;
    out.retain(|(path, _)| fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()));
    Ok(out)
}

/// The entries of a directory that are not directories.
pub(crate) fn files(dir: &Path) -> Result<Vec<(PathBuf, String)>, Error> {
    let mut out = entries(dir)?;
    out.retain(|(path, _)| fs::symlink_metadata(path).is_ok_and(|m| !m.is_dir()));
    Ok(out)
}

/// The metadata of a path, without a follow of symlinks. `None` if another
/// process removed the path. On Windows zan tries again while another
/// process still has the path open (see [`zan_fs::symlink_metadata`]).
pub(crate) fn stat(path: &Path) -> Result<Option<fs::Metadata>, Error> {
    match zan_fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io("read the metadata of", path)(e)),
    }
}

/// Like [`stat`], for an entry of `tmp/`. On Windows another process can
/// still have the entry open after a delete of it, for example when a
/// download fails, or while a virus scanner reads a new file. If the entry
/// stays busy after the wait, it goes into `busy`, and the result is
/// `None`. The entry is a temporary file of another process, so zan does not
/// stop for it. Errors for objects and trees use [`stat`], and they stay
/// errors.
fn tmp_stat(path: &Path, busy: &mut Vec<PathBuf>) -> Result<Option<fs::Metadata>, Error> {
    match zan_fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) if busy_in_trash(&e) => {
            busy.push(path.to_path_buf());
            Ok(None)
        }
        Err(e) => Err(Error::io("read the metadata of", path)(e)),
    }
}

/// Remove an entry of `tmp/` with [`remove_tree`]. The result is `false`
/// if the entry stays busy after the wait. The entry then goes into `busy`
/// (see [`tmp_stat`]).
fn remove_tmp(path: &Path, busy: &mut Vec<PathBuf>) -> Result<bool, Error> {
    match remove_tree(path) {
        Ok(()) => Ok(true),
        Err(e) if busy_in_trash(&e) => {
            busy.push(path.to_path_buf());
            Ok(false)
        }
        Err(e) => Err(Error::io("remove", path)(e)),
    }
}

/// Delete the files of a trash entry that have no other hard link, and
/// the entry itself if no file has one. `freed` counts the disk bytes of
/// the deleted files. A clone frees nothing while another file of its
/// clone group stays, so it does not count. The last file of the group
/// has no clone left and counts.
fn empty_trash(trash: &Path, freed: &mut u64) -> Result<(), Error> {
    let mut dir_bytes = 0;
    let mut kept = false;
    let mut stack = vec![trash.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Some(meta) = trash_stat(&path)? else {
            continue;
        };
        if meta.is_dir() {
            dir_bytes += disk_bytes(&meta);
            stack.extend(trash_entries(&path)?.into_iter().map(|(p, _)| p));
        } else if links(&meta) <= 1 {
            let shared = clone_of(&path, &meta, false).is_some();
            remove_read_only(&path)?;
            if !shared {
                *freed += disk_bytes(&meta);
            }
        } else {
            kept = true;
        }
    }
    // With no hard links left, the prune has nothing to count, and the
    // empty directories go now.
    if !kept {
        remove_tree(trash).map_err(Error::io("remove", trash))?;
        *freed += dir_bytes;
    }
    Ok(())
}

/// Delete each file under `path` that is not one of the `kept` inodes, and
/// each directory that is empty then. A dry run deletes nothing. The result
/// is the disk bytes of the directories that stay, or `None` if nothing
/// stays. A busy file does not wait here, because the next prune tries
/// again.
fn thin(path: &Path, kept: &HashSet<(u64, u64)>, dry_run: bool) -> Result<Option<u64>, Error> {
    let Some(meta) = trash_stat(path)? else {
        return Ok(None);
    };
    if !meta.is_dir() {
        if inode(&meta).is_some_and(|key| kept.contains(&key)) {
            return Ok(Some(0));
        }
        if !dry_run {
            remove_tree_once(path).map_err(Error::io("remove", path))?;
        }
        return Ok(None);
    }
    let mut stays = None;
    for (child, _) in trash_entries(path)? {
        if let Some(bytes) = thin(&child, kept, dry_run)? {
            stays = Some(stays.unwrap_or(0) + bytes);
        }
    }
    if let Some(bytes) = stays {
        return Ok(Some(bytes + disk_bytes(&meta)));
    }
    if !dry_run {
        remove_tree_once(path).map_err(Error::io("remove", path))?;
    }
    Ok(None)
}

/// Whether an error in the trash comes from a file that another process
/// still has open on Windows. Windows deletes such a file only when the
/// last handle closes. Until then each stat, open or delete of it fails
/// with "access denied", and its directory is not empty. Only zan writes
/// the trash, so zan leaves such an entry for the next prune.
fn busy_in_trash(e: &io::Error) -> bool {
    zan_fs::is_busy(e) || (cfg!(windows) && e.kind() == io::ErrorKind::DirectoryNotEmpty)
}

/// Like [`stat`], for an entry of the trash: an entry that another process
/// still has open on Windows counts as gone (see [`busy_in_trash`]).
fn trash_stat(path: &Path) -> Result<Option<fs::Metadata>, Error> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound || busy_in_trash(&e) => Ok(None),
        Err(e) => Err(Error::io("read the metadata of", path)(e)),
    }
}

/// Like [`entries`], for a directory of the trash: a directory that is
/// about to go on Windows has no entries (see [`busy_in_trash`]).
fn trash_entries(dir: &Path) -> Result<Vec<(PathBuf, String)>, Error> {
    match entries(dir) {
        Err(Error::Io { source, .. }) if busy_in_trash(&source) => Ok(Vec::new()),
        result => result,
    }
}

/// The time of the last status change: the ctime on Unix. The publish
/// rename and each new hard link change it. Other systems use the creation
/// time.
#[cfg(unix)]
pub(crate) fn changed(meta: &fs::Metadata) -> SystemTime {
    use std::os::unix::fs::MetadataExt;
    let secs = u64::try_from(meta.ctime()).unwrap_or(0);
    let nanos = u32::try_from(meta.ctime_nsec()).unwrap_or(0);
    SystemTime::UNIX_EPOCH + Duration::new(secs, nanos)
}

#[cfg(not(unix))]
pub(crate) fn changed(meta: &fs::Metadata) -> SystemTime {
    meta.created()
        .or_else(|_| meta.modified())
        .unwrap_or_else(|_| SystemTime::now())
}

/// The last time that a process touched an entry of `tmp/`: the newer of
/// the modification time and [`changed`]. A writer sets the time of an
/// object to [`crate::OBJECT_MTIME`] before it renames the file out of
/// `tmp/`. The modification time alone then looks old, but the status time
/// is new, so the file stays.
pub(crate) fn touched(meta: &fs::Metadata) -> SystemTime {
    meta.modified()
        .map_or_else(|_| changed(meta), |t| t.max(changed(meta)))
}

/// The number of hard links. Other systems than Unix give 1.
#[cfg(unix)]
fn links(meta: &fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::nlink(meta)
}

#[cfg(not(unix))]
fn links(_meta: &fs::Metadata) -> u64 {
    1
}

/// The bytes that a file uses on disk: the allocated blocks on Unix, the
/// length on other systems.
#[cfg(unix)]
pub fn disk_bytes(meta: &fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::blocks(meta) * 512
}

/// The bytes that a file uses on disk: the length.
#[cfg(not(unix))]
pub fn disk_bytes(meta: &fs::Metadata) -> u64 {
    meta.len()
}

/// The disk bytes that a removal of `path` frees, see [`own_bytes`]. zan
/// removes each path right after it counts it, so a file that two removed
/// paths share counts with the last one.
fn tree_bytes(path: &Path) -> Result<u64, Error> {
    own_bytes(&[path.to_path_buf()])
}

/// Remove a read-only file. Windows refuses to remove a read-only file, so
/// zan clears the flag and tries again. A missing file is not an error.
pub(crate) fn remove_read_only(path: &Path) -> Result<(), Error> {
    match zan_fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) if cfg!(windows) && e.kind() == io::ErrorKind::PermissionDenied => {
            make_writable(path).map_err(Error::io("change the permissions of", path))?;
            missing(zan_fs::remove_file(path))
                .map(drop)
                .map_err(Error::io("remove", path))
        }
        Err(e) => Err(Error::io("remove", path)(e)),
    }
}

/// Remove a file, a symlink or a directory tree with read-only entries.
///
/// zan never follows a symlink, so it never removes data outside `path`.
/// If a directory is read-only, zan makes the directories writable and
/// tries again. On Windows it also clears the read-only flag of the files.
/// A missing path is not an error.
///
/// Another process can remove the same tree at the same time, for example
/// two prunes that both remove a trash entry. An entry that the other
/// process removed first is not an error.
///
/// If zan may not remove an entry even after it made the entries
/// writable, for example because the parent of `path` is read-only, the
/// result is the first "permission denied" error.
///
/// On Windows the other process can still have an entry open while it
/// deletes it. Until it closes the entry, each stat, open or delete of it
/// fails with "access denied". zan then tries again for about
/// [`zan_fs::BUSY_WAIT`].
pub fn remove_tree(path: &Path) -> io::Result<()> {
    let mut waits = zan_fs::BusyWait::new();
    loop {
        match remove_tree_once(path) {
            Err(e) if busy_in_trash(&e) && waits.wait() => {}
            result => return result,
        }
    }
}

/// Like [`remove_tree`], but with no wait for an entry that another
/// process has open on Windows.
fn remove_tree_once(path: &Path) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    match remove_shared(path, meta.is_dir()) {
        Err(first) if first.kind() == io::ErrorKind::PermissionDenied => {
            if make_writable(path).is_err() {
                return Err(first);
            }
            match remove_shared(path, meta.is_dir()) {
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Err(first),
                result => result,
            }
        }
        result => result,
    }
}

/// Remove `path` and all under it. Another process can remove the same
/// entries at the same time. A delete then fails with "not found" for
/// `path` or for an entry under it. If `path` is gone, the work is done.
/// On Windows a `path` that the other process deleted but still has open
/// counts as gone (see [`busy_in_trash`]). Else zan tries again, and each
/// try removes more. After 100 tries the result is the last error. Other
/// errors, for example "permission denied", come back at once.
#[allow(
    clippy::disallowed_methods,
    reason = "this has its own rules for the next try"
)]
fn remove_shared(path: &Path, dir: bool) -> io::Result<()> {
    let mut tries = 0;
    loop {
        let result = if dir {
            fs::remove_dir_all(path)
        } else {
            fs::remove_file(path)
        };
        match result {
            Err(e) if e.kind() == io::ErrorKind::NotFound => match fs::symlink_metadata(path) {
                Err(gone) if gone.kind() == io::ErrorKind::NotFound || zan_fs::is_busy(&gone) => {
                    return Ok(());
                }
                _ if tries == 100 => return Err(e),
                _ => tries += 1,
            },
            result => return result,
        }
    }
}

/// `None` for an error "not found": another process removed the entry.
fn missing<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Make each directory under `path` writable, and on Windows each file too.
/// Symlinks are not followed. An entry that another process removes in the
/// meantime is skipped.
fn make_writable(path: &Path) -> io::Result<()> {
    let Some(meta) = missing(fs::symlink_metadata(path))? else {
        return Ok(());
    };
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    if meta.is_dir() || cfg!(windows) {
        let mut permissions = meta.permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            permissions.set_mode(permissions.mode() | 0o700);
        }
        #[cfg(not(unix))]
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        if missing(fs::set_permissions(path, permissions))?.is_none() {
            return Ok(());
        }
    }
    if meta.is_dir() {
        let Some(entries) = missing(fs::read_dir(path))? else {
            return Ok(());
        };
        for entry in entries {
            let Some(entry) = missing(entry)? else {
                continue;
            };
            make_writable(&entry.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn make_writable_skips_a_removed_entry() {
        let dir = tempfile::tempdir().unwrap();
        make_writable(&dir.path().join("gone")).unwrap();
        remove_tree(&dir.path().join("gone")).unwrap();
    }

    #[test]
    fn old_buckets() {
        assert!(is_old_bucket("objects-v0"));
        assert!(is_old_bucket("toolchains-v0"));
        assert!(is_old_bucket("lake-proxy-v0"));
        assert!(!is_old_bucket("lake-proxy-v1"));
        assert!(!is_old_bucket("objects-v1"));
        assert!(!is_old_bucket("objects-v2"));
        assert!(!is_old_bucket("photos-v0"));
        assert!(!is_old_bucket("objects"));
        assert!(!is_old_bucket("objects-vx"));
        assert!(!is_old_bucket("tmp"));
    }

    #[test]
    fn buckets_are_sorted_and_versioned() {
        let mut sorted = BUCKETS;
        sorted.sort_unstable();
        assert_eq!(sorted, BUCKETS);
        for bucket in BUCKETS {
            assert!(bucket == TMP || bucket.ends_with("-v1"), "{bucket}");
        }
    }
}
