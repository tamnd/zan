//! Tests of prune, clean, the store lock and the disk use.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Barrier;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, SystemTime};

use zan_fs::LockOptions;
use zan_store::{Entry, Error, ObjectId, PruneOptions, Store, Tree, TreeId};

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("cache")).unwrap();
    (dir, store)
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Put one file object for each text and a tree with them.
fn tree_of(store: &Store, texts: &[&str]) -> TreeId {
    let entries = texts
        .iter()
        .map(|text| {
            let object = store.put_bytes(text.as_bytes(), false).unwrap();
            Entry::file(format!("{text}.txt"), object.id, false)
        })
        .collect();
    store.put_tree(&Tree::new(entries).unwrap()).unwrap()
}

/// Options that see all present data as older than the grace period.
fn later(roots: Vec<TreeId>) -> PruneOptions {
    let mut options = PruneOptions::new(roots);
    options.now = SystemTime::now() + Duration::from_hours(2);
    options
}

fn has(store: &Store, text: &str) -> bool {
    store.has_object(&ObjectId::of(text.as_bytes()), false)
}

#[test]
fn prune_keeps_the_roots_and_removes_the_rest() {
    let (_dir, store) = store();
    let kept = tree_of(&store, &["a", "shared"]);
    let dropped = tree_of(&store, &["b", "shared"]);
    store.put_bytes(b"loose", false).unwrap();

    let lock = store.lock(|_| {}).unwrap();
    let pruned = store.prune(&lock, &later(vec![kept])).unwrap();
    assert_eq!((pruned.objects, pruned.trees), (2, 1));
    assert!(pruned.object_bytes > 0 && pruned.tree_bytes > 0);
    assert!(has(&store, "a") && has(&store, "shared"));
    assert!(!has(&store, "b") && !has(&store, "loose"));
    assert!(store.has_tree(&kept) && !store.has_tree(&dropped));
    for (object, exec) in store.tree(&kept).unwrap().objects() {
        store.verify_object(&object, exec).unwrap();
    }

    // A second prune finds nothing.
    let again = store.prune(&lock, &later(vec![kept])).unwrap();
    assert_eq!(again.bytes(), 0);
}

#[test]
fn prune_keeps_young_data() {
    let (_dir, store) = store();
    let tree = tree_of(&store, &["a"]);
    store.put_bytes(b"loose", false).unwrap();
    let lock = store.lock(|_| {}).unwrap();
    let pruned = store.prune(&lock, &PruneOptions::new(Vec::new())).unwrap();
    assert_eq!((pruned.objects, pruned.trees), (0, 0));
    // The young tree, its object and the loose object.
    assert_eq!(pruned.young, 3);
    assert!(pruned.young_bytes > 0);
    // The data is new, so it gets old one grace period from now.
    let until = pruned.young_until.unwrap();
    let after = SystemTime::now() + zan_store::GRACE;
    assert!(until <= after, "{until:?} {after:?}");
    assert!(
        until + Duration::from_mins(1) > after,
        "{until:?} {after:?}"
    );
    assert!(store.has_tree(&tree) && has(&store, "a") && has(&store, "loose"));

    // Without young data the time is not set.
    let pruned = store.prune(&lock, &later(Vec::new())).unwrap();
    assert_eq!((pruned.young, pruned.young_bytes), (0, 0));
    assert_eq!(pruned.young_until, None);
}

// The refresh changes the status time (ctime) on Unix and the creation
// time on Windows.
#[test]
fn a_second_put_makes_an_object_young_again() {
    let (_dir, store) = store();
    store.put_bytes(b"again", false).unwrap();
    thread::sleep(Duration::from_millis(50));
    let between = SystemTime::now();
    thread::sleep(Duration::from_millis(50));
    store.put_bytes(b"again", false).unwrap();
    let tree = tree_of(&store, &["t"]);
    thread::sleep(Duration::from_millis(50));
    let after_tree = SystemTime::now();
    thread::sleep(Duration::from_millis(50));
    tree_of(&store, &["t"]);

    let lock = store.lock(|_| {}).unwrap();
    let mut options = PruneOptions::new(Vec::new());
    options.grace = Duration::ZERO;
    options.now = between;
    options.dry_run = true;
    let pruned = store.prune(&lock, &options).unwrap();
    assert_eq!(pruned.objects, 0, "{pruned:?}");

    // The second `put_tree` makes the tree young too. The object `again`
    // is older than `after_tree`, so it goes.
    options.now = after_tree;
    options.dry_run = false;
    let pruned = store.prune(&lock, &options).unwrap();
    assert_eq!((pruned.objects, pruned.trees), (1, 0), "{pruned:?}");
    assert!(store.has_tree(&tree) && has(&store, "t") && !has(&store, "again"));
}

#[test]
fn a_store_without_the_prune_lock_works() {
    let (_dir, store) = store();
    let root = store.root().to_path_buf();
    let prune_lock = root.join(".prune.lock");
    tree_of(&store, &["old"]);
    // A store of zan 0.0.3 has no prune lock, and an open does not add it.
    fs::remove_file(&prune_lock).unwrap();
    let store = Store::open(&root).unwrap();
    assert!(!prune_lock.exists());

    // The first reuse makes the file.
    tree_of(&store, &["old"]);
    assert!(prune_lock.is_file());

    // So does the first prune.
    fs::remove_file(&prune_lock).unwrap();
    let lock = store.lock(|_| {}).unwrap();
    let pruned = store.prune(&lock, &later(Vec::new())).unwrap();
    assert_eq!((pruned.objects, pruned.trees), (1, 1), "{pruned:?}");
    assert!(prune_lock.is_file());

    // Clean keeps it.
    tree_of(&store, &["new"]);
    store.clean(&lock).unwrap();
    assert!(prune_lock.is_file());
    assert!(!has(&store, "new"));
}

/// Set the creation time of a file. Prune reads it on Windows.
#[cfg(windows)]
fn set_created(path: &Path, time: SystemTime) {
    use std::os::windows::fs::{FileTimesExt, OpenOptionsExt};
    const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
    let file = fs::OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .open(path)
        .unwrap();
    file.set_times(fs::FileTimes::new().set_created(time))
        .unwrap();
}

#[cfg(windows)]
#[test]
fn a_reused_object_stays_on_windows() {
    let (_dir, store) = store();
    let old = SystemTime::now() - Duration::from_hours(2);
    let tree = tree_of(&store, &["reused"]);
    let object = store.object_path(&ObjectId::of(b"reused"), false);
    let tree_path = store.tree_path(&tree);
    set_created(&object, old);
    set_created(&tree_path, old);
    let lock = store.lock(|_| {}).unwrap();
    let mut options = PruneOptions::new(Vec::new());
    options.dry_run = true;
    let plan = store.prune(&lock, &options).unwrap();
    assert_eq!((plan.objects, plan.trees), (1, 1), "{plan:?}");

    // A reuse sets a new creation time, so the prune keeps both.
    tree_of(&store, &["reused"]);
    options.dry_run = false;
    let pruned = store.prune(&lock, &options).unwrap();
    assert_eq!((pruned.objects, pruned.trees), (0, 0), "{pruned:?}");
    assert!(has(&store, "reused") && store.has_tree(&tree));

    // The prune deletes the old object. NTFS can give the new copy the
    // creation time of the deleted file, and zan sets a new one.
    set_created(&object, old);
    set_created(&tree_path, old);
    let pruned = store.prune(&lock, &options).unwrap();
    assert_eq!((pruned.objects, pruned.trees), (1, 1), "{pruned:?}");
    tree_of(&store, &["reused"]);
    let pruned = store.prune(&lock, &options).unwrap();
    assert_eq!((pruned.objects, pruned.trees), (0, 0), "{pruned:?}");
    assert!(has(&store, "reused") && store.has_tree(&tree));
}

#[cfg(windows)]
#[test]
fn an_adopted_link_makes_an_object_young_on_windows() {
    let (_dir, store) = store();
    store.put_bytes(b"olean", false).unwrap();
    let object = store.object_path(&ObjectId::of(b"olean"), false);
    set_created(&object, SystemTime::now() - Duration::from_hours(2));
    let staging = store.staging("install").unwrap();
    fs::write(staging.path().join("a.olean"), b"olean").unwrap();
    let adopted = store.adopt(staging.path()).unwrap();
    assert_eq!(adopted.shared, 1);

    // Windows gives no link count, so only the new creation time keeps the
    // object until the toolchain is a root.
    let lock = store.lock(|_| {}).unwrap();
    let pruned = store.prune(&lock, &PruneOptions::new(Vec::new())).unwrap();
    assert_eq!(pruned.objects, 0, "{pruned:?}");
    assert!(has(&store, "olean"));
}

#[test]
fn a_writer_waits_while_a_prune_deletes() {
    let (_dir, store) = store();
    let tree = tree_of(&store, &["w"]);
    // A prune holds this lock from the stat of an object to its delete.
    let held = LockOptions::exclusive()
        .try_lock(&store.root().join(".prune.lock"))
        .unwrap();
    // A new object needs no lock. On Windows it waits too, because its new
    // name can have an old creation time until zan sets a new one.
    if !cfg!(windows) {
        store.put_bytes(b"new", false).unwrap();
    }
    let done = AtomicBool::new(false);
    thread::scope(|scope| {
        let writer = scope.spawn(|| {
            store.put_bytes(b"w", false).unwrap();
            store.put_tree(&store.tree(&tree).unwrap()).unwrap();
            done.store(true, Ordering::SeqCst);
        });
        thread::sleep(Duration::from_millis(300));
        assert!(!done.load(Ordering::SeqCst), "the writer did not wait");
        drop(held);
        writer.join().unwrap();
    });
    assert!(done.load(Ordering::SeqCst));
}

#[cfg(unix)]
#[test]
fn prune_keeps_objects_with_other_links() {
    let (dir, store) = store();
    store.put_bytes(b"linked", false).unwrap();
    let path = store.object_path(&ObjectId::of(b"linked"), false);
    fs::hard_link(&path, dir.path().join("project-file")).unwrap();
    let lock = store.lock(|_| {}).unwrap();
    let pruned = store.prune(&lock, &later(Vec::new())).unwrap();
    assert_eq!((pruned.objects, pruned.linked), (0, 1));
    assert!(path.is_file());
}

#[cfg(unix)]
#[test]
fn a_dry_run_counts_released_links() {
    let (_dir, store) = store();
    let staging = store.staging("install").unwrap();
    fs::create_dir_all(staging.path().join("bin")).unwrap();
    fs::write(staging.path().join("bin/lean"), b"lean").unwrap();
    fs::write(staging.path().join("LICENSE"), b"license").unwrap();
    store.adopt(staging.path()).unwrap();
    let dest = store.root().join("toolchains-v1").join("x");
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    store.publish(staging, &dest).unwrap();

    let lock = store.lock(|_| {}).unwrap();
    let mut options = later(Vec::new());
    options.dry_run = true;
    let pruned = store.prune(&lock, &options).unwrap();
    assert_eq!((pruned.objects, pruned.linked), (0, 2));
    options.released = vec![dest.clone()];
    let pruned = store.prune(&lock, &options).unwrap();
    assert_eq!((pruned.objects, pruned.linked), (2, 0));
    assert!(dest.join("bin/lean").is_file());
}

/// Adopt the files into the store and publish them as the toolchain
/// `toolchains-v1/<name>`. The files are hard links to their objects.
#[cfg(unix)]
fn toolchain(store: &Store, name: &str, files: &[(&str, &[u8])]) -> (TreeId, PathBuf) {
    let staging = store.staging("install").unwrap();
    for (path, bytes) in files {
        let path = staging.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
    let tree = store.adopt(staging.path()).unwrap().tree.id();
    let dest = store.root().join("toolchains-v1").join(name);
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    store.publish(staging, &dest).unwrap();
    (tree, dest)
}

// The removal of a hard link sets the ctime of the object to now. Before
// `release`, a removed toolchain made all its objects young, and a prune in
// the same run freed almost nothing.
#[cfg(unix)]
#[test]
fn a_released_toolchain_frees_what_the_dry_run_said() {
    let (_dir, store) = store();
    let shared = vec![1u8; 20_000];
    let (lean, olean, young) = (vec![2u8; 30_000], vec![3u8; 40_000], vec![4u8; 50_000]);
    let (kept, kept_dest) = toolchain(&store, "kept", &[("bin/lean", &shared)]);
    let (_, dest) = toolchain(
        &store,
        "old",
        &[
            ("bin/lean", &lean),
            ("lib/lean/a.olean", &olean),
            ("lib/lean/b.olean", &young),
            ("share/shared", &shared),
        ],
    );
    thread::sleep(Duration::from_millis(100));
    let between = SystemTime::now();
    thread::sleep(Duration::from_millis(100));
    // A writer uses one object after `between`, so that object is young
    // and stays.
    store.put_bytes(&young, false).unwrap();

    let lock = store.lock(|_| {}).unwrap();
    let mut options = PruneOptions::new(vec![kept]);
    options.grace = Duration::ZERO;
    options.now = between;
    options.dry_run = true;
    options.released = vec![dest.clone()];
    let plan = store.prune(&lock, &options).unwrap();
    assert_eq!(
        (plan.objects, plan.trees, plan.young),
        (2, 1, 1),
        "{plan:?}"
    );
    assert!(dest.join("bin/lean").is_file());

    // An earlier prune wrote its process id into the prune lock. The first
    // write of the id fills one block, and that is not part of the plan.
    drop(
        LockOptions::exclusive()
            .try_lock(&store.root().join(".prune.lock"))
            .unwrap(),
    );
    let before = zan_store::disk_usage(store.root()).unwrap().bytes;
    let now = store.release(&dest).unwrap().unwrap();
    assert!(!dest.exists());
    options.dry_run = false;
    options.released = Vec::new();
    let pruned = store.prune(&lock, &options).unwrap();
    let after = zan_store::disk_usage(store.root()).unwrap().bytes;
    assert_eq!((pruned.objects, pruned.trees), (plan.objects, plan.trees));
    assert_eq!(pruned.removed, plan.removed);
    assert_eq!(now + pruned.bytes(), plan.bytes());
    assert_eq!(before - after, plan.bytes());
    assert!(plan.bytes() >= 70_000, "{plan:?}");

    // The trash keeps only the link of the young object, so that the
    // object does not get young again. The kept toolchain stays.
    let trash = names(store.tmp());
    assert_eq!(trash.len(), 1, "{trash:?}");
    let entry = store.tmp().join(&trash[0]);
    assert_eq!(names(&entry), ["lib"]);
    assert_eq!(names(&entry.join("lib/lean")), ["b.olean"]);
    assert_eq!(fs::read(kept_dest.join("bin/lean")).unwrap(), shared);
    assert!(store.has_object(&ObjectId::of(&shared), false));
    assert!(store.has_object(&ObjectId::of(&young), false));
    assert!(!store.has_object(&ObjectId::of(&lean), false));
}

/// The status time (ctime) of a file.
#[cfg(unix)]
fn ctime(path: &Path) -> SystemTime {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path).unwrap();
    let nanos = u32::try_from(meta.ctime_nsec()).unwrap();
    SystemTime::UNIX_EPOCH + Duration::new(u64::try_from(meta.ctime()).unwrap(), nanos)
}

/// The latest status time of the objects in the store.
#[cfg(unix)]
fn newest_object(store: &Store) -> SystemTime {
    let mut newest = SystemTime::UNIX_EPOCH;
    for shard in fs::read_dir(store.root().join("objects-v1")).unwrap() {
        for object in fs::read_dir(shard.unwrap().path()).unwrap() {
            newest = newest.max(ctime(&object.unwrap().path()));
        }
    }
    newest
}

// The delete of a hard link sets the ctime of its object to now. A prune
// that deleted the trash link of a young object would make it young again
// and keep it for one more grace period. The trash entry keeps such links,
// so the time of the young data holds, and a later prune frees it.
#[cfg(unix)]
#[test]
fn the_trash_keeps_the_links_of_young_objects() {
    let (_dir, store) = store();
    let (_, dest) = toolchain(&store, "x", &[("bin/lean", b"lean"), ("lib/a", b"a")]);
    let installed = newest_object(&store);
    thread::sleep(Duration::from_millis(200));

    let lock = store.lock(|_| {}).unwrap();
    let mut options = PruneOptions::new(Vec::new());
    options.dry_run = true;
    options.released = vec![dest.clone()];
    let plan = store.prune(&lock, &options).unwrap();
    assert_eq!((plan.objects, plan.young, plan.tmp), (0, 3, 0), "{plan:?}");

    store.release(&dest).unwrap().unwrap();
    let pruned = store.prune(&lock, &PruneOptions::new(Vec::new())).unwrap();
    assert_eq!(
        (pruned.objects, pruned.young, pruned.tmp),
        (0, 3, 0),
        "{pruned:?}"
    );
    // No delete changed the objects, so the time is the one of the plan.
    assert_eq!(newest_object(&store), installed);
    assert_eq!(pruned.young_until, plan.young_until);
    assert_eq!(pruned.young_bytes, plan.young_bytes);
    let trash = names(store.tmp());
    assert_eq!(trash.len(), 1, "{trash:?}");

    // When the objects are old, a prune frees them and removes the entry.
    let pruned = store.prune(&lock, &later(Vec::new())).unwrap();
    assert_eq!(
        (pruned.objects, pruned.young, pruned.tmp),
        (2, 0, 1),
        "{pruned:?}"
    );
    assert_eq!(names(store.tmp()), Vec::<String>::new());
}

// Another toolchain still links an object of a removed one. The trash keeps
// only the links of the young objects. The shared object has another link,
// so its link in the trash goes, and the object stays.
#[cfg(unix)]
#[test]
fn the_trash_keeps_only_the_links_of_young_objects() {
    let (_dir, store) = store();
    let both: &[u8] = b"shared";
    let (_, gone) = toolchain(&store, "gone", &[("bin/lean", b"lean"), ("share/s", both)]);
    let (kept_tree, kept) = toolchain(
        &store,
        "kept",
        &[("bin/other", b"other"), ("share/s", both)],
    );
    store.release(&gone).unwrap().unwrap();
    let lock = store.lock(|_| {}).unwrap();

    // Without a root, the shared object stays for its link in `kept`.
    let pruned = store.prune(&lock, &PruneOptions::new(Vec::new())).unwrap();
    assert_eq!((pruned.objects, pruned.tmp), (0, 0), "{pruned:?}");
    let trash = store.tmp().join(&names(store.tmp())[0]);
    assert_eq!(names(&trash), ["bin"]);
    assert_eq!(names(&trash.join("bin")), ["lean"]);
    assert_eq!(fs::read(kept.join("share/s")).unwrap(), both);

    // With `kept` as a root, a later prune frees the object of `gone` only.
    let pruned = store.prune(&lock, &later(vec![kept_tree])).unwrap();
    assert_eq!((pruned.objects, pruned.tmp), (1, 1), "{pruned:?}");
    assert_eq!(names(store.tmp()), Vec::<String>::new());
    assert!(has(&store, "shared") && has(&store, "other") && !has(&store, "lean"));
    assert_eq!(fs::read(kept.join("share/s")).unwrap(), both);
}

// A prune that is killed while it deletes a trash entry leaves part of it.
// The delete of one link made its object young again. The next prune keeps
// the young objects and the rest of the entry. A later prune frees all, and
// an entry older than `tmp_age` goes in any case.
#[cfg(unix)]
#[test]
fn a_prune_killed_in_the_trash_leaves_no_entry_for_ever() {
    let (_dir, store) = store();
    let files: &[(&str, &[u8])] = &[("bin/lean", b"lean"), ("lib/a", b"a"), ("lib/b", b"b")];
    let (_, dest) = toolchain(&store, "x", files);
    store.release(&dest).unwrap().unwrap();
    let trash = store.tmp().join(&names(store.tmp())[0]);
    thread::sleep(Duration::from_millis(100));
    // The killed prune deleted one link.
    fs::remove_file(trash.join("lib/a")).unwrap();
    let restarted = ctime(&store.object_path(&ObjectId::of(b"a"), false));

    let lock = store.lock(|_| {}).unwrap();
    let pruned = store.prune(&lock, &PruneOptions::new(Vec::new())).unwrap();
    assert_eq!(
        (pruned.objects, pruned.young, pruned.tmp),
        (0, 4, 0),
        "{pruned:?}"
    );
    assert!(pruned.young_until.unwrap() >= restarted + zan_store::GRACE);
    assert!(trash.join("bin/lean").is_file() && trash.join("lib/b").is_file());

    // An entry older than `tmp_age` goes, also with young links in it. The
    // dry run says that this makes the objects young again.
    let mut options = PruneOptions::new(Vec::new());
    options.tmp_age = Duration::ZERO;
    options.dry_run = true;
    let plan = store.prune(&lock, &options).unwrap();
    assert_eq!((plan.objects, plan.tmp), (0, 1), "{plan:?}");
    assert!(plan.young_until.unwrap() >= options.now + options.grace);

    // When the objects are old, a prune frees them and removes the entry.
    let pruned = store.prune(&lock, &later(Vec::new())).unwrap();
    assert_eq!((pruned.objects, pruned.tmp), (3, 1), "{pruned:?}");
    assert_eq!(names(store.tmp()), Vec::<String>::new());
    assert!(!has(&store, "a") && !has(&store, "lean"));
}

// Two cleaners, for example a gc and an uninstall, can remove the same
// trash entry at the same time. Each one must take an entry that the other
// one removed first as done, also when read-only entries make it clear the
// flags and try again.
#[test]
fn removers_of_one_tree_at_the_same_time_all_succeed() {
    let dir = tempfile::tempdir().unwrap();
    for round in 0..20 {
        let root = dir.path().join(format!("trash-{round}"));
        for d in 0..8 {
            let sub = root.join(format!("d{d}/e"));
            fs::create_dir_all(&sub).unwrap();
            for f in 0..16 {
                let file = sub.join(format!("f{f}"));
                fs::write(&file, b"x").unwrap();
                read_only(&file);
            }
            read_only(&sub);
            read_only(sub.parent().unwrap());
        }
        let start = Barrier::new(4);
        thread::scope(|scope| {
            let removers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        zan_store::remove_tree(&root)
                    })
                })
                .collect();
            for remover in removers {
                remover.join().unwrap().unwrap();
            }
        });
        assert!(!root.exists(), "round {round}");
    }
}

// A real permission error must come back as such. zan makes the entries
// under the path writable, but never the parent, so the delete fails with
// "permission denied" and the directory stays. Root may write to a
// read-only directory, so the test does nothing for root.
#[cfg(unix)]
#[test]
fn remove_tree_gives_back_a_real_permission_error() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("parent");
    let tree = parent.join("tree");
    fs::create_dir_all(tree.join("sub")).unwrap();
    fs::write(tree.join("sub/file"), b"x").unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();
    let root = fs::write(parent.join("probe"), b"").is_ok();
    let result = zan_store::remove_tree(&tree);
    let mode = fs::metadata(&parent).unwrap().permissions().mode() & 0o777;
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
    if root {
        return;
    }
    let e = result.unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
    assert!(tree.is_dir());
    assert_eq!(mode, 0o555);
}

fn read_only(path: &Path) {
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(path, permissions).unwrap();
}

#[test]
fn release_deletes_copies_at_once() {
    let (_dir, store) = store();
    let dest = store.root().join("toolchains-v1").join("copied");
    fs::create_dir_all(dest.join("bin")).unwrap();
    fs::write(dest.join("bin/lean"), vec![5u8; 10_000]).unwrap();
    let freed = store.release(&dest).unwrap().unwrap();
    assert!(freed >= 10_000, "{freed}");
    assert!(!dest.exists());
    // No file has another link, so no trash is left.
    assert_eq!(names(store.tmp()), Vec::<String>::new());
    assert_eq!(store.release(&dest).unwrap(), None);
}

#[cfg(unix)]
#[test]
fn release_keeps_hard_links_for_the_prune() {
    let (_dir, store) = store();
    let (_, dest) = toolchain(&store, "x", &[("bin/lean", b"lean")]);
    fs::write(dest.join("notes.txt"), b"a copy").unwrap();
    store.release(&dest).unwrap().unwrap();
    let trash = names(store.tmp());
    assert_eq!(trash.len(), 1, "{trash:?}");
    assert!(trash[0].starts_with("trash-"), "{trash:?}");
    let entry = store.tmp().join(&trash[0]);
    assert!(entry.join("bin/lean").is_file());
    assert!(!entry.join("notes.txt").exists());

    // The trash is not counted as a link, so the old object goes.
    let lock = store.lock(|_| {}).unwrap();
    let pruned = store.prune(&lock, &later(Vec::new())).unwrap();
    assert_eq!((pruned.objects, pruned.linked, pruned.tmp), (1, 0, 1));
    assert_eq!(names(store.tmp()), Vec::<String>::new());
}

#[test]
fn a_dry_run_removes_nothing() {
    let (_dir, store) = store();
    let tree = tree_of(&store, &["a", "b"]);
    let lock = store.lock(|_| {}).unwrap();
    let mut options = later(Vec::new());
    options.dry_run = true;
    let plan = store.prune(&lock, &options).unwrap();
    assert_eq!((plan.objects, plan.trees), (2, 1));
    assert!(store.has_tree(&tree) && has(&store, "a"));
    options.dry_run = false;
    assert_eq!(store.prune(&lock, &options).unwrap(), plan);
    assert!(!store.has_tree(&tree) && !has(&store, "a"));
}

// An install puts its tree before the syncs of the publish. When the syncs
// take longer than the grace period, a prune sees an old tree that has no
// root yet, and an object of a copied file that has no other link.
#[test]
fn a_slow_publish_puts_back_what_a_prune_deleted() {
    let (_dir, store) = store();
    let staging = store.staging("install").unwrap();
    fs::create_dir_all(staging.path().join("bin")).unwrap();
    fs::write(staging.path().join("bin/lean"), b"lean").unwrap();
    let lean = store.put_bytes(b"lean", false).unwrap();
    let tree = Tree::new(vec![
        Entry::dir("bin"),
        Entry::file("bin/lean", lean.id, false),
    ])
    .unwrap();
    store.put_tree(&tree).unwrap();

    let lock = store.lock(|_| {}).unwrap();
    let pruned = store.prune(&lock, &later(Vec::new())).unwrap();
    assert_eq!((pruned.objects, pruned.trees), (1, 1));
    assert!(!store.has_tree(&tree.id()));

    let dest = store.root().join("toolchains-v1").join("x");
    store.publish_tree(staging, &dest, &tree).unwrap();
    assert!(store.has_tree(&tree.id()));
    store.verify_object(&lean.id, false).unwrap();
    assert_eq!(fs::read(dest.join("bin/lean")).unwrap(), b"lean");
    let pruned = store.prune(&lock, &later(vec![tree.id()])).unwrap();
    assert_eq!((pruned.objects, pruned.trees), (0, 0));
}

// `publish_tree` holds the prune lock shared, and `put_reader` in it takes
// the lock shared a second time. A prune that waits for the exclusive lock
// must not make that second lock wait. zan polls each lock without a wait,
// so a waiting prune holds nothing, and a shared lock goes to each handle
// while only shared locks are held.
#[test]
fn a_waiting_prune_does_not_stop_a_publish() {
    let (_dir, store) = store();
    let root = store.root().to_path_buf();
    let staging = store.staging("install").unwrap();
    fs::create_dir_all(staging.path().join("bin")).unwrap();
    fs::write(staging.path().join("bin/lean"), b"lean").unwrap();
    let lean = store.put_bytes(b"lean", false).unwrap();
    let tree = Tree::new(vec![
        Entry::dir("bin"),
        Entry::file("bin/lean", lean.id, false),
    ])
    .unwrap();
    store.put_tree(&tree).unwrap();
    let lock = store.lock(|_| {}).unwrap();
    let pruned = store.prune(&lock, &later(Vec::new())).unwrap();
    assert_eq!((pruned.objects, pruned.trees), (1, 1));
    drop(lock);

    let path = root.join(".prune.lock");
    let held = LockOptions::shared().lock(&path, |_| {}).unwrap();
    let waiting = AtomicBool::new(false);
    let published = AtomicBool::new(false);
    thread::scope(|scope| {
        let prune = scope.spawn(|| {
            LockOptions::exclusive()
                .timeout(Some(Duration::from_mins(1)))
                .lock(&path, |_| waiting.store(true, Ordering::SeqCst))
                .unwrap()
        });
        while !waiting.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(5));
        }
        let publish = scope.spawn(|| {
            let other = Store::open(&root).unwrap();
            let dest = root.join("toolchains-v1").join("x");
            other.publish_tree(staging, &dest, &tree).unwrap();
            published.store(true, Ordering::SeqCst);
        });
        let start = std::time::Instant::now();
        while !published.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(20) {
            thread::sleep(Duration::from_millis(10));
        }
        // Release the lock before the check, so that a failed check does
        // not leave both threads waiting.
        drop(held);
        assert!(published.load(Ordering::SeqCst), "the publish waited");
        publish.join().unwrap();
        drop(prune.join().unwrap());
    });
    assert!(store.has_tree(&tree.id()));
    store.verify_object(&lean.id, false).unwrap();
}

#[test]
fn a_root_without_a_tree_file_is_skipped() {
    let (_dir, store) = store();
    let lock = store.lock(|_| {}).unwrap();
    let pruned = store.prune(&lock, &later(vec![TreeId([9; 32])])).unwrap();
    assert_eq!(pruned.bytes(), 0);
}

#[test]
fn a_corrupt_root_tree_stops_the_prune() {
    let (_dir, store) = store();
    let tree = tree_of(&store, &["a"]);
    store.put_bytes(b"loose", false).unwrap();
    let path = store.tree_path(&tree);
    let mut permissions = fs::metadata(&path).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    fs::set_permissions(&path, permissions).unwrap();
    fs::write(&path, b"broken").unwrap();
    let lock = store.lock(|_| {}).unwrap();
    assert!(matches!(
        store.prune(&lock, &later(vec![tree])),
        Err(Error::Corrupt { .. })
    ));
    assert!(has(&store, "loose"));
}

#[test]
fn prune_removes_old_tmp_entries_and_trash() {
    let (_dir, store) = store();
    let tmp = store.tmp().to_path_buf();
    fs::write(tmp.join("old.part"), b"old").unwrap();
    // A killed `zan outdated` leaves its bare repo in `tmp/`.
    fs::create_dir_all(tmp.join("peek-1-0/objects/pack")).unwrap();
    fs::write(tmp.join("peek-1-0/objects/pack/a.pack"), b"pack").unwrap();
    fs::create_dir_all(tmp.join("trash-1/entry")).unwrap();
    fs::write(tmp.join("trash-1/entry/file"), b"x").unwrap();
    thread::sleep(Duration::from_millis(50));
    let cutoff = SystemTime::now();
    thread::sleep(Duration::from_millis(50));
    // A writer sets the time of an object before it renames the file out
    // of `tmp/`. The file is new all the same, so it stays.
    let fresh = fs::File::create(tmp.join("fresh.part")).unwrap();
    fresh
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(zan_store::OBJECT_MTIME))
        .unwrap();
    drop(fresh);

    let lock = store.lock(|_| {}).unwrap();
    let mut options = PruneOptions::new(Vec::new());
    options.now = cutoff;
    options.tmp_age = Duration::ZERO;
    let pruned = store.prune(&lock, &options).unwrap();
    assert_eq!(pruned.tmp, 3);
    assert!(pruned.tmp_bytes > 0);
    assert_eq!(names(&tmp), ["fresh.part"]);
}

// On Windows a file in the trash that another process has open does not
// go. The prune leaves that trash entry for the next prune and does not
// fail.
#[cfg(windows)]
#[test]
fn prune_leaves_a_trash_entry_with_an_open_file() {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    let (_dir, store) = store();
    let tmp = store.tmp().to_path_buf();
    fs::create_dir_all(tmp.join("trash-1/lib")).unwrap();
    fs::write(tmp.join("trash-1/lib/F.olean"), b"x").unwrap();
    let file = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(tmp.join("trash-1/lib/F.olean"))
        .unwrap();

    let lock = store.lock(|_| {}).unwrap();
    let pruned = store.prune(&lock, &later(Vec::new())).unwrap();
    assert_eq!(pruned.tmp, 0);
    assert!(tmp.join("trash-1").exists());

    drop(file);
    let pruned = store.prune(&lock, &later(Vec::new())).unwrap();
    assert_eq!(pruned.tmp, 1);
    assert!(!tmp.join("trash-1").exists());
}

#[test]
fn prune_removes_old_versions_of_known_buckets_only() {
    let (_dir, store) = store();
    let root = store.root().to_path_buf();
    for dir in [
        "objects-v0/ab",
        "toolchains-v0/x",
        "objects-v2",
        "photos-v0",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    fs::write(root.join("objects-v0/ab/file"), b"old").unwrap();
    let lock = store.lock(|_| {}).unwrap();
    let pruned = store.prune(&lock, &PruneOptions::new(Vec::new())).unwrap();
    assert_eq!(pruned.buckets, ["objects-v0", "toolchains-v0"]);
    assert!(pruned.bucket_bytes > 0);
    let names = names(&root);
    assert!(
        !names
            .iter()
            .any(|n| n == "objects-v0" || n == "toolchains-v0")
    );
    assert!(names.iter().any(|n| n == "objects-v2"));
    assert!(names.iter().any(|n| n == "photos-v0"));
}

#[test]
fn clean_keeps_the_markers_the_locks_and_busy_entries() {
    let (_dir, store) = store();
    tree_of(&store, &["a"]);
    let toolchains = store.root().join("toolchains-v1");
    for name in ["free", "busy"] {
        fs::create_dir_all(toolchains.join(name).join("bin")).unwrap();
        fs::write(toolchains.join(name).join("bin/lean"), b"lean").unwrap();
    }
    fs::write(toolchains.join("free.used"), b"").unwrap();
    let held = LockOptions::exclusive()
        .try_lock(&toolchains.join("busy.lock"))
        .unwrap();
    LockOptions::exclusive()
        .try_lock(&toolchains.join("free.lock"))
        .unwrap();
    fs::write(store.tmp().join("download.part"), b"young").unwrap();

    let lock = store.lock(|_| {}).unwrap();
    let cleaned = store.clean(&lock).unwrap();
    assert_eq!(cleaned.busy, [toolchains.join("busy")]);
    assert!(cleaned.entries >= 4, "{cleaned:?}");
    assert!(cleaned.bytes > 0);
    assert_eq!(
        names(store.root()),
        [
            ".git",
            ".gitignore",
            ".lock",
            ".prune.lock",
            "CACHEDIR.TAG",
            "VERSION",
            "objects-v1",
            "tmp",
            "toolchains-v1",
            "trees-v1"
        ]
    );
    assert_eq!(names(&toolchains), ["busy", "busy.lock", "free.lock"]);
    assert_eq!(
        names(&store.root().join("objects-v1")),
        Vec::<String>::new()
    );
    assert_eq!(names(&store.root().join("trees-v1")), Vec::<String>::new());
    // A young file in `tmp/` can belong to a running download.
    assert_eq!(names(store.tmp()), ["download.part"]);
    drop(held);

    // The store still works.
    let tree = tree_of(&store, &["a"]);
    assert!(store.tree(&tree).is_ok());
}

// Each inode counts once, and a file with a link outside the store frees
// nothing. Lake 4.38 links the artifacts of a project into `lake-v1`, so
// most of that bucket can be shared.
#[cfg(unix)]
#[test]
fn clean_counts_the_bytes_that_it_frees() {
    let (dir, store) = store();
    toolchain(&store, "x", &[("bin/lean", &vec![1u8; 40_000])]);
    let lake = store.root().join("lake-v1");
    fs::create_dir_all(lake.join("artifacts")).unwrap();
    // Two links in the store, and one artifact that a project links too.
    fs::write(lake.join("artifacts/a.olean"), vec![2u8; 30_000]).unwrap();
    fs::hard_link(lake.join("artifacts/a.olean"), lake.join("a-copy.olean")).unwrap();
    fs::write(lake.join("artifacts/b.olean"), vec![3u8; 50_000]).unwrap();
    let project = dir.path().join("project.olean");
    fs::hard_link(lake.join("artifacts/b.olean"), &project).unwrap();

    let usage = zan_store::disk_usage(store.root()).unwrap();
    let bucket = usage.buckets.iter().find(|b| b.name == "lake-v1").unwrap();
    let b = fs::metadata(&project).unwrap();
    assert_eq!(bucket.shared, zan_store::disk_bytes(&b));
    assert_eq!(usage.shared, bucket.shared);
    let toolchains = usage
        .buckets
        .iter()
        .find(|b| b.name == "toolchains-v1")
        .unwrap();
    assert_eq!(toolchains.shared, 0);

    let lock = store.lock(|_| {}).unwrap();
    let before = zan_store::disk_usage(store.root()).unwrap().bytes;
    let cleaned = store.clean(&lock).unwrap();
    let after = zan_store::disk_usage(store.root()).unwrap().bytes;
    // The store no longer has the shared file, but the disk keeps it.
    assert_eq!(cleaned.bytes, before - after - zan_store::disk_bytes(&b));
    assert!(cleaned.bytes >= 70_000, "{cleaned:?}");
    assert!(cleaned.bytes < 150_000, "{cleaned:?}");
    assert_eq!(fs::read(&project).unwrap(), vec![3u8; 50_000]);
}

#[test]
fn clear_bucket_removes_one_bucket() {
    let (_dir, store) = store();
    let mathlib = store.root().join("mathlib-v1");
    fs::create_dir_all(&mathlib).unwrap();
    fs::write(mathlib.join("0123456789abcdef.ltar"), b"archive").unwrap();
    let tree = tree_of(&store, &["a"]);
    let lock = store.lock(|_| {}).unwrap();
    let cleaned = store.clear_bucket(&lock, "mathlib-v1").unwrap();
    assert_eq!(cleaned.entries, 1);
    assert_eq!(names(&mathlib), Vec::<String>::new());
    assert!(store.has_tree(&tree));
    let none = store.clear_bucket(&lock, "sources-v1").unwrap();
    assert_eq!(none.entries, 0);
}

#[test]
fn open_existing_refuses_a_directory_that_is_not_a_store() {
    let dir = tempfile::tempdir().unwrap();
    assert!(
        Store::open_existing(dir.path().join("none"))
            .unwrap()
            .is_none()
    );

    let home = dir.path().join("home");
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join("notes.txt"), b"keep me").unwrap();
    let err = Store::open_existing(&home).unwrap_err();
    assert!(matches!(err, Error::NotAStore(_)), "{err:?}");
    assert_eq!(err.code(), zan_errors::Code::SettingInvalid);
    assert_eq!(err.to_diagnostic().hints().len(), 1);

    // A `VERSION` file is not enough without `CACHEDIR.TAG`.
    fs::write(home.join("VERSION"), b"1\n").unwrap();
    assert!(matches!(
        Store::open_existing(&home),
        Err(Error::NotAStore(_))
    ));
    assert_eq!(names(&home), ["VERSION", "notes.txt"]);

    let root = dir.path().join("cache");
    Store::open(&root).unwrap();
    assert!(Store::open_existing(&root).unwrap().is_some());
}

#[test]
fn the_store_lock_waits_for_the_holder() {
    let (_dir, store) = store();
    let root = store.root().to_path_buf();
    let first = store.lock(|_| {}).unwrap();
    let waited = AtomicBool::new(false);
    thread::scope(|scope| {
        let handle = scope.spawn(|| {
            let other = Store::open(&root).unwrap();
            let _lock = other
                .lock(|_| waited.store(true, Ordering::SeqCst))
                .unwrap();
        });
        thread::sleep(Duration::from_millis(200));
        drop(first);
        handle.join().unwrap();
    });
    assert!(waited.load(Ordering::SeqCst));
}

#[test]
fn disk_usage_counts_each_file_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("cache");
    let none = zan_store::disk_usage(&root).unwrap();
    assert!(!none.exists);
    assert_eq!(none.bytes, 0);
    assert!(!root.exists());

    let store = Store::open(&root).unwrap();
    let staging = store.staging("install").unwrap();
    fs::create_dir_all(staging.path().join("bin")).unwrap();
    fs::write(staging.path().join("bin/lean"), vec![7u8; 10_000]).unwrap();
    fs::write(staging.path().join("LICENSE"), b"license").unwrap();
    store.adopt(staging.path()).unwrap();
    let dest = root.join("toolchains-v1").join("x");
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    store.publish(staging, &dest).unwrap();
    store.put_bytes(b"loose", false).unwrap();

    let usage = zan_store::disk_usage(&root).unwrap();
    assert!(usage.exists);
    assert_eq!(usage.buckets[0].name, "toolchains-v1");
    assert_eq!(usage.buckets[0].dirs, 1);
    let objects = usage
        .buckets
        .iter()
        .find(|b| b.name == "objects-v1")
        .unwrap();
    if cfg!(unix) {
        // The two toolchain files are hard links, counted in `toolchains-v1`.
        assert_eq!(usage.buckets[0].files, 2);
        assert_eq!(objects.files, 1);
    }
    let sum: u64 = usage.buckets.iter().map(|b| b.bytes).sum();
    assert!(usage.bytes >= sum && usage.bytes > 10_000);
}

#[test]
fn store_usage_splits_a_project_into_own_and_shared() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("cache");
    Store::open(&root).unwrap();
    let artifact = root.join("lake-v1").join("artifact");
    fs::create_dir_all(artifact.parent().unwrap()).unwrap();
    fs::write(&artifact, vec![1u8; 20_000]).unwrap();

    let project = dir.path().join("project");
    let build = project.join(".lake").join("build");
    fs::create_dir_all(&build).unwrap();
    fs::write(project.join("Main.lean"), vec![2u8; 30_000]).unwrap();
    fs::hard_link(project.join("Main.lean"), build.join("Main.copy")).unwrap();
    fs::hard_link(&artifact, build.join("artifact")).unwrap();
    let missing = dir.path().join("missing");

    let store = zan_store::store_usage(&root).unwrap();
    assert_eq!(store.usage, zan_store::disk_usage(&root).unwrap());
    let calls = std::sync::Mutex::new(Vec::new());
    let dirs = store.measure(&[project.clone(), missing.clone()], &|done| {
        calls.lock().unwrap().push(done);
    });
    let mut calls = calls.into_inner().unwrap();
    calls.sort_unstable();
    assert_eq!(calls, [1, 2]);
    assert_eq!(dirs.len(), 2);
    assert_eq!(dirs[0].path, project);
    assert!(dirs[0].exists);
    assert!(!dirs[1].exists);
    assert_eq!((dirs[1].own, dirs[1].shared), (0, 0));

    let bytes = |path: &Path| zan_store::disk_bytes(&fs::symlink_metadata(path).unwrap());
    let folders = bytes(&project) + bytes(&project.join(".lake")) + bytes(&build);
    let linked = bytes(&artifact);
    if cfg!(unix) {
        // The second name of `Main.lean` counts once, and the link of the
        // store file is shared.
        assert_eq!(dirs[0].own, folders + bytes(&project.join("Main.lean")));
        assert_eq!(dirs[0].shared, linked);
    } else {
        assert_eq!(dirs[0].shared, 0);
        assert!(dirs[0].own >= linked + 2 * bytes(&project.join("Main.lean")));
    }
}

/// The environment variable that turns [`writer_child`] on.
const WRITER: &str = "ZAN_TEST_WRITER_STORE";

/// The writer of `prune_while_another_process_writes`. It is a test so that
/// the test binary can run it in a child process.
#[test]
#[ignore = "a helper process of `prune_while_another_process_writes`"]
fn writer_child() {
    let Some(root) = std::env::var_os(WRITER) else {
        return;
    };
    let seed = std::env::var("ZAN_TEST_WRITER_SEED").unwrap();
    let store = Store::open(PathBuf::from(root)).unwrap();
    let list = store.root().join(format!("written-{seed}.txt"));
    let mut out = fs::File::create(list).unwrap();
    for i in 0..150 {
        let entries = (0..4)
            .map(|j| {
                let text = format!("{seed} {i} {j} {}", "x".repeat(j * 100));
                let object = store.put_bytes(text.as_bytes(), j == 3).unwrap();
                Entry::file(format!("f{j}"), object.id, j == 3)
            })
            .collect();
        let id = store.put_tree(&Tree::new(entries).unwrap()).unwrap();
        writeln!(out, "{}", id.to_hex()).unwrap();
    }
    out.sync_all().unwrap();
}

#[test]
fn prune_while_another_process_writes() {
    let (_dir, store) = store();
    let garbage = tree_of(&store, &["g1", "g2", "g3"]);
    store.put_bytes(b"loose garbage", false).unwrap();
    thread::sleep(Duration::from_millis(100));
    let t0 = SystemTime::now();
    thread::sleep(Duration::from_millis(100));

    let exe = std::env::current_exe().unwrap();
    let children: Vec<_> = (0..2)
        .map(|seed| {
            Command::new(&exe)
                .args(["writer_child", "--exact", "--ignored", "--test-threads=1"])
                .env(WRITER, store.root())
                .env("ZAN_TEST_WRITER_SEED", seed.to_string())
                .spawn()
                .unwrap()
        })
        .collect();

    // Prune again and again while the writers run. Data older than `t0` is
    // garbage, and the data of the writers is newer.
    let mut options = PruneOptions::new(Vec::new());
    options.now = t0;
    options.grace = Duration::ZERO;
    let mut rounds = 0;
    let mut children = children;
    loop {
        let lock = store.lock(|_| {}).unwrap();
        store.prune(&lock, &options).unwrap();
        drop(lock);
        rounds += 1;
        let done = children.iter_mut().all(|c| c.try_wait().unwrap().is_some());
        if done {
            break;
        }
    }
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }
    assert!(rounds >= 1);

    let lock = store.lock(|_| {}).unwrap();
    store.prune(&lock, &options).unwrap();
    assert!(!store.has_tree(&garbage));
    assert!(!has(&store, "g1") && !has(&store, "loose garbage"));
    let mut trees = 0;
    for seed in 0..2 {
        let list = fs::read_to_string(store.root().join(format!("written-{seed}.txt"))).unwrap();
        for line in list.lines() {
            let id: TreeId = line.parse().unwrap();
            for (object, exec) in store.tree(&id).unwrap().objects() {
                store.verify_object(&object, exec).unwrap();
            }
            trees += 1;
        }
    }
    assert_eq!(trees, 300);
}

/// Test data with a pattern that depends on `seed`.
#[cfg(target_os = "macos")]
fn data(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| {
            seed.wrapping_add(u8::try_from(i % 251).unwrap())
                .wrapping_mul(7)
        })
        .collect()
}

// On macOS a program and a library of a toolchain are clones of their
// objects. A clone has its own inode, but the removal of a toolchain frees
// its data only one time, with the object.
#[cfg(target_os = "macos")]
#[test]
fn a_released_toolchain_with_clones_frees_what_the_dry_run_said() {
    use std::os::unix::fs::PermissionsExt;

    let (_dir, store) = store();
    let files: [(&str, Vec<u8>, u32); 3] = [
        ("bin/lake", data(1, 300_000), 0o755),
        ("lib/lean/libleanshared.dylib", data(2, 400_000), 0o644),
        ("lib/lean/Init.olean", data(3, 200_000), 0o644),
    ];
    let staging = store.staging("install").unwrap();
    for (rel, bytes, mode) in &files {
        let path = staging.path().join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(*mode)).unwrap();
    }
    store.adopt(staging.path()).unwrap();
    let dest = store.root().join("toolchains-v1").join("old");
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    store.publish(staging, &dest).unwrap();
    for rel in ["bin/lake", "lib/lean/libleanshared.dylib"] {
        let group = zan_fs::clone_group(&dest.join(rel));
        assert_eq!(group.map(|g| g.files), Some(2), "{rel}");
    }
    // The clones are not data of the toolchain alone.
    let own = zan_store::own_bytes(std::slice::from_ref(&dest)).unwrap();
    assert!(own < 100_000, "{own}");

    let lock = store.lock(|_| {}).unwrap();
    let mut options = later(Vec::new());
    options.dry_run = true;
    options.released = vec![dest.clone()];
    let plan = store.prune(&lock, &options).unwrap();
    assert_eq!((plan.objects, plan.linked), (3, 0), "{plan:?}");
    assert!(plan.bytes() >= 900_000, "{plan:?}");
    assert!(plan.bytes() < 1_200_000, "{plan:?}");

    // An earlier prune wrote its process id into the prune lock. The first
    // write of the id fills one block, and that is not part of the plan.
    drop(
        LockOptions::exclusive()
            .try_lock(&store.root().join(".prune.lock"))
            .unwrap(),
    );
    let before = zan_store::disk_usage(store.root()).unwrap().bytes;
    let now = store.release(&dest).unwrap().unwrap();
    // The clones go at once, but their objects keep the data.
    assert!(now < 100_000, "{now}");
    options.dry_run = false;
    options.released = Vec::new();
    let pruned = store.prune(&lock, &options).unwrap();
    let after = zan_store::disk_usage(store.root()).unwrap().bytes;
    assert_eq!(pruned.removed, plan.removed);
    assert_eq!(now + pruned.bytes(), plan.bytes());
    assert_eq!(before - after, plan.bytes());
}

// A clone outside the store keeps its object, as a hard link does. The
// delete of the object would free nothing.
#[cfg(target_os = "macos")]
#[test]
fn prune_keeps_an_object_with_a_clone() {
    let (dir, store) = store();
    let bytes = data(4, 300_000);
    let object = store.put_bytes(&bytes, true).unwrap();
    let path = store.object_path(&object.id, true);
    let project = dir.path().join("project");
    fs::create_dir_all(&project).unwrap();
    let clone = project.join("libfoo.dylib");
    let mode = zan_fs::clone_or_copy(&path, &clone).unwrap();
    assert_eq!(mode, zan_fs::LinkMode::Clone);

    let lock = store.lock(|_| {}).unwrap();
    let pruned = store.prune(&lock, &later(Vec::new())).unwrap();
    assert_eq!((pruned.objects, pruned.linked), (0, 1), "{pruned:?}");
    assert!(store.has_object(&object.id, true));

    // The lake cache counts as a place outside the objects too: a clear of
    // that bucket frees nothing while the object stays.
    let lake = store.root().join("lake-v1");
    fs::create_dir_all(&lake).unwrap();
    zan_fs::clone_or_copy(&path, &lake.join("libfoo.dylib")).unwrap();
    let own = zan_store::own_bytes(&[lake.join("libfoo.dylib")]).unwrap();
    assert_eq!(own, 0);

    fs::remove_file(&clone).unwrap();
    fs::remove_file(lake.join("libfoo.dylib")).unwrap();
    let pruned = store.prune(&lock, &later(Vec::new())).unwrap();
    assert_eq!((pruned.objects, pruned.linked), (1, 0), "{pruned:?}");
    assert!(pruned.object_bytes >= 300_000, "{pruned:?}");
    assert!(!store.has_object(&object.id, true));
}

#[test]
fn prune_removes_a_compiled_file_that_no_build_used_for_a_month() {
    let (dir, store) = store();
    let object = dir.path().join("A.c.o.export");
    fs::write(&object, b"code").unwrap();
    let (key, hash) = ("ab".repeat(32), "0123456789abcdef");
    assert!(store.compiled().unwrap().is_empty());
    store.put_compiled(&key, hash, &object).unwrap();
    // The project can change its file, and the store keeps its own.
    fs::write(&object, b"other").unwrap();
    let files = store.compiled().unwrap();
    let file = &files[&key];
    assert_eq!(files.len(), 1);
    assert_eq!(file.hash, hash);
    assert_eq!(fs::read(&file.path).unwrap(), b"code");
    assert_eq!(names(store.tmp()), Vec::<String>::new());

    let lock = store.lock(|_| {}).unwrap();
    let mut options = later(Vec::new());
    let now = options.now;
    options.now = now + zan_store::COMPILED_AGE - Duration::from_hours(48);
    assert_eq!(store.prune(&lock, &options).unwrap().compiled, 0);
    options.now = now + zan_store::COMPILED_AGE;
    options.dry_run = true;
    let pruned = store.prune(&lock, &options).unwrap();
    assert_eq!(pruned.compiled, 1);
    assert!(pruned.compiled_bytes > 0);
    assert!(file.path.exists());
    options.dry_run = false;
    assert_eq!(store.prune(&lock, &options).unwrap().compiled, 1);
    assert!(store.compiled().unwrap().is_empty());
}
