//! A small bundle for the tests.

#![allow(dead_code)]

use std::io::Cursor;

use zan_catalogue::Platform;
use zan_fetch::Sha256;
use zan_pack::{Archive, Commit, Error, Index, Writer, git_path};

/// A path and its data.
pub(crate) type Data = (String, Vec<u8>);

pub(crate) fn archives() -> Vec<Archive> {
    vec![
        Archive {
            platform: Platform::Windows,
            asset: "lean-4.37.1-windows.tar.zst".into(),
            sha256: Sha256::of(b"windows"),
        },
        Archive {
            platform: Platform::LinuxAarch64,
            asset: "lean-4.37.1-linux_aarch64.tar.zst".into(),
            sha256: Sha256::of(b"linux"),
        },
    ]
}

pub(crate) fn commits() -> Vec<Commit> {
    vec![
        Commit {
            url: "https://github.com/leanprover-community/batteries".into(),
            rev: "a".repeat(40),
        },
        Commit {
            url: "ssh://git.example.org/me/dep".into(),
            rev: "b".repeat(64),
        },
    ]
}

/// The parts of the bundle, in the order of the file. One has more bytes
/// than a buffer of zan, and one has as many as a tar block.
pub(crate) fn sample() -> Vec<Data> {
    let [batteries, dep] = [&commits()[0], &commits()[1]].map(git_path);
    assert!(batteries < dep);
    vec![
        ("zan/linux-aarch64/zan".into(), vec![1; 1000]),
        ("zan/windows-x86_64/zan.exe".into(), vec![2; 512]),
        (batteries, vec![3; 300_000]),
        (dep, vec![4; 1]),
        (
            "toolchains/lean-4.37.1-linux_aarch64.tar.zst".into(),
            vec![5; 511],
        ),
        (
            "toolchains/lean-4.37.1-windows.tar.zst".into(),
            vec![6; 513],
        ),
        ("mathlib/0000000000000001.ltar".into(), b"LTR4 one".to_vec()),
        ("mathlib/00000000000000fe.ltar".into(), b"LTR4 two".to_vec()),
    ]
}

/// The index for `parts`, given in the reverse order.
pub(crate) fn plan(commits: Vec<Commit>, parts: &[Data]) -> Result<Index, Error> {
    let sizes = parts
        .iter()
        .rev()
        .map(|(path, data)| (path.clone(), data.len() as u64))
        .collect();
    Index::plan(
        "0.0.12".into(),
        "leanprover/lean4:v4.37.1".into(),
        archives(),
        commits,
        sizes,
    )
}

pub(crate) fn index(parts: &[Data]) -> Index {
    plan(commits(), parts).unwrap()
}

/// Writes the bundle and gives its bytes and its index.
pub(crate) fn write(index: Index, parts: &[Data]) -> (Vec<u8>, Index) {
    let mut writer = Writer::new(Cursor::new(Vec::new()), index).unwrap();
    while let Some(i) = writer.next() {
        let path = &writer.index().parts()[i].path;
        let (_, data) = parts.iter().find(|(p, _)| p == path).unwrap();
        writer.add(&data[..]).unwrap();
    }
    let (out, index) = writer.finish().unwrap();
    (out.into_inner(), index)
}

pub(crate) fn bundle(parts: &[Data]) -> (Vec<u8>, Index) {
    write(index(parts), parts)
}
