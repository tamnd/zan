//! Prune, clean and the disk use with a temporary file that another
//! process deleted but still has open on Windows.
//!
//! Each open and each delete of such a "delete pending" file fails with
//! "access denied" until the last handle closes. zan waits for it, and the
//! waits that end in a failure share one limit for each process (see
//! `zan_fs::BUSY_LIMIT`). These tests use up that limit, so they have their
//! own test binary.

#![cfg(windows)]

use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

use zan_store::{PruneOptions, Store};

/// Make a file that is 3 days old, so that prune and clean remove it, mark
/// it for delete with the old Windows rule and keep it open. The file is
/// then "delete pending" until the handle closes.
fn delete_pending(path: &Path) -> fs::File {
    use std::os::windows::fs::{FileTimesExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    const DELETE: u32 = 0x0001_0000;
    const FILE_SHARE_ALL: u32 = 7;
    const FILE_DISPOSITION_INFO: i32 = 4;
    #[allow(unsafe_code, reason = "std has no call that marks a file for delete")]
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetFileInformationByHandle(
            file: *mut std::ffi::c_void,
            class: i32,
            info: *const std::ffi::c_void,
            size: u32,
        ) -> i32;
    }
    let old = SystemTime::now() - Duration::from_hours(72);
    let times = fs::FileTimes::new().set_modified(old).set_created(old);
    let file = fs::File::create(path).unwrap();
    io::Write::write_all(&mut &file, b"x").unwrap();
    file.set_times(times).unwrap();
    drop(file);
    let file = fs::OpenOptions::new()
        .access_mode(DELETE)
        .share_mode(FILE_SHARE_ALL)
        .open(path)
        .unwrap();
    let delete: u8 = 1;
    #[allow(unsafe_code, reason = "std has no call that marks a file for delete")]
    // SAFETY: `file` keeps the handle open for the call, and `delete` is a
    // FILE_DISPOSITION_INFO, one byte, that lives for the call.
    let done = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FILE_DISPOSITION_INFO,
            (&raw const delete).cast(),
            1,
        )
    };
    assert_ne!(done, 0, "{}", io::Error::last_os_error());
    let e = fs::File::open(path).unwrap_err();
    assert_eq!(e.raw_os_error(), Some(5), "{e:?}");
    file
}

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("cache")).unwrap();
    (dir, store)
}

/// The other process closes the file soon, as a virus scanner does. The
/// prune waits, and then the file is gone. The name of this test sorts
/// first, so it runs before the waits of the other tests use up the limit.
#[test]
fn a_prune_waits_for_a_file_that_closes_soon() {
    let (_dir, store) = store();
    let part = store.tmp().join("object-1-0-0.part");
    let file = delete_pending(&part);
    let closer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        drop(file);
    });

    let lock = store.lock(|_| {}).unwrap();
    let mut options = PruneOptions::new(Vec::new());
    options.now = SystemTime::now() + Duration::from_hours(48);
    let pruned = store.prune(&lock, &options).unwrap();
    closer.join().unwrap();
    assert!(pruned.busy.is_empty(), "{:?}", pruned.busy);
    assert!(!part.exists());
}

/// The part file of a download that failed a moment ago in another
/// process. The prune does not fail, keeps the file and does not count it.
#[test]
fn prune_keeps_a_delete_pending_tmp_file() {
    let (_dir, store) = store();
    let tmp = store.tmp().to_path_buf();
    fs::write(tmp.join("old.part"), b"old").unwrap();
    let part = tmp.join("object-1-0-0.part");
    let file = delete_pending(&part);

    let lock = store.lock(|_| {}).unwrap();
    let mut options = PruneOptions::new(Vec::new());
    options.now = SystemTime::now() + Duration::from_hours(48);
    let pruned = store.prune(&lock, &options).unwrap();
    assert_eq!(pruned.busy, std::slice::from_ref(&part));
    assert_eq!(pruned.tmp, 1);
    assert!(!tmp.join("old.part").exists());

    drop(file);
    assert!(!part.exists());
}

#[test]
fn clean_keeps_a_delete_pending_tmp_file() {
    let (_dir, store) = store();
    let tmp = store.tmp().to_path_buf();
    let part = tmp.join("object-1-0-0.part");
    let file = delete_pending(&part);

    let lock = store.lock(|_| {}).unwrap();
    let cleaned = store.clean(&lock).unwrap();
    assert!(cleaned.busy.contains(&part), "{:?}", cleaned.busy);

    drop(file);
    assert!(!part.exists());
}

#[test]
fn disk_usage_does_not_fail_on_a_delete_pending_tmp_file() {
    let (_dir, store) = store();
    let tmp = store.tmp().to_path_buf();
    fs::create_dir_all(tmp.join("staging-1")).unwrap();
    let in_dir = delete_pending(&tmp.join("staging-1/file"));
    let part = delete_pending(&tmp.join("object-1-0-0.part"));

    let usage = zan_store::disk_usage(store.root()).unwrap();
    assert!(usage.exists);
    zan_store::store_usage(store.root()).unwrap();
    drop((in_dir, part));
}
