//! `Git::clone_files`: the files of a clone against a commit, with the
//! hash of each file.

mod common;

use std::fs;

use common::Fixture;
use zan_git::{Change, Files, GitStore};

#[test]
fn clone_files_hashes_each_file_and_changes_nothing() {
    let fx = Fixture::new();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let git = fx.zan_git();
    let dir = fx.path("work/pkg");
    let rev = &fx.revs[2];
    fx.checkout(&repos, rev, &dir);
    // The commit has a symbolic link, a program and a name that is not
    // ASCII.
    assert_eq!(git.clone_files(&dir, rev).unwrap(), Files::default());

    // Lake writes into `.lake`, which does not count. A new file is
    // untracked.
    fs::create_dir_all(dir.join(".lake/build")).unwrap();
    fs::write(dir.join(".lake/build/out"), "x").unwrap();
    fs::write(dir.join("new.txt"), "x").unwrap();
    let files = git.clone_files(&dir, rev).unwrap();
    assert!(files.changed.is_empty(), "{files:?}");
    assert_eq!(files.untracked, ["new.txt"]);

    // A change with the same size and the same times shows, and the
    // index of the clone stays as it was.
    let source = dir.join("Dep.lean");
    let time = fs::metadata(&source).unwrap().modified().unwrap();
    let index = fs::read(dir.join(".git/index")).unwrap();
    fs::write(&source, "def dep : Nat := 9\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&source)
        .unwrap()
        .set_modified(time)
        .unwrap();
    fs::remove_file(dir.join("text.txt")).unwrap();
    let files = git.clone_files(&dir, rev).unwrap();
    assert_eq!(files.changed, ["Dep.lean", "text.txt"]);
    assert_eq!(fs::read(dir.join(".git/index")).unwrap(), index);
}

#[test]
fn clone_files_keeps_line_ends_and_runs_no_filter() {
    let fx = Fixture::new();
    let up = fx.path("up");
    fs::write(
        up.join(".gitattributes"),
        "text.txt eol=crlf\nDep.lean filter=evil\n",
    )
    .unwrap();
    let rev = fx.add_commit(&["add", ".gitattributes"]);
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let git = fx.zan_git();
    let dir = fx.path("work/pkg");
    fx.checkout(&repos, &rev, &dir);
    assert_eq!(fs::read(dir.join("text.txt")).unwrap(), b"a\r\nb\r\n");

    // The config of the clone defines the filter. zan must not run it.
    let marker = fx.path("ran");
    let config = format!(
        "[filter \"evil\"]\n\tclean = touch '{m}'; cat\n\tsmudge = touch '{m}'; cat\n\trequired = true\n",
        m = marker.to_string_lossy().replace('\\', "/")
    );
    let mut text = fs::read_to_string(dir.join(".git/config")).unwrap();
    text.push_str(&config);
    // A command for `core.fsmonitor` must not run either.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let hook = fx.path("fsmonitor");
        fs::write(
            &hook,
            format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.to_string_lossy()),
        )
        .unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        text.push_str("[core]\n\tfsmonitor = ");
        text.push_str(&hook.to_string_lossy());
        text.push('\n');
    }
    fs::write(dir.join(".git/config"), text).unwrap();
    let files = git.clone_files(&dir, &rev).unwrap();
    assert!(files.changed.is_empty(), "{files:?}");
    assert_eq!(files.filters, ["evil"]);
    assert!(!marker.exists());
}

/// git for Windows refuses a path over 260 characters without
/// `core.longpaths`. zan gives the setting to its own git commands and
/// writes it in no config.
#[test]
fn a_package_with_paths_over_260_characters() {
    let fx = Fixture::new();
    let up = fx.path("up");
    let source = fx.path("long-source");
    fs::write(&source, "def long := 1\n").unwrap();
    let blob = fx.git(&up, &["hash-object", "-w", &source.to_string_lossy()]);
    // Only the index has the file, because the git of the test cannot
    // write it on Windows.
    let name = format!("{0}/{0}/{0}/Long.lean", "d".repeat(90));
    let info = format!("100644,{},{name}", blob.trim());
    fx.git(&up, &["update-index", "--add", "--cacheinfo", &info]);
    let tree = fx.git(&up, &["write-tree"]);
    let commit = ["commit-tree", "-m", "long", "-p", "HEAD", tree.trim()];
    let commit = fx.git(&up, &commit);
    let bare = fx.bare.to_string_lossy().into_owned();
    let to_main = format!("{}:refs/heads/main", commit.trim());
    fx.git(&up, &["push", "-q", &bare, &to_main]);
    let rev = commit.trim().parse().unwrap();

    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let git = fx.zan_git();
    let dir = fx.path("work/pkg");
    fx.checkout(&repos, &rev, &dir);
    let file = dir.join(&name);
    assert!(file.as_os_str().len() > 260);
    assert_eq!(fs::read(&file).unwrap(), b"def long := 1\n");
    assert!(!git.clone_changed(&dir).unwrap());
    assert_eq!(git.clone_files(&dir, &rev).unwrap(), Files::default());
    fs::write(&file, "def long := 22\n").unwrap();
    assert!(git.clone_changed(&dir).unwrap());
    assert_eq!(git.clone_files(&dir, &rev).unwrap().changed, [name]);

    for config in [dir.join(".git/config"), fx.path("home/.gitconfig")] {
        let text = fs::read_to_string(config).unwrap().to_lowercase();
        assert!(!text.contains("longpaths"), "{text}");
    }
    // The git of the user has no such setting here, so it stops. This
    // shows that the test needs the setting.
    #[cfg(windows)]
    {
        let out = fx.git_output(fx.root.path(), &["clone", "-q", &fx.url, "plain"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{stderr}");
        assert!(stderr.contains("Filename too long"), "{stderr}");
    }
}

/// `Git::changed_paths` gives the blobs of each side, and
/// `Git::read_blobs` reads them with one git process.
#[test]
fn reads_the_blobs_of_two_commits() {
    let fx = Fixture::new();
    let git = fx.zan_git();
    let dir = fx.path("work/pkg");
    fx.lake_clone(&fx.revs[2], &dir);
    let git_dir = dir.join(".git");
    let changed = git
        .changed_paths(&git_dir, &fx.revs[0], &fx.revs[2])
        .unwrap();
    // Where git keeps the mode of files, `git add -A` in c1 removes the
    // executable bit of run.sh, so run.sh changes only there.
    let paths: Vec<(&str, Change)> = changed
        .iter()
        .filter(|p| p.path != "run.sh")
        .map(|p| (p.path.as_str(), p.change))
        .collect();
    assert_eq!(
        paths,
        [
            ("Dep.lean", Change::Modified),
            ("Dep/Extra.lean", Change::Added),
            ("link", Change::Added),
            ("notes/\u{fc}n\u{ef}.txt", Change::Added),
        ]
    );
    let dep = &changed[0];
    let extra = &changed[1];
    assert_eq!(extra.old, None);
    let missing = "0123456789012345678901234567890123456789";
    let ids = [
        dep.old.as_deref().unwrap(),
        dep.new.as_deref().unwrap(),
        missing,
        extra.new.as_deref().unwrap(),
    ];
    let mut got = Vec::new();
    git.read_blobs(&git_dir, &ids, |i, bytes| got.push((i, bytes)))
        .unwrap();
    assert_eq!(
        got,
        [
            (0, Some(b"def dep : Nat := 1\n".to_vec())),
            (1, Some(b"def dep : Nat := 3\n".to_vec())),
            (2, None),
            (3, Some(b"def extra : Nat := 4\n".to_vec())),
        ]
    );
    git.read_blobs(&git_dir, &[], |_, _| panic!("no blob"))
        .unwrap();
}

#[test]
fn reads_no_missing_file_of_a_partial_clone() {
    let fx = Fixture::new();
    let git = fx.zan_git();
    let dir = fx.path("work/pkg");
    let path = dir.to_string_lossy().into_owned();
    // A partial clone with the commits and the trees. The checkout of c0
    // fetches the files of c0 only.
    fx.git(
        fx.root.path(),
        &[
            "clone",
            "-q",
            "--filter=blob:none",
            "--no-checkout",
            &fx.url,
            &path,
        ],
    );
    fx.git(&dir, &["checkout", "-q", "--detach", fx.revs[0].as_str()]);
    let git_dir = dir.join(".git");
    let changed = git
        .changed_paths(&git_dir, &fx.revs[0], &fx.revs[2])
        .unwrap();
    let dep = changed.iter().find(|p| p.path == "Dep.lean").unwrap();
    let ids = [dep.old.as_deref().unwrap(), dep.new.as_deref().unwrap()];
    let read = || {
        let mut got = Vec::new();
        git.read_blobs(&git_dir, &ids, |i, bytes| got.push((i, bytes.is_some())))
            .unwrap();
        got
    };
    // git fetches no file on a read, so the second read is the same.
    assert_eq!(read(), [(0, true), (1, false)]);
    assert_eq!(read(), [(0, true), (1, false)]);
}
