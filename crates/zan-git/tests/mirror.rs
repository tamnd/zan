//! Mirrors: git asks another remote, and nothing on the disk shows it.

mod common;

use std::fs;
use std::io::ErrorKind;
use std::net::TcpListener;

use common::Fixture;
use zan_errors::Code;
use zan_git::{Error, Git, GitStore, Origin, RemoteUrl};

/// The git of the test, with `https://up.invalid/a` on `mirror`.
fn git(fx: &Fixture, mirror: &str) -> Git {
    let mirror = mirror.to_owned();
    fx.zan_git().mirrors(move |url| {
        assert!(!url.contains("secret"), "{url}");
        Ok((url == "https://up.invalid/a").then(|| mirror.clone()))
    })
}

fn remote(url: &str) -> RemoteUrl {
    RemoteUrl::parse(url, Origin::User).unwrap()
}

#[test]
fn git_asks_the_mirror_and_the_checkout_has_the_upstream_url() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, git(&fx, &fx.url));
    let url = remote("https://me:secret@up.invalid/a");
    let repo = repos.open(&url).unwrap();
    let c2 = &fx.revs[2];

    assert!(repo.ls_remote(&url).unwrap().refs.len() > 2);
    assert!(repo.fetch(c2, &url).unwrap());
    assert!(repo.read_file(c2, "lakefile.toml", &url).unwrap().is_some());
    let dir = fx.path("dep");
    repo.checkout(c2, &dir, "https://up.invalid/a", &url)
        .unwrap();
    assert_eq!(
        fx.git(&dir, &["config", "remote.origin.url"]).trim(),
        "https://up.invalid/a"
    );
    assert_eq!(fx.git(&dir, &["status", "--porcelain"]), "");

    // Neither the clone nor the store has the URL of the mirror.
    let config = fs::read_to_string(repo.path().join("config")).unwrap();
    assert!(!config.contains(&fx.url), "{config}");
    let config = fs::read_to_string(dir.join(".git/config")).unwrap();
    assert!(!config.contains(&fx.url), "{config}");
    let refs = repos.peek(&url).unwrap().ls_remote().unwrap();
    assert!(refs.refs.len() > 2);
}

#[test]
fn an_error_names_the_mirror_and_git_does_not_ask_the_upstream() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let missing = format!("{}-missing", fx.url);
    let repos = GitStore::new(&store, git(&fx, &missing));
    let url = remote("https://up.invalid/a");
    let e = repos.open(&url).unwrap().ls_remote(&url).unwrap_err();
    let Error::Git {
        url: Some(asked), ..
    } = &e
    else {
        panic!("{e:?}");
    };
    assert!(asked.contains("up.git-missing"), "{e:?}");
    assert!(!format!("{e:?}").contains("up.invalid"), "{e:?}");
}

/// The mirrors cannot read the URL, so one of them can be for its server.
#[test]
fn git_does_not_ask_a_remote_that_the_mirrors_cannot_read() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = remote(&format!(
        "http://me:secret@{}/a",
        listener.local_addr().unwrap()
    ));
    let git = fx.zan_git().mirrors(|_| Err("bad port".to_owned()));
    let repos = GitStore::new(&store, git);
    let repo = repos.open(&url).unwrap();
    let c2 = &fx.revs[2];
    let mut peek = repos.peek(&url).unwrap();
    for error in [
        repo.ls_remote(&url).unwrap_err(),
        repo.ls_remote_all(&url).unwrap_err(),
        repo.fetch(c2, &url).unwrap_err(),
        peek.ls_remote().unwrap_err(),
        peek.read_file(c2, "lakefile.toml").unwrap_err(),
    ] {
        assert!(matches!(error, Error::BadUrl { .. }), "{error:?}");
        assert_eq!(error.code(), Code::SettingInvalid);
        let text = error.to_string();
        assert!(text.contains("if a mirror covers it (bad port)"), "{text}");
        assert!(!text.contains("secret"), "{text}");
    }
    let asked = listener.accept().map(drop).unwrap_err();
    assert_eq!(asked.kind(), ErrorKind::WouldBlock);

    // A remote on the disk needs no mirror, and then the commit is here.
    let disk = fx.remote();
    let repo = repos.open(&disk).unwrap();
    assert!(repo.fetch(c2, &disk).unwrap());
    assert!(!repo.fetch(c2, &url).unwrap());
}

#[test]
fn offline_uses_the_saved_refs_of_the_mirror_only() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let url = remote("https://up.invalid/a");
    // Something saved the refs of the upstream remote.
    let direct = GitStore::new(&store, fx.zan_git());
    direct.open(&url).unwrap().ls_remote(&fx.remote()).unwrap();
    let offline = |git: Git| {
        GitStore::new(&store, git.offline(true))
            .open(&url)
            .unwrap()
            .ls_remote(&url)
    };
    assert!(offline(fx.zan_git()).unwrap().saved.is_some());
    let e = offline(git(&fx, "https://me:secret@mirror.invalid/a")).unwrap_err();
    assert_eq!(e.code(), Code::OfflineMissing);
    let text = e.to_string();
    assert!(text.contains("https://mirror.invalid/a"), "{text}");
}
