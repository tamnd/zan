use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use zan_fs::{
    AtomicFile, AtomicOptions, LinkMode, Linker, LockError, LockKind, LockOptions,
    ensure_cachedir_tag, is_cachedir, is_temp_name, link_or_copy, write_atomic,
};

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

#[test]
fn atomic_write_replaces_and_leaves_no_temp() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.json");
    write_atomic(&path, b"one").unwrap();
    write_atomic(&path, b"two").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"two");
    assert_eq!(names(dir.path()), ["a.json"]);
}

#[test]
fn atomic_drop_without_commit_removes_temp() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    write_atomic(&path, b"old").unwrap();
    {
        let mut file = AtomicFile::create(&path).unwrap();
        file.write_all(b"new").unwrap();
        let name = file.temp_path().file_name().unwrap().to_str().unwrap();
        assert!(is_temp_name(name), "{name}");
        assert!(file.temp_path().exists());
    }
    assert_eq!(fs::read(&path).unwrap(), b"old");
    assert_eq!(names(dir.path()), ["a"]);
}

#[test]
fn atomic_staging_dir() {
    let dir = tempfile::tempdir().unwrap();
    let tmp = dir.path().join("tmp");
    let out = dir.path().join("out");
    fs::create_dir_all(&tmp).unwrap();
    fs::create_dir_all(&out).unwrap();
    let mut file = AtomicOptions::new()
        .staging(&tmp)
        .sync_dir(false)
        .create(&out.join("obj"))
        .unwrap();
    assert!(file.temp_path().starts_with(&tmp));
    file.write_all(b"data").unwrap();
    file.commit().unwrap();
    assert_eq!(fs::read(out.join("obj")).unwrap(), b"data");
    assert_eq!(names(&tmp), Vec::<String>::new());
}

#[cfg(unix)]
#[test]
fn atomic_mode() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ro");
    let mut file = AtomicOptions::new().mode(0o444).create(&path).unwrap();
    file.write_all(b"x").unwrap();
    file.commit().unwrap();
    let mode = fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o444);
}

#[test]
fn atomic_error_names_the_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing").join("a");
    let err = write_atomic(&path, b"x").unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NotFound);
    assert_eq!(err.op(), "create");
    assert!(err.to_string().starts_with("failed to create `"), "{err}");
}

#[test]
fn exclusive_lock_blocks_a_second_holder() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.lock");
    let held = LockOptions::exclusive().try_lock(&path).unwrap();
    assert_eq!(held.kind(), LockKind::Exclusive);
    // Windows locks block reads from other handles, so only Unix can read the holder.
    if cfg!(unix) {
        assert_eq!(zan_fs::holder(&path), Some(std::process::id()));
    }
    match LockOptions::exclusive().try_lock(&path) {
        Err(LockError::WouldBlock { holder, .. }) => {
            if cfg!(unix) {
                assert_eq!(holder, Some(std::process::id()));
            }
        }
        other => panic!("expected WouldBlock, got {other:?}"),
    }
    assert!(matches!(
        LockOptions::shared().try_lock(&path),
        Err(LockError::WouldBlock { .. })
    ));
    drop(held);
    LockOptions::exclusive().try_lock(&path).unwrap();
    assert!(path.exists(), "the lock file stays");
}

/// The test starts itself two times: as the holder, which it kills, and as
/// the child of the holder, which goes on.
#[test]
fn a_child_keeps_the_lock_after_a_kill_of_the_holder() {
    use std::process::{Command, Stdio};

    const NAME: &str = "a_child_keeps_the_lock_after_a_kill_of_the_holder";
    const ROLE: &str = "ZAN_TEST_LOCK_ROLE";
    const DIR: &str = "ZAN_TEST_LOCK_DIR";
    let start = |role: &str, dir: &Path, stdin: Stdio| {
        Command::new(std::env::current_exe().unwrap())
            .args([NAME, "--exact"])
            .env(ROLE, role)
            .env(DIR, dir)
            .stdin(stdin)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    let tmp = std::env::var_os(DIR)
        .is_none()
        .then(|| tempfile::tempdir().unwrap());
    let dir = tmp.as_ref().map_or_else(
        || PathBuf::from(std::env::var_os(DIR).unwrap()),
        |tmp| tmp.path().to_path_buf(),
    );
    let (path, ready, ended) = (dir.join("c.lock"), dir.join("ready"), dir.join("ended"));
    match std::env::var(ROLE).as_deref() {
        Ok("holder") => {
            let held = LockOptions::exclusive().try_lock(&path).unwrap();
            let handle = held.for_child().unwrap();
            let mut child = start("child", &dir, Stdio::from(handle));
            child.wait().unwrap();
            return;
        }
        Ok(_) => {
            fs::write(&ready, b"").unwrap();
            std::thread::sleep(Duration::from_secs(1));
            fs::write(&ended, b"").unwrap();
            return;
        }
        Err(_) => {}
    }
    let mut holder = start("holder", &dir, Stdio::null());
    while !ready.exists() {
        assert!(holder.try_wait().unwrap().is_none(), "the holder ended");
        std::thread::sleep(Duration::from_millis(5));
    }
    holder.kill().unwrap();
    holder.wait().unwrap();
    let lock = LockOptions::exclusive()
        .timeout(Some(Duration::from_mins(1)))
        .lock(&path, |_| {})
        .unwrap();
    assert!(ended.exists(), "the lock was free while the child ran");
    // The holder frees the lock as before.
    drop(lock);
    LockOptions::exclusive().try_lock(&path).unwrap();
}

#[test]
fn shared_locks_share() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.lock");
    let a = LockOptions::shared().try_lock(&path).unwrap();
    let b = LockOptions::shared().try_lock(&path).unwrap();
    assert!(LockOptions::exclusive().try_lock(&path).is_err());
    drop((a, b));
    LockOptions::exclusive().try_lock(&path).unwrap();
}

#[test]
fn a_shared_lock_works_on_a_file_that_the_user_cannot_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.lock");
    fs::write(&path, b"").unwrap();
    // The owner of the store opened the file before.
    let owner = fs::OpenOptions::new().write(true).open(&path).unwrap();
    set_readonly(&path, true);
    if fs::OpenOptions::new().write(true).open(&path).is_ok() {
        // Root can write each file.
        return;
    }

    // An exclusive lock writes the process id, so it needs the file.
    let error = LockOptions::exclusive().try_lock(&path).unwrap_err();
    assert!(error.is_not_writable(), "{error:?}");
    // A shared lock holds off the owner, and the owner holds it off.
    let shared = LockOptions::shared().try_lock(&path).unwrap();
    assert!(owner.try_lock().is_err());
    drop(shared);
    owner.try_lock().unwrap();
    let error = LockOptions::shared().try_lock(&path).unwrap_err();
    assert!(matches!(error, LockError::WouldBlock { .. }), "{error:?}");
    assert!(!error.is_not_writable());
    owner.unlock().unwrap();
    set_readonly(&path, false);
}

fn set_readonly(path: &Path, readonly: bool) {
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(readonly);
    fs::set_permissions(path, permissions).unwrap();
}

/// With no lock file there is nothing that a gc would wait for, so this
/// must not look like a lock.
#[cfg(unix)]
#[test]
fn a_shared_lock_needs_a_lock_file() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    fs::create_dir(&store).unwrap();
    set_readonly(&store, true);
    if fs::write(store.join("probe"), b"").is_ok() {
        // Root can write in each directory.
        return;
    }
    let error = LockOptions::shared()
        .try_lock(&store.join("s.lock"))
        .unwrap_err();
    assert!(error.is_not_writable(), "{error:?}");
    set_readonly(&store, false);
}

#[test]
fn lock_times_out_and_calls_on_wait_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.lock");
    let _held = LockOptions::exclusive().try_lock(&path).unwrap();
    let mut calls = 0;
    let err = LockOptions::exclusive()
        .timeout(Some(Duration::from_millis(60)))
        .lock(&path, |_| calls += 1)
        .unwrap_err();
    assert_eq!(calls, 1);
    match err {
        LockError::Timeout { waited, .. } => assert!(waited >= Duration::from_millis(60)),
        other => panic!("expected Timeout, got {other:?}"),
    }
}

#[test]
fn lock_waits_for_the_holder() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("w.lock");
    let held = LockOptions::exclusive().try_lock(&path).unwrap();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        drop(held);
    });
    let lock = LockOptions::exclusive()
        .timeout(Some(Duration::from_secs(10)))
        .lock(&path, |_| {})
        .unwrap();
    t.join().unwrap();
    drop(lock);
}

// The wait ends soon after the flag is set, with no timeout, and the
// holder keeps its lock.
#[test]
fn lock_until_stops_the_wait_when_the_flag_is_set() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("u.lock");
    let held = LockOptions::exclusive().try_lock(&path).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        flag.store(true, Ordering::Release);
    });
    let start = Instant::now();
    let mut calls = 0;
    let err = LockOptions::exclusive()
        .timeout(None)
        .lock_until(&path, &stop, |_| calls += 1)
        .unwrap_err();
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!(calls, 1);
    assert!(matches!(err, LockError::WouldBlock { .. }), "{err:?}");
    t.join().unwrap();
    assert!(LockOptions::exclusive().try_lock(&path).is_err());
    drop(held);
    // A free lock does not look at the flag.
    LockOptions::exclusive()
        .lock_until(&path, &stop, |_| panic!("the lock is free"))
        .unwrap();
}

#[test]
fn link_mode_names() {
    for mode in LinkMode::ALL {
        assert_eq!(mode.as_str().parse::<LinkMode>().unwrap(), mode);
    }
    assert!("symlink".parse::<LinkMode>().is_err());
}

#[test]
fn linker_probes_and_commits() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    fs::write(&src, b"olean bytes").unwrap();
    let linker = Linker::new(LinkMode::Clone);
    assert_eq!(linker.committed(), None);
    let mode = linker.link(&src, &dir.path().join("a")).unwrap();
    assert_eq!(linker.committed(), Some(mode));
    assert_eq!(linker.link(&src, &dir.path().join("b")).unwrap(), mode);
    assert_eq!(fs::read(dir.path().join("b")).unwrap(), b"olean bytes");
    assert_eq!(linker.downgraded().is_some(), mode != LinkMode::Clone);
    #[allow(clippy::print_stderr)]
    {
        eprintln!("committed link mode on this file system: {mode}");
    }
}

#[test]
fn linker_does_not_commit_on_caller_errors() {
    let dir = tempfile::tempdir().unwrap();
    let linker = Linker::new(LinkMode::Clone);
    let err = linker
        .link(&dir.path().join("missing"), &dir.path().join("a"))
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NotFound);
    assert_eq!(linker.committed(), None);

    let src = dir.path().join("src");
    let dst = dir.path().join("dst");
    fs::write(&src, b"new").unwrap();
    fs::write(&dst, b"old").unwrap();
    let err = linker.link(&src, &dst).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::AlreadyExists);
    assert_eq!(linker.committed(), None);
    assert_eq!(fs::read(&dst).unwrap(), b"old");
}

#[cfg(unix)]
#[test]
fn hardlink_shares_the_inode_and_copy_does_not() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    fs::write(&src, b"x").unwrap();

    let hard = Linker::new(LinkMode::Hardlink);
    assert_eq!(
        hard.link(&src, &dir.path().join("h")).unwrap(),
        LinkMode::Hardlink
    );
    let ino = |p: &Path| fs::metadata(p).unwrap().ino();
    assert_eq!(ino(&src), ino(&dir.path().join("h")));

    let copy = Linker::new(LinkMode::Copy);
    assert_eq!(
        copy.link(&src, &dir.path().join("c")).unwrap(),
        LinkMode::Copy
    );
    assert_ne!(ino(&src), ino(&dir.path().join("c")));
    assert_eq!(copy.downgraded(), None);
}

/// A kill can stop zan at each step of a clone. So a clone that has data
/// must have the mode of its source too: a later run takes a build file by
/// its data and does not look at the mode.
#[cfg(unix)]
#[test]
fn a_clone_with_data_has_the_mode_of_its_source() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    fs::write(&src, b"{}").unwrap();
    // `leantar` gives its files this mode, and a new file has 0644.
    fs::set_permissions(&src, fs::Permissions::from_mode(0o600)).unwrap();
    if LinkMode::Clone
        .link(&src, &dir.path().join("probe"))
        .is_err()
    {
        // CI sets this on a disk that can clone.
        assert!(
            std::env::var_os("ZAN_TEST_MUST_CLONE").is_none(),
            "ZAN_TEST_MUST_CLONE is set, but {} cannot clone",
            dir.path().display()
        );
        return;
    }
    let stop = AtomicBool::new(false);
    let dst = dir.path().join("dst");
    let (seen, wrong) = std::thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            let (mut seen, mut wrong) = (0, 0);
            while !stop.load(Ordering::Relaxed) {
                if let Ok(meta) = fs::metadata(&dst)
                    && meta.len() > 0
                {
                    seen += 1;
                    wrong += usize::from(meta.mode() & 0o777 != 0o600);
                }
            }
            (seen, wrong)
        });
        for _ in 0..5_000 {
            LinkMode::Clone.link(&src, &dst).unwrap();
            fs::remove_file(&dst).unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        watcher.join().unwrap()
    });
    assert_eq!(
        wrong, 0,
        "{wrong} of {seen} looks saw data with another mode"
    );
}

/// A clone has exactly the mode of its source, also with bits that the
/// umask takes away and with no write bit. A clone that fails leaves no
/// file.
#[cfg(unix)]
#[test]
fn a_clone_keeps_each_mode_and_a_failure_leaves_no_file() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    let dst = dir.path().join("dst");
    fs::write(&src, b"data").unwrap();
    for mode in [0o444, 0o600, 0o666, 0o755] {
        fs::set_permissions(&src, fs::Permissions::from_mode(mode)).unwrap();
        if LinkMode::Clone.link(&src, &dst).is_err() {
            assert!(!dst.exists());
            continue;
        }
        assert_eq!(fs::metadata(&dst).unwrap().mode() & 0o777, mode);
        assert_eq!(fs::read(&dst).unwrap(), b"data");
        fs::remove_file(&dst).unwrap();
    }
}

/// Another process can put the same object into the store while zan links
/// it. The name always has a file, so the link must work.
#[cfg(unix)]
#[test]
fn hard_link_works_while_the_source_is_replaced() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("object");
    fs::write(&src, "x").unwrap();
    let stop = AtomicBool::new(false);
    let failed = std::thread::scope(|scope| {
        scope.spawn(|| {
            let part = tmp.path().join("part");
            while !stop.load(Ordering::Relaxed) {
                fs::write(&part, "x").unwrap();
                fs::rename(&part, &src).unwrap();
            }
        });
        let dst = tmp.path().join("link");
        let failed = (0..20_000).find_map(|_| {
            let e = zan_fs::hard_link(&src, &dst).err();
            let _ = fs::remove_file(&dst);
            e
        });
        stop.store(true, Ordering::Relaxed);
        failed
    });
    assert!(failed.is_none(), "{failed:?}");

    let missing = zan_fs::hard_link(&tmp.path().join("no"), &tmp.path().join("link"));
    assert_eq!(missing.unwrap_err().kind(), ErrorKind::NotFound);
}

#[test]
fn link_or_copy_stops_on_caller_errors() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    let dst = dir.path().join("dst");
    let err = link_or_copy(LinkMode::Hardlink, &src, &dst).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NotFound);
    fs::write(&src, b"new").unwrap();
    fs::write(&dst, b"old").unwrap();
    let err = link_or_copy(LinkMode::Hardlink, &src, &dst).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&dst).unwrap(), b"old");
    let copy = dir.path().join("copy");
    assert_eq!(
        link_or_copy(LinkMode::Copy, &src, &copy).unwrap(),
        LinkMode::Copy
    );
    assert_eq!(fs::read(&copy).unwrap(), b"new");
}

/// Linux refuses a hard link to a file of another user when
/// `fs.protected_hardlinks` is on, and a hard link to another file system.
/// A copy solves both.
#[cfg(target_os = "linux")]
#[test]
fn link_or_copy_copies_when_the_link_is_refused() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let src = Path::new("/etc/passwd");
    let dst = dir.path().join("passwd");
    let mode = link_or_copy(LinkMode::Hardlink, src, &dst).unwrap();
    assert_eq!(fs::read(&dst).unwrap(), fs::read(src).unwrap());
    let same = fs::metadata(src).unwrap().ino() == fs::metadata(&dst).unwrap().ino();
    assert_eq!(same, mode == LinkMode::Hardlink, "{mode}");
}

#[test]
fn linker_from_many_threads() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    fs::write(&src, b"data").unwrap();
    let linker = Arc::new(Linker::new(LinkMode::Clone));
    let threads: Vec<_> = (0..16)
        .map(|i| {
            let linker = Arc::clone(&linker);
            let src = src.clone();
            let dst = dir.path().join(format!("f{i}"));
            std::thread::spawn(move || linker.link(&src, &dst).unwrap())
        })
        .collect();
    let modes: Vec<LinkMode> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    let committed = linker.committed().unwrap();
    assert!(modes.iter().all(|&m| m == committed || m == LinkMode::Copy));
}

#[test]
fn cachedir_tag() {
    let dir = tempfile::tempdir().unwrap();
    assert!(!is_cachedir(dir.path()).unwrap());
    assert!(ensure_cachedir_tag(dir.path()).unwrap());
    assert!(is_cachedir(dir.path()).unwrap());
    assert!(!ensure_cachedir_tag(dir.path()).unwrap());
    let text = fs::read_to_string(dir.path().join("CACHEDIR.TAG")).unwrap();
    assert!(text.starts_with("Signature: 8a477f597d28d172789f06886806bc55"));
}

#[test]
fn sync_filesystem_runs_on_linux_only() {
    let dir = tempfile::tempdir().unwrap();
    let synced = zan_fs::sync_filesystem(dir.path()).unwrap();
    assert_eq!(synced, cfg!(target_os = "linux"));
    if cfg!(target_os = "linux") {
        assert!(zan_fs::sync_filesystem(&dir.path().join("missing")).is_err());
    }
}

/// Windows programs that use the old limit stop at 260 characters.
#[test]
fn paths_over_260_characters() {
    let tmp = tempfile::tempdir().unwrap();
    let part = "d".repeat(90);
    let top = tmp.path().join(&part);
    let dir = top.join(&part).join(&part);
    fs::create_dir_all(&dir).unwrap();
    assert!(dir.as_os_str().len() > 260);

    let src = dir.join("src");
    write_atomic(&src, b"one").unwrap();
    write_atomic(&src, b"two").unwrap();
    for mode in [LinkMode::Hardlink, LinkMode::Copy] {
        let dst = dir.join(mode.as_str());
        mode.link(&src, &dst).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"two");
    }
    link_or_copy(LinkMode::Clone, &src, &dir.join("first")).unwrap();
    zan_fs::rename(dir.join("first"), dir.join("second")).unwrap();
    zan_fs::remove_file(dir.join("second")).unwrap();
    assert_eq!(names(&dir), ["copy", "hardlink", "src"]);

    let lock = dir.join("a.lock");
    let held = LockOptions::exclusive().try_lock(&lock).unwrap();
    assert!(LockOptions::exclusive().try_lock(&lock).is_err());
    drop(held);
    zan_fs::rename(&top, tmp.path().join("moved")).unwrap();
    zan_fs::remove_dir_all(tmp.path().join("moved")).unwrap();
    assert_eq!(names(tmp.path()), [""; 0]);
}
