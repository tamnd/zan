//! A peek reads small files of commits with no history.

mod common;

use std::fs;

use common::Fixture;
use zan_git::{GitStore, Rev};

#[test]
fn a_peek_lists_branches_tags_and_head_only() {
    let fx = Fixture::new();
    let c0 = fx.revs[0].as_str();
    fx.git(&fx.bare, &["update-ref", "refs/pull/1/head", c0]);
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let peek = repos.peek(&fx.remote()).unwrap();
    let refs = peek.ls_remote().unwrap();
    assert_eq!(refs.head.as_deref(), Some("refs/heads/main"));
    let names: Vec<&str> = refs.refs.iter().map(|r| r.name.as_str()).collect();
    for name in ["HEAD", "refs/heads/main", "refs/tags/v0", "refs/tags/v1"] {
        assert!(names.contains(&name), "{name} in {names:?}");
    }
    assert!(!names.contains(&"refs/pull/1/head"), "{names:?}");
    let v1 = refs.refs.iter().find(|r| r.name == "refs/tags/v1").unwrap();
    assert_eq!(v1.peeled.as_deref(), Some(fx.revs[1].as_str()));
}

#[test]
fn a_peek_reads_a_file_with_no_history_and_cleans_up() {
    let fx = Fixture::new();
    let up = fx.path("up");
    fs::write(up.join("big.txt"), "x".repeat(5000)).unwrap();
    let c3 = fx.add_commit(&["add", "big.txt"]);
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let mut peek = repos.peek(&fx.remote()).unwrap();
    let dir = peek.dir().to_path_buf();
    assert_eq!(
        peek.read_file(&c3, "Dep.lean").unwrap().unwrap(),
        b"def dep : Nat := 3\n"
    );
    assert!(peek.has(&c3));
    assert!(!peek.has(&fx.revs[2]));
    assert!(peek.pack_bytes() > 0);
    // The fetch was shallow: c2, the parent of c3, is not there.
    let parent = fx
        .command(&dir)
        .env("GIT_NO_LAZY_FETCH", "1")
        .args(["--git-dir", ".", "cat-file", "-e", fx.revs[2].as_str()])
        .output()
        .unwrap();
    assert!(!parent.status.success());
    // A file over the size limit of the filter comes in one more fetch.
    assert_eq!(peek.read_file(&c3, "big.txt").unwrap().unwrap().len(), 5000);
    assert_eq!(peek.read_file(&c3, "missing.txt").unwrap(), None);
    assert!(peek.read_file(&c3, "../x").is_err());
    // The store repository is not touched.
    assert!(!repos.dir().join(fx.remote().id().as_str()).exists());
    drop(peek);
    assert!(!dir.exists());
}

#[test]
fn a_peek_fetches_many_commits_at_once_and_finds_commits() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let mut peek = repos.peek(&fx.remote()).unwrap();
    peek.fetch(&fx.revs).unwrap();
    assert!(fx.revs.iter().all(|r| peek.has(r)));
    fx.go_offline();
    // The commits are there, so the read needs no remote.
    assert_eq!(
        peek.read_file(&fx.revs[0], "Dep.lean").unwrap().unwrap(),
        b"def dep : Nat := 1\n"
    );
    fx.go_online();
    let refs = peek.ls_remote().unwrap();
    let tag: Rev = refs
        .refs
        .iter()
        .find(|r| r.name == "refs/tags/v1")
        .unwrap()
        .oid
        .parse()
        .unwrap();
    assert_eq!(peek.commit_of(&tag).unwrap().as_ref(), Some(&fx.revs[1]));
    let missing: Rev = "0123456789abcdef0123456789abcdef01234567".parse().unwrap();
    assert_eq!(peek.commit_of(&missing).unwrap(), None);
}
