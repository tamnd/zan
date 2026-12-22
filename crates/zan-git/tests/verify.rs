//! Each result of `zan_git::verify`, and what git does in that state.

mod common;

use std::fs;

use common::Fixture;
use zan_git::{GitStore, Verdict, verify};

#[test]
fn verify_finds_each_state_of_a_package() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let [c1, c2] = [&fx.revs[1], &fx.revs[2]];
    let pkg = fx.path("pkgs/dep");

    assert_eq!(verify(&pkg, c2, &fx.url).unwrap(), Verdict::NoGit);
    fs::create_dir_all(&pkg).unwrap();
    assert_eq!(verify(&pkg, c2, &fx.url).unwrap(), Verdict::NoGit);
    fs::remove_dir(&pkg).unwrap();

    fx.checkout(&repos, c2, &pkg);
    assert_eq!(verify(&pkg, c2, &fx.url).unwrap(), Verdict::Ok);

    fx.git(&pkg, &["checkout", "-q", c1.as_str()]);
    assert_eq!(
        verify(&pkg, c2, &fx.url).unwrap(),
        Verdict::HeadMoved {
            head: c1.to_string()
        }
    );
    fx.git(&pkg, &["checkout", "-q", c2.as_str()]);

    let other = "https://example.invalid/dep";
    fx.git(&pkg, &["remote", "set-url", "origin", other]);
    assert_eq!(
        verify(&pkg, c2, &fx.url).unwrap(),
        Verdict::UrlChanged {
            url: other.to_owned()
        }
    );
    fx.git(&pkg, &["remote", "set-url", "origin", &fx.url]);
    assert_eq!(verify(&pkg, c2, &fx.url).unwrap(), Verdict::Ok);

    let clone = fx.path("clone");
    fx.lake_clone(c2, &clone);
    assert_eq!(verify(&clone, c2, &fx.url).unwrap(), Verdict::NotZan);
}

/// The store is gone, for example after `zan cache clean` or an uninstall
/// of zan, and the upstream cannot be reached. The package is still a
/// valid git repository for Lake.
#[test]
fn a_package_needs_no_store() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let c2 = &fx.revs[2];
    let pkg = fx.path("pkgs/dep");
    fx.checkout(&repos, c2, &pkg);
    zan_store::remove_tree(store.root()).unwrap();
    fx.go_offline();
    assert_eq!(verify(&pkg, c2, &fx.url).unwrap(), Verdict::Ok);
    // The checks of Lake: `HEAD`, the URL, and `git diff HEAD`.
    assert_eq!(fx.git(&pkg, &["rev-parse", "HEAD"]).trim(), c2.as_str());
    assert_eq!(
        fx.git(&pkg, &["remote", "get-url", "origin"]).trim(),
        fx.url
    );
    fx.git(&pkg, &["diff", "--exit-code", "HEAD"]);
    assert_eq!(fx.git(&pkg, &["status", "--porcelain"]), "");
    // The files of an older commit are not in the package, as in a clone
    // by Lake of Lean v4.35 and newer. With the upstream back, git gets
    // them.
    let c0 = fx.revs[0].as_str();
    assert!(
        !fx.git_output(&pkg, &["checkout", "-q", c0])
            .status
            .success()
    );
    fx.go_online();
    fx.git(&pkg, &["checkout", "-q", c0]);
    assert_eq!(fx.git(&pkg, &["status", "--porcelain"]), "");
}
