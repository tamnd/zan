//! Archives that zan must accept, and what it writes for them.

mod common;

use std::fs;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::{Entry, Tar, zstd};
use zan_fetch::{Error, Expected, ExtractOptions, Limits, MIN_MTIME, Sha256};

fn options() -> ExtractOptions {
    ExtractOptions {
        case_insensitive: false,
        ..ExtractOptions::default()
    }
}

fn sample() -> Vec<u8> {
    let long = format!("lean-4.0.0-linux/lib/{}/deep.olean", "n".repeat(150));
    Tar::new()
        .dir("lean-4.0.0-linux/")
        .dir("lean-4.0.0-linux/bin/")
        .exe("lean-4.0.0-linux/bin/lean", b"#!/bin/sh\necho lean\n")
        .file("lean-4.0.0-linux/LICENSE", b"license text")
        .file("lean-4.0.0-linux/lib/lean/Init.olean", &[7u8; 5000])
        .gnu_long(b'L', long.as_bytes())
        .file("lean-4.0.0-linux/ignored-gnu-name", b"gnu")
        .pax(&[
            ("path", b"lean-4.0.0-linux/pax/name.txt"),
            ("mtime", b"1600000000.25"),
            ("uid", b"1000"),
            ("SCHILY.xattr.user.x", b"y"),
        ])
        .file("lean-4.0.0-linux/ignored-pax-name", b"pax")
        .entry(Entry {
            mtime: 0,
            ..Entry::file("lean-4.0.0-linux/old", b"old")
        })
        .entry(Entry {
            mtime: 99_999_999_999,
            ..Entry::file("lean-4.0.0-linux/future", b"future")
        })
        .entry(Entry {
            prefix: b"lean-4.0.0-linux/prefix".to_vec(),
            ..Entry::file("name", b"prefixed")
        })
        .finish()
}

#[test]
fn unpack_writes_the_tree() {
    let root = tempfile::tempdir().unwrap();
    let dest = root.path().join("dest");
    let archive = zstd(&sample());
    let expected = Expected {
        sha256: Some(Sha256::of(&archive)),
        size: Some(archive.len() as u64),
    };
    let now = SystemTime::now();
    let options = ExtractOptions { now, ..options() };
    let unpacked = zan_fetch::unpack(&archive[..], &dest, &expected, &options).unwrap();

    assert_eq!(unpacked.sha256, Sha256::of(&archive));
    assert_eq!(unpacked.size, archive.len() as u64);
    let s = &unpacked.summary;
    assert_eq!(s.top.as_deref(), Some("lean-4.0.0-linux"));
    assert_eq!((s.entries, s.files, s.dirs, s.symlinks), (10, 8, 1, 0));
    // The digest of each file is the BLAKE3 of the bytes on disk.
    assert_eq!(s.blake3.len(), 8);
    for (rel, digest) in &s.blake3 {
        let bytes = fs::read(dest.join(rel)).unwrap();
        assert_eq!(digest, blake3::hash(&bytes).as_bytes(), "{rel}");
    }
    assert!(s.blake3.iter().any(|(rel, _)| rel == "prefix/name"));

    assert_eq!(
        fs::read(dest.join("bin/lean")).unwrap(),
        b"#!/bin/sh\necho lean\n"
    );
    assert_eq!(
        fs::read(dest.join("lib/lean/Init.olean")).unwrap(),
        vec![7u8; 5000]
    );
    let long = dest.join("lib").join("n".repeat(150)).join("deep.olean");
    assert_eq!(fs::read(long).unwrap(), b"gnu");
    assert_eq!(fs::read(dest.join("pax/name.txt")).unwrap(), b"pax");
    assert_eq!(fs::read(dest.join("prefix/name")).unwrap(), b"prefixed");
    assert!(!dest.join("ignored-gnu-name").exists());
    assert!(!dest.join("ignored-pax-name").exists());
    assert!(!dest.join("lean-4.0.0-linux").exists());

    let mtime = |p: &str| fs::metadata(dest.join(p)).unwrap().modified().unwrap();
    assert_eq!(
        mtime("LICENSE"),
        UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    );
    assert_eq!(
        mtime("pax/name.txt"),
        UNIX_EPOCH + Duration::from_secs(1_600_000_000)
    );
    assert_eq!(mtime("old"), UNIX_EPOCH + Duration::from_secs(MIN_MTIME));
    let future = mtime("future").duration_since(now).unwrap();
    assert!(future <= Duration::from_hours(24), "{future:?}");

    for file in ["bin/lean", "LICENSE"] {
        assert!(
            fs::metadata(dest.join(file))
                .unwrap()
                .permissions()
                .readonly(),
            "{file}"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &str| fs::metadata(dest.join(p)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode("bin/lean"), 0o555);
        assert_eq!(mode("LICENSE"), 0o444);
    }
}

#[test]
fn start_write_makes_the_same_tree() {
    let root = tempfile::tempdir().unwrap();
    let archive = zstd(&sample());
    let expected = Expected {
        sha256: Some(Sha256::of(&archive)),
        size: Some(archive.len() as u64),
    };
    let now = SystemTime::now();
    let mut results = Vec::new();
    for start_write in [false, true] {
        let dest = root.path().join(format!("dest-{start_write}"));
        let options = ExtractOptions {
            now,
            start_write,
            ..options()
        };
        let unpacked = zan_fetch::unpack(&archive[..], &dest, &expected, &options).unwrap();
        for (rel, digest) in &unpacked.summary.blake3 {
            let bytes = fs::read(dest.join(rel)).unwrap();
            assert_eq!(digest, blake3::hash(&bytes).as_bytes(), "{rel}");
        }
        results.push(unpacked.summary);
    }
    assert_eq!(results[0], results[1]);
}

/// Linux refuses to run a file while a writable descriptor of it is open
/// ("Text file busy"). With `start_write`, a program must run directly
/// after the unpack, also when the background thread is behind.
#[cfg(target_os = "linux")]
#[test]
fn start_write_leaves_programs_that_run() {
    let mut tar = Tar::new().dir("t/").dir("t/bin/");
    for i in 0..20 {
        tar = tar.file(&format!("t/data/{i}"), &[7u8; 16 * 1024]);
    }
    let archive = zstd(&tar.exe("t/bin/run", b"#!/bin/sh\nexit 0\n").finish());
    let expected = Expected {
        sha256: Some(Sha256::of(&archive)),
        size: Some(archive.len() as u64),
    };
    let options = ExtractOptions {
        start_write: true,
        ..options()
    };
    let root = tempfile::tempdir().unwrap();
    for i in 0..300 {
        let dest = root.path().join(i.to_string());
        zan_fetch::unpack(&archive[..], &dest, &expected, &options).unwrap();
        let status = std::process::Command::new(dest.join("bin/run"))
            .status()
            .unwrap_or_else(|e| panic!("run {i}: {e}"));
        assert!(status.success(), "run {i}: {status}");
    }
}

#[test]
fn writable_when_asked() {
    let root = tempfile::tempdir().unwrap();
    let dest = root.path().join("dest");
    let options = ExtractOptions {
        read_only: false,
        ..options()
    };
    zan_fetch::extract(&sample()[..], &dest, &options).unwrap();
    assert!(
        !fs::metadata(dest.join("LICENSE"))
            .unwrap()
            .permissions()
            .readonly()
    );
}

#[cfg(unix)]
#[test]
fn symlinks_inside_the_root() {
    let tar = Tar::new()
        .dir("t/")
        .file("t/lib2/libfoo.so.1", b"so")
        .symlink("t/lib/libfoo.so", "../lib2/libfoo.so.1")
        .symlink("t/lib/up", "..")
        .symlink("t/lib/chain", "up/lib2")
        .symlink("t/dangling", "missing/file")
        .finish();
    let root = tempfile::tempdir().unwrap();
    let dest = root.path().join("dest");
    let summary = zan_fetch::extract(&tar[..], &dest, &options()).unwrap();
    assert_eq!(summary.symlinks, 4);
    assert_eq!(
        fs::read_link(dest.join("lib/libfoo.so")).unwrap().to_str(),
        Some("../lib2/libfoo.so.1")
    );
    assert_eq!(fs::read(dest.join("lib/libfoo.so")).unwrap(), b"so");
    assert_eq!(fs::read(dest.join("lib/chain/libfoo.so.1")).unwrap(), b"so");
    assert!(
        fs::symlink_metadata(dest.join("dangling"))
            .unwrap()
            .is_symlink()
    );
}

#[test]
fn pax_path_wins_over_gnu_name() {
    let tar = Tar::new()
        .dir("t/")
        .gnu_long(b'L', b"t/../gnu")
        .pax(&[("path", b"t/pax")])
        .file("t/ustar", b"x")
        .finish();
    let root = tempfile::tempdir().unwrap();
    let dest = root.path().join("dest");
    zan_fetch::extract(&tar[..], &dest, &options()).unwrap();
    assert!(dest.join("pax").is_file());
}

/// Windows programs that use the old limit stop at 260 characters.
#[test]
fn a_path_over_260_characters() {
    let name = format!("{0}/{0}/{0}/deep.olean", "n".repeat(90));
    let tar = Tar::new()
        .gnu_long(b'L', format!("t/{name}").as_bytes())
        .file("t/ustar", b"deep")
        .finish();
    let root = tempfile::tempdir().unwrap();
    let dest = root.path().join("dest");
    zan_fetch::extract(&tar[..], &dest, &options()).unwrap();
    let file = dest.join(name);
    assert!(file.as_os_str().len() > 260);
    assert_eq!(fs::read(&file).unwrap(), b"deep");
    assert!(fs::metadata(&file).unwrap().permissions().readonly());
}

#[test]
fn global_pax_header_is_ignored() {
    let tar = Tar::new()
        .pax_raw(b'g', common::pax_record("path", b"/etc/passwd"))
        .dir("t/")
        .file("t/a", b"x")
        .finish();
    let root = tempfile::tempdir().unwrap();
    zan_fetch::extract(&tar[..], &root.path().join("dest"), &options()).unwrap();
}

#[test]
fn gnu_magic_and_top_without_entry() {
    let tar = Tar::new()
        .entry(Entry {
            magic: common::Magic::Gnu,
            ..Entry::file("t/a", b"x")
        })
        .file("t/b/c", b"y")
        .finish();
    let root = tempfile::tempdir().unwrap();
    let dest = root.path().join("dest");
    let summary = zan_fetch::extract(&tar[..], &dest, &options()).unwrap();
    assert_eq!(summary.top.as_deref(), Some("t"));
    assert_eq!(fs::read(dest.join("b/c")).unwrap(), b"y");
}

#[cfg(target_os = "linux")]
#[test]
fn case_variants_on_a_case_sensitive_system() {
    let tar = Tar::new()
        .dir("t/")
        .file("t/Readme", b"1")
        .file("t/README", b"2")
        .finish();
    let root = tempfile::tempdir().unwrap();
    zan_fetch::extract(&tar[..], &root.path().join("dest"), &options()).unwrap();
}

#[test]
fn large_file_and_multiple_frames() {
    let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    let tar = Tar::new().dir("t/").file("t/big", &big).finish();
    let (first, second) = tar.split_at(tar.len() / 2);
    let mut archive = zstd(first);
    archive.extend_from_slice(&zstd(second));
    let root = tempfile::tempdir().unwrap();
    let dest = root.path().join("dest");
    let options = ExtractOptions {
        limits: Limits::exact(2, big.len() as u64),
        ..options()
    };
    let unpacked = zan_fetch::unpack(&archive[..], &dest, &Expected::default(), &options).unwrap();
    assert_eq!(unpacked.summary.unpacked_size, big.len() as u64);
    assert_eq!(fs::read(dest.join("big")).unwrap(), big);
}

/// More files than the buffers that zan has, with sizes on both sides of
/// the size of a buffer.
#[test]
fn many_files_on_many_threads() {
    let data = |i: usize| {
        let len = [0, 1, 700, 262_143, 262_144, 262_145, 700_000][i % 7];
        vec![u8::try_from(i % 251).unwrap(); len]
    };
    let mut tar = Tar::new();
    for i in 0..400 {
        tar = tar.file(&format!("top/d{}/f{i}", i % 9), &data(i));
    }
    let root = tempfile::tempdir().unwrap();
    let dest = root.path().join("dest");
    let archive = zstd(&tar.finish());
    let done = zan_fetch::unpack(&archive[..], &dest, &Expected::default(), &options()).unwrap();
    assert_eq!(done.summary.files, 400);
    assert_eq!(done.summary.blake3.len(), 400);
    for (i, (path, digest)) in done.summary.blake3.iter().enumerate() {
        assert_eq!(*path, format!("d{}/f{i}", i % 9));
        assert_eq!(*digest, *blake3::hash(&data(i)).as_bytes(), "{path}");
        assert!(fs::read(dest.join(path)).unwrap() == data(i), "{path}");
    }
}

/// zan cannot make the file `bad`. The archive is also damaged after it,
/// and the error is still the one of the file, which comes first.
#[test]
fn a_file_that_zan_cannot_write_stops_the_unpack() {
    let bad = "n".repeat(300);
    let mut tar = Tar::new()
        .file("top/good", b"good")
        .pax(&[("path", format!("top/{bad}").as_bytes())])
        .file("top/short", &vec![1; 600_000]);
    for i in 0..300 {
        tar = tar.file(&format!("top/f{i}"), &vec![2; 300_000]);
    }
    let mut tar = tar.finish();
    tar.truncate(tar.len() - 100_000);
    let root = tempfile::tempdir().unwrap();
    let dest = root.path().join("dest");
    let error =
        zan_fetch::unpack(&zstd(&tar)[..], &dest, &Expected::default(), &options()).unwrap_err();
    match error {
        Error::Io { op, path, .. } => {
            assert_eq!(op, "create file");
            assert_eq!(path, dest.join(bad));
        }
        e => panic!("{e:?}"),
    }
    assert!(!dest.exists());
}

#[test]
fn reads_in_small_pieces() {
    struct Trickle<'a>(&'a [u8]);
    impl std::io::Read for Trickle<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = buf.len().min(self.0.len()).min(7);
            buf[..n].copy_from_slice(&self.0[..n]);
            self.0 = &self.0[n..];
            Ok(n)
        }
    }
    let archive = zstd(&sample());
    let root = tempfile::tempdir().unwrap();
    let dest = root.path().join("dest");
    zan_fetch::unpack(Trickle(&archive), &dest, &Expected::default(), &options()).unwrap();
    assert_eq!(fs::read(dest.join("LICENSE")).unwrap(), b"license text");
}

#[test]
fn existing_destination() {
    let root = tempfile::tempdir().unwrap();
    let dest = root.path().join("dest");
    fs::create_dir(&dest).unwrap();
    zan_fetch::extract(&sample()[..], &dest, &options()).unwrap();

    let busy = root.path().join("busy");
    fs::create_dir(&busy).unwrap();
    fs::write(busy.join("keep"), b"keep").unwrap();
    let error = zan_fetch::unpack(
        &zstd(&sample())[..],
        &busy,
        &Expected::default(),
        &options(),
    )
    .unwrap_err();
    assert!(matches!(error, Error::DestNotEmpty(_)), "{error:?}");
    assert_eq!(fs::read(busy.join("keep")).unwrap(), b"keep");
}

#[test]
fn limits_from_archive_size() {
    let limits = Limits::for_archive(1 << 30);
    assert_eq!(limits.max_unpacked_size, 16 << 30);
    assert_eq!(limits.max_entry_size, Limits::DEFAULT_ENTRY_SIZE);
    assert_eq!(Limits::for_archive(10).max_entries, 65_536);
}
