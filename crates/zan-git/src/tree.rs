//! The checked-out tree of each revision, in `git-v1/<id>/zan-trees/`.
//!
//! The checkout that finds no store tree of its revision makes it: git
//! writes the files with `read-tree` from the pack into a staging
//! directory, zan renames it to `zan-trees/<rev>/` and writes the marker
//! `zan-trees/<rev>.ok` last. The directory has:
//!
//! - `files/`: the files of the revision;
//! - `index`: the git index of these files, with their stat data;
//! - `core`: the `core` settings of git that the files depend on, for
//!   example `filemode`.
//!
//! A later checkout copies the files into the package with 4 threads, as
//! clones where the file system can clone, and writes the index of the
//! package from the stored index with the stat data of the new files. So
//! `git status` in the package reads no file. The package gets copies and
//! not hard links: an editor that writes to a file of the package in
//! place must not change the store or another project.
//!
//! Each file of a store tree has the same time, one second or more before
//! the tree was made. A copy keeps it. The index of the package is newer
//! than each file, so git takes no entry as racily clean, and an edit
//! gives a new time that git sees, also an edit of the same size in the
//! same second.
//!
//! # No sync, so each reader checks the bytes
//!
//! The tree store does not sync: zan writes the files, the index and the
//! marker of a store tree with no `fsync` and no `syncfs`. On a cold
//! Mathlib checkout the syncs took longer than the copy of the files.
//! Only the tree store works like this (see `GitStore::tree_store`): the
//! packs, the toolchains and each other store keep their syncs.
//!
//! So the marker does not prove that the files are on the disk. After a
//! power loss a tree can have a valid marker and a file that is empty,
//! full of zeros, cut or missing, an index that is cut, or an empty
//! marker. Each reader that uses the bytes of a tree must check them
//! first:
//!
//! - A checkout walks the entries of the stored index, not the directory,
//!   so a file in `files/` that the index does not name never gets into a
//!   package. For each entry it compares the type (a regular file, not a
//!   symbolic link), the size, the time and the execute bit with the
//!   index, then reads the file and compares its blob id with the index.
//!   The index ends with the SHA-1 of its bytes, and zan refuses an index
//!   with another sum, also a sum of only zeros, which git writes with
//!   `index.skipHash`. Any difference is damage: zan removes the tree,
//!   makes it again from the pack, and copies from the new tree.
//! - Right after it made a tree, the same checkout does not hash the
//!   files again: it hashed each one when it made the tree, and it still
//!   holds the lock of the repository.
//! - A run makes a tree again only once. If a tree that this run made is
//!   damaged at a later use in the same run, git writes the package with
//!   `read-tree`, and the next run makes the tree.
//! - `verify_trees` (`zan doctor --deep`) hashes each file and only
//!   reports a damaged tree.
//! - gc and `zan cache size` read only the names, the markers and the
//!   sizes. They copy no data into a package.
//!
//! zan copies only plain trees. A revision with a symbolic link, a
//! submodule, a `.gitattributes` file (which can name filters such as
//! Git LFS) or a path that is not ASCII gets the marker `read-tree` and
//! an empty directory, and each checkout of it runs `read-tree` as
//! before. So does a revision whose files `read-tree` changed, for
//! example with `core.autocrlf` or an `eol` attribute of the user: zan
//! hashes each file when it makes the tree. Such a revision never gets a
//! tree that zan then finds damaged.
//!
//! zan looks at the git config of the user only when it makes a tree. If
//! the user later sets `core.autocrlf` or `core.attributesFile`, a tree
//! that exists does not change, and checkouts copy the files as git wrote
//! them first. Only the `core` settings that `git init` finds for the
//! file system, for example `core.filemode`, are compared at each use.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::{self, File, FileTimes};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use zan_fs::LinkMode;
use zan_store::{SharedBuild, SharedDir, Store};

use crate::error::Error;
use crate::index::{Entry, Index, Stat, blob_id};
use crate::lock::RepoLock;
use crate::pack::TREES;
use crate::repo::{BUCKET, Repo};
use crate::rev::Rev;

/// The number of threads that copy the files of one package. More gave
/// no gain on a CI runner.
const THREADS: usize = 4;

/// The marker of a tree that zan copies.
const COPY: &[u8] = b"copy\n";

/// The marker of a revision that each checkout reads with `read-tree`.
const READ_TREE: &[u8] = b"read-tree\n";

/// The settings of the `read-tree` that makes a store tree. They give an
/// index that zan can read (see [`Index::parse`]), whatever the config of
/// the user says.
const INDEX_SETTINGS: [&str; 9] = [
    "index.version=2",
    "index.skipHash=false",
    "index.recordEndOfIndexEntries=false",
    "index.recordOffsetTable=false",
    "feature.manyFiles=false",
    "core.splitIndex=false",
    "core.untrackedCache=false",
    "core.fsmonitor=false",
    "core.sparseCheckout=false",
];

/// What a checkout did with a store tree.
enum Used {
    /// The package has the files and the index.
    Copied,
    /// The tree was made with other `core` settings. git writes the files.
    OtherCore,
}

/// Why a copy from a store tree stopped.
enum Fault {
    /// The store tree is damaged.
    Damaged,
    /// A file of the package could not be written.
    Io(Error),
}

impl From<Error> for Fault {
    fn from(e: Error) -> Self {
        Fault::Io(e)
    }
}

/// Why [`Repo::copy_tree`] stopped.
enum Stop {
    /// The store could not read, make or remove the tree, also when git
    /// failed to write it. git writes the files of the package with
    /// `read-tree`, and zan does not report the fault.
    Store,
    /// A file of the package could not be written. The checkout fails.
    Checkout(Error),
}

/// What [`Repo::copy_tree`] gives after [`use_tree`]: `Some` when it is
/// done, `None` for a damaged tree, which zan removes.
fn copied(used: Result<Used, Fault>) -> Result<Option<bool>, Stop> {
    match used {
        Ok(Used::Copied) => Ok(Some(true)),
        Ok(Used::OtherCore) => Ok(Some(false)),
        Err(Fault::Damaged) => Ok(None),
        Err(Fault::Io(e)) => Err(Stop::Checkout(e)),
    }
}

impl Repo<'_> {
    /// The store tree of `rev`.
    fn shared_tree(&self, store: &Store, rev: &Rev) -> SharedDir {
        store.shared_dir(&format!("{BUCKET}/{}/{TREES}", self.id()), rev.as_str())
    }

    /// Puts the files of `rev` and the index into the new package `dir`
    /// from the store tree of `rev`, and makes the store tree first if it
    /// is missing. `git_dir` has the pack of `rev`, and `probed` is the
    /// `core` settings of the package. Gives `false` when git must write
    /// the files with `read-tree`. The caller holds the lock `lock` of the
    /// repository.
    ///
    /// A checkout worked before zan had store trees, so each fault of the
    /// store side only gives `false`: a full disk, a read-only store, and
    /// also a failure of the `read-tree` that writes the tree into the
    /// store. Then `read-tree` runs in the package from the same pack. If
    /// the pack is damaged, that `read-tree` fails, and the caller makes
    /// the pack again. A file of the package that zan cannot write is an
    /// error.
    pub(crate) fn copy_tree(
        &self,
        rev: &Rev,
        dir: &Path,
        git_dir: &Path,
        probed: &[(String, String)],
        lock: &RepoLock,
    ) -> Result<bool, Error> {
        if !self.store().copies() || rev.as_str().len() != 40 {
            return Ok(false);
        }
        match self.try_copy_tree(rev, dir, git_dir, probed, lock) {
            Ok(copied) => Ok(copied),
            Err(Stop::Checkout(e)) => Err(e),
            Err(Stop::Store) => {
                clear_work_tree(dir)?;
                Ok(false)
            }
        }
    }

    /// The work of [`Repo::copy_tree`].
    fn try_copy_tree(
        &self,
        rev: &Rev,
        dir: &Path,
        git_dir: &Path,
        probed: &[(String, String)],
        lock: &RepoLock,
    ) -> Result<bool, Stop> {
        let repos = self.store();
        let store = repos.tree_store().map_err(|_| Stop::Store)?;
        let shared = self.shared_tree(&store, rev);
        let core = core_text(probed);
        match shared.marker().as_deref() {
            Some(READ_TREE) => return Ok(false),
            Some(COPY) => {
                if let Some(copied) = copied(use_tree(shared.path(), dir, &core, false))? {
                    return Ok(copied);
                }
                clear_work_tree(dir).map_err(Stop::Checkout)?;
                shared.remove(&store).map_err(|_| Stop::Store)?;
                if repos.tree_damaged(shared.path()) {
                    return Ok(false);
                }
            }
            _ if repos.tree_failed(shared.path()) => return Ok(false),
            _ => {}
        }
        // git writes the tree into the store, so a failure of git here can
        // be a full disk of the store and not a damaged pack.
        let made = self.make_tree(&store, &shared, rev, git_dir, probed, lock);
        if !made.map_err(|_| Stop::Store)? {
            return Ok(false);
        }
        // This process made the tree and hashed each file, and it holds
        // the lock: the files need no second hash.
        if let Some(copied) = copied(use_tree(shared.path(), dir, &core, true))? {
            return Ok(copied);
        }
        repos.tree_damaged(shared.path());
        clear_work_tree(dir).map_err(Stop::Checkout)?;
        shared.remove(&store).map_err(|_| Stop::Store)?;
        Ok(false)
    }

    /// Makes the store tree of `rev` if it is missing, after the first
    /// checkout of `rev` into `dir` placed the pack. git writes the files
    /// into the store with `read-tree` from that pack, as in
    /// [`Repo::copy_tree`]. A failure only costs time in a later checkout,
    /// so zan does not report it.
    ///
    /// A marker is enough to skip the work here: the checkout that uses
    /// the tree checks each file.
    pub(crate) fn add_tree(
        &self,
        rev: &Rev,
        dir: &Path,
        probed: &[(String, String)],
        lock: &RepoLock,
    ) {
        if !self.store().copies() || rev.as_str().len() != 40 {
            return;
        }
        let Ok(store) = self.store().tree_store() else {
            return;
        };
        let shared = self.shared_tree(&store, rev);
        if !shared.is_complete() && !self.store().tree_failed(shared.path()) {
            let _ = self.make_tree(&store, &shared, rev, &dir.join(".git"), probed, lock);
        }
    }

    /// Makes the store tree of `rev` with `read-tree` from `git_dir`. Gives
    /// `false` if the tree is not plain: then the store keeps only the
    /// marker `read-tree`.
    fn make_tree(
        &self,
        store: &Store,
        shared: &SharedDir,
        rev: &Rev,
        git_dir: &Path,
        probed: &[(String, String)],
        lock: &RepoLock,
    ) -> Result<bool, Error> {
        let build = shared.build(store, lock.write()?)?;
        self.store().tree_made(shared.path());
        let files = build.path().join("files");
        fs::create_dir(&files).map_err(Error::io("create directory", &files))?;
        let index_path = build.path().join("index");
        let git = self.store().git();
        let mut cmd = git.local();
        for (key, value) in probed {
            cmd.arg("-c").arg(format!("core.{key}={value}"));
        }
        for setting in INDEX_SETTINGS {
            cmd.args(["-c", setting]);
        }
        // The pack has each object of `rev`. A missing one is damage, and
        // git must not fetch it.
        cmd.env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_INDEX_FILE", &index_path)
            .arg("--git-dir")
            .arg(git_dir)
            .arg("--work-tree")
            .arg(&files)
            .args(["read-tree", "-u", "--reset", rev.as_str()]);
        git.run_locked(cmd, "read-tree", None, lock)?;
        let bytes = fs::read(&index_path).map_err(Error::io("read", &index_path))?;
        let Some(index) = Index::parse(bytes).filter(is_plain) else {
            return publish_read_tree(build);
        };
        seal_tree(build, &index, probed)
    }
}

/// Finishes the new store tree `build` with the files of `index`, which
/// `read-tree` wrote into `files/`. zan checks that each file has the
/// bytes of its blob, gives each file one time, and writes the index with the stat
/// data of the files, the `core` file and the marker `copy`.
///
/// Gives `false` if a file has other bytes than its blob: a filter or an
/// end-of-line setting of the user, for example `core.autocrlf`, changed
/// it. A copy would not do the same, so the store keeps the marker
/// `read-tree`.
fn seal_tree(
    build: SharedBuild<'_>,
    index: &Index,
    probed: &[(String, String)],
) -> Result<bool, Error> {
    let files = build.path().join("files");
    // One time for each file, one second or more in the past, so that the
    // index of a package is newer than each file.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let time = UNIX_EPOCH + Duration::from_secs(now.as_secs().saturating_sub(1).max(1));
    let converted = AtomicBool::new(false);
    let stats = each_entry(index.entries(), |entry| {
        let path = join(&files, &entry.path);
        let data = fs::read(&path).map_err(Error::io("read", &path))?;
        if blob_id(&data) != entry.oid {
            converted.store(true, Ordering::Relaxed);
            return Err(Error::io("check", &path)(io::ErrorKind::InvalidData.into()));
        }
        let file = File::open(&path).map_err(Error::io("open", &path))?;
        file.set_times(FileTimes::new().set_modified(time))
            .map_err(Error::io("set the time of", &path))?;
        let meta = file
            .metadata()
            .map_err(Error::io("read the metadata of", &path))?;
        Ok(Stat::of(&meta))
    });
    let stats = match stats {
        Ok(stats) => stats,
        Err(_) if converted.load(Ordering::Relaxed) => return publish_read_tree(build),
        Err(e) => return Err(e),
    };
    let index_path = build.path().join("index");
    fs::write(&index_path, index.with_stats(&stats)).map_err(Error::io("write", &index_path))?;
    let core_path = build.path().join("core");
    fs::write(&core_path, core_text(probed)).map_err(Error::io("write", &core_path))?;
    zan_fs::crash_point("git-tree-written");
    build.publish(COPY)?;
    Ok(true)
}

/// Makes the directories of the files of `index` under `root`.
fn make_dirs(root: &Path, index: &Index) -> Result<(), Error> {
    let mut made = HashSet::new();
    for entry in index.entries() {
        let path = join(root, &entry.path);
        if let Some(parent) = path.parent()
            && made.insert(parent.to_path_buf())
        {
            fs::create_dir_all(parent).map_err(Error::io("create directory", parent))?;
        }
    }
    Ok(())
}

/// Publishes an empty directory with the marker `read-tree`, for a
/// revision that zan does not copy. Gives `false`, as [`Repo::copy_tree`] does then.
fn publish_read_tree(build: SharedBuild<'_>) -> Result<bool, Error> {
    for name in ["files", "index"] {
        let path = build.path().join(name);
        zan_store::remove_tree(&path).map_err(Error::io("remove", &path))?;
    }
    build.publish(READ_TREE)?;
    Ok(false)
}

/// Copies the files of the store tree `tree` into the package `dir`, and
/// writes the index of the package last. zan copies only the files that
/// the stored index names, and checks each one before it copies it (see
/// the module doc). With `fresh`, this process just made the tree and
/// hashed its files, so zan does not hash them again.
fn use_tree(tree: &Path, dir: &Path, core: &str, fresh: bool) -> Result<Used, Fault> {
    match fs::read_to_string(tree.join("core")) {
        Ok(text) if text == core => {}
        Ok(_) => return Ok(Used::OtherCore),
        Err(_) => return Err(Fault::Damaged),
    }
    let bytes = fs::read(tree.join("index")).map_err(|_| Fault::Damaged)?;
    let index = Index::parse(bytes).filter(is_plain).ok_or(Fault::Damaged)?;
    let filemode = !core.lines().any(|line| line == "filemode=false");
    let files = tree.join("files");
    make_dirs(dir, &index)?;
    let damaged = AtomicBool::new(false);
    let clone = AtomicBool::new(true);
    let stats = each_entry(index.entries(), |entry| {
        let src = join(&files, &entry.path);
        let dst = join(dir, &entry.path);
        let fault = || {
            damaged.store(true, Ordering::Relaxed);
            Error::io("check", &src)(io::ErrorKind::InvalidData.into())
        };
        let Some(time) = check(&src, entry, filemode) else {
            return Err(fault());
        };
        let file = if fresh {
            put(&src, &dst, &clone)?;
            File::open(&dst).map_err(Error::io("open", &dst))?
        } else {
            let data = fs::read(&src).map_err(|_| fault())?;
            if blob_id(&data) != entry.oid {
                return Err(fault());
            }
            write_checked(&src, &dst, &data, entry.is_exec(), &clone)?
        };
        file.set_times(FileTimes::new().set_modified(time))
            .map_err(Error::io("set the time of", &dst))?;
        let meta = file
            .metadata()
            .map_err(Error::io("read the metadata of", &dst))?;
        Ok(Stat::of(&meta))
    });
    let stats = match stats {
        Ok(stats) => stats,
        Err(_) if damaged.load(Ordering::Relaxed) => return Err(Fault::Damaged),
        Err(e) => return Err(Fault::Io(e)),
    };
    let git_dir = dir.join(".git");
    let tmp = git_dir.join("index.zan-new");
    let target = git_dir.join("index");
    fs::write(&tmp, index.with_stats(&stats)).map_err(Error::io("write", &tmp))?;
    zan_fs::crash_point("git-tree-copied");
    zan_fs::rename(&tmp, &target).map_err(Error::io("rename", &tmp))?;
    Ok(Used::Copied)
}

/// The time of the file `src` of a store tree, if its type, size, time
/// and execute bit match the stored index.
fn check(src: &Path, entry: &Entry, filemode: bool) -> Option<SystemTime> {
    let meta = fs::symlink_metadata(src).ok()?;
    let stat = Stat::of(&meta);
    let exec = meta.permissions().mode() & 0o100 != 0;
    let same = meta.is_file()
        && stat_size(&meta) == entry.size
        && (stat.mtime_secs(), mtime_nsec(&meta)) == entry.mtime
        && (!filemode || exec == entry.is_exec());
    if same { meta.modified().ok() } else { None }
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "git keeps the low 32 bits of the size"
)]
fn stat_size(meta: &fs::Metadata) -> u32 {
    meta.len() as u32
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "nanoseconds are below one billion"
)]
fn mtime_nsec(meta: &fs::Metadata) -> u32 {
    std::os::unix::fs::MetadataExt::mtime_nsec(meta) as u32
}

/// Puts the data of `src` into the new file `dst`: a clone while the file
/// system can clone, else a copy. Both keep the mode of `src`. `clone`
/// turns false at the first clone that the file system refuses.
fn put(src: &Path, dst: &Path, clone: &AtomicBool) -> Result<(), Error> {
    if try_clone(src, dst, clone)? {
        return Ok(());
    }
    Ok(LinkMode::Copy.link(src, dst)?)
}

/// Clones `src` to the new file `dst` while `clone` is true. Gives `false`
/// when the file system cannot clone, and then sets `clone` to false.
fn try_clone(src: &Path, dst: &Path, clone: &AtomicBool) -> Result<bool, Error> {
    if !clone.load(Ordering::Relaxed) {
        return Ok(false);
    }
    match LinkMode::Clone.link(src, dst) {
        Ok(()) => Ok(true),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::AlreadyExists
            ) =>
        {
            Err(e.into())
        }
        Err(_) => {
            clone.store(false, Ordering::Relaxed);
            Ok(false)
        }
    }
}

/// Makes the new file `dst` with `data`, the bytes of the store file
/// `src` that zan checked, and gives it open. A clone of
/// `src` keeps the mode of `src`, which [`check`] compared with the
/// index. Else zan writes `data` to a file with the mode of the index,
/// as git does: 0777 or 0666, less the umask.
fn write_checked(
    src: &Path,
    dst: &Path,
    data: &[u8],
    exec: bool,
    clone: &AtomicBool,
) -> Result<File, Error> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    if try_clone(src, dst, clone)? {
        return File::open(dst).map_err(Error::io("open", dst));
    }
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(if exec { 0o777 } else { 0o666 })
        .open(dst)
        .map_err(Error::io("create", dst))?;
    file.write_all(data).map_err(Error::io("write", dst))?;
    Ok(file)
}

/// Runs `work` for each entry on up to [`THREADS`] threads, and gives the
/// results in the order of the entries. The first error stops the work.
fn each_entry<T: Send>(
    entries: &[Entry],
    work: impl Fn(&Entry) -> Result<T, Error> + Sync,
) -> Result<Vec<T>, Error> {
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let first_error: Mutex<Option<Error>> = Mutex::new(None);
    let threads = THREADS.min(entries.len().div_ceil(64)).max(1);
    let parts: Vec<Vec<(usize, T)>> = thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    while !stop.load(Ordering::Relaxed) {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(entry) = entries.get(i) else {
                            break;
                        };
                        match work(entry) {
                            Ok(value) => done.push((i, value)),
                            Err(e) => {
                                stop.store(true, Ordering::Relaxed);
                                let mut slot = first_error
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                slot.get_or_insert(e);
                                break;
                            }
                        }
                    }
                    done
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    });
    if let Some(e) = first_error
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        return Err(e);
    }
    let mut slots: Vec<Option<T>> = (0..entries.len()).map(|_| None).collect();
    for (i, value) in parts.into_iter().flatten() {
        slots[i] = Some(value);
    }
    Ok(slots.into_iter().flatten().collect())
}

/// Whether zan can copy the tree of `index`: each entry is a regular
/// file, no file is a `.gitattributes`, and each path is ASCII and differs
/// from the others also when case does not count. A file system that
/// ignores case would put two such paths in one place.
fn is_plain(index: &Index) -> bool {
    // Each path and each directory, in lower case, and whether it is a
    // directory.
    let mut seen: HashMap<Vec<u8>, bool> = HashMap::new();
    index.entries().iter().all(|entry| {
        let path = entry.path.to_ascii_lowercase();
        let name = path.rsplit(|&b| b == b'/').next().unwrap_or(&[]);
        if !entry.is_file() || !entry.path.is_ascii() || name == b".gitattributes" {
            return false;
        }
        let dirs_fit = path
            .iter()
            .enumerate()
            .filter(|&(_, &b)| b == b'/')
            .all(|(end, _)| *seen.entry(path[..end].to_vec()).or_insert(true));
        dirs_fit && seen.insert(path, false).is_none()
    })
}

/// The `core` settings as the text of the `core` file: one `key=value`
/// line for each.
fn core_text(probed: &[(String, String)]) -> String {
    let mut text = String::new();
    for (key, value) in probed {
        let _ = writeln!(text, "{key}={value}");
    }
    text
}

/// `root` joined with a path of an index.
fn join(root: &Path, path: &[u8]) -> PathBuf {
    root.join(std::ffi::OsStr::from_bytes(path))
}

/// Removes each entry of the package `dir` but `.git`, after a copy that
/// stopped, so that `read-tree` starts from an empty work tree.
fn clear_work_tree(dir: &Path) -> Result<(), Error> {
    for entry in fs::read_dir(dir).map_err(Error::io("read directory", dir))? {
        let entry = entry.map_err(Error::io("read directory", dir))?;
        if entry.file_name() == ".git" {
            continue;
        }
        let path = entry.path();
        zan_store::remove_tree(&path).map_err(Error::io("remove", &path))?;
    }
    let index = dir.join(".git/index");
    match zan_fs::remove_file(&index) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(Error::io("remove", &index)(e)),
        _ => Ok(()),
    }
}

/// What [`verify_trees`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VerifiedTrees {
    /// The store trees that zan checked.
    pub trees: u64,
    /// The directory of each damaged store tree, in the order of the
    /// repositories and revisions. When the directory is removed, the
    /// next checkout of its revision makes the tree again.
    pub damaged: Vec<PathBuf>,
}

/// Hashes each file of each store tree in `git-v1/*/zan-trees/` of
/// `store`, and compares it with the object id in the stored index. This
/// changes nothing. zan takes the lock of each repository, so that no
/// checkout removes a tree while zan reads it.
pub fn verify_trees(store: &Store) -> Result<VerifiedTrees, Error> {
    let mut found = VerifiedTrees::default();
    let bucket = store.root().join(BUCKET);
    let repos = match fs::read_dir(&bucket) {
        Ok(iter) => iter,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(found),
        Err(e) => return Err(Error::io("read directory", &bucket)(e)),
    };
    let mut names: Vec<String> = repos
        .flatten()
        .map(|repo| repo.file_name().to_string_lossy().into_owned())
        .filter(|name| name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit()))
        .collect();
    names.sort_unstable();
    for name in names {
        let _lock =
            zan_fs::LockOptions::exclusive().lock(&bucket.join(format!("{name}.lock")), |_| {})?;
        for shared in store.shared_dirs(&format!("{BUCKET}/{name}/{TREES}"))? {
            if shared.marker().as_deref() != Some(COPY) {
                continue;
            }
            found.trees += 1;
            if tree_is_sound(shared.path()) {
                continue;
            }
            found.damaged.push(shared.path().to_path_buf());
        }
    }
    Ok(found)
}

/// Whether each file of the store tree `tree` has the bytes that the
/// stored index names.
fn tree_is_sound(tree: &Path) -> bool {
    let Some(index) = fs::read(tree.join("index")).ok().and_then(Index::parse) else {
        return false;
    };
    let files = tree.join("files");
    each_entry(index.entries(), |entry| {
        let path = join(&files, &entry.path);
        let sound = check(&path, entry, false).is_some()
            && fs::read(&path).is_ok_and(|data| blob_id(&data) == entry.oid);
        if sound {
            Ok(())
        } else {
            Err(Error::io("check", path)(io::ErrorKind::InvalidData.into()))
        }
    })
    .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::Git;
    use crate::repo::GitStore;

    #[test]
    fn only_the_tree_store_does_not_sync() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let repos = GitStore::new(&store, Git::find("git").unwrap());
        assert!(!repos.tree_store().unwrap().syncs());
        // The store of the packs and the store of the caller still sync,
        // also after the tree store was opened.
        assert!(repos.open_store().unwrap().syncs());
        assert!(store.syncs());
        assert!(Store::open(dir.path()).unwrap().syncs());
    }

    #[test]
    fn a_run_makes_a_damaged_tree_again_only_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let repos = GitStore::new(&store, Git::find("git").unwrap());
        let tree = dir.path().join("tree");
        // A tree of an earlier run: this run makes it again.
        assert!(!repos.tree_damaged(&tree));
        assert!(!repos.tree_failed(&tree));
        repos.tree_made(&tree);
        assert!(!repos.tree_failed(&tree));
        // Damaged again: this run gives up on it.
        assert!(repos.tree_damaged(&tree));
        assert!(repos.tree_failed(&tree));
        // A clone of the `GitStore` is in the same run.
        assert!(repos.clone().tree_failed(&tree));
        // A new run makes it again.
        let next = GitStore::new(&store, Git::find("git").unwrap());
        assert!(!next.tree_failed(&tree));
    }
}
