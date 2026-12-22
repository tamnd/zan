//! Protocols, URLs, secrets and the git program.

mod common;

use std::fs;

use common::{Fixture, all_bytes, contains, names_with_prefix};
use zan_errors::Code;
use zan_git::{BUCKET, Error, Git, GitStore, Origin, RemoteUrl};

/// The user's `insteadOf` turns an https URL into a `file://` URL. zan
/// keeps the rule for https: git refuses the file protocol, for the fetch
/// and for the fetch that `read-tree` starts by itself.
#[test]
fn insteadof_cannot_turn_on_another_protocol() {
    let fx = Fixture::new();
    let https = "https://example.invalid/dep";
    fx.add_config(&format!("[url \"{}\"]\n\tinsteadOf = {https}\n", fx.url));
    // git itself follows the rule of the user.
    let probe = fx.git_output(fx.root.path(), &["ls-remote", https]);
    assert!(
        probe.status.success(),
        "{}",
        String::from_utf8_lossy(&probe.stderr)
    );

    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let remote = RemoteUrl::parse(https, Origin::Dependency).unwrap();
    let repo = repos.open(&remote).unwrap();
    let c2 = &fx.revs[2];
    let err = repo.fetch(c2, &remote).unwrap_err();
    assert_eq!(err.code(), Code::SettingInvalid, "{err:?}");
    assert!(!repo.has(c2));

    // The commit comes from a URL of the user. The trees and files come
    // from the lazy fetch of `read-tree`, through the https URL.
    let file = fx.remote();
    assert!(repo.fetch(c2, &file).unwrap());
    let dir = fx.path("pkgs/dep");
    let err = repo.checkout(c2, &dir, https, &remote).unwrap_err();
    let Error::Git { op, stderr, .. } = &err else {
        panic!("{err:?}");
    };
    assert_eq!(*op, "read-tree");
    assert!(stderr.contains("not allowed"), "{stderr}");
    assert!(!dir.exists());
    assert_eq!(
        names_with_prefix(&fx.path("pkgs"), ".dep.zan-"),
        Vec::<String>::new()
    );

    // With the file URL of the user the checkout works, and the package
    // keeps the URL of the manifest. `git remote get-url` applies the
    // `insteadOf` rule, so read the config value itself.
    repo.checkout(c2, &dir, https, &file).unwrap();
    assert_eq!(
        fx.git(&dir, &["config", "--get", "remote.origin.url"])
            .trim(),
        https
    );
    assert_eq!(fx.git(&dir, &["status", "--porcelain"]), "");
}

/// The protocol rule does not come from the user's config, which can
/// allow every protocol.
#[test]
fn the_user_config_cannot_allow_more() {
    let fx = Fixture::new();
    fx.add_config("[protocol]\n\tallow = always\n");
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let https = "https://example.invalid/dep";
    fx.add_config(&format!("[url \"{}\"]\n\tinsteadOf = {https}\n", fx.url));
    let remote = RemoteUrl::parse(https, Origin::User).unwrap();
    let err = repos
        .open(&remote)
        .unwrap()
        .fetch(&fx.revs[0], &remote)
        .unwrap_err();
    assert_eq!(err.code(), Code::SettingInvalid, "{err:?}");
}

#[test]
fn urls_with_the_same_normal_form_share_a_repository() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let c2 = &fx.revs[2];
    let first = fx.remote();
    assert!(repos.open(&first).unwrap().fetch(c2, &first).unwrap());
    let slash = RemoteUrl::parse(&format!("{}/", fx.url), Origin::User).unwrap();
    assert_eq!(slash.id(), first.id());
    let repo = repos.open(&slash).unwrap();
    assert!(!repo.fetch(c2, &slash).unwrap());
    repo.checkout(c2, &fx.path("dep"), &fx.url, &slash).unwrap();
    assert_eq!(names_with_prefix(&store.root().join(BUCKET), "").len(), 2);

    // A repository that holds another URL is an error, and zan does not
    // use it.
    let config = repo.path().join("config");
    let text = fs::read_to_string(&config).unwrap();
    let text = text.replace(first.normalized(), "https://example.invalid/other");
    fs::write(&config, text).unwrap();
    let err = repos.open(&first).unwrap_err();
    assert!(matches!(err, Error::UrlMismatch { .. }), "{err:?}");
    assert_eq!(err.code(), Code::Invariant);
    assert!(err.to_string().contains("https://example.invalid/other"));
}

/// A password in a URL is not in the store and not in a message.
#[test]
fn passwords_stay_out_of_the_store_and_the_messages() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let url = "https://zanuser:hunter2secret@127.0.0.1:1/dep.git";
    let remote = RemoteUrl::parse(url, Origin::Dependency).unwrap();
    assert_eq!(remote.normalized(), "https://127.0.0.1:1/dep");
    let repo = repos.open(&remote).unwrap();
    let err = repo.fetch(&fx.revs[0], &remote).unwrap_err();
    assert_eq!(err.code(), Code::HostUnreachable, "{err:?}");
    let text = format!(
        "{err} {err:?} {} {:?}",
        err.to_diagnostic(),
        err.to_diagnostic()
    );
    assert!(!text.contains("hunter2secret"), "{text}");
    assert!(!format!("{remote} {remote:?}").contains("hunter2secret"));
    for (path, bytes) in all_bytes(&store.root().join(BUCKET)) {
        assert!(!contains(&bytes, b"hunter2secret"), "{}", path.display());
        assert!(!contains(&bytes, b"zanuser"), "{}", path.display());
    }
}

#[test]
fn dependencies_cannot_use_plain_protocols() {
    for url in [
        "http://example.com/a",
        "git://example.com/a",
        "file:///tmp/a",
        "/tmp/a",
    ] {
        let err = RemoteUrl::parse(url, Origin::Dependency).unwrap_err();
        assert!(
            matches!(err, Error::ProtocolRefused { .. }),
            "{url}: {err:?}"
        );
        assert_eq!(err.code(), Code::SettingInvalid);
        let user = RemoteUrl::parse(url, Origin::User).unwrap();
        let warns = url.starts_with("http:") || url.starts_with("git:");
        assert_eq!(user.warning().is_some(), warns, "{url}");
    }
}

#[test]
fn a_missing_git_is_a_clear_error() {
    let fx = Fixture::new();
    let err = Git::find(fx.path("no-such-git")).unwrap_err();
    assert!(matches!(err, Error::GitMissing { .. }), "{err:?}");
    assert_eq!(err.code(), Code::GitMissing);
    assert!(
        err.to_diagnostic()
            .hints()
            .iter()
            .any(|h| h.contains("Install git"))
    );
}

#[cfg(unix)]
#[test]
fn an_old_git_is_a_clear_error() {
    use std::os::unix::fs::PermissionsExt;
    let fx = Fixture::new();
    // A shell writes each script, not this process. Other tests start
    // programs from their threads, and a child that this process forks
    // holds its open files until it runs its program. If one of them held
    // the script open for writing, the run of the script failed with
    // "Text file busy" (ETXTBSY).
    let fake = |name: &str, output: &str| {
        let path = fx.path(name);
        let status = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                "printf '#!/bin/sh\\necho %s\\n' \"$2\" > \"$1\"",
                "sh",
            ])
            .arg(&path)
            .arg(format!("'{output}'"))
            .status()
            .unwrap();
        assert!(status.success());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    };
    let err = Git::find(fake("old-git", "git version 2.17.1")).unwrap_err();
    assert!(matches!(err, Error::GitTooOld { .. }), "{err:?}");
    assert_eq!(err.code(), Code::GitMissing);
    let text = err.to_string();
    assert!(text.contains("2.17.1") && text.contains(&zan_git::MIN_VERSION.to_string()));
    let err = Git::find(fake("not-git", "hello")).unwrap_err();
    assert!(matches!(err, Error::GitVersion { .. }), "{err:?}");
    let git = Git::find(fake("new-git", "git version 2.47.1.windows.2")).unwrap();
    assert_eq!(git.version().to_string(), "2.47.1");
}

#[test]
fn the_real_git_is_new_enough() {
    let fx = Fixture::new();
    assert!(fx.zan_git().version() >= zan_git::MIN_VERSION);
}
