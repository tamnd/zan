//! Package checkouts against a local upstream repository.

mod common;

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use common::{Fixture, files, names_with_prefix};
use zan_fs::LinkMode;
use zan_git::{BUCKET, Error, GitStore, GitVersion, PACKS, Rev, Verdict};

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
    for describe in [&["describe"][..], &["describe", "--tags"]] {
        assert_eq!(fx.result(pkg, describe), fx.result(clone, describe));
    }
    assert_eq!(
        fx.git(pkg, &["tag", "--merged", "HEAD"]),
        fx.git(clone, &["tag", "--merged", "HEAD"])
    );
    fx.git(pkg, &["fsck", "--no-progress"]);
}

/// The checks that work offline, in a package with no store, as in a
/// partial clone by Lake: the files, `git status`, the log and the tags.
fn assert_works_alone(fx: &Fixture, pkg: &Path, rev: &Rev) {
    assert!(!pkg.join(".git/objects/info/alternates").exists());
    assert_eq!(fx.git(pkg, &["status", "--porcelain"]), "");
    fx.git(pkg, &["diff", "--exit-code", "HEAD"]);
    assert_eq!(fx.git(pkg, &["rev-parse", "HEAD"]).trim(), rev.as_str());
    let log = fx.git(pkg, &["log", "--format=%H"]);
    assert_eq!(log.lines().next(), Some(rev.as_str()));
    fx.git(pkg, &["fsck", "--no-progress"]);
    fx.git(pkg, &["fsck", "--no-progress", "--connectivity-only"]);
}

/// The pack of `rev` in the store.
fn store_pack(repos: &GitStore, fx: &Fixture, rev: &Rev) -> std::path::PathBuf {
    let repo = repos.open(&fx.remote()).unwrap();
    repo.path().join(PACKS).join(format!("{rev}.pack"))
}

/// The pack of a package. A package has one pack until git fetches more
/// objects into it, for example for `git log -p`.
fn package_pack(pkg: &Path) -> std::path::PathBuf {
    let dir = pkg.join(".git/objects/pack");
    let packs = names_with_prefix(&dir, "pack-");
    let packs: Vec<&String> = packs
        .iter()
        .filter(|n| Path::new(n).extension().is_some_and(|e| e == "pack"))
        .collect();
    assert_eq!(packs.len(), 1, "{packs:?}");
    dir.join(packs[0])
}

#[cfg(unix)]
fn inode(path: &Path) -> u64 {
    std::os::unix::fs::MetadataExt::ino(&fs::metadata(path).unwrap())
}

#[test]
fn a_checkout_matches_a_clone() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let [c0, c1, c2] = [&fx.revs[0], &fx.revs[1], &fx.revs[2]];
    let pkg = fx.path("project/.lake/packages/dep");
    fx.checkout(&repos, c2, &pkg);
    let pack = package_pack(&pkg);
    let clone = fx.path("clone");
    fx.lake_clone(c2, &clone);
    assert_like_a_clone(&fx, &pkg, &clone);

    // The store has one repository, with the URL, and the package has a
    // hard link to its pack of c2.
    let repo = repos.open(&fx.remote()).unwrap();
    assert_eq!(
        repo.path(),
        store.root().join(BUCKET).join(repo.id().as_str())
    );
    let config = fs::read_to_string(repo.path().join("config")).unwrap();
    assert!(config.contains(&format!("url = \"{}\"", fx.remote().normalized())));
    assert!(!config.contains("[remote \"origin\"]\n\turl"), "{config}");
    assert!(!pkg.join(".git/objects/info/alternates").exists());
    assert_eq!(
        fs::read(&pack).unwrap(),
        fs::read(store_pack(&repos, &fx, c2)).unwrap()
    );
    #[cfg(unix)]
    assert_eq!(inode(&pack), inode(&store_pack(&repos, &fx, c2)));
    assert!(fs::metadata(&pack).unwrap().permissions().readonly());
    assert!(pack.with_extension("promisor").exists());
    assert_eq!(
        fs::read_to_string(pkg.join(".git/info/exclude")).unwrap(),
        "/.lake/\n"
    );
    assert!(repo.has(c2));
    assert!(!repo.has(c1));
    assert_eq!(zan_git::verify(&pkg, c2, &fx.url).unwrap(), Verdict::Ok);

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

#[cfg(unix)]
#[test]
fn a_checkout_goes_on_when_an_old_one_stays() {
    use std::os::unix::fs::PermissionsExt;

    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let remote = fx.remote();
    let repo = repos.open(&remote).unwrap();
    let old = fx.path("pkgs/.dep.zan-1-2-3");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("f"), b"x").unwrap();
    fs::set_permissions(&old, fs::Permissions::from_mode(0o555)).unwrap();
    if fs::write(old.join("probe"), b"").is_ok() {
        // Root can write in each directory.
        return;
    }

    let pkg = fx.path("pkgs/dep");
    let left = repo.checkout(&fx.revs[1], &pkg, &fx.url, &remote).unwrap();
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].path, old);
    assert_eq!(fx.git(&pkg, &["status", "--porcelain"]), "");

    // The next checkout removes it.
    fs::set_permissions(&old, fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_dir_all(&pkg).unwrap();
    let left = repo.checkout(&fx.revs[1], &pkg, &fx.url, &remote).unwrap();
    assert!(left.is_empty(), "{left:?}");
    assert!(!old.exists());
}

/// A git that outlives its zan can make the directories of a removed
/// repository again, without `config`. A power loss can leave `config`
/// empty. zan makes such a repository again.
#[test]
fn a_damaged_store_repository_is_made_again() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let remote = fx.remote();
    let rev = &fx.revs[1];
    let path = store.root().join(BUCKET).join(remote.id().as_str());
    for (name, config) in [("missing", None), ("empty", Some(""))] {
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(path.join("objects/pack")).unwrap();
        fs::write(path.join("objects/pack/old"), b"x").unwrap();
        if let Some(text) = config {
            fs::write(path.join("config"), text).unwrap();
        }
        let repo = repos.open(&remote).unwrap();
        assert!(!repo.has(rev), "{name}");
        let pkg = fx.path(&format!("{name}/dep"));
        repo.checkout(rev, &pkg, &fx.url, &remote).unwrap();
        assert_eq!(fx.git(&pkg, &["status", "--porcelain"]), "", "{name}");
        assert!(!path.join("objects/pack/old").exists(), "{name}");
        fx.git(&path, &["fsck", "--no-progress"]);
    }
}

/// Starts checkouts in a child process and kills it at different times.
/// Then a checkout works and the store passes `git fsck`.
#[cfg(unix)]
#[test]
fn a_killed_checkout_leaves_a_store_that_works() {
    use std::process::Command;
    use std::time::Duration;

    let fx = Fixture::new();
    let store = fx.store("store");
    for (round, ms) in [20_u64, 60, 120, 250, 500].into_iter().enumerate() {
        let mut child = kill_helper_command(&fx, round).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(ms));
        let group = format!("-{}", child.id());
        let _ = Command::new("kill").args(["-KILL", "--", &group]).status();
        let _ = child.wait();
    }
    assert_store_works(&fx, &store);
}

/// git writes the refs of a fetch one after the other. Here zan and git
/// are killed after the commit is in the store and before its tags are.
/// The next checkout must get the tags.
#[cfg(unix)]
#[test]
fn a_fetch_killed_before_the_tags_gets_them_later() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::ExitStatusExt;

    let fx = Fixture::new();
    let store = fx.store("store");
    // A git whose fetch leaves out the tags and then kills zan.
    let git = fx.path("git");
    let script = format!(
        r#"#!/bin/sh
fetch=
for arg; do
    [ "$arg" = fetch ] && fetch=yes
done
[ "$fetch" ] || exec '{git}' "$@"
for arg; do
    shift
    case "$arg" in
        +refs/tags/*) ;;
        *) set -- "$@" "$arg" ;;
    esac
done
'{git}' "$@"
kill -KILL "$PPID"
"#,
        git = fx.program.display()
    );
    fs::write(&git, script).unwrap();
    fs::set_permissions(&git, fs::Permissions::from_mode(0o755)).unwrap();
    let status = kill_helper_command(&fx, 0)
        .env("ZAN_TEST_GIT", &git)
        .status()
        .unwrap();
    assert_eq!(status.signal(), Some(9), "{status}");
    let repos = GitStore::new(&store, fx.zan_git());
    let repo = repos.open(&fx.remote()).unwrap();
    assert!(repo.has_commit(&fx.revs[0]).unwrap());
    assert_store_works(&fx, &store);
}

/// Each commit can be checked out of `store`, and is as a clone.
#[cfg(unix)]
fn assert_store_works(fx: &Fixture, store: &zan_store::Store) {
    let repos = GitStore::new(store, fx.zan_git());
    let remote = fx.remote();
    let repo = repos.open(&remote).unwrap();
    let pkg = fx.path("last/dep");
    for rev in &fx.revs {
        let _ = fs::remove_dir_all(&pkg);
        repo.checkout(rev, &pkg, &fx.url, &remote).unwrap();
        let clone = fx.path("clone");
        let _ = fs::remove_dir_all(&clone);
        fx.lake_clone(rev, &clone);
        assert_like_a_clone(fx, &pkg, &clone);
    }
    fx.git(repo.path(), &["fsck", "--no-progress"]);
}

/// The command that runs [`kill_helper`] in its own process group.
#[cfg(unix)]
fn kill_helper_command(fx: &Fixture, round: usize) -> std::process::Command {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;

    let revs: Vec<String> = fx.revs.iter().map(ToString::to_string).collect();
    let mut helper = std::process::Command::new(std::env::current_exe().unwrap());
    helper
        .args([
            "--exact",
            "kill_helper",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("ZAN_TEST_KILL_ROOT", fx.root.path())
        .env("ZAN_TEST_KILL_ROUND", round.to_string())
        .env("ZAN_TEST_KILL_REVS", revs.join(","))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    helper
}

/// The child of [`a_killed_checkout_leaves_a_store_that_works`]. It
/// removes the store repository and checks out again, until it is killed.
/// So the kill can stop a fetch, a lazy fetch or a `read-tree`.
#[cfg(unix)]
#[test]
#[ignore = "a helper process of the tests that kill zan"]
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

/// A package keeps working with no store and no upstream, and it has the
/// tags of its history and no other tags.
#[test]
fn a_package_works_with_no_store_and_no_upstream() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let c2 = &fx.revs[2];
    let pkg = fx.path("project/.lake/packages/dep");
    fx.checkout(&repos, c2, &pkg);
    let clone = fx.path("clone");
    fx.lake_clone(c2, &clone);

    zan_store::remove_tree(store.root()).unwrap();
    fx.go_offline();
    assert_works_alone(&fx, &pkg, c2);
    assert_eq!(files(&pkg), files(&clone));
    assert_eq!(fx.git(&pkg, &["tag"]), "v0\nv1\nv1-again\n");
    for describe in [&["describe"][..], &["describe", "--tags"]] {
        assert_eq!(fx.result(&pkg, describe), fx.result(&clone, describe));
    }
    assert_eq!(zan_git::verify(&pkg, c2, &fx.url).unwrap(), Verdict::Ok);
}

/// The tags of a pack are the tags that the store had when zan made it.
/// A new commit fetches the tags again.
#[test]
fn a_pack_keeps_the_tags_of_its_time() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let c2 = &fx.revs[2];
    fx.checkout(&repos, c2, &fx.path("a/dep"));
    let up = fx.path("up");
    let bare = fx.bare.to_string_lossy().into_owned();
    fx.git(&up, &["tag", "-a", "-m", "v2", "v2", c2.as_str()]);
    fx.git(&up, &["push", "-q", &bare, "v2"]);

    fx.checkout(&repos, c2, &fx.path("b/dep"));
    assert_eq!(fx.git(&fx.path("b/dep"), &["tag"]), "v0\nv1\nv1-again\n");
    let c3 = fx.add_commit(&["rm", "-q", "text.txt"]);
    fx.checkout(&repos, &c3, &fx.path("c/dep"));
    assert_eq!(
        fx.git(&fx.path("c/dep"), &["tag"]),
        "v0\nv1\nv1-again\nv2\n"
    );
    assert_eq!(
        fx.git(&fx.path("c/dep"), &["describe"]).trim(),
        format!("v2-1-g{}", &c3.as_str()[..7])
    );
    fx.git(&fx.path("c/dep"), &["fsck", "--no-progress"]);
}

/// A failed fetch of the tags does not stop the checkout.
#[test]
fn a_failed_fetch_of_the_tags_is_not_an_error() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let remote = fx.remote();
    let repo = repos.open(&remote).unwrap();
    assert!(repo.fetch(&fx.revs[0], &remote).unwrap());
    // A directory where git wants to write the tag `v1`.
    let tags = repo.path().join("refs/tags");
    let _ = fs::remove_file(tags.join("v1"));
    let _ = fs::remove_file(repo.path().join("packed-refs"));
    fs::create_dir_all(tags.join("v1")).unwrap();
    fs::write(tags.join("v1/x"), format!("{}\n", fx.revs[0])).unwrap();
    let c3 = fx.add_commit(&["rm", "-q", "text.txt"]);
    let pkg = fx.path("p/dep");
    repo.checkout(&c3, &pkg, &fx.url, &remote).unwrap();
    assert_eq!(fx.git(&pkg, &["status", "--porcelain"]), "");
    fx.git(&pkg, &["fsck", "--no-progress"]);
    assert!(!fx.git(&pkg, &["tag"]).contains("v1\n"));
}

/// Two projects share the pack. `git gc`, `git repack -a -d` and a removal
/// of one project leave the pack of the other one and of the store as they
/// were. On Windows the removal of a package with read-only packs works.
#[test]
fn projects_share_the_pack_and_cannot_change_it() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let c2 = &fx.revs[2];
    let [one, two] = [fx.path("one/dep"), fx.path("two/dep")];
    fx.checkout(&repos, c2, &one);
    fx.checkout(&repos, c2, &two);
    let shared = store_pack(&repos, &fx, c2);
    let bytes = fs::read(&shared).unwrap();
    for pkg in [&one, &two] {
        let pack = package_pack(pkg);
        assert!(fs::metadata(&pack).unwrap().permissions().readonly());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&pack).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o444);
            assert_eq!(inode(&pack), inode(&shared));
        }
    }
    let removed = repos.remove_unused_packs().unwrap();
    if cfg!(unix) {
        assert_eq!(removed.packs, 0);
    } else {
        assert_eq!(removed.packs, 1);
        fx.checkout(&repos, c2, &fx.path("three/dep"));
    }
    let shared_bytes = fs::read(&shared).unwrap();

    fx.git(&one, &["gc", "--quiet"]);
    fx.git(&one, &["repack", "-a", "-d", "-q"]);
    assert_works_alone(&fx, &one, c2);
    fs::remove_dir_all(&one).unwrap();

    assert_eq!(fs::read(&shared).unwrap(), shared_bytes);
    if cfg!(unix) {
        assert_eq!(shared_bytes, bytes);
    }
    assert_eq!(fs::read(package_pack(&two)).unwrap(), bytes);
    fx.go_offline();
    assert_works_alone(&fx, &two, c2);
    fs::remove_dir_all(&two).unwrap();
    assert_eq!(fs::read(&shared).unwrap(), shared_bytes);
}

/// `remove_unused_packs` removes a pack that no package links. The next
/// checkout makes it again from the store, with no upstream.
#[test]
fn an_unused_pack_is_removed_and_made_again() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let c2 = &fx.revs[2];
    let pkg = fx.path("a/dep");
    fx.checkout(&repos, c2, &pkg);
    fs::remove_dir_all(&pkg).unwrap();
    let removed = repos.remove_unused_packs().unwrap();
    assert_eq!(removed.packs, 1);
    assert!(removed.bytes > 0);
    assert!(!store_pack(&repos, &fx, c2).exists());
    assert_eq!(repos.remove_unused_packs().unwrap().packs, 0);

    fx.go_offline();
    fx.checkout(&repos, c2, &pkg);
    assert!(store_pack(&repos, &fx, c2).exists());
    assert_works_alone(&fx, &pkg, c2);
    assert_eq!(fx.git(&pkg, &["tag"]), "v0\nv1\nv1-again\n");
}

/// A crash can leave a pack with no index, or files of two runs. zan
/// makes the pack again.
#[test]
fn a_broken_pack_is_made_again() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let c2 = &fx.revs[2];
    fx.checkout(&repos, c2, &fx.path("a/dep"));
    let pack = store_pack(&repos, &fx, c2);
    let idx = pack.with_extension("idx");
    let mut bad = fs::read(&pack).unwrap();
    fx.go_offline();

    zan_store::remove_tree(&idx).unwrap();
    fx.checkout(&repos, c2, &fx.path("b/dep"));
    assert!(idx.exists());
    assert_works_alone(&fx, &fx.path("b/dep"), c2);

    // A pack whose checksum is not the one in the index.
    zan_store::remove_tree(&pack).unwrap();
    let last = bad.len() - 1;
    bad[last] ^= 1;
    fs::write(&pack, &bad).unwrap();
    fx.checkout(&repos, c2, &fx.path("c/dep"));
    assert_ne!(fs::read(&pack).unwrap(), bad);
    assert_works_alone(&fx, &fx.path("c/dep"), c2);
    // The packages of before keep their own files.
    assert_works_alone(&fx, &fx.path("a/dep"), c2);
}

/// The cheap check reads only the ends of a pack. When git cannot read a
/// pack that passes it, zan removes the pack, makes it again from the store
/// and tries once more.
#[test]
fn a_pack_with_a_damaged_middle_is_made_again() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let c2 = &fx.revs[2];
    fx.checkout(&repos, c2, &fx.path("a/dep"));
    let pack = store_pack(&repos, &fx, c2);
    let mut bad = fs::read(&pack).unwrap();
    // The header and the checksum at the end stay as they are.
    let end = bad.len() - 20;
    for byte in &mut bad[end / 2..end] {
        *byte ^= 0xff;
    }
    // The pack is read-only and the package of before links to it, so the
    // damaged pack is a new file.
    zan_store::remove_tree(&pack).unwrap();
    fs::write(&pack, &bad).unwrap();
    fx.go_offline();

    fx.checkout(&repos, c2, &fx.path("b/dep"));
    assert_ne!(fs::read(&pack).unwrap(), bad);
    assert_works_alone(&fx, &fx.path("b/dep"), c2);
    assert_works_alone(&fx, &fx.path("a/dep"), c2);
    // The next checkout uses the new pack.
    fx.checkout(&repos, c2, &fx.path("c/dep"));
    assert_works_alone(&fx, &fx.path("c/dep"), c2);
}

/// `verify_packs` hashes each pack and compares it with the checksum at
/// its end. It names a damaged pack and changes nothing.
#[test]
fn verify_packs_finds_a_changed_pack() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let c0 = &fx.revs[0];
    let c2 = &fx.revs[2];
    fx.checkout(&repos, c0, &fx.path("a/dep"));
    fx.checkout(&repos, c2, &fx.path("b/dep"));
    let found = zan_git::verify_packs(&store).unwrap();
    assert_eq!((found.packs, found.damaged.len()), (2, 0));
    assert_eq!(found.unreadable, []);

    // A changed byte in the middle of a pack that no package links.
    let pack = store_pack(&repos, &fx, c2);
    let mut bad = fs::read(&pack).unwrap();
    let middle = bad.len() / 2;
    bad[middle] ^= 0x01;
    zan_store::remove_tree(&pack).unwrap();
    fs::write(&pack, &bad).unwrap();
    let found = zan_git::verify_packs(&store).unwrap();
    assert_eq!(found.packs, 2);
    assert_eq!(found.damaged.len(), 1);
    let damaged = &found.damaged[0];
    assert_eq!(damaged.rev, c2.as_str());
    assert_eq!(damaged.path, pack);
    assert!(!damaged.linked);
    assert_eq!(fs::read(&pack).unwrap(), bad);
}

/// A damaged pack that a package links has the same bytes in the package.
#[cfg(unix)]
#[test]
fn verify_packs_tells_a_linked_pack() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let c0 = &fx.revs[0];
    let pkg = fx.path("a/dep");
    fx.checkout(&repos, c0, &pkg);
    let pack = store_pack(&repos, &fx, c0);
    fs::set_permissions(&pack, fs::Permissions::from_mode(0o644)).unwrap();
    let mut bytes = fs::read(&pack).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0x01;
    fs::OpenOptions::new()
        .write(true)
        .open(&pack)
        .and_then(|mut f| std::io::Write::write_all(&mut f, &bytes))
        .unwrap();
    let found = zan_git::verify_packs(&store).unwrap();
    assert_eq!(found.damaged.len(), 1);
    let damaged = &found.damaged[0];
    assert!(damaged.linked);
    let meta = fs::metadata(package_pack(&pkg)).unwrap();
    assert_eq!(damaged.file_id, Some((meta.dev(), meta.ino())));
}

/// With `LinkMode::Copy` the package gets its own copy of the pack.
#[test]
fn a_copy_of_the_pack_is_a_file_of_its_own() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git()).with_link_mode(LinkMode::Copy);
    assert_eq!(repos.link_mode(), LinkMode::Copy);
    let c2 = &fx.revs[2];
    let pkg = fx.path("a/dep");
    fx.checkout(&repos, c2, &pkg);
    let pack = package_pack(&pkg);
    let shared = store_pack(&repos, &fx, c2);
    assert_eq!(fs::read(&pack).unwrap(), fs::read(&shared).unwrap());
    assert!(fs::metadata(&pack).unwrap().permissions().readonly());
    #[cfg(unix)]
    assert_ne!(inode(&pack), inode(&shared));
    // The store does not need the pack any more.
    assert_eq!(repos.remove_unused_packs().unwrap().packs, 1);
    fx.go_offline();
    assert_works_alone(&fx, &pkg, c2);
}

/// `make_pack` fetches all that a checkout needs, so the checkout after
/// it needs no upstream and gives the same package as a clone.
#[test]
fn a_made_pack_needs_no_upstream() {
    let fx = Fixture::new();
    let git = fx.zan_git();
    let fetch_stdin = GitVersion {
        major: 2,
        minor: 29,
        patch: 0,
    };
    if git.version() < fetch_stdin {
        return;
    }
    let store = fx.store("store");
    let repos = GitStore::new(&store, git);
    let remote = fx.remote();
    let c2 = &fx.revs[2];
    let repo = repos.open(&remote).unwrap();
    assert!(repo.make_pack(c2, &remote).unwrap());
    assert!(!repo.make_pack(c2, &remote).unwrap());

    // The pack is the one that a checkout makes.
    let other = fx.store("other");
    let others = GitStore::new(&other, fx.zan_git());
    fx.checkout(&others, c2, &fx.path("q/dep"));
    assert_eq!(
        fs::read(store_pack(&repos, &fx, c2)).unwrap(),
        fs::read(store_pack(&others, &fx, c2)).unwrap()
    );

    let clone = fx.path("clone");
    fx.lake_clone(c2, &clone);
    fs::rename(&fx.bare, fx.path("up.git.away")).unwrap();
    let pkg = fx.path("p/dep");
    repo.checkout(c2, &pkg, &fx.url, &remote).unwrap();
    assert_eq!(files(&pkg), files(&clone));
    assert_eq!(fx.git(&pkg, &["status", "--porcelain"]), "");
}

/// A git that must stop runs nothing.
#[test]
fn a_stopped_git_runs_nothing() {
    let fx = Fixture::new();
    let stop = Arc::new(AtomicBool::new(true));
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git().unattended(stop));
    let remote = fx.remote();
    let repo = repos.open(&remote).unwrap();
    let err = repo.make_pack(&fx.revs[2], &remote).unwrap_err();
    assert!(matches!(err, Error::Stopped { .. }), "{err:?}");
}

/// A checkout from the store of another user cannot take the lock. The
/// error must name that cause, and no other zan process.
#[cfg(unix)]
#[test]
fn a_store_that_the_user_cannot_write_gives_the_true_cause() {
    use std::os::unix::fs::PermissionsExt;

    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let remote = fx.remote();
    let repo = repos.open(&remote).unwrap();
    repo.fetch(&fx.revs[1], &remote).unwrap();
    let lock = repo.path().with_extension("lock");
    fs::set_permissions(&lock, fs::Permissions::from_mode(0o444)).unwrap();
    if fs::OpenOptions::new().write(true).open(&lock).is_ok() {
        // Root can write each file.
        return;
    }

    let error = repo
        .checkout(&fx.revs[1], &fx.path("pkgs/dep"), &fx.url, &remote)
        .unwrap_err()
        .to_diagnostic();
    assert_eq!(error.code(), zan_errors::Code::PermissionDenied);
    assert!(
        error.message().contains(&lock.display().to_string()),
        "{error:?}"
    );
    assert_eq!(error.hints().len(), 2, "{error:?}");
    assert!(error.hints()[0].contains("zan sync"), "{error:?}");
    assert!(error.hints()[1].contains("ZAN_CACHE_DIR"), "{error:?}");
}

/// Sets the mode of each directory and each file under `dir`, so that the
/// user can write them or not.
#[cfg(unix)]
fn set_writable(dir: &Path, on: bool) {
    use std::os::unix::fs::PermissionsExt;

    if on {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
    }
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            set_writable(&entry.path(), on);
        } else if kind.is_file() && !on {
            fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o444)).unwrap();
        }
    }
    if !on {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
    }
}

/// A container can mount the store read-only. A checkout works if the
/// store has the pack, and else the error says that the store is not
/// complete.
#[cfg(unix)]
#[test]
fn a_store_that_only_reads_gives_what_it_has() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let remote = fx.remote();
    let [c0, c1, c2] = [&fx.revs[0], &fx.revs[1], &fx.revs[2]];
    let first = GitStore::new(&store, fx.zan_git());
    fx.checkout(&first, c2, &fx.path("a/dep"));
    first.open(&remote).unwrap().fetch(c1, &remote).unwrap();
    set_writable(store.root(), false);
    if fs::write(store.root().join("probe"), b"").is_ok() {
        // Root can write in each directory.
        return;
    }

    let far = zan_git::RemoteUrl::parse("https://up.invalid/a", zan_git::Origin::User).unwrap();
    for offline in [false, true] {
        let store = fx.store("store");
        let repos = GitStore::new(&store, fx.zan_git().offline(offline));
        let repo = repos.open(&remote).unwrap();
        let pkg = fx.path(&format!("b-{offline}/dep"));
        fx.checkout(&repos, c2, &pkg);
        assert_eq!(files(&pkg), files(&fx.path("a/dep")));
        assert_works_alone(&fx, &pkg, c2);
        assert!(!repo.make_pack(c2, &remote).unwrap());
        assert_eq!(
            repo.read_file(c2, "Dep/Extra.lean", &remote)
                .unwrap()
                .unwrap(),
            b"def extra : Nat := 4\n"
        );

        // The store has the commit c1 but not its files, and nothing of the
        // commit c0. zan can ask a remote on the disk also in offline mode.
        let from = if offline { &far } else { &remote };
        for rev in [c1, c0] {
            let dir = fx.path(&format!("c-{offline}/dep"));
            let err = repo.checkout(rev, &dir, &fx.url, from).unwrap_err();
            let expected = if offline {
                matches!(err, Error::Offline { .. })
            } else {
                matches!(err, Error::ReadOnly { .. })
            };
            assert!(expected, "{rev} {offline}: {err:?}");
            assert!(!dir.exists());
        }
    }

    // A repository that the store does not have at all.
    let other = zan_git::RemoteUrl::parse(&format!("{}x", fx.url), zan_git::Origin::User).unwrap();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let err = repos.open(&other).unwrap().fetch(c2, &other).unwrap_err();
    assert!(matches!(err, Error::ReadOnly { .. }), "{err:?}");
    set_writable(store.root(), true);
}
