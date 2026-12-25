//! The check of packs from another person.

mod common;

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use common::Fixture;
use sha1::{Digest as _, Sha1};
use zan_errors::Code;
use zan_git::{Error, GitStore, GitVersion, Quarantine, Rev};

/// Checks `pack` against `rev`. Gives the check that failed.
fn check(fx: &Fixture, rev: &Rev, pack: &[u8]) -> Result<PathBuf, &'static str> {
    let dir = tempfile::tempdir_in(fx.root.path()).unwrap();
    let git = fx.zan_git();
    let quarantine = Quarantine::new(&git, &dir.path().join("q"), rev).unwrap();
    fs::write(quarantine.pack(), pack).unwrap();
    match quarantine.check() {
        Ok(idx) => {
            assert!(idx.is_file());
            Ok(idx)
        }
        Err(e) => {
            assert_eq!(e.code(), Code::VerifyFailed, "{e}");
            let text = format!("{:?}", e.to_diagnostic());
            assert!(text.contains(rev.as_str()), "{text}");
            let Error::BadPack { op, stderr, .. } = e else {
                panic!("{e:?}");
            };
            assert!(!stderr.is_empty(), "{op}");
            Err(op)
        }
    }
}

/// The lines of a git command.
fn lines(fx: &Fixture, repo: &Path, args: &[&str]) -> Vec<String> {
    fx.git(repo, args).lines().map(str::to_owned).collect()
}

/// The objects that the pack of `rev` has.
fn objects(fx: &Fixture, repo: &Path, rev: &str) -> Vec<String> {
    let mut list = lines(fx, repo, &["rev-list", "--objects", "--no-walk", rev]);
    list.extend(lines(fx, repo, &["rev-list", rev]));
    list
}

/// A pack with the objects of `list`.
fn pack(fx: &Fixture, repo: &Path, list: &[String], args: &[&str]) -> Vec<u8> {
    let mut child = fx
        .command(repo)
        .args(["pack-objects", "-q", "--stdout"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all((list.join("\n") + "\n").as_bytes())
        .unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    out.stdout
}

/// `data` as a zlib stream with no compression.
fn zlib(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    let mut chunks = data.chunks(0xffff).peekable();
    while let Some(chunk) = chunks.next() {
        let len = u16::try_from(chunk.len()).unwrap();
        out.push(u8::from(chunks.peek().is_none()));
        out.extend(len.to_le_bytes());
        out.extend((!len).to_le_bytes());
        out.extend(chunk);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for byte in data {
        a = (a + u32::from(*byte)) % 65521;
        b = (b + a) % 65521;
    }
    out.extend((b << 16 | a).to_be_bytes());
    out
}

/// A size as git writes it: 7 bits in each byte. The first byte has room
/// for `first` bits only, after the bits in `start`.
fn size(start: u8, first: u32, mut n: usize) -> Vec<u8> {
    let mut out = vec![start | u8::try_from(n & ((1 << first) - 1)).unwrap()];
    n >>= first;
    while n > 0 {
        *out.last_mut().unwrap() |= 0x80;
        out.push(u8::try_from(n & 0x7f).unwrap());
        n >>= 7;
    }
    out
}

/// `pack` with two more objects: a file of 64 KiB, and a delta that has
/// this file `copies` times. The delta needs one byte for each copy.
fn with_delta(pack: &[u8], copies: usize) -> Vec<u8> {
    const LEN: usize = 0x10000;
    let base = vec![b'x'; LEN];
    let id = Sha1::digest([format!("blob {LEN}\0").as_bytes(), &base].concat());
    let mut delta = size(0, 7, LEN);
    delta.extend(size(0, 7, LEN * copies));
    delta.resize(delta.len() + copies, 0x80);

    let mut out = pack[..pack.len() - 20].to_vec();
    let count = u32::from_be_bytes(out[8..12].try_into().unwrap()) + 2;
    out[8..12].copy_from_slice(&count.to_be_bytes());
    let (blob, ref_delta) = (3 << 4, 7 << 4);
    out.extend(size(blob, 4, LEN));
    out.extend(zlib(&base));
    out.extend(size(ref_delta, 4, delta.len()));
    out.extend(id);
    out.extend(zlib(&delta));
    let sum = Sha1::digest(&out);
    out.extend(sum);
    out
}

/// Whether git has `version`.
fn git_has(fx: &Fixture, minor: u32) -> bool {
    let version = GitVersion {
        major: 2,
        minor,
        patch: 0,
    };
    fx.zan_git().version() >= version
}

#[test]
fn an_exported_pack_passes() {
    let fx = Fixture::new();
    if !git_has(&fx, 29) {
        return;
    }
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let remote = fx.remote();
    let repo = repos.open(&remote).unwrap();
    let c2 = &fx.revs[2];
    repo.export_pack(c2, &remote, &fx.path("a.pack")).unwrap();
    check(&fx, c2, &fs::read(fx.path("a.pack")).unwrap()).unwrap();
    // The second time, the store has the pack.
    fx.go_offline();
    repo.export_pack(c2, &remote, &fx.path("b.pack")).unwrap();
    assert!(fs::read(fx.path("a.pack")).unwrap() == fs::read(fx.path("b.pack")).unwrap());
    // The check leaves the pack as it is, also when it is a hard link.
    let git = fx.zan_git();
    let quarantine = Quarantine::new(&git, &fx.path("q"), c2).unwrap();
    repo.export_pack(c2, &remote, &quarantine.pack()).unwrap();
    quarantine.check().unwrap();
    fx.checkout(&repos, c2, &fx.path("p/dep"));
    assert_eq!(fx.git(&fx.path("p/dep"), &["status", "--porcelain"]), "");
}

#[test]
fn a_damaged_pack() {
    let fx = Fixture::new();
    let up = fx.path("up");
    let c2 = &fx.revs[2];
    let good = pack(&fx, &up, &objects(&fx, &up, c2.as_str()), &[]);
    check(&fx, c2, &good).unwrap();
    for at in [0, 5, 11, 20, good.len() / 2, good.len() - 1] {
        let mut bad = good.clone();
        bad[at] ^= 0x10;
        assert_eq!(check(&fx, c2, &bad), Err("index-pack"), "byte {at}");
    }
    for len in [0, 10, 12, good.len() / 2, good.len() - 20, good.len() - 1] {
        assert_eq!(
            check(&fx, c2, &good[..len]),
            Err("index-pack"),
            "{len} bytes"
        );
    }
    let more = [&good[..], b"more"].concat();
    assert_eq!(check(&fx, c2, &more), Err("index-pack"));
}

/// A small pack whose last object is much larger than the pack. git
/// stops before it takes memory for a file over the limit.
#[test]
fn a_delta_bomb() {
    let fx = Fixture::new();
    let up = fx.path("up");
    let c2 = &fx.revs[2];
    let good = pack(&fx, &up, &objects(&fx, &up, c2.as_str()), &[]);
    let mib = |n: usize| with_delta(&good, n * 16);
    let small = mib(64);
    assert!(small.len() < 100_000, "{}", small.len());
    check(&fx, c2, &small).unwrap();
    for n in [600, 1 << 14] {
        let bomb = mib(n);
        assert!(bomb.len() < 400_000, "{}", bomb.len());
        assert_eq!(check(&fx, c2, &bomb), Err("index-pack"), "{n} MiB");
    }
    // A pack that claims more objects than it has.
    let mut many = good.clone();
    many[8..12].fill(0xff);
    assert_eq!(check(&fx, c2, &many), Err("index-pack"));
}

/// Puts a pack from another person into the store, and makes a checkout
/// with no network.
#[test]
fn an_import() {
    let fx = Fixture::new();
    let up = fx.path("up");
    let [c1, c2] = [&fx.revs[1], &fx.revs[2]];
    let good = pack(&fx, &up, &objects(&fx, &up, c2.as_str()), &[]);
    let remote = fx.remote();
    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git().offline(true));
    let repo = repos.open(&remote).unwrap();
    fx.go_offline();
    let import = |rev: &Rev, bytes: &[u8]| {
        let dir = tempfile::tempdir_in(store.tmp()).unwrap();
        let quarantine = Quarantine::new(repos.git(), &dir.path().join("q"), rev).unwrap();
        fs::write(quarantine.pack(), bytes).unwrap();
        repo.import_pack(&quarantine)
    };

    // A pack that is not good does not make the repository.
    let e = import(c2, &good[..good.len() - 1]).unwrap_err();
    assert!(matches!(e, Error::BadPack { .. }), "{e:?}");
    import(&up_tree(&fx), &good).unwrap_err();
    assert!(!repo.path().exists());
    assert!(!repo.has_all(c2));

    import(c2, &good).unwrap();
    assert!(repo.has(c2) && repo.has_all(c2));
    assert!(!repo.has(c1));
    fx.git(repo.path(), &["fsck", "--connectivity-only"]);
    let packs = repo.path().join("objects/pack");
    let files = |end: &str| -> Vec<PathBuf> {
        fs::read_dir(&packs)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == end))
            .collect()
    };
    for end in ["pack", "idx", "promisor"] {
        assert_eq!(files(end).len(), 1, "{end}");
        assert!(
            fs::metadata(&files(end)[0])
                .unwrap()
                .permissions()
                .readonly()
        );
    }

    // zan was killed before the index, or before the ref. The next import
    // ends the work.
    let ref_file = repo.path().join(format!("refs/zan/{c2}"));
    zan_store::remove_tree(&files("idx")[0]).unwrap();
    assert!(!repo.has_all(c2));
    import(c2, &good).unwrap();
    assert!(repo.has_all(c2));
    fs::write(&ref_file, "").unwrap();
    assert!(!repo.has_all(c2));
    import(c2, &good).unwrap();
    assert!(repo.has_all(c2));
    assert_eq!(files("pack").len(), 1);

    // A second pack comes next to the first one.
    let list = objects(&fx, &up, c1.as_str());
    import(c1, &pack(&fx, &up, &list, &[])).unwrap();
    assert_eq!(files("pack").len(), 2);
    if git_has(&fx, 29) {
        for (rev, dir) in [(c2, "p/two"), (c1, "p/one")] {
            fx.checkout(&repos, rev, &fx.path(dir));
            assert_eq!(fx.git(&fx.path(dir), &["status", "--porcelain"]), "");
            assert_eq!(
                fx.git(&fx.path(dir), &["rev-parse", "HEAD"]).trim(),
                rev.as_str()
            );
        }
    }
}

/// The id of a tree in the upstream repository.
fn up_tree(fx: &Fixture) -> Rev {
    let id = fx.git(&fx.path("up"), &["rev-parse", "HEAD^{tree}"]);
    id.trim().parse().unwrap()
}

/// `git index-pack` accepts each of these packs. zan has to see that an
/// object is not there.
#[test]
fn a_pack_with_a_missing_object() {
    let fx = Fixture::new();
    let up = fx.path("up");
    let [c0, c1, c2] = [0, 1, 2].map(|i| fx.revs[i].to_string());
    let good = objects(&fx, &up, &c2);
    let id = |spec: &str| fx.git(&up, &["rev-parse", spec]).trim().to_owned();
    for (missing, op) in [
        (c2.clone(), "cat-file"),
        (c1, "rev-list"),
        (c0, "rev-list"),
        (id("HEAD^{tree}"), "rev-list"),
        (id("HEAD:Dep"), "rev-list"),
        (id("HEAD:Dep.lean"), "rev-list"),
        (id("HEAD:Dep/Extra.lean"), "rev-list"),
        (id("HEAD:link"), "rev-list"),
    ] {
        let list: Vec<String> = good
            .iter()
            .filter(|line| !line.starts_with(&missing))
            .cloned()
            .collect();
        assert!(list.len() < good.len(), "{missing}");
        let bytes = pack(&fx, &up, &list, &[]);
        assert_eq!(check(&fx, &fx.revs[2], &bytes), Err(op), "{missing}");
    }
}

/// A thin pack has deltas against objects that it does not have.
#[test]
fn a_thin_pack() {
    let fx = Fixture::new();
    let up = fx.path("up");
    let lines: Vec<String> = (0..2000).map(|i| format!("line {i}\n")).collect();
    let text = lines.concat();
    fs::write(up.join("text.txt"), &text).unwrap();
    let old = fx.add_commit(&["add", "-A"]);
    fs::write(up.join("text.txt"), text + "one more\n").unwrap();
    let new = fx.add_commit(&["add", "-A"]);
    let list = [new.to_string(), format!("^{old}")];
    let thin = pack(&fx, &up, &list, &["--revs", "--thin"]);
    assert_eq!(check(&fx, &new, &thin), Err("index-pack"));
}

#[test]
fn the_pack_of_another_commit() {
    let fx = Fixture::new();
    let up = fx.path("up");
    let bytes = pack(&fx, &up, &objects(&fx, &up, fx.revs[1].as_str()), &[]);
    assert_eq!(check(&fx, &fx.revs[2], &bytes), Err("cat-file"));
}

/// An id that is a tree or a tag is not a commit.
#[test]
fn an_id_of_another_object() {
    let fx = Fixture::new();
    let up = fx.path("up");
    let mut list = objects(&fx, &up, fx.revs[2].as_str());
    let tag = fx.git(&up, &["rev-parse", "v1"]);
    list.push(tag.trim().to_owned());
    let bytes = pack(&fx, &up, &list, &[]);
    check(&fx, &fx.revs[2], &bytes).unwrap();
    let tree = fx.git(&up, &["rev-parse", "HEAD^{tree}"]);
    for id in [tag, tree] {
        let id: Rev = id.trim().parse().unwrap();
        assert_eq!(check(&fx, &id, &bytes), Err("cat-file"));
    }
}

/// A tree with the name `.git` would write into the repository of a
/// checkout.
#[test]
fn a_tree_with_a_bad_name() {
    let fx = Fixture::new();
    let up = fx.path("up");
    let blob = fx.git(&up, &["rev-parse", "HEAD:Dep.lean"]);
    let tree = |mode: &str, kind: &str, id: &str, name: &str| {
        let mut child = fx
            .command(&up)
            .arg("mktree")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let line = format!("{mode} {kind} {}\t{name}\n", id.trim());
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(line.as_bytes()).unwrap();
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{name}");
        String::from_utf8(out.stdout).unwrap()
    };
    let hooks = tree("100755", "blob", &blob, "post-checkout");
    for (name, good) in [
        ("git", true),
        (".git", false),
        (".GIT", false),
        ("..", false),
    ] {
        let root = tree("040000", "tree", &hooks, name);
        let commit = fx.git(&up, &["commit-tree", "-m", "x", root.trim()]);
        let commit: Rev = commit.trim().parse().unwrap();
        let bytes = pack(&fx, &up, &objects(&fx, &up, commit.as_str()), &[]);
        let checked = check(&fx, &commit, &bytes);
        if good {
            checked.unwrap();
        } else {
            assert_eq!(checked, Err("index-pack"), "{name}");
        }
    }
}

#[test]
fn a_repository_with_sha256() {
    let fx = Fixture::new();
    if !git_has(&fx, 42) {
        return;
    }
    let repo = fx.path("sha256");
    fs::create_dir(&repo).unwrap();
    fx.git(&repo, &["init", "-q", "--object-format=sha256"]);
    fs::write(repo.join("a"), "a\n").unwrap();
    fx.git(&repo, &["add", "a"]);
    fx.git(&repo, &["commit", "-qm", "a"]);
    let rev: Rev = fx
        .git(&repo, &["rev-parse", "HEAD"])
        .trim()
        .parse()
        .unwrap();
    assert_eq!(rev.as_str().len(), 64);
    let list = objects(&fx, &repo, rev.as_str());
    check(&fx, &rev, &pack(&fx, &repo, &list, &[])).unwrap();
    let list: Vec<String> = list.into_iter().filter(|l| !l.ends_with(" a")).collect();
    let bytes = pack(&fx, &repo, &list, &[]);
    assert_eq!(check(&fx, &rev, &bytes), Err("rev-list"));
}

#[test]
fn the_pointers_of_git_lfs() {
    let fx = Fixture::new();
    let up = fx.path("up");
    let pointer = |hash: &str, end: &str| {
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{hash}\nsize 12{end}")
    };
    let pointers = |rev: &Rev| {
        let dir = tempfile::tempdir_in(fx.root.path()).unwrap();
        let git = fx.zan_git();
        let quarantine = Quarantine::new(&git, &dir.path().join("q"), rev).unwrap();
        let bytes = pack(&fx, &up, &objects(&fx, &up, rev.as_str()), &[]);
        fs::write(quarantine.pack(), bytes).unwrap();
        quarantine.check().unwrap();
        quarantine.lfs_pointers().unwrap()
    };
    let hash = "0a".repeat(32);
    // A text about pointers, and a hash that is too short.
    fs::write(
        up.join("a.md"),
        "version https://git-lfs.github.com/spec/v1\n",
    )
    .unwrap();
    fs::write(up.join("b"), pointer(&hash[1..], "\n")).unwrap();
    assert_eq!(
        pointers(&fx.add_commit(&["add", "-A"])),
        Vec::<String>::new()
    );
    fs::create_dir(up.join("a dir")).unwrap();
    fs::write(up.join("a dir/c.bin"), pointer(&hash, "\n")).unwrap();
    fs::write(up.join("d:\u{e9}"), pointer(&hash, "")).unwrap_or_default();
    let found = pointers(&fx.add_commit(&["add", "-A"]));
    assert_eq!(found[0], "a dir/c.bin");
    if cfg!(target_os = "linux") {
        assert_eq!(found[1..], ["d:\u{e9}"]);
    }
}
