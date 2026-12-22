//! The steps of a toolchain install, many times, with the real `bin/lake`
//! and its libraries on macOS. Each round writes new files, adopts them,
//! publishes the directory with one rename and runs `lake --version` two
//! times. With hard links, `lake` failed at times with `Library not
//! loaded`.
//!
//! CI runs it on macOS with a toolchain that zan installed:
//!
//! ```text
//! ZAN_DYLD_TOOLCHAIN=<dir> cargo test -p zan-store --test dyld -- --ignored
//! ```

#![cfg(target_os = "macos")]

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Command;

use zan_store::Store;

/// The number of installs.
const ROUNDS: usize = 50;

/// `bin/lake` and the libraries in `lib` and `lib/lean`, relative to
/// `toolchain`.
fn files(toolchain: &Path) -> Vec<PathBuf> {
    let mut files = vec![PathBuf::from("bin/lake")];
    for dir in ["lib", "lib/lean"] {
        for entry in fs::read_dir(toolchain.join(dir)).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "dylib") && path.is_file() {
                files.push(path.strip_prefix(toolchain).unwrap().to_owned());
            }
        }
    }
    files
}

/// Write a new file `dst` with the data and the mode of `src`, as an
/// extraction does. `fs::copy` would make a clone on APFS.
fn write_new(src: &Path, dst: &Path) {
    let mode = fs::metadata(src).unwrap().mode() & 0o777;
    fs::create_dir_all(dst.parent().unwrap()).unwrap();
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(dst)
        .unwrap();
    io::copy(&mut File::open(src).unwrap(), &mut out).unwrap();
}

/// Delete a store with its read-only files.
fn remove(dir: &Path) {
    let status = Command::new("chmod").arg("-R").arg("u+w").arg(dir).status();
    assert!(status.unwrap().success());
    fs::remove_dir_all(dir).unwrap();
}

/// Run `lake --version`. The result is the message on failure.
fn lake(dir: &Path) -> Option<String> {
    let output = Command::new(dir.join("bin/lake"))
        .arg("--version")
        .output()
        .unwrap();
    (!output.status.success()).then(|| String::from_utf8_lossy(&output.stderr).into_owned())
}

#[test]
#[ignore = "needs a toolchain in ZAN_DYLD_TOOLCHAIN"]
fn installs_with_the_real_lake_run() {
    let source = PathBuf::from(
        std::env::var_os("ZAN_DYLD_TOOLCHAIN").expect("ZAN_DYLD_TOOLCHAIN names a toolchain"),
    );
    let files = files(&source);
    assert!(files.len() > 2, "{files:?}");
    let tmp = tempfile::tempdir().unwrap();
    let mut failures = Vec::new();
    let mut store_dir = tmp.path().join("store-0");
    let mut store = Store::open(&store_dir).unwrap();
    for round in 0..ROUNDS {
        // Every second round uses a new store, so the files become new
        // objects. The other rounds find the objects in the store.
        if round > 0 && round % 2 == 0 {
            remove(&store_dir);
            store_dir = tmp.path().join(format!("store-{round}"));
            store = Store::open(&store_dir).unwrap();
        }
        let staging = store.staging("install").unwrap();
        for rel in &files {
            write_new(&source.join(rel), &staging.path().join(rel));
        }
        let adopted = store.adopt(staging.path()).unwrap();
        let dest = store_dir.join("toolchains-v1").join(format!("t-{round}"));
        store.publish_tree(staging, &dest, &adopted.tree).unwrap();
        for rel in &files {
            let links = fs::metadata(dest.join(rel)).unwrap().nlink();
            assert_eq!(
                links,
                1,
                "round {round}: {} has {links} names",
                rel.display()
            );
        }
        failures.extend(lake(&dest).map(|e| format!("round {round}, first run: {e}")));
        // A prune reads the object names.
        for (id, exec) in adopted.tree.objects() {
            fs::metadata(store.object_path(&id, exec)).unwrap();
        }
        failures.extend(lake(&dest).map(|e| format!("round {round}, second run: {e}")));
        remove(&dest);
    }
    assert!(
        failures.is_empty(),
        "{} of {} runs failed:\n{}",
        failures.len(),
        2 * ROUNDS,
        failures.join("\n")
    );
}
