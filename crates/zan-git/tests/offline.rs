//! Offline mode: git uses no network, and the store gives the data.
//!
//! The https, http and git URLs point to a listener that counts the
//! connections. The `ssh` program and the credential helper only write a
//! mark.

mod common;

use std::fs;
use std::net::{Shutdown, SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use common::{Fixture, names_with_prefix};
use zan_errors::Code;
use zan_git::{Error, Git, GitStore, NotInStore, Origin, PACKS, RemoteUrl};
use zan_store::Store;

struct World {
    fx: Fixture,
    store: Store,
    listener: Option<TcpListener>,
    addr: SocketAddr,
}

impl World {
    fn new() -> Self {
        let mut fx = Fixture::new();
        // Nothing can connect to a listener in `unshare -n`.
        let listener = std::env::var_os("ZAN_TEST_NO_NETWORK")
            .is_none()
            .then(|| TcpListener::bind(("127.0.0.1", 0)).unwrap());
        let addr = listener.as_ref().map_or(([127, 0, 0, 1], 9).into(), |l| {
            l.set_nonblocking(true).unwrap();
            l.local_addr().unwrap()
        });
        let mark = |name: &str| fx.path(name).to_string_lossy().replace('\\', "/");
        let (ssh, helper) = (mark("ssh-ran"), mark("helper-ran"));
        // The user allows each protocol, in the config and in the
        // environment.
        fx.add_config(&format!(
            "[protocol]\n\tallow = always\n[protocol \"https\"]\n\tallow = always\n\
             [credential]\n\thelper = \"!echo x >> '{helper}'; false\"\n"
        ));
        fx.env.push((
            "GIT_ALLOW_PROTOCOL".into(),
            "https:http:ssh:git:file".into(),
        ));
        fx.env.push((
            "GIT_SSH_COMMAND".into(),
            format!("echo x >> '{ssh}'; false").into(),
        ));
        let store = fx.store("store");
        Self {
            fx,
            store,
            listener,
            addr,
        }
    }

    fn git(&self, offline: bool) -> Git {
        self.fx.zan_git().offline(offline)
    }

    fn repos(&self, offline: bool) -> GitStore {
        GitStore::new(&self.store, self.git(offline))
    }

    /// The same repository path with four protocols.
    fn urls(&self) -> Vec<RemoteUrl> {
        ["https", "http", "git", "ssh"]
            .iter()
            .map(|scheme| url(&format!("{scheme}://{}/dep", self.addr)))
            .collect()
    }

    /// Whether something connected, or `ssh` or the helper started.
    fn network(&self) -> bool {
        self.listener.as_ref().is_some_and(|l| l.accept().is_ok())
            || self.fx.path("ssh-ran").exists()
            || self.fx.path("helper-ran").exists()
    }

    fn dir(&self, name: &str) -> PathBuf {
        self.fx.path(name)
    }
}

fn url(text: &str) -> RemoteUrl {
    RemoteUrl::parse(text, Origin::User).unwrap()
}

fn missing(err: &Error) -> &NotInStore {
    let Error::Offline { missing, .. } = err else {
        panic!("{err:?}");
    };
    assert_eq!(err.code(), Code::OfflineMissing);
    let diagnostic = err.to_diagnostic();
    assert_eq!(
        diagnostic.hints(),
        ["Run the same command once without --offline"]
    );
    missing
}

/// The control for the other tests.
#[test]
fn git_connects_with_no_offline() {
    let w = World::new();
    if w.listener.is_none() {
        return;
    }
    let listener = w.listener.as_ref().unwrap();
    for url in w.urls() {
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            // git waits for an answer, so close each connection.
            let count = scope.spawn(|| {
                let mut count = 0;
                while !done.load(Ordering::SeqCst) {
                    if let Ok((stream, _)) = listener.accept() {
                        let _ = stream.shutdown(Shutdown::Both);
                        count += 1;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                count
            });
            // The thread must stop before a check fails, or the test hangs.
            let result = w.repos(false).open(&url).and_then(|r| r.ls_remote(&url));
            done.store(true, Ordering::SeqCst);
            let count = count.join().unwrap();
            assert!(result.is_err(), "{url}: {result:?}");
            assert!(
                count > 0 || w.fx.path("ssh-ran").exists(),
                "{url}: {result:?}"
            );
        });
    }
}

#[test]
fn an_empty_store_gives_errors_and_no_connection() {
    let w = World::new();
    let repos = w.repos(true);
    let c2 = &w.fx.revs[2];
    let commit = NotInStore::Commit(c2.to_string());
    for url in w.urls() {
        let repo = repos.open(&url).unwrap();
        let err = repo.ls_remote(&url).unwrap_err();
        assert_eq!(*missing(&err), NotInStore::Refs);
        assert_eq!(
            err.to_string(),
            format!("zan has no saved refs of {url}, and offline mode is on")
        );
        assert_eq!(*missing(&repo.fetch(c2, &url).unwrap_err()), commit);
        assert_eq!(*missing(&repo.commit_of(c2, &url).unwrap_err()), commit);
        let err = repo.read_file(c2, "lakefile.toml", &url).unwrap_err();
        assert_eq!(*missing(&err), commit);
        let dir = w.dir("pkgs/dep");
        let err = repo.checkout(c2, &dir, url.as_str(), &url).unwrap_err();
        assert_eq!(*missing(&err), commit);
        assert!(!dir.exists());
        let mut peek = repos.peek(&url).unwrap();
        assert_eq!(*missing(&peek.ls_remote().unwrap_err()), NotInStore::Refs);
        assert_eq!(
            *missing(&peek.fetch(std::slice::from_ref(c2)).unwrap_err()),
            commit
        );
        let err = peek.read_file(c2, "lakefile.toml").unwrap_err();
        assert_eq!(*missing(&err), commit);
        assert_eq!(*missing(&peek.commit_of(c2).unwrap_err()), commit);
    }
    assert!(!w.network());
}

#[test]
fn a_full_store_works_with_no_connection() {
    let w = World::new();
    let c2 = &w.fx.revs[2];
    let file = w.fx.remote();
    for (n, url) in w.urls().iter().enumerate() {
        // As an online run: the refs, a file and a checkout.
        let online = w.repos(false);
        let repo = online.open(url).unwrap();
        let refs = repo.ls_remote(&file).unwrap();
        assert_eq!(refs.saved, None);
        let dir = w.dir(&format!("online{n}"));
        repo.checkout(c2, &dir, url.as_str(), &file).unwrap();

        let repos = w.repos(true);
        let repo = repos.open(url).unwrap();
        let mut saved = repo.ls_remote(url).unwrap();
        assert!(saved.saved.take().is_some());
        assert_eq!(saved, refs);
        let mut peek = repos.peek(url).unwrap();
        assert_eq!(peek.ls_remote().unwrap().refs, refs.refs);
        assert_eq!(peek.commit_of(c2).unwrap().as_ref(), Some(c2));
        assert!(peek.read_file(c2, "lakefile.toml").unwrap().is_some());
        assert!(!repo.fetch(c2, url).unwrap());
        // A commit of the history has no `refs/zan/`.
        let c0 = &w.fx.revs[0];
        assert!(!repo.fetch(c0, url).unwrap());
        assert_eq!(repo.commit_of(c0, url).unwrap().as_ref(), Some(c0));
        assert!(repo.read_file(c2, "lakefile.toml", url).unwrap().is_some());
        assert_eq!(repo.read_file(c2, "absent", url).unwrap(), None);
        let dir = w.dir(&format!("offline{n}"));
        repo.checkout(c2, &dir, url.as_str(), url).unwrap();
        assert_eq!(w.fx.git(&dir, &["status", "--porcelain"]), "");

        // git cannot read the pack of the revision. The store has all
        // files, so zan makes the pack again.
        let packs = repo.path().join(PACKS);
        for name in names_with_prefix(&packs, c2.as_str()) {
            let path = packs.join(name);
            if path.extension().is_some_and(|e| e == "pack") {
                let mut bytes = fs::read(&path).unwrap();
                let end = bytes.len() - 40;
                bytes[32..end].fill(0);
                fs::remove_file(&path).unwrap();
                fs::write(&path, bytes).unwrap();
            }
        }
        let dir = w.dir(&format!("again{n}"));
        repo.checkout(c2, &dir, url.as_str(), url).unwrap();
        assert_eq!(w.fx.git(&dir, &["status", "--porcelain"]), "");
    }
    assert!(!w.network());
}

/// git fetches the trees and the files of a commit by itself, also when
/// zan runs only `ls-tree` or `read-tree`.
#[test]
fn a_commit_with_no_files_gives_an_error_and_no_connection() {
    let w = World::new();
    let c2 = &w.fx.revs[2];
    for url in w.urls() {
        w.repos(false)
            .open(&url)
            .unwrap()
            .fetch(c2, &w.fx.remote())
            .unwrap();
        let repos = w.repos(true);
        let repo = repos.open(&url).unwrap();
        let files = NotInStore::Files(c2.to_string());
        let err = repo.read_file(c2, "lakefile.toml", &url).unwrap_err();
        assert_eq!(*missing(&err), files);
        let err = repo.exists(c2, "lakefile.toml", &url).unwrap_err();
        assert_eq!(*missing(&err), files);
        let err = repo.make_pack(c2, &url).unwrap_err();
        assert_eq!(*missing(&err), files);
        let dir = w.dir("pkgs/dep");
        let err = repo.checkout(c2, &dir, url.as_str(), &url).unwrap_err();
        assert_eq!(*missing(&err), files);
        assert!(!dir.exists());
    }
    assert!(!w.network());
}

/// Saved refs with no `HEAD` do not tell the default branch. Offline, zan
/// says so and does not guess it.
#[test]
fn saved_refs_with_no_head_give_no_default_branch() {
    let w = World::new();
    let file = w.fx.remote();
    for url in w.urls() {
        let online = w.repos(false);
        let repo = online.open(&url).unwrap();
        let refs = repo.ls_remote_no_head(&file).unwrap();
        assert!(refs.head_unknown);
        assert_eq!(refs.head, None);
        assert!(refs.refs.iter().all(|r| r.name != "HEAD"));

        let repos = w.repos(true);
        let repo = repos.open(&url).unwrap();
        let err = repo.ls_remote(&url).unwrap_err();
        assert_eq!(*missing(&err), NotInStore::Head);
        assert_eq!(
            err.to_string(),
            format!(
                "zan does not know the default branch of {url}: it saved only the branches \
                 and tags, and offline mode is on"
            )
        );
        let err = repos.peek(&url).unwrap().ls_remote().unwrap_err();
        assert_eq!(*missing(&err), NotInStore::Head);
        let mut saved = repo.ls_remote_no_head(&url).unwrap();
        assert!(saved.saved.take().is_some());
        assert_eq!(saved, refs);

        // An answer with `HEAD` takes the place of the saved refs.
        let with_head = online.open(&url).unwrap().ls_remote(&file).unwrap();
        assert!(!with_head.head_unknown);
        let mut saved = repo.ls_remote(&url).unwrap();
        assert!(saved.saved.take().is_some());
        assert_eq!(saved, with_head);
    }
    assert!(!w.network());
}

/// A remote on the disk needs no network. A rule of the user that turns its
/// URL into an https URL does not work.
#[test]
fn a_remote_on_the_disk_works() {
    let w = World::new();
    let c2 = &w.fx.revs[2];
    let repos = w.repos(true);
    let file = w.fx.remote();
    let repo = repos.open(&file).unwrap();
    assert_eq!(repo.ls_remote(&file).unwrap().saved, None);
    repo.checkout(c2, &w.dir("dep"), &w.fx.url, &file).unwrap();
    // zan does not save the refs of a remote on the disk.
    assert!(!w.store.root().join("index-v1/refs").exists());

    let https = format!("https://{}/dep", w.addr);
    w.fx.add_config(&format!("[url \"{https}\"]\n\tinsteadOf = {}\n", w.fx.url));
    let err = repo.ls_remote(&file).unwrap_err();
    assert!(format!("{err:?}").contains("not allowed"), "{err:?}");
    assert!(!repo.fetch(c2, &file).unwrap());
    assert!(!w.network());
}

/// The smudge filter of Git LFS downloads files. Offline, it does not
/// start, and zan does not write the pointer file as if it were the file.
#[test]
fn the_filter_of_git_lfs_does_not_start() {
    let w = World::new();
    let up = w.dir("up");
    fs::write(up.join(".gitattributes"), "*.bin filter=lfs -text\n").unwrap();
    fs::write(up.join("data.bin"), "version https://git-lfs\n").unwrap();
    let rev = w.fx.add_commit(&["add", "-A"]);
    let mark = w.dir("lfs-ran").to_string_lossy().replace('\\', "/");
    w.fx.add_config(&format!(
        "[filter \"lfs\"]\n\tsmudge = \"echo x >> '{mark}'; cat\"\n\trequired = true\n"
    ));
    let url = &w.urls()[0];
    let online = w.repos(false);
    let repo = online.open(url).unwrap();
    let file = w.fx.remote();
    repo.checkout(&rev, &w.dir("online"), url.as_str(), &file)
        .unwrap();
    assert!(w.dir("lfs-ran").exists());
    fs::remove_file(w.dir("lfs-ran")).unwrap();
    let repos = w.repos(true);
    let repo = repos.open(url).unwrap();
    let err = repo
        .checkout(&rev, &w.dir("offline"), url.as_str(), url)
        .unwrap_err();
    assert_eq!(*missing(&err), NotInStore::Lfs(rev.to_string()));
    assert!(!w.dir("lfs-ran").exists());
    // The pack of the revision is good, so it stays.
    assert!(
        !names_with_prefix(&repo.path().join(PACKS), rev.as_str()).is_empty(),
        "zan removed the pack"
    );
}
