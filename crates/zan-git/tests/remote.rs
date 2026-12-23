//! The questions of `zan update` about a remote: its refs, the commit of
//! an object, and the paths of a commit.

mod common;

use common::Fixture;
use zan_git::{GitStore, Rev};

#[test]
fn ls_remote_gives_the_branches_the_tags_and_head() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let remote = fx.remote();
    let refs = repos.open(&remote).unwrap().ls_remote(&remote).unwrap();
    let [c0, c1, c2] = [&fx.revs[0], &fx.revs[1], &fx.revs[2]];
    assert_eq!(refs.head.as_deref(), Some("refs/heads/main"));
    let get = |name: &str| {
        refs.refs
            .iter()
            .find(|r| r.name == name)
            .unwrap_or_else(|| panic!("no {name} in {refs:?}"))
    };
    assert_eq!(get("HEAD").oid, c2.as_str());
    assert_eq!(get("refs/heads/main").oid, c2.as_str());
    assert_eq!(get("refs/heads/main").peeled, None);
    assert_eq!(get("refs/tags/v0").oid, c0.as_str());
    assert_eq!(get("refs/tags/v0").peeled, None);
    let v1 = get("refs/tags/v1");
    assert_ne!(v1.oid, c1.as_str());
    assert_eq!(v1.peeled.as_deref(), Some(c1.as_str()));
    // git peels a tag of a tag to the commit.
    assert_eq!(
        get("refs/tags/v1-again").peeled.as_deref(),
        Some(c1.as_str())
    );
}

/// `ls_remote` has no pull requests, and `ls_remote_all` has them.
#[test]
fn only_ls_remote_all_gives_the_other_refs() {
    let fx = Fixture::new();
    let c1 = fx.revs[1].as_str();
    let bare = &fx.bare;
    for name in ["refs/pull/7/head", "refs/remotes/origin/HEAD"] {
        fx.git(bare, &["update-ref", name, c1]);
    }
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let remote = fx.remote();
    let repo = repos.open(&remote).unwrap();
    let names = |refs: zan_git::RemoteRefs| -> Vec<String> {
        refs.refs.into_iter().map(|r| r.name).collect()
    };
    let want = [
        "HEAD",
        "refs/heads/main",
        "refs/tags/blob",
        "refs/tags/side",
        "refs/tags/v0",
        "refs/tags/v1",
        "refs/tags/v1-again",
    ];
    assert_eq!(names(repo.ls_remote(&remote).unwrap()), want);
    let peek = repos.peek(&remote).unwrap();
    assert_eq!(names(peek.ls_remote().unwrap()), want);
    let all = repo.ls_remote_all(&remote).unwrap();
    assert_eq!(all.head.as_deref(), Some("refs/heads/main"));
    let all = names(all);
    assert_eq!(all.len(), want.len() + 2, "{all:?}");
    assert!(all.iter().any(|n| n == "refs/pull/7/head"), "{all:?}");
}

#[test]
fn commit_of_peels_tags_and_gives_none_for_a_missing_object() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let remote = fx.remote();
    let repo = repos.open(&remote).unwrap();
    let c1 = &fx.revs[1];
    assert_eq!(repo.commit_of(c1, &remote).unwrap().as_ref(), Some(c1));
    let refs = repo.ls_remote(&remote).unwrap();
    let tag = |name: &str| -> Rev {
        let found = refs.refs.iter().find(|r| r.name == name).unwrap();
        found.oid.parse().unwrap()
    };
    assert_eq!(
        repo.commit_of(&tag("refs/tags/v1"), &remote)
            .unwrap()
            .as_ref(),
        Some(c1)
    );
    // A tag of a file is not a commit.
    assert_eq!(
        repo.commit_of(&tag("refs/tags/blob"), &remote).unwrap(),
        None
    );
    let missing: Rev = "0123456789abcdef0123456789abcdef01234567".parse().unwrap();
    assert_eq!(repo.commit_of(&missing, &remote).unwrap(), None);
    // With no remote, the answer is an error, not `None`.
    fx.go_offline();
    let other: Rev = "1123456789abcdef0123456789abcdef01234567".parse().unwrap();
    assert!(repo.commit_of(&other, &remote).is_err());
}

#[test]
fn local_tag_reads_the_tags_of_the_store_with_no_remote() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let remote = fx.remote();
    let repo = repos.open(&remote).unwrap();
    // No repository yet.
    assert_eq!(repo.local_tag("v1").unwrap(), None);
    let [c0, c1] = [&fx.revs[0], &fx.revs[1]];
    // A fetch also gets the tags.
    repo.fetch(&fx.revs[2], &remote).unwrap();
    fx.go_offline();
    let listed = repo.local_tag("v0").unwrap().unwrap();
    assert_eq!(listed.name, "refs/tags/v0");
    assert_eq!(listed.oid, c0.as_str());
    assert_eq!(listed.peeled, None);
    let v1 = repo.local_tag("v1").unwrap().unwrap();
    assert_ne!(v1.oid, c1.as_str());
    assert_eq!(v1.peeled.as_deref(), Some(c1.as_str()));
    // A tag of a tag goes to the commit, as with `ls-remote`.
    let again = repo.local_tag("v1-again").unwrap().unwrap();
    assert_eq!(again.peeled.as_deref(), Some(c1.as_str()));
    // A tag of a file is not a commit.
    assert_eq!(repo.local_tag("blob").unwrap(), None);
    for name in [
        "none",
        "v*",
        "-v1",
        "refs/tags/v1",
        "v1/../v0",
        "v1.lock",
        "v1.LOCK/x",
        "",
    ] {
        assert_eq!(repo.local_tag(name).unwrap(), None, "{name}");
    }
}

#[test]
fn exists_sees_files_and_directories() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let remote = fx.remote();
    let repo = repos.open(&remote).unwrap();
    let [c0, c2] = [&fx.revs[0], &fx.revs[2]];
    assert!(repo.exists(c2, ".", &remote).unwrap());
    assert!(repo.exists(c2, "lakefile.toml", &remote).unwrap());
    assert!(repo.exists(c2, "Dep", &remote).unwrap());
    assert!(repo.exists(c2, "Dep/Extra.lean", &remote).unwrap());
    assert!(!repo.exists(c2, "Dep/None.lean", &remote).unwrap());
    assert!(!repo.exists(c0, "Dep", &remote).unwrap());
    assert!(repo.exists(c2, "../x", &remote).is_err());
}

#[test]
fn clone_state_reads_head_and_origin_and_sees_changes() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let git = fx.zan_git();
    let dir = fx.path("work/pkg");
    assert_eq!(git.clone_state(&dir).unwrap(), None);
    fx.checkout(&repos, &fx.revs[1], &dir);
    let state = git.clone_state(&dir).unwrap().unwrap();
    assert_eq!(state.head.as_ref(), Some(&fx.revs[1]));
    assert_eq!(state.origin.as_deref(), Some(fx.url.as_str()));
    assert!(!git.clone_changed(&dir).unwrap());

    // The build directory of the package does not count.
    std::fs::create_dir_all(dir.join(".lake/build")).unwrap();
    std::fs::write(dir.join(".lake/build/out"), "x").unwrap();
    assert!(!git.clone_changed(&dir).unwrap());
    std::fs::write(dir.join("new.txt"), "x").unwrap();
    assert!(git.clone_changed(&dir).unwrap());
    std::fs::remove_file(dir.join("new.txt")).unwrap();
    std::fs::write(dir.join("lakefile.toml"), "changed").unwrap();
    assert!(git.clone_changed(&dir).unwrap());

    git.set_origin(&dir, "https://example.com/other").unwrap();
    let state = git.clone_state(&dir).unwrap().unwrap();
    assert_eq!(state.origin.as_deref(), Some("https://example.com/other"));
}

/// The state that git gives for the clone in `dir`.
fn state_of_git(fx: &Fixture, dir: &std::path::Path) -> zan_git::CloneState {
    let head = fx.git(dir, &["rev-parse", "HEAD"]);
    let origin = fx.git(dir, &["config", "--get", "remote.origin.url"]);
    zan_git::CloneState {
        head: Some(Rev::parse(head.trim()).unwrap()),
        origin: Some(origin.trim_end().to_owned()),
    }
}

#[test]
fn clone_state_from_the_files_is_the_state_from_git() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let git = fx.zan_git();
    let config = |dir: &std::path::Path| dir.join(".git").join("config");
    let add = |dir: &std::path::Path, text: &str| {
        let mut all = std::fs::read_to_string(config(dir)).unwrap();
        all.push_str(text);
        std::fs::write(config(dir), all).unwrap();
    };

    let zan = fx.path("work/zan");
    fx.checkout(&repos, &fx.revs[1], &zan);
    let lake = fx.path("work/lake");
    fx.lake_clone(&fx.revs[0], &lake);
    // A clone on a branch, which only git reads.
    let branch = fx.path("work/branch");
    fx.lake_clone(&fx.revs[0], &branch);
    fx.git(&branch, &["checkout", "-q", "main"]);
    // An include that sets another URL.
    let include = fx.path("work/include");
    fx.lake_clone(&fx.revs[0], &include);
    let other = fx.path("other.config");
    std::fs::write(
        &other,
        "[remote \"origin\"]\n\turl = https://example.com/in\n",
    )
    .unwrap();
    // A `\` in a git config starts an escape, so a Windows path needs `/`.
    let other = other.display().to_string().replace('\\', "/");
    add(&include, &format!("[include]\n\tpath = {other}\n"));
    // A value with quotes and a comment, and a second URL.
    let quoted = fx.path("work/quoted");
    fx.lake_clone(&fx.revs[0], &quoted);
    add(
        &quoted,
        "[Remote \"origin\"]\n\tURL = \"https://example.com/a b\" ; note\n",
    );
    for dir in [&zan, &lake, &branch, &include, &quoted] {
        let state = git.clone_state(dir).unwrap().unwrap();
        assert_eq!(state, state_of_git(&fx, dir), "{}", dir.display());
    }
    let state = git.clone_state(&include).unwrap().unwrap();
    assert_eq!(state.origin.as_deref(), Some("https://example.com/in"));
}

#[test]
fn clone_local_tips_sees_commits_of_the_user() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let git = fx.zan_git();
    let remote = fx.remote();
    let repo = repos.open(&remote).unwrap();
    let old = &fx.revs[1];

    // A checkout of zan has only HEAD. Its tip is the old revision, and the
    // store has it.
    let zan = fx.path("work/zan");
    fx.checkout(&repos, old, &zan);
    let tips = git.clone_local_tips(&zan, &[]).unwrap();
    assert!(tips.iter().all(|t| repo.has_commit(t).unwrap()), "{tips:?}");
    assert_eq!(
        git.clone_local_tips(&zan, std::slice::from_ref(old))
            .unwrap(),
        []
    );

    // A clone of Lake has its remote branches, so nothing is local.
    let lake = fx.path("work/lake");
    fx.lake_clone(old, &lake);
    assert_eq!(git.clone_local_tips(&lake, &[]).unwrap(), []);

    // A commit on a detached HEAD.
    let detached = fx.path("work/detached");
    fx.lake_clone(old, &detached);
    fx.git(&detached, &["commit", "-q", "--allow-empty", "-m", "mine"]);
    let tips = git
        .clone_local_tips(&detached, std::slice::from_ref(old))
        .unwrap();
    assert_eq!(tips.len(), 1);
    assert!(!repo.has_commit(&tips[0]).unwrap());

    // A commit on a branch that is not checked out.
    let branch = fx.path("work/branch");
    fx.lake_clone(old, &branch);
    fx.git(&branch, &["checkout", "-q", "-b", "work"]);
    fx.git(&branch, &["commit", "-q", "--allow-empty", "-m", "mine"]);
    fx.git(&branch, &["checkout", "-q", "--detach", old.as_str()]);
    assert_eq!(
        git.clone_local_tips(&branch, std::slice::from_ref(old))
            .unwrap()
            .len(),
        1
    );

    // A stash.
    let stash = fx.path("work/stash");
    fx.lake_clone(old, &stash);
    std::fs::write(stash.join("lakefile.toml"), "changed").unwrap();
    fx.git(&stash, &["stash", "push", "-q"]);
    assert!(!git.clone_changed(&stash).unwrap());
    assert_eq!(
        git.clone_local_tips(&stash, std::slice::from_ref(old))
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn a_checkout_of_zan_is_marked() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let git = fx.zan_git();
    let rev = &fx.revs[1];

    let dir = fx.path("work/pkg");
    fx.checkout(&repos, rev, &dir);
    assert!(git.made_by_zan(&dir).unwrap());

    // A clone as Lake makes it.
    let lake = fx.path("work/lake");
    fx.lake_clone(rev, &lake);
    assert!(!git.made_by_zan(&lake).unwrap());
}
