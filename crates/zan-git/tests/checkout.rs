//! Package checkouts against a local upstream repository.

mod common;

use std::fs;
use std::path::Path;

use common::{Fixture, files, names_with_prefix};
use zan_git::{BUCKET, Error, GitStore, GitVersion, Verdict};

/// The checks that a user or Lake runs in a package.
fn assert_like_a_clone(fx: &Fixture, pkg: &Path, clone: &Path) {
    assert_eq!(files(pkg), files(clone));
    assert_eq!(fx.git(pkg, &["status", "--porcelain"]), "");
    fx.git(pkg, &["diff", "--exit-code", "HEAD"]);
    assert_eq!(
        fx.git(pkg, &["rev-parse", "HEAD"]),
        fx.git(clone, &["rev-parse", "HEAD"])
    );
    assert_eq!(fx.git(pkg, &["remote", "get-url", "origin"]).trim(), fx.url);
    let log = ["log", "-p", "-3", "--format=%H %s"];
    assert_eq!(fx.git(pkg, &log), fx.git(clone, &log));
    fx.git(pkg, &["fsck", "--no-progress"]);
}

#[test]
fn a_checkout_matches_a_clone() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let [c0, c1, c2] = [&fx.revs[0], &fx.revs[1], &fx.revs[2]];
    let pkg = fx.path("project/.lake/packages/dep");
    fx.checkout(&repos, c2, &pkg);
    let clone = fx.path("clone");
    fx.lake_clone(c2, &clone);
    assert_like_a_clone(&fx, &pkg, &clone);

    // The store has one repository, with the URL, and the package uses
    // its objects.
    let repo = repos.open(&fx.remote()).unwrap();
    assert_eq!(
        repo.path(),
        store.root().join(BUCKET).join(repo.id().as_str())
    );
    let config = fs::read_to_string(repo.path().join("config")).unwrap();
    assert!(config.contains(&format!("url = \"{}\"", fx.remote().normalized())));
    assert!(!config.contains("[remote \"origin\"]\n\turl"), "{config}");
    let alternates = fs::read_to_string(pkg.join(".git/objects/info/alternates")).unwrap();
    assert_eq!(
        fs::canonicalize(alternates.trim()).unwrap(),
        fs::canonicalize(repo.objects()).unwrap()
    );
    assert!(repo.has(c2));
    assert!(!repo.has(c1));
    assert_eq!(repos.verify(&pkg, c2, &fx.url).unwrap(), Verdict::Ok);

    // Another commit, as `git checkout` in the package. git fetches what
    // the store does not have.
    fx.git(&pkg, &["checkout", "-q", c0.as_str()]);
    fx.git(&clone, &["checkout", "-q", c0.as_str()]);
    assert_like_a_clone(&fx, &pkg, &clone);
    fx.git(&pkg, &["checkout", "-q", c2.as_str()]);
    fx.git(&clone, &["checkout", "-q", c2.as_str()]);
    assert_like_a_clone(&fx, &pkg, &clone);
    fx.git(repo.path(), &["fsck", "--no-progress"]);
}

#[test]
fn autocrlf_gives_the_same_files_as_a_clone() {
    let fx = Fixture::new();
    fx.add_config("[core]\n\tautocrlf = true\n");
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let c2 = &fx.revs[2];
    let pkg = fx.path("pkg");
    fx.checkout(&repos, c2, &pkg);
    let clone = fx.path("clone");
    fx.lake_clone(c2, &clone);
    assert_eq!(files(&pkg), files(&clone));
    let text = fs::read(pkg.join("text.txt")).unwrap();
    assert_eq!(text, b"a\r\nb\r\n");
    assert_eq!(
        fx.git(&pkg, &["status", "--porcelain"]),
        fx.git(&clone, &["status", "--porcelain"])
    );
}

#[test]
fn a_second_checkout_needs_no_upstream() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let remote = fx.remote();
    let [c0, _, c2] = [&fx.revs[0], &fx.revs[1], &fx.revs[2]];
    fx.checkout(&repos, c2, &fx.path("a/dep"));
    fs::rename(&fx.bare, fx.path("up.git.away")).unwrap();

    let repo = repos.open(&remote).unwrap();
    assert!(!repo.fetch(c2, &remote).unwrap());
    fx.checkout(&repos, c2, &fx.path("b/dep"));
    assert_eq!(files(&fx.path("a/dep")), files(&fx.path("b/dep")));
    assert_eq!(fx.git(&fx.path("b/dep"), &["status", "--porcelain"]), "");

    // The store has the commit c0 but not its files, and the upstream is
    // gone.
    let dir = fx.path("c/dep");
    let err = repo.checkout(c0, &dir, &fx.url, &remote).unwrap_err();
    assert!(
        matches!(
            err,
            Error::Git {
                op: "read-tree",
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(err.code(), zan_errors::Code::GitNotFound);
    assert!(!dir.exists());
    assert_eq!(
        names_with_prefix(&fx.path("c"), ".dep.zan-"),
        Vec::<String>::new()
    );

    // A checkout into a directory that exists is an error.
    let err = repo
        .checkout(c2, &fx.path("a/dep"), &fx.url, &remote)
        .unwrap_err();
    assert!(matches!(err, Error::Exists { .. }), "{err:?}");
}

#[test]
fn reads_a_file_at_a_commit() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let remote = fx.remote();
    let repo = repos.open(&remote).unwrap();
    let [c0, c1, c2] = [&fx.revs[0], &fx.revs[1], &fx.revs[2]];
    assert_eq!(
        repo.read_file(c0, "Dep.lean", &remote).unwrap().unwrap(),
        b"def dep : Nat := 1\n"
    );
    assert_eq!(
        repo.read_file(c2, "Dep/Extra.lean", &remote)
            .unwrap()
            .unwrap(),
        b"def extra : Nat := 4\n"
    );
    assert_eq!(
        repo.read_file(c2, "notes/\u{fc}n\u{ef}.txt", &remote)
            .unwrap()
            .unwrap(),
        "\u{fc}\n".as_bytes()
    );
    assert_eq!(repo.read_file(c1, "missing.txt", &remote).unwrap(), None);
    assert_eq!(repo.read_file(c0, "Dep/Extra.lean", &remote).unwrap(), None);
    // git reads a path as a pattern or a prefix, and zan does not.
    for absent in [
        "Dep/*",
        "Dep.lea",
        "D",
        "lakefile",
        "dep.lean",
        "notes/*.txt",
    ] {
        assert_eq!(
            repo.read_file(c2, absent, &remote).unwrap(),
            None,
            "{absent}"
        );
    }
    for bad in ["", "/etc/passwd", "../x", "a//b", "a/../b", "a\nb"] {
        let err = repo.read_file(c0, bad, &remote).unwrap_err();
        assert!(matches!(err, Error::BadPath { .. }), "{bad:?}: {err:?}");
    }
}

/// A directory, a symbolic link or a submodule is not a file.
#[test]
fn reading_a_path_that_is_not_a_file_is_an_error() {
    let fx = Fixture::new();
    let gitlink = format!("160000,{},sub", fx.revs[0]);
    let c3 = fx.add_commit(&["update-index", "--add", "--cacheinfo", &gitlink]);
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let remote = fx.remote();
    let repo = repos.open(&remote).unwrap();
    for (path, kind) in [
        ("Dep", "directory"),
        ("link", "symbolic link"),
        ("sub", "submodule"),
    ] {
        let err = repo.read_file(&c3, path, &remote).unwrap_err();
        let Error::NotAFile { kind: found, .. } = &err else {
            panic!("{path}: {err:?}");
        };
        assert_eq!(*found, kind);
        assert_eq!(err.code(), zan_errors::Code::GitNotFound);
    }
}

/// The store has the commit but not its trees, and the upstream is gone.
/// Then zan cannot tell whether the file exists, and this is an error.
#[test]
fn a_failed_fetch_of_a_tree_is_not_a_missing_file() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let remote = fx.remote();
    let repo = repos.open(&remote).unwrap();
    let c2 = &fx.revs[2];
    assert!(repo.fetch(c2, &remote).unwrap());
    fs::rename(&fx.bare, fx.path("up.git.away")).unwrap();
    for path in ["lakefile.toml", "missing.txt", "Dep/Extra.lean"] {
        let err = repo.read_file(c2, path, &remote).unwrap_err();
        assert!(matches!(err, Error::Git { op: "ls-tree", .. }), "{err:?}");
    }
    // With the upstream back, the same calls work.
    fs::rename(fx.path("up.git.away"), &fx.bare).unwrap();
    assert!(
        repo.read_file(c2, "lakefile.toml", &remote)
            .unwrap()
            .is_some()
    );
    assert_eq!(repo.read_file(c2, "missing.txt", &remote).unwrap(), None);
}

/// A power loss can leave the ref of a commit empty. zan does not take
/// it as a ref, and the next fetch writes it again.
#[test]
fn an_empty_ref_is_fetched_again() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let remote = fx.remote();
    let repo = repos.open(&remote).unwrap();
    let [c1, c2] = [&fx.revs[1], &fx.revs[2]];
    assert!(repo.fetch(c2, &remote).unwrap());
    let ref_file = repo.path().join(format!("refs/zan/{c2}"));
    for broken in [String::new(), format!("{c1}\n"), "0123".to_owned()] {
        fs::write(&ref_file, &broken).unwrap();
        assert!(!repo.has(c2));
        assert!(repo.fetch(c2, &remote).unwrap(), "{broken:?}");
        assert!(repo.has(c2));
        assert_eq!(fs::read_to_string(&ref_file).unwrap().trim(), c2.as_str());
    }
    fs::write(&ref_file, "").unwrap();
    let dir = fx.path("p/dep");
    repo.checkout(c2, &dir, &fx.url, &remote).unwrap();
    fx.git(&dir, &["fsck", "--no-progress"]);
}

/// With `safe.bareRepository=explicit` (git 2.38 and newer), git refuses
/// a bare repository that it finds by itself. zan names it each time.
#[test]
fn safe_bare_repository_explicit_works() {
    let fx = Fixture::new();
    let git = fx.zan_git();
    if git.version()
        < (GitVersion {
            major: 2,
            minor: 38,
            patch: 0,
        })
    {
        return;
    }
    fx.add_config("[safe]\n\tbareRepository = explicit\n");
    let store = fx.store("store");
    let repos = GitStore::new(&store, git);
    let remote = fx.remote();
    let repo = repos.open(&remote).unwrap();
    let [c0, c2] = [&fx.revs[0], &fx.revs[2]];
    assert!(repo.fetch(c0, &remote).unwrap());
    assert!(
        repo.read_file(c2, "lakefile.toml", &remote)
            .unwrap()
            .is_some()
    );
    let dir = fx.path("p/dep");
    repo.checkout(c2, &dir, &fx.url, &remote).unwrap();
    assert_eq!(fx.git(&dir, &["status", "--porcelain"]), "");
}

#[test]
fn eight_threads_check_out_at_once() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    std::thread::scope(|scope| {
        for i in 0..8 {
            let (fx, repos) = (&fx, &repos);
            scope.spawn(move || {
                let rev = &fx.revs[1 + i % 2];
                fx.checkout(repos, rev, &fx.path(&format!("p{i}/dep")));
            });
        }
    });
    let clone = fx.path("clone");
    for (i, rev) in [&fx.revs[1], &fx.revs[2]].into_iter().enumerate() {
        fx.lake_clone(rev, &clone);
        for j in (i..8).step_by(2) {
            assert_like_a_clone(&fx, &fx.path(&format!("p{j}/dep")), &clone);
        }
        fs::remove_dir_all(&clone).unwrap();
    }
    let repos_dir = store.root().join(BUCKET);
    let names = names_with_prefix(&repos_dir, "");
    assert_eq!(names.len(), 2, "{names:?}");
}

#[test]
fn what_a_stopped_run_left_is_removed() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let remote = fx.remote();
    let repo = repos.open(&remote).unwrap();
    let [c1, c2] = [&fx.revs[1], &fx.revs[2]];
    repo.fetch(c2, &remote).unwrap();
    let path = repo.path();
    let leftovers = [
        path.join("packed-refs.lock"),
        path.join(format!("refs/zan/{c1}.lock")),
        path.join("objects/pack/tmp_pack_x1"),
        path.join("objects/pack/.tmp-1-pack-x.idx"),
    ];
    for file in &leftovers {
        fs::write(file, b"x").unwrap();
    }
    let dirs = [
        path.join("objects/incoming-x1"),
        store.tmp().join(format!("git-{}-1-2-3", repo.id())),
        fx.path("pkgs/.dep.zan-1-2-3"),
    ];
    for dir in &dirs {
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/f"), b"x").unwrap();
    }
    let other = store.tmp().join("git-0000000000000000-1-2-3");
    fs::create_dir_all(&other).unwrap();

    let pkg = fx.path("pkgs/dep");
    repo.checkout(c1, &pkg, &fx.url, &remote).unwrap();
    for left in leftovers.iter().chain(&dirs) {
        assert!(!left.exists(), "{} is still there", left.display());
    }
    assert!(other.exists(), "the staging of another repository stays");
    assert_eq!(fx.git(&pkg, &["status", "--porcelain"]), "");
    fx.git(path, &["fsck", "--no-progress"]);
}

#[test]
fn a_store_repository_that_is_not_a_repository_is_an_error() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let remote = fx.remote();
    let path = store.root().join(BUCKET).join(remote.id().as_str());
    fs::create_dir_all(&path).unwrap();
    let err = repos.open(&remote).unwrap_err();
    assert!(matches!(err, Error::UrlMismatch { .. }), "{err:?}");
    assert_eq!(err.code(), zan_errors::Code::Invariant);
}

/// Starts checkouts in a child process and kills it at different times.
/// Then a checkout works and the store passes `git fsck`.
#[cfg(unix)]
#[test]
fn a_killed_checkout_leaves_a_store_that_works() {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    let fx = Fixture::new();
    let store = fx.store("store");
    let exe = std::env::current_exe().unwrap();
    for (round, ms) in [20_u64, 60, 120, 250, 500].into_iter().enumerate() {
        let mut child = Command::new(&exe)
            .args([
                "--exact",
                "kill_helper",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("ZAN_TEST_KILL_ROOT", fx.root.path())
            .env("ZAN_TEST_KILL_ROUND", round.to_string())
            .env(
                "ZAN_TEST_KILL_REVS",
                fx.revs
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(","),
            )
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(ms));
        let group = format!("-{}", child.id());
        let _ = Command::new("kill").args(["-KILL", "--", &group]).status();
        let _ = child.wait();
    }
    let repos = GitStore::new(&store, fx.zan_git());
    let remote = fx.remote();
    let repo = repos.open(&remote).unwrap();
    let pkg = fx.path("last/dep");
    for rev in &fx.revs {
        let _ = fs::remove_dir_all(&pkg);
        repo.checkout(rev, &pkg, &fx.url, &remote).unwrap();
        let clone = fx.path("clone");
        let _ = fs::remove_dir_all(&clone);
        fx.lake_clone(rev, &clone);
        assert_like_a_clone(&fx, &pkg, &clone);
    }
    fx.git(repo.path(), &["fsck", "--no-progress"]);
}

/// The child of [`a_killed_checkout_leaves_a_store_that_works`]. It
/// removes the store repository and checks out again, until it is killed.
/// So the kill can stop a fetch, a lazy fetch or a `read-tree`.
#[cfg(unix)]
#[test]
#[ignore = "a helper process of a_killed_checkout_leaves_a_store_that_works"]
fn kill_helper() {
    let Some(root) = std::env::var_os("ZAN_TEST_KILL_ROOT") else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    let round = std::env::var("ZAN_TEST_KILL_ROUND").unwrap();
    let revs: Vec<zan_git::Rev> = std::env::var("ZAN_TEST_KILL_REVS")
        .unwrap()
        .split(',')
        .map(|r| r.parse().unwrap())
        .collect();
    let home = root.join("home");
    let env = vec![
        ("HOME".into(), home.clone().into_os_string()),
        (
            "GIT_CONFIG_GLOBAL".into(),
            home.join(".gitconfig").into_os_string(),
        ),
        ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
    ];
    let git = zan_git::Git::find_with_env(common::program(), env).unwrap();
    let store = zan_store::Store::open(root.join("store")).unwrap();
    let repos = GitStore::new(&store, git);
    let url = common::file_url(&root.join("up.git"));
    let remote = zan_git::RemoteUrl::parse(&url, zan_git::Origin::User).unwrap();
    let repo = repos.open(&remote).unwrap();
    let mut i = 0;
    loop {
        // As `zan cache clean`: move the repository away, then remove it.
        let old = root.join(format!("old-{round}-{i}"));
        if fs::rename(repo.path(), &old).is_ok() {
            fs::remove_dir_all(&old).unwrap();
        }
        let dir = root.join(format!("kill-{round}-{i}/dep"));
        repo.checkout(&revs[i % 3], &dir, &url, &remote).unwrap();
        i += 1;
    }
}
