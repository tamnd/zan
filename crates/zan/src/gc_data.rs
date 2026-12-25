//! The data of projects that `zan gc` looks at after the toolchains: the
//! Mathlib archives, the packs of the git repositories and the Lake cache.
//!
//! - A `.ltar` file in `mathlib-v1` goes only if no list of a project
//!   names it (see [`zan_cache_mathlib::archives`]) and it is older than
//!   the keep period. zan does not know every project: the record can be
//!   new or removed, and two homes can share one cache. A wrong removal
//!   costs a download, so a file that no list names stays for the keep
//!   period.
//! - A build tree in `mathlib-trees-v1` goes only if no project names it
//!   (see [`zan_cache_mathlib::tree::record`]) and no `get` linked it in
//!   the keep period. Projects keep their hard links, so a removal frees
//!   only the files that no project links.
//! - A build tree in `mathlib-clone-trees-v1` goes when no `get` cloned
//!   it in the keep period. Projects keep their clones, so a removal
//!   frees only the blocks that no project shares.
//! - A pack in `git-v1/*/zan-packs` stays while a package links it.
//! - A list of module hashes in `index-v1/mathlib-hashes` (see
//!   [`zan_cache_mathlib::hash_list`]) goes when zan did not write it in
//!   the keep period. A list that zan removed while a project still uses
//!   its commits costs one more read of the sources.
//! - A saved `lean-toolchain` of a commit in `index-v1/lean-toolchain`
//!   goes when zan did not read it in the keep period. A removal costs
//!   one more fetch of the commit.
//! - zan never removes data from `lake-v1`, because it cannot see which
//!   project uses an artifact, and a removal can cost hours of builds.
//!   gc only reports its size and the part that is old.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use zan_cache_mathlib::archives;
use zan_cache_mathlib::tree;
use zan_errors::Diagnostic;
use zan_fs::{LockError, LockOptions};
use zan_store::{SharedSweep, Store, StoreLock};
use zan_toolchain::projects::{self, Project};

use crate::cache_get::USE_LOCK;

/// The names of the archives that the lists of the projects name, and
/// the build trees that the projects link.
#[derive(Debug, Default)]
pub(crate) struct Users {
    keep: HashSet<String>,
    trees: HashSet<String>,
}

impl Users {
    /// Read the lists and the tree records of the recorded projects and of
    /// the known projects of elan. A project with no list adds no name.
    pub(crate) fn read(recorded: &[Project], elan: &[PathBuf]) -> Self {
        let roots: Vec<&Path> = recorded
            .iter()
            .map(|p| p.path.as_path())
            .chain(elan.iter().map(PathBuf::as_path))
            .collect();
        let keep = roots.iter().copied().flat_map(archives::read).collect();
        let trees = roots.iter().copied().filter_map(tree::record).collect();
        Self { keep, trees }
    }
}

/// Read the record of projects in `home` again, then the lists of its
/// projects and of the known projects of elan in `elan`. With no
/// `$ZAN_HOME`, only the projects of elan count.
pub(crate) fn read_users(
    home: Option<&Path>,
    elan: &[PathBuf],
    keep: Duration,
    now: SystemTime,
) -> Result<Users, Diagnostic> {
    let recorded = match home {
        Some(home) => projects::load(home, keep, now).map_err(|e| e.to_diagnostic())?,
        None => Vec::new(),
    };
    Ok(Users::read(&recorded, elan))
}

/// What gc did with the Mathlib archives, or would do in a dry run.
#[derive(Debug, Default, Clone)]
pub(crate) struct Swept {
    /// The archives that gc removed.
    pub(crate) removed: u64,
    /// Their disk bytes.
    pub(crate) bytes: u64,
    /// The archives that no list names and that are newer than the keep
    /// period.
    pub(crate) unlisted: u64,
    /// Their disk bytes.
    pub(crate) unlisted_bytes: u64,
    /// The archives that no list names and that are newer than the grace
    /// period. A running `get` can own them.
    pub(crate) young: u64,
    /// A `zan cache get` held the lock, so gc kept all archives.
    pub(crate) busy: bool,
}

/// Remove the archives in the `mathlib-v1` bucket of `store` that no
/// project uses (see the module documentation). With `dry_run`, only
/// count them.
///
/// gc first takes the lock that each `get` holds, and only then calls
/// `users` to read the lists. So a `get` that ends just before gc has
/// its list and its record in place.
pub(crate) fn sweep_archives(
    store: &Store,
    users: impl FnOnce() -> Result<Users, Diagnostic>,
    keep: Duration,
    now: SystemTime,
    dry_run: bool,
) -> Result<Swept, Diagnostic> {
    let mut swept = Swept::default();
    let dir = store.root().join(zan_store::MATHLIB);
    if !dir.is_dir() {
        return Ok(swept);
    }
    let _lock = if dry_run {
        None
    } else {
        match LockOptions::exclusive().try_lock(&dir.join(USE_LOCK)) {
            Ok(lock) => Some(lock),
            Err(LockError::WouldBlock { .. } | LockError::Timeout { .. }) => {
                swept.busy = true;
                return Ok(swept);
            }
            Err(e) => return Err(zan_toolchain::Error::Lock(e).to_diagnostic()),
        }
    };
    let users = users()?;
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(swept),
        Err(e) => return Err(io_error("read directory", &dir, e)),
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let ltar = Path::new(&name).extension().is_some_and(|e| e == "ltar");
        if !ltar || users.keep.contains(&name) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let age = |time: SystemTime| now.duration_since(time).unwrap_or_default();
        let modified = meta.modified().map_or(Duration::ZERO, age);
        let bytes = zan_store::disk_bytes(&meta);
        if modified.min(age(changed(&meta))) < zan_store::GRACE {
            swept.young += 1;
        } else if modified < keep {
            swept.unlisted += 1;
            swept.unlisted_bytes += bytes;
        } else {
            if !dry_run {
                match zan_fs::remove_file(entry.path()) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(io_error("remove", &entry.path(), e)),
                }
            }
            swept.removed += 1;
            swept.bytes += bytes;
        }
    }
    Ok(swept)
}

/// The time of the last status change: the ctime on Unix, and the
/// creation time on other systems, as prune reads it.
#[cfg(unix)]
fn changed(meta: &fs::Metadata) -> SystemTime {
    use std::os::unix::fs::MetadataExt;
    let secs = u64::try_from(meta.ctime()).unwrap_or(0);
    SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
}

#[cfg(not(unix))]
fn changed(meta: &fs::Metadata) -> SystemTime {
    meta.created()
        .or_else(|_| meta.modified())
        .unwrap_or_else(|_| SystemTime::now())
}

/// The files of an index directory that gc removed, or would remove.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct SweptFiles {
    /// The number of files.
    pub(crate) removed: u64,
    /// Their disk bytes.
    pub(crate) bytes: u64,
}

/// An index directory whose files gc removes after the keep period.
#[derive(Debug, Clone, Copy)]
pub(crate) enum IndexFiles {
    /// The lists of Mathlib module hashes. zan reads a list in place of
    /// the sources.
    HashLists,
    /// The saved `lean-toolchain` files of commits. zan reads one in
    /// place of a fetch.
    ToolchainFiles,
}

impl IndexFiles {
    /// The directory in `index-v1/`.
    fn dir(self) -> &'static str {
        match self {
            IndexFiles::HashLists => zan_cache_mathlib::hash_list::DIR,
            IndexFiles::ToolchainFiles => zan_git::TOOLCHAIN_FILES,
        }
    }

    /// The number of hex digits in the name of a file.
    fn name_len(self) -> usize {
        match self {
            IndexFiles::HashLists => 16,
            IndexFiles::ToolchainFiles => 64,
        }
    }
}

/// Remove the files of `files` that zan did not write or read in the keep
/// period, or count them in a dry run. zan reads these files in place of
/// slower work, so a removal only costs time.
pub(crate) fn sweep_index(
    store: &Store,
    files: IndexFiles,
    keep: Duration,
    now: SystemTime,
    dry_run: bool,
) -> Result<SweptFiles, Diagnostic> {
    let mut swept = SweptFiles::default();
    let dir = store.root().join(zan_store::INDEX).join(files.dir());
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(swept),
        Err(e) => return Err(io_error("read directory", &dir, e)),
    };
    for entry in entries.flatten() {
        // Only the files, not the temporary files that zan writes now.
        let ours = entry.file_name().to_str().is_some_and(|name| {
            name.len() == files.name_len() && name.bytes().all(|b| b.is_ascii_hexdigit())
        });
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let old = meta
            .modified()
            .is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age >= keep));
        if !ours || !meta.is_file() || !old {
            continue;
        }
        if !dry_run {
            match zan_fs::remove_file(entry.path()) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(io_error("remove", &entry.path(), e)),
            }
        }
        swept.removed += 1;
        swept.bytes += zan_store::disk_bytes(&meta);
    }
    Ok(swept)
}

/// Remove the Mathlib build trees that no project links and the clone
/// trees that no `get` used in `keep` (see the module documentation), or
/// count them in a dry run.
pub(crate) fn sweep_trees(
    store: &Store,
    lock: &StoreLock,
    users: &Users,
    keep: Duration,
    now: SystemTime,
    dry_run: bool,
) -> Result<SharedSweep, Diagnostic> {
    let used = |id: &str| users.trees.contains(id);
    let mut swept = store
        .sweep_shared(lock, zan_store::MATHLIB_TREES, &used, keep, now, dry_run)
        .map_err(|e| e.to_diagnostic())?;
    // A project keeps no record of the tree that it cloned, so only the
    // time of the last clone counts.
    let cloned = store
        .sweep_shared(
            lock,
            zan_store::MATHLIB_CLONE_TREES,
            &|_| false,
            keep,
            now,
            dry_run,
        )
        .map_err(|e| e.to_diagnostic())?;
    swept.removed += cloned.removed;
    swept.bytes += cloned.bytes;
    swept.unused += cloned.unused;
    swept.unused_bytes += cloned.unused_bytes;
    swept.busy += cloned.busy;
    Ok(swept)
}

/// Remove the packs that no package links and the store trees of their
/// revisions, or count them in a dry run.
pub(crate) fn sweep_packs(
    store: &Store,
    dry_run: bool,
) -> Result<zan_git::RemovedPacks, Diagnostic> {
    zan_git::remove_unused_packs(store, dry_run).map_err(|e| e.to_diagnostic())
}

/// The size of the Lake cache.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct LakeCache {
    /// The disk bytes of the files.
    pub(crate) bytes: u64,
    /// The disk bytes of the files that did not change in the keep period.
    pub(crate) old_bytes: u64,
}

/// Measure the `lake-v1` bucket of `store`. Files that zan cannot read
/// count as zero bytes.
pub(crate) fn lake_cache(store: &Store, keep: Duration, now: SystemTime) -> LakeCache {
    let mut size = LakeCache::default();
    let mut dirs = vec![store.root().join(zan_store::LAKE)];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                dirs.push(entry.path());
                continue;
            }
            let bytes = zan_store::disk_bytes(&meta);
            size.bytes += bytes;
            let old = meta
                .modified()
                .is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age >= keep));
            if old {
                size.old_bytes += bytes;
            }
        }
    }
    size
}

/// A diagnostic for a failed file operation.
pub(crate) fn io_error(op: &'static str, path: &Path, source: io::Error) -> Diagnostic {
    zan_toolchain::Error::Io {
        op,
        path: path.to_path_buf(),
        source,
    }
    .to_diagnostic()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: Duration = Duration::from_hours(24);
    const KEEP: Duration = Duration::from_hours(24 * 30);

    fn ltar(dir: &Path, name: &str, age: Duration) {
        let path = dir.join(name);
        fs::write(&path, "ltar").unwrap();
        set_age(&path, age);
    }

    fn set_age(path: &Path, age: Duration) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - age)
            .unwrap();
    }

    /// A store with a `mathlib-v1` bucket in `root`.
    fn store(root: &Path) -> (Store, PathBuf) {
        let store = Store::open(root.join("store")).unwrap();
        let dir = store.root().join(zan_store::MATHLIB);
        fs::create_dir_all(&dir).unwrap();
        (store, dir)
    }

    /// The ctime of the files of a test is now, so gc measures from 2
    /// hours later, after the grace period.
    fn later() -> SystemTime {
        SystemTime::now() + Duration::from_hours(2)
    }

    /// A project in `root/name` with a `lean-toolchain` file and a list
    /// of archives, as zan reads it from a record in `root/name-home`.
    fn project(root: &Path, name: &str, list: &str) -> Project {
        let dir = root.join(name);
        fs::create_dir_all(dir.join(".lake/zan")).unwrap();
        fs::write(dir.join("lean-toolchain"), "leanprover/lean4:v4.37.1\n").unwrap();
        fs::write(dir.join(archives::FILE), list).unwrap();
        let text = serde_json::json!({
            "version": 1,
            "projects": [{"path": dir, "toolchain": "t", "last_used": 0}],
        })
        .to_string();
        let home = root.join(format!("{name}-home"));
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join(projects::FILE), text).unwrap();
        let mut loaded = projects::load(&home, DAY, SystemTime::now()).unwrap();
        loaded.pop().unwrap()
    }

    #[test]
    fn hash_lists_go_after_the_keep_period() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _) = store(tmp.path());
        let dir = store
            .root()
            .join(zan_store::INDEX)
            .join(zan_cache_mathlib::hash_list::DIR);
        fs::create_dir_all(&dir).unwrap();
        ltar(&dir, "00112233445566aa", DAY * 40);
        ltar(&dir, "00112233445566bb", DAY * 2);
        ltar(&dir, ".00112233445566cc.tmp", DAY * 40);
        let sweep = |dry_run| {
            sweep_index(
                &store,
                IndexFiles::HashLists,
                KEEP,
                SystemTime::now(),
                dry_run,
            )
            .unwrap()
        };
        assert_eq!(sweep(true).removed, 1);
        assert!(dir.join("00112233445566aa").exists());
        assert_eq!(sweep(false).removed, 1);
        assert!(!dir.join("00112233445566aa").exists());
        assert!(dir.join("00112233445566bb").exists());
        assert!(dir.join(".00112233445566cc.tmp").exists());
        // No directory is no error.
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(sweep(false).removed, 0);
    }

    #[test]
    fn saved_toolchain_files_go_after_the_keep_period() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _) = store(tmp.path());
        let dir = store
            .root()
            .join(zan_store::INDEX)
            .join(zan_git::TOOLCHAIN_FILES);
        fs::create_dir_all(&dir).unwrap();
        let (old, new) = ("a".repeat(64), "b".repeat(64));
        ltar(&dir, &old, DAY * 40);
        ltar(&dir, &new, DAY * 2);
        ltar(&dir, "00112233445566aa", DAY * 40);
        let swept = sweep_index(
            &store,
            IndexFiles::ToolchainFiles,
            KEEP,
            SystemTime::now(),
            false,
        )
        .unwrap();
        assert_eq!(swept.removed, 1);
        assert!(!dir.join(&old).exists());
        assert!(dir.join(&new).exists());
        assert!(dir.join("00112233445566aa").exists());
    }

    #[test]
    fn archives_that_no_list_names_go_after_the_keep_period() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, dir) = store(tmp.path());
        ltar(&dir, "a.ltar", DAY * 40);
        ltar(&dir, "b.ltar", DAY * 40);
        ltar(&dir, "c.ltar", DAY * 2);
        ltar(&dir, "d.ltar", Duration::ZERO);
        fs::write(dir.join("notes.txt"), "keep").unwrap();
        let a = project(tmp.path(), "p", "a.ltar\n");
        let users = || Ok(Users::read(std::slice::from_ref(&a), &[]));

        let dry = sweep_archives(&store, users, KEEP, later(), true).unwrap();
        assert_eq!((dry.removed, dry.unlisted), (1, 2));
        assert!(dir.join("b.ltar").exists());
        let swept = sweep_archives(&store, users, KEEP, later(), false).unwrap();
        assert_eq!((swept.removed, swept.unlisted), (1, 2));
        assert!(swept.unlisted_bytes > 0);
        assert!(!dir.join("b.ltar").exists());
        assert!(dir.join("c.ltar").exists());

        // `--keep-days 0` removes each file that no list names.
        let swept = sweep_archives(&store, users, Duration::ZERO, later(), false).unwrap();
        assert_eq!((swept.removed, swept.unlisted), (2, 0));
        assert!(dir.join("a.ltar").exists());
        assert!(!dir.join("c.ltar").exists());
        assert!(!dir.join("d.ltar").exists());
        assert!(dir.join("notes.txt").exists());
    }

    /// Sweep a store with an archive of 2 hours and one of 40 days, which
    /// no list names, and the users that `home` gives.
    fn sweep_with(home: Option<&Path>) -> (u64, u64) {
        let tmp = tempfile::tempdir().unwrap();
        let (store, dir) = store(tmp.path());
        ltar(&dir, "new.ltar", Duration::ZERO);
        ltar(&dir, "old.ltar", DAY * 40);
        let users = || read_users(home, &[], KEEP, later());
        let swept = sweep_archives(&store, users, KEEP, later(), false).unwrap();
        assert!(dir.join("new.ltar").exists());
        assert!(!dir.join("old.ltar").exists());
        (swept.removed, swept.unlisted)
    }

    // The first gc after an update from zan 0.0.6 has no record of
    // projects, and their gets wrote no list.
    #[test]
    fn the_first_gc_after_an_update_keeps_new_archives() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        assert_eq!(sweep_with(Some(&home)), (1, 1));
    }

    // The hint of Z0517 tells the user to remove the record.
    #[test]
    fn a_removed_record_keeps_new_archives() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        fs::write(
            home.join(projects::FILE),
            r#"{"version": 1, "projects": []}"#,
        )
        .unwrap();
        fs::remove_file(home.join(projects::FILE)).unwrap();
        assert_eq!(sweep_with(Some(&home)), (1, 1));
    }

    #[test]
    fn no_zan_home_keeps_new_archives() {
        assert_eq!(sweep_with(None), (1, 1));
    }

    #[test]
    fn two_projects_keep_the_archives_that_they_share() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let a = project(root, "a", "shared.ltar\na.ltar\n");
        let b = project(root, "b", "shared.ltar\nb.ltar\n");
        let users = Users::read(&[a.clone(), b.clone()], &[]);
        let mut keep: Vec<&str> = users.keep.iter().map(String::as_str).collect();
        keep.sort_unstable();
        assert_eq!(keep, ["a.ltar", "b.ltar", "shared.ltar"]);

        // A deleted project names nothing, and a project of elan counts
        // too.
        fs::remove_dir_all(&a.path).unwrap();
        let users = Users::read(&[a], std::slice::from_ref(&b.path));
        let mut keep: Vec<&str> = users.keep.iter().map(String::as_str).collect();
        keep.sort_unstable();
        assert_eq!(keep, ["b.ltar", "shared.ltar"]);
    }

    #[test]
    fn a_running_get_keeps_all_archives() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, dir) = store(tmp.path());
        ltar(&dir, "a.ltar", DAY * 40);
        let _get = LockOptions::shared()
            .lock(&dir.join(USE_LOCK), |_| {})
            .unwrap();
        // gc reads the lists only after it has the lock.
        let users = || -> Result<Users, Diagnostic> { panic!("read before the lock") };
        let swept = sweep_archives(&store, users, DAY, later(), false).unwrap();
        assert!(swept.busy);
        assert!(dir.join("a.ltar").exists());
    }
}
