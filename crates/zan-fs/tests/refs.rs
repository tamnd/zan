//! Tests of block cloning on a real ReFS volume. NTFS has no block cloning.
//!
//! `.github/scripts/dev-drive.ps1` makes the volume, and CI runs these
//! tests with `--run-ignored only` and the root of the volume in
//! `ZAN_TEST_REFS`. Without the variable they fail, so a missing volume can
//! never look like a success.
#![cfg(windows)]

use std::fs::{self, File};
use std::io::{Seek as _, SeekFrom, Write as _};
use std::os::windows::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use zan_fs::{LinkMode, Linker, link_or_copy};

const MIB: usize = 1024 * 1024;
const FILE_ATTRIBUTE_SPARSE_FILE: u32 = 0x200;

/// A new directory on the ReFS volume.
fn on_refs() -> tempfile::TempDir {
    let root = std::env::var_os("ZAN_TEST_REFS").expect("ZAN_TEST_REFS is not set");
    tempfile::tempdir_in(PathBuf::from(root)).unwrap()
}

/// `len` bytes that are not zero and not the same in each cluster.
fn bytes(len: usize, seed: u8) -> Vec<u8> {
    let byte = |i: usize| i ^ (i >> 8) ^ (i >> 16) ^ usize::from(seed);
    (0..len)
        .map(|i| u8::try_from(byte(i) % 255).unwrap() | 1)
        .collect()
}

/// Write a new file and wait until the disk has it.
fn write_synced(path: &Path, data: &[u8]) {
    let mut file = File::create_new(path).unwrap();
    file.write_all(data).unwrap();
    file.sync_all().unwrap();
}

/// The free bytes of the volume of `dir`.
fn free_space(dir: &Path) -> u64 {
    let script = "[IO.DriveInfo]::new($env:ZAN_TEST_DRIVE).AvailableFreeSpace";
    let out = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("ZAN_TEST_DRIVE", dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

/// The space of a clone is the space of its source. A second file with the
/// same bytes shows that the measure sees real data.
#[test]
#[ignore = "needs a ReFS volume in ZAN_TEST_REFS"]
fn clones_use_no_space_for_the_data() {
    let dir = on_refs();
    let src = dir.path().join("src");
    let data = bytes(64 * MIB + 123, 0);
    write_synced(&src, &data);

    let before = free_space(dir.path());
    let linker = Linker::new(LinkMode::Clone);
    for i in 0..8 {
        let dst = dir.path().join(format!("clone-{i}"));
        assert_eq!(linker.link(&src, &dst).unwrap(), LinkMode::Clone);
    }
    assert_eq!(linker.downgraded(), None);
    assert!(!linker.clone_fell_back());
    let clones = before.saturating_sub(free_space(dir.path()));

    let before = free_space(dir.path());
    write_synced(&dir.path().join("data"), &data);
    let written = before.saturating_sub(free_space(dir.path()));

    #[allow(clippy::print_stderr)]
    {
        eprintln!("8 clones used {clones} bytes, and 1 written file used {written} bytes");
    }
    assert!(written >= 60 * MIB as u64, "{written}");
    assert!(clones < 32 * MIB as u64, "{clones}");
    for i in 0..8 {
        assert!(fs::read(dir.path().join(format!("clone-{i}"))).unwrap() == data);
    }
}

/// A write into a clone does not change the store file, for sizes on both
/// sides of a cluster.
#[test]
#[ignore = "needs a ReFS volume in ZAN_TEST_REFS"]
fn a_write_into_a_clone_leaves_the_source() {
    let dir = on_refs();
    for size in [0, 1, 4095, 4096, 4097, 65_535, 65_536, 65_537, MIB + 1] {
        let src = dir.path().join(format!("src-{size}"));
        let dst = dir.path().join(format!("dst-{size}"));
        let data = bytes(size, 1);
        fs::write(&src, &data).unwrap();
        // The files of the store are read-only.
        let mut permissions = fs::metadata(&src).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&src, permissions).unwrap();

        LinkMode::Clone.link(&src, &dst).unwrap();
        assert!(fs::read(&dst).unwrap() == data, "{size}");
        let meta = fs::metadata(&dst).unwrap();
        assert!(meta.permissions().readonly(), "{size}");
        assert_eq!(meta.file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE, 0);

        let mut permissions = meta.permissions();
        #[expect(
            clippy::permissions_set_readonly_false,
            reason = "the test writes into the clone"
        )]
        permissions.set_readonly(false);
        fs::set_permissions(&dst, permissions).unwrap();
        let mut file = File::options().write(true).open(&dst).unwrap();
        file.write_all(b"new").unwrap();
        file.seek(SeekFrom::End(0)).unwrap();
        file.write_all(b"more").unwrap();
        file.sync_all().unwrap();
        drop(file);
        assert!(fs::read(&src).unwrap() == data, "{size}");
        assert!(fs::metadata(&src).unwrap().permissions().readonly());
        assert!(fs::read(&dst).unwrap().starts_with(b"new"), "{size}");
        assert!(fs::read(&dst).unwrap().ends_with(b"more"), "{size}");
    }
}

/// ReFS can give zeros to a clone of a file that is not on the disk yet,
/// when many threads clone it (<https://github.com/microsoft/CopyOnWrite/issues/12>).
/// `reflink-copy` flushes the source to prevent this.
#[test]
#[ignore = "needs a ReFS volume in ZAN_TEST_REFS"]
fn many_threads_clone_a_new_file() {
    let dir = on_refs();
    for round in 0..40 {
        let src = dir.path().join(format!("src-{round}"));
        let data = bytes(MIB + 7, round);
        fs::write(&src, &data).unwrap();
        std::thread::scope(|scope| {
            for thread in 0..8 {
                let (src, data) = (&src, &data);
                let dst = dir.path().join(format!("dst-{round}-{thread}"));
                scope.spawn(move || {
                    LinkMode::Clone.link(src, &dst).unwrap();
                    assert!(fs::read(&dst).unwrap() == *data, "{}", dst.display());
                });
            }
        });
    }
}

/// The store on the system drive and the project on ReFS, and the other way:
/// a clone and a hard link cannot go from one volume to another.
#[test]
#[ignore = "needs a ReFS volume in ZAN_TEST_REFS"]
fn another_volume_gets_a_copy() {
    let refs = on_refs();
    let system = tempfile::tempdir().unwrap();
    for (from, to) in [(&system, &refs), (&refs, &system)] {
        let src = from.path().join("src");
        fs::write(&src, b"olean").unwrap();
        let linker = Linker::new(LinkMode::Clone);
        let used = linker.link(&src, &to.path().join("a")).unwrap();
        assert_eq!(used, LinkMode::Copy);
        assert_eq!(linker.downgraded(), Some((LinkMode::Clone, LinkMode::Copy)));
        let used = link_or_copy(LinkMode::Hardlink, &src, &to.path().join("b")).unwrap();
        assert_eq!(used, LinkMode::Copy);
        assert_eq!(fs::read(to.path().join("b")).unwrap(), b"olean");
    }
}
