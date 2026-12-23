//! Checkouts that copy the store tree of a revision, against a real git.

#![cfg(unix)]

mod common;

use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use common::{Fixture, files};
use zan_git::{Git, GitStore, PACKS, Rev, TREES};

/// The store tree of `rev`, and its marker.
fn store_tree(repos: &GitStore, fx: &Fixture, rev: &Rev) -> (PathBuf, PathBuf) {
    let repo = repos.open(&fx.remote()).unwrap();
    let dir = repo.path().join(TREES);
    (dir.join(rev.as_str()), dir.join(format!("{rev}.ok")))
}

/// The pack of `rev` in the store.
fn store_pack(repos: &GitStore, fx: &Fixture, rev: &Rev) -> PathBuf {
    let repo = repos.open(&fx.remote()).unwrap();
    repo.path().join(PACKS).join(format!("{rev}.pack"))
}

/// Removes the store tree of `rev` and its marker.
fn remove_store_tree(repos: &GitStore, fx: &Fixture, rev: &Rev) {
    let (tree, marker) = store_tree(repos, fx, rev);
    fs::remove_file(marker).unwrap();
    zan_store::remove_tree(&tree).unwrap();
}

/// The checks of a package that a user or Lake makes.
fn assert_clean(fx: &Fixture, pkg: &Path, rev: &Rev) {
    let clone = fx.path(&format!("clone-{}", &rev.as_str()[..8]));
    if !clone.exists() {
        fx.lake_clone(rev, &clone);
    }
    assert_eq!(files(pkg), files(&clone));
    assert_eq!(fx.git(pkg, &["status", "--porcelain"]), "");
    fx.git(pkg, &["diff", "--exit-code", "HEAD"]);
    fx.git(pkg, &["fsck", "--no-progress"]);
}

/// The index of a package and its time.
fn index_state(pkg: &Path) -> (Vec<u8>, SystemTime) {
    let path = pkg.join(".git/index");
    let time = fs::metadata(&path).unwrap().modified().unwrap();
    (fs::read(&path).unwrap(), time)
}

#[test]
fn a_second_checkout_copies_the_store_tree() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let c0 = &fx.revs[0];
    let a = fx.path("a/dep");
    fx.checkout(&repos, c0, &a);
    let (tree, marker) = store_tree(&repos, &fx, c0);
    assert_eq!(fs::read(&marker).unwrap(), b"copy\n");
    assert!(tree.join("files/Dep.lean").is_file());
    assert_clean(&fx, &a, c0);

    // The second checkout needs no upstream and no read-tree.
    fx.go_offline();
    let b = fx.path("b/dep");
    fx.checkout(&repos, c0, &b);
    let before = index_state(&b);
    assert_clean(&fx, &b, c0);
    // git status read the stat data only: it did not write the index.
    assert_eq!(index_state(&b), before);
    let mode = fs::metadata(b.join("run.sh")).unwrap().permissions().mode();
    assert_eq!(mode & 0o111, 0o111);

    // The package has copies: an edit in place changes no other file.
    let file = b.join("Dep.lean");
    let stored = tree.join("files/Dep.lean");
    assert_ne!(
        fs::metadata(&file).unwrap().ino(),
        fs::metadata(&stored).unwrap().ino()
    );
    fs::write(&file, b"def dep : Nat := 7\n").unwrap();
    assert_eq!(fs::read(&stored).unwrap(), b"def dep : Nat := 1\n");
    assert_eq!(
        fs::read(a.join("Dep.lean")).unwrap(),
        b"def dep : Nat := 1\n"
    );
}

#[test]
fn git_sees_each_change_in_a_copied_package() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let c0 = &fx.revs[0];
    fx.checkout(&repos, c0, &fx.path("first/dep"));
    let [touched, edited, removed] = ["touched", "edited", "removed"].map(|name| {
        let pkg = fx.path(&format!("{name}/dep"));
        fx.checkout(&repos, c0, &pkg);
        pkg
    });

    // An edit of the same size right after the checkout, in the same
    // second, before git looked at the package.
    fs::write(edited.join("Dep.lean"), b"def dep : Nat := 9\n").unwrap();
    assert_eq!(fx.git(&edited, &["status", "--porcelain"]), " M Dep.lean\n");

    // A new time with the same bytes is no change.
    File::options()
        .write(true)
        .open(touched.join("Dep.lean"))
        .unwrap()
        .set_modified(SystemTime::now())
        .unwrap();
    assert_eq!(fx.git(&touched, &["status", "--porcelain"]), "");
    fx.git(&touched, &["diff", "--exit-code", "HEAD"]);

    fs::remove_file(removed.join("run.sh")).unwrap();
    assert_eq!(fx.git(&removed, &["status", "--porcelain"]), " D run.sh\n");
}

/// A new run, as a new process has: a new `GitStore`.
fn next_run(fx: &Fixture, store: &zan_store::Store) -> GitStore {
    GitStore::new(store, fx.zan_git())
}

/// Writes `data` to `path` and keeps the time of the file.
fn rewrite(path: &Path, data: &[u8]) {
    let time = fs::metadata(path).unwrap().modified().unwrap();
    fs::write(path, data).unwrap();
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(time)
        .unwrap();
}

#[test]
fn a_damaged_store_tree_is_made_again() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = next_run(&fx, &store);
    let c0 = &fx.revs[0];
    fx.checkout(&repos, c0, &fx.path("a/dep"));
    let (tree, marker) = store_tree(&repos, &fx, c0);
    let stored = tree.join("files/text.txt");

    // Another size.
    fs::write(&stored, b"a\nb\nc\n").unwrap();
    let b = fx.path("b/dep");
    fx.checkout(&next_run(&fx, &store), c0, &b);
    assert_clean(&fx, &b, c0);
    assert_eq!(fs::read(&stored).unwrap(), b"a\nb\n");
    assert_eq!(fs::read(&marker).unwrap(), b"copy\n");

    // The same size and another time.
    let old = fs::metadata(&stored).unwrap().modified().unwrap();
    fs::write(&stored, b"x\ny\n").unwrap();
    let c = fx.path("c/dep");
    fx.checkout(&next_run(&fx, &store), c0, &c);
    assert_clean(&fx, &c, c0);
    assert_eq!(fs::read(&stored).unwrap(), b"a\nb\n");

    // The same size and the same time: only a hash finds it.
    let old_time = fs::metadata(&stored).unwrap().modified().unwrap();
    assert!(old_time >= old);
    rewrite(&stored, b"x\ny\n");
    let found = zan_git::verify_trees(&store).unwrap();
    assert_eq!(found.trees, 1);
    assert_eq!(found.damaged, std::slice::from_ref(&tree));
    // The check changes nothing.
    assert!(marker.exists());
    assert_eq!(fs::read(&stored).unwrap(), b"x\ny\n");
    // A checkout hashes each file too, and makes the tree again.
    let d = fx.path("d/dep");
    fx.checkout(&next_run(&fx, &store), c0, &d);
    assert_clean(&fx, &d, c0);
    assert_eq!(fs::read(&stored).unwrap(), b"a\nb\n");
    let found = zan_git::verify_trees(&store).unwrap();
    assert_eq!((found.trees, found.damaged), (1, vec![]));
}

/// Damages the store tree of c0 with `damage`, as a power loss can do to
/// a store that does not sync, and checks the next run: the checkout
/// works, the package gets the right bytes, and the store tree is right
/// again. `damage` gets the tree and its marker, which stays valid.
fn after_power_loss(damage: impl FnOnce(&Path, &Path)) {
    let fx = Fixture::new();
    let store = fx.store("store");
    let c0 = &fx.revs[0];
    fx.checkout(&next_run(&fx, &store), c0, &fx.path("a/dep"));
    let repos = next_run(&fx, &store);
    let (tree, marker) = store_tree(&repos, &fx, c0);
    damage(&tree, &marker);
    let b = fx.path("b/dep");
    fx.checkout(&repos, c0, &b);
    assert_clean(&fx, &b, c0);
    assert_eq!(fs::read(&marker).unwrap(), b"copy\n");
    let found = zan_git::verify_trees(&store).unwrap();
    assert_eq!((found.trees, found.damaged), (1, vec![]));
    // The run after copies from the tree.
    let c = fx.path("c/dep");
    fx.checkout(&next_run(&fx, &store), c0, &c);
    assert_clean(&fx, &c, c0);
}

#[test]
fn power_loss_a_file_of_length_zero() {
    after_power_loss(|tree, _| rewrite(&tree.join("files/text.txt"), b""));
}

#[test]
fn power_loss_a_file_of_zeros() {
    after_power_loss(|tree, _| rewrite(&tree.join("files/text.txt"), &[0; 4]));
}

#[test]
fn power_loss_a_missing_file() {
    after_power_loss(|tree, _| fs::remove_file(tree.join("files/Dep.lean")).unwrap());
}

#[test]
fn power_loss_a_cut_index() {
    after_power_loss(|tree, _| {
        let index = tree.join("index");
        let bytes = fs::read(&index).unwrap();
        fs::write(&index, &bytes[..bytes.len() / 2]).unwrap();
    });
}

#[test]
fn power_loss_an_empty_marker() {
    after_power_loss(|_, marker| fs::write(marker, b"").unwrap());
}

/// git writes zeros in place of the sum at the end of the index when the
/// user sets `index.skipHash`. zan takes such an index as damaged.
#[test]
fn an_index_with_a_sum_of_zeros_is_damaged() {
    after_power_loss(|tree, _| {
        let index = tree.join("index");
        let mut bytes = fs::read(&index).unwrap();
        let body = bytes.len() - 20;
        bytes[body..].fill(0);
        fs::write(&index, &bytes).unwrap();
    });
}

/// A symbolic link in place of a file is damage, also when its target
/// has the right bytes.
#[test]
fn a_link_in_a_store_tree_is_damaged() {
    after_power_loss(|tree, _| {
        let file = tree.join("files/Dep.lean");
        let target = tree.parent().unwrap().join("outside.lean");
        fs::copy(&file, &target).unwrap();
        fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(&target, &file).unwrap();
    });
}

#[test]
fn another_mode_in_a_store_tree_is_damaged() {
    after_power_loss(|tree, _| {
        let file = tree.join("files/run.sh");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    });
}

/// A file in a store tree that the stored index does not name never gets
/// into a package.
#[test]
fn an_extra_file_in_a_store_tree_is_not_copied() {
    after_power_loss(|tree, _| {
        fs::write(tree.join("files/Extra.lean"), b"def extra : Nat := 0\n").unwrap();
        fs::create_dir(tree.join("files/more")).unwrap();
        fs::write(tree.join("files/more/x.txt"), b"x\n").unwrap();
    });
}

/// A tree that this run made and that is damaged at its next use is not
/// made a second time in the same run: git writes the package with
/// `read-tree`, and the next run makes the tree.
#[test]
fn one_run_makes_a_damaged_tree_again_only_once() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = next_run(&fx, &store);
    let c0 = &fx.revs[0];
    fx.checkout(&repos, c0, &fx.path("a/dep"));
    let (tree, marker) = store_tree(&repos, &fx, c0);
    rewrite(&tree.join("files/text.txt"), &[0; 4]);
    for name in ["b", "c"] {
        let pkg = fx.path(&format!("{name}/dep"));
        fx.checkout(&repos, c0, &pkg);
        assert_clean(&fx, &pkg, c0);
        assert!(!tree.exists() && !marker.exists(), "{name}");
    }
    let d = fx.path("d/dep");
    fx.checkout(&next_run(&fx, &store), c0, &d);
    assert_clean(&fx, &d, c0);
    assert_eq!(fs::read(&marker).unwrap(), b"copy\n");
    let found = zan_git::verify_trees(&store).unwrap();
    assert_eq!((found.trees, found.damaged), (1, vec![]));
}

/// Two processes check out the same revision from the same damaged tree
/// at the same time. The lock of the repository puts them in turn: the
/// first makes the tree again, the second copies from it.
#[test]
fn two_processes_use_one_damaged_tree() {
    use std::process::{Command, Stdio};

    let fx = Fixture::new();
    let store = fx.store("store");
    let c0 = &fx.revs[0];
    fx.checkout(&next_run(&fx, &store), c0, &fx.path("a/dep"));
    let (tree, marker) = store_tree(&next_run(&fx, &store), &fx, c0);
    rewrite(&tree.join("files/text.txt"), &[0; 4]);
    let exe = std::env::current_exe().unwrap();
    let children: Vec<_> = ["b", "c"]
        .iter()
        .map(|name| {
            Command::new(&exe)
                .args([
                    "--exact",
                    "two_processes_helper",
                    "--ignored",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .envs(fx.env.clone())
                .env("ZAN_TEST_TWO_ROOT", fx.root.path())
                .env("ZAN_TEST_TWO_REV", c0.as_str())
                .env("ZAN_TEST_TWO_PKG", fx.path(&format!("{name}/dep")))
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap()
        })
        .collect();
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }
    for name in ["b", "c"] {
        let pkg = fx.path(&format!("{name}/dep"));
        assert!(pkg.join(".git/index").is_file(), "{name}");
        assert_clean(&fx, &pkg, c0);
    }
    assert_eq!(fs::read(&marker).unwrap(), b"copy\n");
    let found = zan_git::verify_trees(&store).unwrap();
    assert_eq!((found.trees, found.damaged), (1, vec![]));
}

/// The child of [`two_processes_use_one_damaged_tree`]: one checkout.
#[test]
#[ignore = "a helper process of two_processes_use_one_damaged_tree"]
fn two_processes_helper() {
    let Some(root) = std::env::var_os("ZAN_TEST_TWO_ROOT") else {
        return;
    };
    let root = PathBuf::from(root);
    let rev: Rev = std::env::var("ZAN_TEST_TWO_REV").unwrap().parse().unwrap();
    let pkg = PathBuf::from(std::env::var_os("ZAN_TEST_TWO_PKG").unwrap());
    let git = Git::find_with_env(common::program(), Vec::new()).unwrap();
    let store = zan_store::Store::open(root.join("store")).unwrap();
    let repos = GitStore::new(&store, git);
    let url = common::file_url(&root.join("up.git"));
    let remote = zan_git::RemoteUrl::parse(&url, zan_git::Origin::User).unwrap();
    let repo = repos.open(&remote).unwrap();
    repo.checkout(&rev, &pkg, &url, &remote).unwrap();
}

/// A store that cannot keep a tree, for example on a full disk, does not
/// stop a checkout: git writes the files with `read-tree`. A file at the
/// path of `zan-trees` stops each write of a tree, also as root.
#[test]
fn a_store_that_cannot_keep_a_tree_uses_read_tree() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let c0 = &fx.revs[0];
    fx.checkout(&repos, c0, &fx.path("a/dep"));
    let (tree, _) = store_tree(&repos, &fx, c0);
    let trees = tree.parent().unwrap();
    fs::remove_dir_all(trees).unwrap();
    fs::write(trees, "").unwrap();

    // The second checkout has the pack, and makes the missing tree.
    let b = fx.path("b/dep");
    fx.checkout(&repos, c0, &b);
    assert_clean(&fx, &b, c0);
    assert!(trees.is_file());

    // The first checkout of a revision does not report it either.
    let c1 = &fx.revs[1];
    let c = fx.path("c/dep");
    fx.checkout(&repos, c1, &c);
    assert_clean(&fx, &c, c1);
}

/// A `read-tree` that fails while it writes the tree into the store, for
/// example on a full disk of the store, is no damage of the pack: git
/// writes the package from the same pack, and the pack stays.
#[test]
fn a_failed_read_tree_into_the_store_keeps_the_pack() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let c0 = &fx.revs[0];
    fx.checkout(&GitStore::new(&store, fx.zan_git()), c0, &fx.path("a/dep"));
    // A git that fails for each `read-tree` into a store tree.
    let wrapper = fx.path("git-full-store");
    let real = fx.program.to_str().unwrap();
    let script = format!(
        "#!/bin/sh\ncase \"$*\" in\n*zan-trees*read-tree*) \
         echo 'fatal: No space left on device' >&2; exit 128 ;;\nesac\nexec '{real}' \"$@\"\n"
    );
    // A shell writes the script, not this process: a child that another
    // test thread forks can hold the file open for writing, and then the
    // run fails with "Text file busy" (see `an_old_git_is_a_clear_error`).
    let status = std::process::Command::new("/bin/sh")
        .args(["-c", "printf '%s' \"$2\" > \"$1\"", "sh"])
        .arg(&wrapper)
        .arg(&script)
        .status()
        .unwrap();
    assert!(status.success());
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let git = Git::find_with_env(&wrapper, fx.env.clone()).unwrap();
    let repos = GitStore::new(&store, git);
    remove_store_tree(&repos, &fx, c0);
    let pack = store_pack(&repos, &fx, c0);
    let before = fs::metadata(&pack).unwrap().ino();
    fx.go_offline();

    let b = fx.path("b/dep");
    fx.checkout(&repos, c0, &b);
    // `assert_clean` clones the upstream to compare the files.
    fx.go_online();
    assert_clean(&fx, &b, c0);
    assert_eq!(fs::metadata(&pack).unwrap().ino(), before);
    let (tree, marker) = store_tree(&repos, &fx, c0);
    assert!(!tree.exists() && !marker.exists());
}

/// With no store tree, a damaged pack makes the `read-tree` into the store
/// fail and then the one into the package. zan makes the pack again, as
/// without store trees, and the next checkout copies.
#[test]
fn a_damaged_pack_with_no_store_tree_is_made_again() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let c0 = &fx.revs[0];
    fx.checkout(&repos, c0, &fx.path("a/dep"));
    remove_store_tree(&repos, &fx, c0);
    let pack = store_pack(&repos, &fx, c0);
    let mut bad = fs::read(&pack).unwrap();
    // The header and the checksum at the end stay, so the cheap check of
    // the pack passes.
    let end = bad.len() - 20;
    for byte in &mut bad[12..end] {
        *byte ^= 0xff;
    }
    zan_store::remove_tree(&pack).unwrap();
    fs::write(&pack, &bad).unwrap();
    fx.go_offline();

    let b = fx.path("b/dep");
    fx.checkout(&repos, c0, &b);
    assert_ne!(fs::read(&pack).unwrap(), bad);
    let (_, marker) = store_tree(&repos, &fx, c0);
    assert_eq!(fs::read(&marker).unwrap(), b"copy\n");
    let c = fx.path("c/dep");
    fx.checkout(&repos, c0, &c);
    // `assert_clean` clones the upstream to compare the files.
    fx.go_online();
    assert_clean(&fx, &b, c0);
    assert_clean(&fx, &c, c0);
}

#[test]
fn a_revision_with_a_link_uses_read_tree() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let c2 = &fx.revs[2];
    fx.checkout(&repos, c2, &fx.path("a/dep"));
    let (tree, marker) = store_tree(&repos, &fx, c2);
    assert_eq!(fs::read(&marker).unwrap(), b"read-tree\n");
    assert!(!tree.join("files").exists());
    let b = fx.path("b/dep");
    fx.checkout(&repos, c2, &b);
    assert_clean(&fx, &b, c2);
}

#[test]
fn a_file_that_git_changes_on_checkout_uses_read_tree() {
    let fx = Fixture::new();
    fx.add_config("[core]\n\tautocrlf = true\n");
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let c0 = &fx.revs[0];
    fx.checkout(&repos, c0, &fx.path("a/dep"));
    let (tree, marker) = store_tree(&repos, &fx, c0);
    assert_eq!(fs::read(&marker).unwrap(), b"read-tree\n");
    assert!(!tree.join("files").exists());
    let b = fx.path("b/dep");
    fx.checkout(&repos, c0, &b);
    assert_eq!(fs::read(b.join("text.txt")).unwrap(), b"a\r\nb\r\n");
}

/// An `eol` attribute changes the files on checkout, so they do not have
/// the blob ids of the index. zan stores no tree for the revision, and
/// each checkout runs `read-tree`, as without store trees. It never
/// becomes a loop of "damaged, make again".
#[test]
fn an_eol_attribute_uses_read_tree() {
    let fx = Fixture::new();
    let attributes = fx.path("home/attributes");
    fs::write(&attributes, "*.txt text eol=crlf\n").unwrap();
    fx.add_config(&format!(
        "[core]\n\tattributesFile = {}\n",
        attributes.display()
    ));
    let store = fx.store("store");
    let c0 = &fx.revs[0];
    fx.checkout(&next_run(&fx, &store), c0, &fx.path("a/dep"));
    let (tree, marker) = store_tree(&next_run(&fx, &store), &fx, c0);
    assert_eq!(fs::read(&marker).unwrap(), b"read-tree\n");
    assert!(!tree.join("files").exists());
    let first = fs::metadata(&marker).unwrap().ino();
    let repos = next_run(&fx, &store);
    for name in ["b", "c"] {
        let pkg = fx.path(&format!("{name}/dep"));
        fx.checkout(&repos, c0, &pkg);
        assert_eq!(fs::read(pkg.join("text.txt")).unwrap(), b"a\r\nb\r\n");
    }
    let d = fx.path("d/dep");
    fx.checkout(&next_run(&fx, &store), c0, &d);
    // No checkout made the tree again.
    assert_eq!(fs::metadata(&marker).unwrap().ino(), first);
    assert_eq!(fs::read(&marker).unwrap(), b"read-tree\n");
}

/// An index of version 4 in the config of the user does not stop the
/// store tree: git writes the index of the tree with version 2.
#[test]
fn an_index_of_version_4_still_makes_the_tree() {
    let fx = Fixture::new();
    fx.add_config("[index]\n\tversion = 4\n");
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let c0 = &fx.revs[0];
    let a = fx.path("a/dep");
    fx.checkout(&repos, c0, &a);
    let (_, marker) = store_tree(&repos, &fx, c0);
    assert_eq!(fs::read(&marker).unwrap(), b"copy\n");
    assert_clean(&fx, &a, c0);
    let b = fx.path("b/dep");
    fx.checkout(&repos, c0, &b);
    assert_clean(&fx, &b, c0);
    let c = fx.path("c/dep");
    fx.checkout(&repos, c0, &c);
    assert_clean(&fx, &c, c0);
}

#[test]
fn other_core_settings_use_read_tree() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let c0 = &fx.revs[0];
    fx.checkout(&repos, c0, &fx.path("a/dep"));
    let (tree, _) = store_tree(&repos, &fx, c0);
    let core = tree.join("core");
    fs::write(&core, "filemode=false\n").unwrap();
    let b = fx.path("b/dep");
    fx.checkout(&repos, c0, &b);
    assert_clean(&fx, &b, c0);
    // The tree stays for checkouts with these settings.
    assert_eq!(fs::read_to_string(&core).unwrap(), "filemode=false\n");
}

#[test]
fn no_store_tree_when_copies_are_off() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git()).with_tree_copies(false);
    let c0 = &fx.revs[0];
    fx.checkout(&repos, c0, &fx.path("a/dep"));
    let b = fx.path("b/dep");
    fx.checkout(&repos, c0, &b);
    let (tree, marker) = store_tree(&repos, &fx, c0);
    assert!(!tree.exists());
    assert!(!marker.exists());
    assert_clean(&fx, &b, c0);
}

#[test]
fn a_tree_goes_with_its_pack() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let [c0, c2] = [&fx.revs[0], &fx.revs[2]];
    let [a, b] = [fx.path("a/dep"), fx.path("b/dep")];
    fx.checkout(&repos, c0, &a);
    fx.checkout(&repos, c2, &b);
    let (tree, marker) = store_tree(&repos, &fx, c0);
    let (_, link_marker) = store_tree(&repos, &fx, c2);

    // Packages link both packs, so all stays.
    let removed = repos.remove_unused_packs().unwrap();
    assert_eq!((removed.packs, removed.trees), (0, 0));
    assert!(tree.is_dir() && marker.is_file() && link_marker.is_file());

    // gc removes only names of 40 hex digits. A file `.ok` would give the
    // empty name, which is the directory of all trees.
    let all = tree.parent().unwrap();
    let short = &c0.as_str()[..12];
    // Not the id of a tree of this test: a file system that ignores case
    // would take it for that directory.
    let upper = "0123456789ABCDEF".repeat(3)[..40].to_owned();
    for name in [".ok", "ok", short, upper.as_str()] {
        fs::write(all.join(name), "").unwrap();
    }
    let removed = repos.remove_unused_packs().unwrap();
    assert_eq!((removed.packs, removed.trees), (0, 0));
    assert!(tree.join("files").is_dir() && marker.is_file());
    for name in [".ok", "ok", short, upper.as_str()] {
        assert!(all.join(name).is_file(), "{name}");
    }

    // A tree with no marker is a leftover, and goes.
    let (tree2, marker2) = store_tree(&repos, &fx, &fx.revs[1]);
    fs::create_dir_all(tree2.join("files")).unwrap();
    let removed = repos.remove_unused_packs().unwrap();
    assert_eq!((removed.packs, removed.trees), (0, 1));
    assert!(!tree2.exists() && !marker2.exists());

    // With no package of c0 and c2, their packs go and the trees with them.
    fs::remove_dir_all(&a).unwrap();
    fs::remove_dir_all(&b).unwrap();
    let plan = zan_git::remove_unused_packs(&store, true).unwrap();
    assert_eq!((plan.packs, plan.trees), (2, 1));
    assert!(plan.tree_bytes > 0);
    assert!(tree.is_dir());
    let removed = repos.remove_unused_packs().unwrap();
    assert_eq!(removed, plan);
    assert!(!tree.exists() && !marker.exists() && !link_marker.exists());

    // The next checkout makes the pack and the tree again.
    fx.checkout(&repos, c0, &a);
    assert_eq!(fs::read(&marker).unwrap(), b"copy\n");
    let c = fx.path("c/dep");
    fx.checkout(&repos, c0, &c);
    assert_clean(&fx, &c, c0);
}

/// Each file of a store tree has one time, one second or more before
/// the tree was made. So the index of a package is newer than each file.
#[test]
fn the_files_of_a_store_tree_are_older_than_the_index() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let c0 = &fx.revs[0];
    let start = SystemTime::now();
    fx.checkout(&repos, c0, &fx.path("a/dep"));
    let b = fx.path("b/dep");
    fx.checkout(&repos, c0, &b);
    let index = fs::metadata(b.join(".git/index"))
        .unwrap()
        .modified()
        .unwrap();
    for (name, _, _) in files(&b) {
        let time = fs::metadata(b.join(&name)).unwrap().modified().unwrap();
        assert!(time + Duration::from_secs(1) <= index, "{name}");
        assert!(time + Duration::from_secs(2) >= start, "{name}");
    }
}
