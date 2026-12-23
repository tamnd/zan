//! A checkout with block clones on a real ReFS volume. See
//! `crates/zan-fs/tests/refs.rs` for the volume and `ZAN_TEST_REFS`.
#![cfg(windows)]

use std::fs;
use std::path::PathBuf;

use zan_fs::{LinkMode, Linker};
use zan_store::{ObjectId, Store};

#[test]
#[ignore = "needs a ReFS volume in ZAN_TEST_REFS"]
fn checkout_clones_the_tree() {
    let root = std::env::var_os("ZAN_TEST_REFS").expect("ZAN_TEST_REFS is not set");
    let dir = tempfile::tempdir_in(PathBuf::from(root)).unwrap();
    let store = Store::open(dir.path().join("cache")).unwrap();
    let staging = store.staging("install").unwrap();
    fs::create_dir(staging.path().join("lib")).unwrap();
    fs::write(staging.path().join("lib/Init.olean"), b"olean").unwrap();
    fs::write(staging.path().join("LICENSE"), b"license").unwrap();
    let tree = store.adopt(staging.path()).unwrap().tree;

    let dest = dir.path().join("project");
    let linker = Linker::new(LinkMode::Clone);
    let checkout = store.checkout(&tree, &dest, &linker).unwrap();
    assert_eq!(checkout.files, 2);
    assert_eq!(checkout.mode, Some(LinkMode::Clone));
    assert!(!linker.clone_fell_back());

    // A write into the project does not change the object.
    let file = dest.join("lib/Init.olean");
    assert_eq!(fs::read(&file).unwrap(), b"olean");
    let mut permissions = fs::metadata(&file).unwrap().permissions();
    #[expect(
        clippy::permissions_set_readonly_false,
        reason = "the test writes into the clone"
    )]
    permissions.set_readonly(false);
    fs::set_permissions(&file, permissions).unwrap();
    fs::write(&file, b"OLEAN").unwrap();
    store.verify_object(&ObjectId::of(b"olean"), false).unwrap();
}
