//! Tests of the store on a real file system.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::thread;

use zan_errors::Code;
use zan_fs::{LinkMode, Linker};
use zan_store::{Entry, Error, Node, ObjectId, Store, Tree, TreeId};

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

fn is_read_only(path: &Path) -> bool {
    fs::metadata(path).unwrap().permissions().readonly()
}

#[cfg(unix)]
fn inode(path: &Path) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    let m = fs::metadata(path).unwrap();
    (m.dev(), m.ino())
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn open_makes_the_layout() {
    let (_dir, store) = store();
    let root = store.root();
    assert_eq!(
        names(root),
        [
            ".git",
            ".gitignore",
            ".lock",
            ".prune.lock",
            "CACHEDIR.TAG",
            "VERSION",
            "objects-v1",
            "tmp",
            "trees-v1"
        ]
    );
    assert_eq!(fs::read_to_string(root.join("VERSION")).unwrap(), "1\n");
    assert_eq!(fs::read_to_string(root.join(".gitignore")).unwrap(), "*\n");
    assert_eq!(fs::read(root.join(".git")).unwrap(), b"");
    assert!(zan_fs::is_cachedir(root).unwrap());
    Store::open(root).unwrap();
}

#[test]
fn newer_store_is_refused() {
    let (_dir, store) = store();
    let root = store.root().to_path_buf();
    fs::write(root.join("VERSION"), "2\n").unwrap();
    let err = Store::open(&root).unwrap_err();
    assert!(matches!(err, Error::TooNew { found: 2 }));
    assert_eq!(err.code(), Code::StoreTooNew);
    fs::write(root.join("VERSION"), "one\n").unwrap();
    let err = Store::open(&root).unwrap_err();
    assert_eq!(err.code(), Code::Invariant);
}

#[test]
fn objects_are_named_by_blake3() {
    let (_dir, store) = store();
    let object = store.put_bytes(b"hello", false).unwrap();
    assert!(object.added);
    assert_eq!(object.size, 5);
    assert_eq!(
        object.id.to_hex(),
        "ea8f163db38682925e4491c5e58d4bb3506ef8c14eb78a86e908c5624a67200f"
    );
    let path = store.object_path(&object.id, false);
    assert_eq!(
        path,
        store.root().join("objects-v1/ea").join(object.id.to_hex())
    );
    assert_eq!(fs::read(&path).unwrap(), b"hello");
    assert!(is_read_only(&path));
    let mtime = fs::metadata(&path).unwrap().modified().unwrap();
    assert_eq!(
        mtime,
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(zan_store::OBJECT_MTIME)
    );
    assert!(store.has_object(&object.id, false));
    assert!(!store.has_object(&object.id, true));
    store.verify_object(&object.id, false).unwrap();
    store.flush().unwrap();
}

#[test]
fn executable_objects_are_separate() {
    let (_dir, store) = store();
    let plain = store.put_bytes(b"#!/bin/sh\n", false).unwrap();
    let exec = store.put_bytes(b"#!/bin/sh\n", true).unwrap();
    assert_eq!(plain.id, exec.id);
    assert!(exec.added);
    let path = store.object_path(&exec.id, true);
    assert_eq!(
        path.file_name().unwrap().to_str().unwrap(),
        format!("{}.x", exec.id)
    );
    #[cfg(unix)]
    {
        assert_eq!(mode(&store.object_path(&plain.id, false)), 0o444);
        assert_eq!(mode(&path), 0o555);
    }
}

#[test]
fn second_put_adds_nothing() {
    let (_dir, store) = store();
    assert!(store.put_bytes(b"same", false).unwrap().added);
    assert!(!store.put_bytes(b"same", false).unwrap().added);
    assert!(!store.put_reader(&b"same"[..], false, None).unwrap().added);
    assert_eq!(names(store.tmp()), Vec::<String>::new());
}

#[test]
fn wrong_expected_id_adds_nothing() {
    let (_dir, store) = store();
    let expected = ObjectId::of(b"good");
    let err = store
        .put_reader(&b"evil"[..], false, Some(expected))
        .unwrap_err();
    let Error::Mismatch {
        expected: e,
        actual,
    } = &err
    else {
        panic!("{err:?}");
    };
    assert_eq!((*e, *actual), (expected, ObjectId::of(b"evil")));
    assert_eq!(err.code(), Code::VerifyFailed);
    assert!(!store.has_object(&expected, false));
    assert!(!store.has_object(actual, false));
    assert_eq!(names(store.tmp()), Vec::<String>::new());
}

#[test]
fn many_threads_add_one_object() {
    let (_dir, store) = store();
    let store = Arc::new(store);
    let data: Arc<Vec<u8>> = Arc::new((0..200_000u32).map(|i| (i % 251) as u8).collect());
    let handles: Vec<_> = (0..16)
        .map(|_| {
            let store = Arc::clone(&store);
            let data = Arc::clone(&data);
            thread::spawn(move || store.put_reader(&data[..], false, None).unwrap())
        })
        .collect();
    let objects: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let id = objects[0].id;
    assert!(objects.iter().all(|o| o.id == id && o.size == 200_000));
    assert!(objects.iter().any(|o| o.added));
    assert_eq!(fs::read(store.object_path(&id, false)).unwrap(), *data);
    assert_eq!(names(store.tmp()), Vec::<String>::new());
    let shard = store
        .object_path(&id, false)
        .parent()
        .unwrap()
        .to_path_buf();
    assert_eq!(names(&shard), [id.to_hex()]);
}

#[test]
fn trees_round_trip() {
    let (_dir, store) = store();
    let a = store.put_bytes(b"a", false).unwrap().id;
    let tree = Tree::new(vec![
        Entry::dir("bin"),
        Entry::file("bin/a", a, true),
        Entry::file("README", a, false),
    ])
    .unwrap();
    let id = store.put_tree(&tree).unwrap();
    assert_eq!(id, tree.id());
    let path = store.tree_path(&id);
    assert_eq!(path, store.root().join(format!("trees-v1/{id}.tree")));
    assert_eq!(TreeId::of(&fs::read(&path).unwrap()), id);
    assert!(is_read_only(&path));
    assert_eq!(store.tree(&id).unwrap(), tree);
    assert_eq!(store.put_tree(&tree).unwrap(), id);
    assert!(store.has_tree(&id));
}

#[test]
fn corrupt_files_are_found() {
    let (_dir, store) = store();
    let tree = Tree::new(vec![Entry::dir("a")]).unwrap();
    let id = store.put_tree(&tree).unwrap();
    let path = store.tree_path(&id);
    make_writable(&path);
    fs::write(&path, b"d b\0\n").unwrap();
    let err = store.tree(&id).unwrap_err();
    assert!(matches!(err, Error::Corrupt { .. }), "{err:?}");
    assert_eq!(err.code(), Code::Invariant);

    let object = store.put_bytes(b"data", false).unwrap();
    let path = store.object_path(&object.id, false);
    make_writable(&path);
    fs::write(&path, b"DATA").unwrap();
    let err = store.verify_object(&object.id, false).unwrap_err();
    assert!(err.to_string().contains("is corrupt"), "{err}");
}

#[expect(
    clippy::permissions_set_readonly_false,
    reason = "the test damages a store file on purpose"
)]
fn make_writable(path: &Path) {
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions).unwrap();
}

/// Write a small toolchain-like directory into a staging directory.
fn sample(dir: &Path) {
    fs::create_dir_all(dir.join("bin")).unwrap();
    fs::create_dir_all(dir.join("lib/lean")).unwrap();
    fs::create_dir_all(dir.join("share/empty")).unwrap();
    fs::write(dir.join("bin/lean"), b"lean binary").unwrap();
    fs::write(dir.join("lib/lean/Init.olean"), b"olean").unwrap();
    fs::write(dir.join("lib/lean/Copy.olean"), b"olean").unwrap();
    fs::write(dir.join("LICENSE"), b"license").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir.join("bin/lean"), fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("../bin/lean", dir.join("lib/lean-link")).unwrap();
    }
}

#[test]
fn adopt_makes_objects_and_a_tree() {
    let (_dir, store) = store();
    let staging = store.staging("install").unwrap();
    sample(staging.path());
    let adopted = store.adopt(staging.path()).unwrap();
    assert_eq!(adopted.files, 4);
    assert_eq!(adopted.bytes, 11 + 5 + 5 + 7);
    assert_eq!(
        (adopted.new_objects, adopted.shared, adopted.copies),
        (3, 1, 0)
    );
    assert_eq!(adopted.shared_bytes, 5);
    let tree = &adopted.tree;
    assert!(store.has_tree(&tree.id()));
    assert_eq!(store.tree(&tree.id()).unwrap(), *tree);
    assert_eq!(tree.get("share/empty"), Some(&Entry::dir("share/empty")));
    let lean = tree.get("bin/lean").unwrap();
    let Node::File { object, exec } = lean.node else {
        panic!("{lean:?}");
    };
    assert_eq!(object, ObjectId::of(b"lean binary"));
    assert_eq!(exec, cfg!(unix));
    #[cfg(unix)]
    {
        assert_eq!(
            tree.get("lib/lean-link"),
            Some(&Entry::symlink("lib/lean-link", "../bin/lean"))
        );
        let olean = store.object_path(&ObjectId::of(b"olean"), false);
        assert_eq!(
            inode(&staging.path().join("lib/lean/Init.olean")),
            inode(&olean)
        );
        assert_eq!(
            inode(&staging.path().join("lib/lean/Copy.olean")),
            inode(&olean)
        );
        assert_eq!(mode(&staging.path().join("bin/lean")), 0o555);
    }
    for (object, exec) in tree.objects() {
        assert!(store.has_object(&object, exec));
        store.verify_object(&object, exec).unwrap();
    }
}

#[test]
fn second_adopt_shares_everything() {
    let (_dir, store) = store();
    let first = store.staging("install").unwrap();
    sample(first.path());
    let one = store.adopt(first.path()).unwrap();
    let second = store.staging("install").unwrap();
    sample(second.path());
    let two = store.adopt(second.path()).unwrap();
    assert_eq!(one.tree.id(), two.tree.id());
    assert_eq!((two.new_objects, two.shared, two.copies), (0, 4, 0));
    assert_eq!(two.shared_bytes, two.bytes);
    // Each link replaced its file, and no temporary name stays.
    assert_eq!(
        names(&second.path().join("lib/lean")),
        ["Copy.olean", "Init.olean"]
    );
    // On macOS a program is a clone, a new inode, and other files are hard
    // links.
    #[cfg(unix)]
    assert_eq!(
        inode(&first.path().join("bin/lean")) == inode(&second.path().join("bin/lean")),
        !cfg!(target_os = "macos")
    );
    #[cfg(unix)]
    assert_eq!(
        inode(&first.path().join("LICENSE")),
        inode(&second.path().join("LICENSE"))
    );
    let again = store.adopt(second.path()).unwrap();
    assert_eq!(again.tree.id(), one.tree.id());
    assert_eq!(again.shared, 4);
}

#[test]
fn adopt_with_known_digests_reads_nothing() {
    let (_dir, store) = store();
    let plain = store.staging("plain").unwrap();
    sample(plain.path());
    let expected = store.adopt(plain.path()).unwrap();

    let (_other, store) = self::store();
    let staging = store.staging("install").unwrap();
    sample(staging.path());
    // A wrong digest shows that zan uses the digest and does not read the
    // file. Callers must never give one.
    let known: HashMap<String, ObjectId> = [
        ("bin/lean", ObjectId::of(b"lean binary")),
        ("lib/lean/Init.olean", ObjectId::of(b"olean")),
        ("LICENSE", ObjectId::of(b"not the license")),
    ]
    .into_iter()
    .map(|(path, id)| (path.to_owned(), id))
    .collect();
    let adopted = store.adopt_hashed(staging.path(), &known).unwrap();
    assert_eq!(adopted.files, expected.files);
    assert_eq!(adopted.bytes, expected.bytes);
    let license = adopted.tree.get("LICENSE").unwrap();
    assert!(
        matches!(license.node, Node::File { object, .. } if object == ObjectId::of(b"not the license"))
    );
    // Without the wrong digest the trees are the same.
    let olean = adopted.tree.get("lib/lean/Copy.olean").unwrap();
    assert_eq!(Some(olean), expected.tree.get("lib/lean/Copy.olean"));
}

#[test]
fn publish_moves_the_staging_directory() {
    let (dir, store) = store();
    let staging = store.staging("install").unwrap();
    sample(staging.path());
    let staged = staging.path().to_path_buf();
    store.adopt(&staged).unwrap();
    let dest = store.root().join("toolchains-v1/lean4");
    store.publish(staging, &dest).unwrap();
    assert!(!staged.exists());
    assert_eq!(fs::read(dest.join("bin/lean")).unwrap(), b"lean binary");

    let other = store.staging("install").unwrap();
    sample(other.path());
    let staged = other.path().to_path_buf();
    let err = store.publish(other, &dest).unwrap_err();
    assert!(matches!(err, Error::Exists(_)), "{err:?}");
    assert!(!staged.exists());
    assert_eq!(names(store.tmp()), Vec::<String>::new());
    drop(dir);
}

/// A store without sync skips only the syncs: the objects, the tree and
/// the published directory are the same.
#[test]
fn a_store_without_sync_makes_the_same_result() {
    let mut results = Vec::new();
    for sync in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("cache")).unwrap().sync(sync);
        let staging = store.staging("install").unwrap();
        sample(staging.path());
        let adopted = store.adopt(staging.path()).unwrap();
        let dest = store.root().join("toolchains-v1/lean4");
        store.publish_tree(staging, &dest, &adopted.tree).unwrap();
        assert_eq!(store.tree(&adopted.tree.id()).unwrap(), adopted.tree);
        for (object, exec) in adopted.tree.objects() {
            store.verify_object(&object, exec).unwrap();
        }
        assert_eq!(fs::read(dest.join("bin/lean")).unwrap(), b"lean binary");
        assert_eq!(names(store.tmp()), Vec::<String>::new());
        results.push((adopted.tree.id(), adopted.new_objects, names(&dest)));
    }
    assert_eq!(results[0], results[1]);
}

#[test]
fn dropped_staging_keeps_the_objects() {
    let (_dir, store) = store();
    let staging = store.staging("install").unwrap();
    sample(staging.path());
    let adopted = store.adopt(staging.path()).unwrap();
    drop(staging);
    assert_eq!(names(store.tmp()), Vec::<String>::new());
    for (object, exec) in adopted.tree.objects() {
        let path = store.object_path(&object, exec);
        assert!(is_read_only(&path));
        store.verify_object(&object, exec).unwrap();
    }
}

#[test]
fn checkout_links_the_tree() {
    let (dir, store) = store();
    let staging = store.staging("install").unwrap();
    sample(staging.path());
    let tree = store.adopt(staging.path()).unwrap().tree;
    for mode in [LinkMode::Hardlink, LinkMode::Copy] {
        let dest = dir.path().join(format!("project-{mode}"));
        let linker = Linker::new(mode);
        let checkout = store.checkout(&tree, &dest, &linker).unwrap();
        assert_eq!(checkout.files, 4);
        assert_eq!(checkout.mode, Some(mode));
        assert_eq!(
            fs::read(dest.join("lib/lean/Init.olean")).unwrap(),
            b"olean"
        );
        assert!(dest.join("share/empty").is_dir());
        #[cfg(unix)]
        {
            assert_eq!(
                fs::read_link(dest.join("lib/lean-link")).unwrap(),
                Path::new("../bin/lean")
            );
            let object = store.object_path(&ObjectId::of(b"lean binary"), true);
            let same = inode(&dest.join("bin/lean")) == inode(&object);
            assert_eq!(same, mode == LinkMode::Hardlink);
        }
        let err = store.checkout(&tree, &dest, &linker).unwrap_err();
        assert!(matches!(err, Error::Exists(_)), "{err:?}");
    }
    assert_eq!(
        names(dir.path()),
        ["cache", "project-copy", "project-hardlink"]
    );
}

#[test]
fn checkout_with_a_missing_object_leaves_nothing() {
    let (dir, store) = store();
    let tree = Tree::new(vec![
        Entry::dir("lib"),
        Entry::file("lib/gone", ObjectId::of(b"never added"), false),
    ])
    .unwrap();
    let dest = dir.path().join("project");
    let err = store
        .checkout(&tree, &dest, &Linker::new(LinkMode::Hardlink))
        .unwrap_err();
    assert!(
        matches!(err, Error::MissingObject { exec: false, .. }),
        "{err:?}"
    );
    assert_eq!(names(dir.path()), ["cache"]);
}

/// Change a file as VS Code does with "Overwrite": make it writable, then
/// write into it. The object behind a hard link changes too.
fn overwrite(path: &Path, bytes: &[u8]) {
    make_writable(path);
    fs::write(path, bytes).unwrap();
}

#[test]
fn adopt_replaces_a_damaged_object() {
    let (_dir, store) = store();
    let first = store.staging("install").unwrap();
    sample(first.path());
    let one = store.adopt(first.path()).unwrap();
    let id = ObjectId::of(b"license");
    let object = store.object_path(&id, false);
    let changed = first.path().join("LICENSE");
    overwrite(&changed, b"LICENSE");
    assert_eq!(fs::read(&object).unwrap(), b"LICENSE");

    let second = store.staging("install").unwrap();
    sample(second.path());
    let two = store.adopt(second.path()).unwrap();
    assert_eq!(one.tree.id(), two.tree.id());
    assert_eq!((two.new_objects, two.shared), (1, 3));
    store.verify_object(&id, false).unwrap();
    assert!(is_read_only(&object));
    let good = second.path().join("LICENSE");
    assert_eq!(fs::read(&good).unwrap(), b"license");
    assert!(is_read_only(&good));
    // The first directory has the old object until zan restores the file.
    assert_eq!(fs::read(&changed).unwrap(), b"LICENSE");
    assert!(store.restore_file(&changed, &id, false).unwrap());
    assert_eq!(fs::read(&changed).unwrap(), b"license");
    assert!(is_read_only(&changed));
    #[cfg(unix)]
    assert_eq!(inode(&changed), inode(&object));
    drop((first, second));
    assert_eq!(names(store.tmp()), Vec::<String>::new());
}

#[test]
fn put_replaces_a_damaged_object() {
    let (_dir, store) = store();
    let object = store.put_bytes(b"data", false).unwrap();
    let path = store.object_path(&object.id, false);
    overwrite(&path, b"DATA");
    let file = store.root().join("file");
    fs::write(&file, b"DATA").unwrap();
    assert!(!store.restore_file(&file, &object.id, false).unwrap());
    assert_eq!(fs::read(&file).unwrap(), b"DATA");

    assert!(store.put_bytes(b"data", false).unwrap().added);
    store.verify_object(&object.id, false).unwrap();
    assert!(is_read_only(&path));
    assert_eq!(names(store.tmp()), Vec::<String>::new());
}

#[test]
fn a_read_only_object_with_a_wrong_size_is_replaced() {
    let (_dir, store) = store();
    let object = store.put_bytes(b"data", false).unwrap();
    let path = store.object_path(&object.id, false);
    overwrite(&path, b"");
    let mut permissions = fs::metadata(&path).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&path, permissions).unwrap();
    assert!(store.put_bytes(b"data", false).unwrap().added);
    store.verify_object(&object.id, false).unwrap();
    assert!(is_read_only(&path));
}

#[test]
fn a_writable_object_with_the_right_content_stays() {
    let (_dir, store) = store();
    let object = store.put_bytes(b"data", false).unwrap();
    let path = store.object_path(&object.id, false);
    make_writable(&path);
    assert!(!store.put_bytes(b"data", false).unwrap().added);
    assert!(is_read_only(&path));
}

#[cfg(unix)]
#[test]
fn a_new_store_needs_a_directory_that_the_user_can_write() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).unwrap();
    if fs::write(root.join("probe"), b"").is_ok() {
        // Root can write in each directory.
        return;
    }
    for path in [root.clone(), root.join("zan")] {
        let error = Store::open(&path).unwrap_err();
        assert!(matches!(error, Error::NoStore { .. }), "{error:?}");
        let error = error.to_diagnostic();
        assert_eq!(error.code(), Code::PermissionDenied);
        assert!(error.message().contains(path.to_str().unwrap()));
        assert!(error.hints()[0].contains("ZAN_CACHE_DIR"), "{error:?}");
    }
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
}
