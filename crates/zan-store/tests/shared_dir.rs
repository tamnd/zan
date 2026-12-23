//! Tests of the shared directories: build, publish, marker, lock and gc.

use std::fs;
use std::time::{Duration, SystemTime};

use zan_fs::LockOptions;
use zan_store::{SharedSweep, Store};

const BUCKET: &str = "mathlib-trees-v1";

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("cache")).unwrap();
    (dir, store)
}

/// Build the shared directory `name` with one file.
fn build(store: &Store, name: &str, text: &str) {
    let dir = store.shared_dir(BUCKET, name);
    let lock = dir.lock_exclusive(|_| {}).unwrap();
    let build = dir.build(store, &lock).unwrap();
    fs::create_dir(build.path().join("sub")).unwrap();
    fs::write(build.path().join("sub/file"), text).unwrap();
    build.seal().unwrap();
    build.publish(b"format 1\n").unwrap();
}

#[test]
fn a_build_publishes_the_directory_and_then_the_marker() {
    let (_tmp, store) = store();
    let dir = store.shared_dir(BUCKET, "abc");
    assert!(!dir.is_complete());
    assert_eq!(dir.marker(), None);
    build(&store, "abc", "one");
    assert!(dir.is_complete());
    assert_eq!(dir.marker().unwrap(), b"format 1\n");
    assert_eq!(
        fs::read_to_string(dir.path().join("sub/file")).unwrap(),
        "one"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir.path().join("sub/file")), 0o444);
        assert_eq!(mode(&dir.path().join("sub")), 0o755);
    }
    let names: Vec<String> = store
        .shared_dirs(BUCKET)
        .unwrap()
        .iter()
        .map(|d| d.name().to_owned())
        .collect();
    assert_eq!(names, ["abc"]);
    // No staging directory stays in `tmp/`.
    assert_eq!(fs::read_dir(store.tmp()).unwrap().count(), 0);
}

/// A store that does not sync publishes the same directory and marker.
/// The setting stays on that `Store`: another one of the same root syncs.
#[test]
fn a_store_that_does_not_sync_publishes_the_same() {
    let (_tmp, store) = store();
    let quick = Store::open(store.root()).unwrap().sync(false);
    build(&quick, "abc", "one");
    let dir = store.shared_dir(BUCKET, "abc");
    assert_eq!(dir.marker().unwrap(), b"format 1\n");
    assert_eq!(
        fs::read_to_string(dir.path().join("sub/file")).unwrap(),
        "one"
    );
    assert!(!quick.syncs());
    assert!(store.syncs());
    assert_eq!(fs::read_dir(store.tmp()).unwrap().count(), 0);
}

#[test]
fn a_new_build_removes_a_leftover_directory_and_its_staging() {
    let (_tmp, store) = store();
    let dir = store.shared_dir(BUCKET, "abc");
    // A build that stopped after the rename and before the marker.
    fs::create_dir_all(dir.path()).unwrap();
    fs::write(dir.path().join("half"), "x").unwrap();
    // And the staging directory of a build that stopped earlier.
    let old = store.tmp().join("shared.mathlib-trees-v1.abc-1-2-0000abcd");
    fs::create_dir_all(old.join("deep")).unwrap();
    // The staging of another directory stays.
    let other = store
        .tmp()
        .join("shared.mathlib-trees-v1.abcd-1-2-0000abcd");
    fs::create_dir_all(&other).unwrap();
    assert!(!dir.is_complete());
    build(&store, "abc", "two");
    assert!(dir.is_complete());
    assert!(!dir.path().join("half").exists());
    assert!(!old.exists());
    assert!(other.exists());
}

#[test]
fn a_build_needs_the_exclusive_lock() {
    let (_tmp, store) = store();
    let dir = store.shared_dir(BUCKET, "abc");
    let lock = dir.lock_shared(|_| {}).unwrap();
    assert!(dir.build(&store, &lock).is_err());
}

#[test]
fn a_deep_bucket_works_with_a_lock_of_the_caller() {
    let (_tmp, store) = store();
    let bucket = "git-v1/0123abcd/zan-trees";
    let dir = store.shared_dir(bucket, "rev1");
    // The caller guards the directory with the lock of its repository.
    let repo_lock = store.root().join("git-v1/0123abcd.lock");
    fs::create_dir_all(repo_lock.parent().unwrap()).unwrap();
    let lock = LockOptions::exclusive().try_lock(&repo_lock).unwrap();
    let build = dir.build(&store, &lock).unwrap();
    let staging = build.path().file_name().unwrap().to_str().unwrap();
    assert!(staging.starts_with("shared.git-v1.0123abcd.zan-trees.rev1-"));
    fs::write(build.path().join("file"), "x").unwrap();
    build.publish(b"1\n").unwrap();
    assert!(dir.is_complete());
    assert_eq!(dir.path(), store.root().join(bucket).join("rev1"));
    assert!(!dir.lock_path().exists());
    assert_eq!(store.shared_dirs(bucket).unwrap().len(), 1);
    assert!(dir.remove(&store).unwrap());
    assert!(!dir.marker_path().exists());
    assert!(!dir.path().exists());
    assert!(!dir.remove(&store).unwrap());
}

#[test]
fn a_dropped_build_leaves_nothing() {
    let (_tmp, store) = store();
    let dir = store.shared_dir(BUCKET, "abc");
    let lock = dir.lock_exclusive(|_| {}).unwrap();
    let build = dir.build(&store, &lock).unwrap();
    fs::write(build.path().join("file"), "x").unwrap();
    build.seal().unwrap();
    drop(build);
    assert!(!dir.path().exists());
    assert_eq!(fs::read_dir(store.tmp()).unwrap().count(), 0);
}

#[test]
fn gc_keeps_used_young_and_busy_directories() {
    let (_tmp, store) = store();
    for name in ["used", "young", "old", "busy"] {
        build(&store, name, name);
    }
    // A leftover with no marker, and a marker with no directory.
    fs::create_dir_all(store.root().join(BUCKET).join("half")).unwrap();
    fs::write(store.root().join(BUCKET).join("gone.ok"), "").unwrap();
    let past = SystemTime::now() - Duration::from_hours(30 * 24);
    for name in ["used", "old", "busy"] {
        let marker = store.shared_dir(BUCKET, name).marker_path().to_path_buf();
        fs::File::options()
            .write(true)
            .open(marker)
            .unwrap()
            .set_modified(past)
            .unwrap();
    }
    let busy = store.shared_dir(BUCKET, "busy");
    let held = LockOptions::shared().try_lock(busy.lock_path()).unwrap();
    let lock = store.lock(|_| {}).unwrap();
    let keep = Duration::from_hours(7 * 24);
    let now = SystemTime::now();
    let used = |name: &str| name == "used";

    let dry = store
        .sweep_shared(&lock, BUCKET, &used, keep, now, true)
        .unwrap();
    assert_eq!((dry.removed, dry.unused, dry.busy), (2, 1, 1), "{dry:?}");
    assert!(store.root().join(BUCKET).join("old").exists());

    let swept: SharedSweep = store
        .sweep_shared(&lock, BUCKET, &used, keep, now, false)
        .unwrap();
    assert_eq!(swept.removed, 2, "{swept:?}");
    assert_eq!(swept.unused, 1);
    assert_eq!(swept.busy, 1);
    assert!(swept.bytes > 0);
    let bucket = store.root().join(BUCKET);
    assert!(!bucket.join("old").exists());
    assert!(!bucket.join("old.ok").exists());
    assert!(!bucket.join("half").exists());
    assert!(!bucket.join("gone.ok").exists());
    assert!(store.shared_dir(BUCKET, "used").is_complete());
    assert!(store.shared_dir(BUCKET, "young").is_complete());
    assert!(busy.is_complete());
    // The lock files stay, because a process can wait on them.
    assert!(bucket.join("old.lock").exists());
    drop(held);
}

// A stray file `.ok` has the empty base name. The directory of that name
// is the bucket, so gc must skip it, even when the file is old.
#[test]
fn an_old_stray_marker_keeps_the_bucket() {
    let (_tmp, store) = store();
    build(&store, "used", "data");
    let bucket = store.root().join(BUCKET);
    let past = SystemTime::now() - Duration::from_hours(30 * 24);
    for name in [".ok", "x.ok.ok"] {
        fs::write(bucket.join(name), "").unwrap();
        fs::File::options()
            .write(true)
            .open(bucket.join(name))
            .unwrap()
            .set_modified(past)
            .unwrap();
    }
    let lock = store.lock(|_| {}).unwrap();
    let swept = store
        .sweep_shared(
            &lock,
            BUCKET,
            &|name| name == "used",
            Duration::ZERO,
            SystemTime::now(),
            false,
        )
        .unwrap();
    assert_eq!(swept, SharedSweep::default());
    assert!(store.shared_dir(BUCKET, "used").is_complete());
    assert_eq!(
        fs::read_to_string(bucket.join("used/sub/file")).unwrap(),
        "data"
    );
    assert!(bucket.join(".ok").is_file());
    assert!(bucket.join("x.ok.ok").is_file());
}

#[test]
fn a_linked_file_frees_nothing() {
    let (tmp, store) = store();
    build(&store, "old", "data");
    let dir = store.shared_dir(BUCKET, "old");
    let outside = tmp.path().join("project-file");
    fs::hard_link(dir.path().join("sub/file"), &outside).unwrap();
    let lock = store.lock(|_| {}).unwrap();
    let swept = store
        .sweep_shared(
            &lock,
            BUCKET,
            &|_| false,
            Duration::ZERO,
            SystemTime::now(),
            false,
        )
        .unwrap();
    assert_eq!(swept.removed, 1);
    assert_eq!(fs::read_to_string(&outside).unwrap(), "data");
    // Only the directories counted, not the file that the project links.
    assert!(swept.bytes < 4096 * 4, "{swept:?}");
}

#[test]
fn touch_and_invalidate_change_the_marker() {
    let (_tmp, store) = store();
    build(&store, "abc", "x");
    let dir = store.shared_dir(BUCKET, "abc");
    let past = SystemTime::now() - Duration::from_hours(24);
    fs::File::options()
        .write(true)
        .open(dir.marker_path())
        .unwrap()
        .set_modified(past)
        .unwrap();
    dir.touch();
    let modified = fs::metadata(dir.marker_path()).unwrap().modified().unwrap();
    assert!(modified > past + Duration::from_hours(1));
    dir.invalidate().unwrap();
    assert!(!dir.is_complete());
    assert!(dir.path().is_dir());
}

#[test]
fn clean_keeps_a_busy_directory_and_its_marker() {
    let (_tmp, store) = store();
    build(&store, "busy", "a");
    build(&store, "free", "b");
    let busy = store.shared_dir(BUCKET, "busy");
    let held = LockOptions::shared().try_lock(busy.lock_path()).unwrap();
    let lock = store.lock(|_| {}).unwrap();
    let cleaned = store.clear_bucket(&lock, BUCKET).unwrap();
    assert_eq!(cleaned.busy.len(), 2, "{cleaned:?}");
    assert!(busy.is_complete());
    let free = store.shared_dir(BUCKET, "free");
    assert!(!free.path().exists());
    assert!(!free.marker_path().exists());
    drop(held);
}
