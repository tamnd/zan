//! Each result of `GitStore::verify`, and what git does in that state.

mod common;

use std::fs;

use common::Fixture;
use zan_git::{GitStore, Verdict};

#[test]
fn verify_finds_each_state_of_a_package() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let [c1, c2] = [&fx.revs[1], &fx.revs[2]];
    let pkg = fx.path("pkgs/dep");

    assert_eq!(repos.verify(&pkg, c2, &fx.url).unwrap(), Verdict::NoGit);
    fs::create_dir_all(&pkg).unwrap();
    assert_eq!(repos.verify(&pkg, c2, &fx.url).unwrap(), Verdict::NoGit);
    fs::remove_dir(&pkg).unwrap();

    fx.checkout(&repos, c2, &pkg);
    assert_eq!(repos.verify(&pkg, c2, &fx.url).unwrap(), Verdict::Ok);

    fx.git(&pkg, &["checkout", "-q", c1.as_str()]);
    assert_eq!(
        repos.verify(&pkg, c2, &fx.url).unwrap(),
        Verdict::HeadMoved {
            head: c1.to_string()
        }
    );
    fx.git(&pkg, &["checkout", "-q", c2.as_str()]);

    let other = "https://example.invalid/dep";
    fx.git(&pkg, &["remote", "set-url", "origin", other]);
    assert_eq!(
        repos.verify(&pkg, c2, &fx.url).unwrap(),
        Verdict::UrlChanged {
            url: other.to_owned()
        }
    );
    fx.git(&pkg, &["remote", "set-url", "origin", &fx.url]);
    assert_eq!(repos.verify(&pkg, c2, &fx.url).unwrap(), Verdict::Ok);

    let clone = fx.path("clone");
    fx.lake_clone(c2, &clone);
    assert_eq!(repos.verify(&clone, c2, &fx.url).unwrap(), Verdict::NotZan);
}

/// A second store sees the checkout of the first one as moved, and
/// `relink` points the checkout at the second store.
#[test]
fn relink_repairs_a_moved_store() {
    let fx = Fixture::new();
    let first = fx.store("first");
    let repos = GitStore::new(&first, fx.zan_git());
    let c2 = &fx.revs[2];
    let pkg = fx.path("pkgs/dep");
    fx.checkout(&repos, c2, &pkg);

    let second = fx.store("second");
    let moved = GitStore::new(&second, fx.zan_git());
    let Verdict::StoreMoved { alternates } = moved.verify(&pkg, c2, &fx.url).unwrap() else {
        panic!("not StoreMoved");
    };
    assert!(
        alternates.starts_with(first.root()),
        "{}",
        alternates.display()
    );

    let remote = fx.remote();
    let repo = moved.open(&remote).unwrap();
    repo.fetch(c2, &remote).unwrap();
    assert!(repo.relink(&pkg).unwrap());
    assert!(!repo.relink(&pkg).unwrap());
    assert_eq!(moved.verify(&pkg, c2, &fx.url).unwrap(), Verdict::Ok);
    fs::remove_dir_all(first.root()).unwrap();
    assert_eq!(fx.git(&pkg, &["status", "--porcelain"]), "");

    // A Lake clone is not a zan checkout, and relink leaves it alone.
    let clone = fx.path("clone");
    fx.lake_clone(c2, &clone);
    assert!(!repo.relink(&clone).unwrap());
}

/// The store repository is gone, for example after `zan cache clean`.
/// Online, git fetches the objects again. Offline, `git diff HEAD` fails,
/// and Lake then warns "repository '...' has local changes".
#[test]
fn a_missing_store_is_found() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let c2 = &fx.revs[2];
    let online = fx.path("online/dep");
    let offline = fx.path("offline/dep");
    fx.checkout(&repos, c2, &online);
    fx.checkout(&repos, c2, &offline);
    let repo_dir = repos.open(&fx.remote()).unwrap().path().to_path_buf();
    fs::remove_dir_all(&repo_dir).unwrap();
    for pkg in [&online, &offline] {
        let Verdict::StoreMissing { alternates } = repos.verify(pkg, c2, &fx.url).unwrap() else {
            panic!("not StoreMissing");
        };
        assert!(alternates.ends_with("objects"), "{}", alternates.display());
    }

    // With the upstream, git gets the objects again from it.
    fx.git(&online, &["diff", "--exit-code", "HEAD"]);
    assert_eq!(fx.git(&online, &["status", "--porcelain"]), "");

    // Without the upstream, git cannot read HEAD.
    fs::rename(&fx.bare, fx.path("up.git.away")).unwrap();
    // git 2.43 says "bad object". git 2.20 tries the upstream and says
    // that it is not a repository.
    let out = fx.git_output(&offline, &["diff", "--exit-code", "HEAD"]);
    assert!(!out.status.success());
    assert_ne!(out.stderr, b"");
    // The checks of Lake read only files, and they still pass.
    assert_eq!(fx.git(&offline, &["rev-parse", "HEAD"]).trim(), c2.as_str());
}
