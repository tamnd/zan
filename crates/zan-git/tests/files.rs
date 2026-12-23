//! `Git::clone_files`: the files of a clone against a commit, with the
//! hash of each file.

mod common;

use std::fs;

use common::Fixture;
use zan_git::{Files, GitStore};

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
