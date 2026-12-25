//! Bundles that a hostile person made, or that broke on the way.
//!
//! Each case changes a good bundle, and zan has to refuse it. The tar file
//! of a case is made here and not with [`zan_pack::Writer`], which cannot
//! write a bad one.

#[path = "../common/mod.rs"]
mod common;

use std::io::{self, Read};

use common::{Data, bundle, sample};
use zan_errors::Code;
use zan_pack::{Error, Index, MAX_INDEX, Reader};

/// Reads the whole bundle.
fn read(bytes: &[u8]) -> Result<(), Error> {
    let mut reader = Reader::open(bytes)?;
    while reader.next().is_some() {
        reader.skip()?;
    }
    reader.finish()
}

/// Reads the whole bundle and gives the error.
#[track_caller]
fn refused(name: &str, bytes: &[u8]) -> Error {
    let e = read(bytes).expect_err(name);
    assert_eq!(e.code(), Code::VerifyFailed, "{name}: {e}");
    e
}

/// The index text of a good bundle.
fn text() -> String {
    bundle(&sample()).1.encode()
}

/// The error for the text of an index with `from` as `to`.
#[track_caller]
fn bad_index(from: &str, to: &str) -> String {
    let good = text();
    assert!(good.contains(from), "no {from} in {good}");
    match Index::parse(good.replacen(from, to, 1).as_bytes()) {
        Err(Error::BadIndex(why)) => why,
        other => panic!("{from} -> {to}: {other:?}"),
    }
}

/// An entry of a tar file.
struct Entry {
    path: Vec<u8>,
    kind: u8,
    link: &'static str,
    size: Option<u64>,
    data: Vec<u8>,
}

fn entry(path: &str, data: &[u8]) -> Entry {
    Entry {
        path: path.into(),
        kind: b'0',
        link: "",
        size: None,
        data: data.to_vec(),
    }
}

impl Entry {
    /// The bytes in the tar file. A plain entry has the same bytes as the
    /// one that zan writes, which `the_test_tar_is_right` checks.
    fn bytes(&self) -> Vec<u8> {
        let mut h = [0u8; 512];
        let mode = if self.path.starts_with(b"zan/") {
            "0000755"
        } else {
            "0000644"
        };
        let size = self.size.unwrap_or(self.data.len() as u64);
        for (at, field) in [
            (0, &self.path[..]),
            (100, mode.as_bytes()),
            (108, b"0000000"),
            (116, b"0000000"),
            (124, format!("{size:011o}").as_bytes()),
            (136, format!("{:011o}", 315_532_800).as_bytes()),
            (148, b"        "),
            (156, &[self.kind]),
            (157, self.link.as_bytes()),
            (257, b"ustar\x0000"),
        ] {
            h[at..at + field.len()].copy_from_slice(field);
        }
        let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        let mut out = h.to_vec();
        out.extend_from_slice(&self.data);
        out.resize(out.len().next_multiple_of(512), 0);
        out
    }
}

/// The good entries: the index and each part.
fn entries() -> Vec<Entry> {
    let mut list = vec![entry("bundle.json", text().as_bytes())];
    list.extend(sample().iter().map(|(path, data)| entry(path, data)));
    list
}

fn tar(entries: &[Entry]) -> Vec<u8> {
    let mut out: Vec<u8> = entries.iter().flat_map(Entry::bytes).collect();
    out.resize(out.len() + 1024, 0);
    out
}

/// The tar file after `edit`.
fn edited(edit: impl FnOnce(&mut Vec<Entry>)) -> Vec<u8> {
    let mut list = entries();
    edit(&mut list);
    tar(&list)
}

#[test]
fn the_test_tar_is_right() {
    assert!(tar(&entries()) == bundle(&sample()).0);
    read(&tar(&entries())).unwrap();
}

#[test]
fn an_entry_that_the_index_does_not_have() {
    let pax = b"30 path=toolchains/other.file\n";
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "one more file",
            edited(|e| e.insert(3, entry("extra", b"x"))),
        ),
        ("a path with ..", edited(|e| e[1].path = b"../zan".into())),
        (
            "an absolute path",
            edited(|e| e[1].path = b"/bin/zan".into()),
        ),
        (
            "another path",
            edited(|e| e[1].path = b"zan/linux-aarch64/zam".into()),
        ),
        (
            "a path in upper case",
            edited(|e| e[1].path = b"ZAN/linux-aarch64/zan".into()),
        ),
        (
            "the same entry twice",
            edited(|e| {
                let again = entry("zan/linux-aarch64/zan", &sample()[0].1);
                e.insert(2, again);
            }),
        ),
        ("a missing entry", edited(|e| drop(e.remove(4)))),
        ("another order", edited(|e| e.swap(1, 2))),
        (
            "a symlink",
            edited(|e| {
                (e[1].kind, e[1].link) = (b'2', "/bin/sh");
            }),
        ),
        (
            "a hard link",
            edited(|e| {
                (e[1].kind, e[1].link) = (b'1', "bundle.json");
            }),
        ),
        ("a file with a link name", edited(|e| e[1].link = "/bin/sh")),
        ("a directory", edited(|e| e[1].kind = b'5')),
        ("a device", edited(|e| e[1].kind = b'3')),
        ("a FIFO", edited(|e| e[1].kind = b'6')),
        ("a sparse file", edited(|e| e[1].kind = b'S')),
        ("an old file type", edited(|e| e[1].kind = 0)),
        (
            "a PAX header",
            edited(|e| {
                let mut x = entry("x", pax);
                x.kind = b'x';
                e.insert(5, x);
            }),
        ),
        (
            "a global PAX header",
            edited(|e| {
                let mut g = entry("g", b"13 size=99999\n");
                g.kind = b'g';
                e.insert(1, g);
            }),
        ),
        (
            "a GNU long name",
            edited(|e| {
                let mut name = entry("././@LongLink", b"zan/linux-aarch64/zan\0");
                name.kind = b'L';
                e.insert(1, name);
            }),
        ),
    ];
    for (name, bytes) in cases {
        let e = refused(name, &bytes);
        assert!(matches!(e, Error::BadEntry { .. }), "{name}: {e:?}");
    }
}

#[test]
fn a_size_that_is_not_in_the_index() {
    for size in [0, 999, 1001, (8 << 30) - 1] {
        let bytes = edited(|e| e[1].size = Some(size));
        let e = refused("a size", &bytes);
        assert!(
            matches!(e, Error::BadEntry { offset, .. } if offset > 0),
            "{e:?}"
        );
    }
    // The data has one byte less than the index and the header say.
    let e = refused(
        "less data",
        &edited(|e| {
            e[3].size = Some(300_000);
            e[3].data.truncate(299_000);
        }),
    );
    assert!(matches!(e, Error::BadPart { .. }), "{e:?}");
}

/// Each changed byte of a bundle is an error.
#[test]
fn a_changed_byte() {
    let good = bundle(&sample()).0;
    for at in (0..good.len()).step_by(97).chain([good.len() - 1]) {
        let mut bytes = good.clone();
        bytes[at] ^= 0x20;
        refused(&format!("byte {at}"), &bytes);
    }
}

#[test]
fn a_changed_part() {
    let index_size = bundle(&sample()).0.len();
    for i in 1..entries().len() {
        let bytes = edited(|e| e[i].data[0] ^= 1);
        assert_eq!(bytes.len(), index_size);
        let e = refused("a changed part", &bytes);
        let path = &sample()[i - 1].0;
        assert!(
            matches!(&e, Error::BadPart { path: p } if p == path),
            "{e:?}"
        );
    }
}

/// The reader gives no good result for a part before it saw the last byte
/// and compared the hash.
#[test]
fn a_part_is_good_only_after_its_hash() {
    let bytes = edited(|e| *e[3].data.last_mut().unwrap() ^= 1);
    let mut reader = Reader::open(&bytes[..]).unwrap();
    reader.skip().unwrap();
    reader.skip().unwrap();
    let mut out = Vec::new();
    reader.copy_to(&mut out).unwrap_err();
    assert_eq!(out.len(), 300_000);
}

#[test]
fn a_bundle_that_ends_too_early() {
    let good = bundle(&sample()).0;
    let first = 512 + text().len().next_multiple_of(512);
    let cuts = [
        513,
        600,
        first - 1,
        first,
        first + 1,
        first + 511,
        first + 512,
        first + 700,
        good.len() - 1024,
        good.len() - 512,
        good.len() - 1,
    ];
    for len in cuts {
        let e = refused(&format!("{len} bytes"), &good[..len]);
        assert!(
            matches!(e, Error::Truncated { offset } if offset == len as u64),
            "{len}: {e:?}"
        );
    }
}

#[test]
fn data_after_the_end() {
    let good = bundle(&sample()).0;
    let with = |tail: &[u8]| [&good[..], tail].concat();
    let mut after = good.clone();
    let at = after.len() - 1000;
    after[at] = b'x';
    let global = {
        let mut g = entry("g", b"11 path=zan\n");
        g.kind = b'g';
        let mut list = entries();
        list.push(g);
        tar(&list)
    };
    for (name, bytes) in [
        ("one zero", with(&[0])),
        ("many zeros", with(&[0; 10_000])),
        ("a second bundle", with(&good)),
        ("in the end marker", after),
        ("a global PAX header", global),
        ("one more file", edited(|e| e.push(entry("extra", b"x")))),
    ] {
        let e = refused(name, &bytes);
        assert!(matches!(e, Error::TrailingData { .. }), "{name}: {e:?}");
    }
}

#[test]
fn a_file_that_is_not_a_bundle() {
    let zip = [b"PK\x03\x04".to_vec(), vec![0; 2000]].concat();
    for (name, bytes) in [
        ("an empty file", Vec::new()),
        ("a short file", b"bundle.json".to_vec()),
        ("zeros", vec![0; 4096]),
        ("a zip file", zip),
        ("another tar", tar(&[entry("README", b"hello")])),
        (
            "a PAX header first",
            edited(|e| {
                let mut x = entry("x", b"20 path=bundle.json\n");
                x.kind = b'x';
                e.insert(0, x);
            }),
        ),
        ("another index", tar(&[entry("bundle.json", b"{}")])),
        ("an empty index", tar(&[entry("bundle.json", b"")])),
    ] {
        let e = refused(name, &bytes);
        assert!(matches!(e, Error::NotABundle), "{name}: {e:?}");
    }
}

/// An input that says it is large takes no memory: zan reads `bundle.json`
/// up to its limit only.
#[test]
fn a_huge_index() {
    #[derive(Debug)]
    struct Endless(u64);
    impl Read for Endless {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            buf.fill(b' ');
            self.0 += buf.len() as u64;
            assert!(self.0 < 2 * MAX_INDEX as u64, "zan reads too much");
            Ok(buf.len())
        }
    }
    let mut header = entry("bundle.json", b"");
    for size in [MAX_INDEX as u64 + 1, (8 << 30) - 1] {
        header.size = Some(size);
        let e = Reader::open(header.bytes().chain(Endless(0))).unwrap_err();
        assert!(
            matches!(&e, Error::BadIndex(why) if why.contains("more than")),
            "{e:?}"
        );
    }
    // The header says 16 MiB, but the file has 3 bytes.
    header.size = Some(MAX_INDEX as u64);
    let e = Reader::open(header.bytes().chain(&b"{\n "[..])).unwrap_err();
    assert!(matches!(e, Error::Truncated { offset: 515 }), "{e:?}");
}

#[test]
fn an_index_with_another_form() {
    let good = text();
    let last = good.len() - 1;
    let cases = [
        good.replacen("  \"zan\"", " \"zan\"", 1),
        good.replacen(",\n", ",\r\n", 1),
        good.replacen(",\n  \"zan\"", ",\n  \"zan\": \"0\",\n  \"zan\"", 1),
        good.replacen(",\n  \"zan\"", ",\n  \"more\": 1,\n  \"zan\"", 1),
        good.replacen("\"size\": 1000", "\"size\": 01000", 1),
        good.replacen("\"size\": 1000", "\"size\": 1e3", 1),
        good.replacen("\"size\": 1000", "\"size\": -1", 1),
        good.replacen("\"size\": 1000", "\"size\": 99999999999999999999", 1),
        good.replacen("windows-x86_64\"", "windows-x86\\u005f64\"", 1),
        good.replacen("leanprover/lean4", "leanprover\\/lean4", 1),
        good.replacen("leanprover/lean4", "l\u{e9}anprover/lean4", 1),
        good[..last].to_owned(),
        format!("{good}\n"),
        format!("{good}{good}"),
    ];
    for text in cases {
        assert_ne!(text, good);
        let e = Index::parse(text.as_bytes()).unwrap_err();
        assert!(matches!(e, Error::BadIndex(_)), "{e:?} for {text}");
    }
    // A hash with upper case letters.
    let hash = blake3_hex(&sample()[0]);
    assert!(hash.contains(|c: char| c.is_ascii_lowercase()));
    let why = bad_index(&hash, &hash.to_uppercase());
    assert!(why.contains("not written as zan writes it"), "{why}");
    // Bytes that are not UTF-8.
    let mut bytes = good.into_bytes();
    bytes[40] = 0xff;
    Index::parse(&bytes).unwrap_err();
}

fn blake3_hex(data: &Data) -> String {
    blake3::hash(&data.1).to_hex().to_string()
}

#[test]
fn a_newer_format() {
    let text = "{\n  \"format\": 2,\n  \"shape\": \"new\"\n}\n";
    let e = refused("format 2", &tar(&[entry("bundle.json", text.as_bytes())]));
    assert!(matches!(e, Error::NewerFormat { found: 2 }), "{e:?}");
}

/// Changes the good index from the first text to the second one. The error
/// has to contain the third one.
fn check_rules(changes: &[(&str, &str, &str)]) {
    for (from, to, want) in changes {
        let why = bad_index(from, to);
        assert!(why.contains(want), "{from} -> {to}: {why}");
        assert!(!why.contains("secret"), "{why}");
    }
}

#[test]
fn a_platform_that_breaks_a_rule() {
    check_rules(&[
        (
            "windows-x86_64\"",
            "windows-arm64\"",
            "does not know the platform",
        ),
        (
            "windows-x86_64\"",
            "linux-aarch64\"",
            "the platforms are not in order",
        ),
        (
            "windows-x86_64\"",
            "linux-x86_64\"",
            "it has no part `zan/linux-x86_64/zan`",
        ),
        (
            "lean-4.37.1-windows.tar.zst\", \"sha",
            "../x.tar.zst\", \"sha",
            "not a file name",
        ),
        (
            "lean-4.37.1-windows.tar.zst\", \"sha",
            "a:b\", \"sha",
            "not a file name",
        ),
        (
            "lean-4.37.1-windows.tar.zst\", \"sha",
            "\", \"sha",
            "not a file name",
        ),
        // The version.
        ("\"0.0.12\"", "\"\"", "not valid for the zan version"),
    ]);
}

#[test]
fn a_commit_that_breaks_a_rule() {
    let long = "a".repeat(41);
    check_rules(&[
        ("https://", "file://", "not valid for a Git URL"),
        ("https://", "HTTPS://", "not valid for a Git URL"),
        ("https://", "https://me:secret@", "`https://github.com/"),
        ("https://", "ext::sh -c ", "not valid for a Git URL"),
        (
            "/batteries\"",
            "/batteries.git\"",
            "not valid for a Git URL",
        ),
        (
            "https://github.com",
            "zzz://github.com",
            "commits are not in order",
        ),
        ("\"rev\": \"aaaa", "\"rev\": \"AAAA", "is not a commit"),
        ("\"rev\": \"aaaa", "\"rev\": \"main", "is not a commit"),
        ("\"rev\": \"aaaa", "\"rev\": \"baaa", "it has no part `git/"),
        (&"a".repeat(40), &long, "is not a commit"),
    ]);
}

#[test]
fn a_part_that_breaks_a_rule() {
    // The second commit, so that its part has another one before it.
    let git = zan_pack::git_path(&common::commits()[1]);
    check_rules(&[
        (
            "mathlib/00000000000000fe",
            "mathlib/00000000000000fg",
            "has no use",
        ),
        ("mathlib/00000000000000fe", "mathlib/fe", "has no use"),
        (
            "mathlib/00000000000000fe",
            "mathlib/00000000000000FE",
            "has no use",
        ),
        (
            "mathlib/00000000000000fe",
            "mathlib/1/../../../x",
            "has no use",
        ),
        (
            "mathlib/00000000000000fe",
            "mathlib/0000000000000001",
            "not in order, or one is there twice",
        ),
        (
            "mathlib/00000000000000fe",
            "mathlib/0000000000000000",
            "not in order",
        ),
        ("mathlib/00000000000000fe.ltar", "objects/0", "has no use"),
        (
            "toolchains/lean-4.37.1-windows.tar.zst",
            "toolchains/lean-4.37.1-xindows.tar.zst",
            "it has no part `toolchains/",
        ),
        (&*git, "git/0000000000000000/x.pack", "not in order"),
        // The sizes.
        (
            "\"size\": 1000,",
            "\"size\": 268435457,",
            "the limit is 268435456",
        ),
        (
            "\"size\": 8,",
            "\"size\": 1073741825,",
            "the limit is 1073741824",
        ),
        (
            "\"size\": 300000,",
            "\"size\": 8589934592,",
            "the limit is 8589934591",
        ),
    ]);
}

#[test]
fn an_index_with_a_part_too_few_or_too_many() {
    let good = text();
    let lines: Vec<&str> = good.lines().collect();
    for part in sample() {
        let without: Vec<&str> = lines
            .iter()
            .filter(|l| !l.contains(&format!("\"path\": \"{}\"", part.0)))
            .copied()
            .collect();
        assert_eq!(without.len(), lines.len() - 1);
        let text = without.join("\n") + "\n";
        // The last part has no comma after it.
        let text = text.replace("},\n  ]", "}\n  ]");
        let result = Index::parse(text.as_bytes());
        if part.0.starts_with("mathlib/") {
            assert_eq!(result.unwrap().parts().len(), sample().len() - 1);
        } else {
            let why = result.unwrap_err().to_string();
            assert!(why.contains("it has no part"), "{why}");
        }
    }
    let line = "    {\"path\": \"mathlib/0000000000000001.ltar\"";
    let why = bad_index(line, &format!("    {{}},\n{line}"));
    assert!(why.contains("does not expect"), "{why}");
}

#[test]
fn an_index_with_too_many_parts() {
    let hash = "0".repeat(64);
    let mut text = text();
    let end = text.find("\n  ]\n}").unwrap();
    text.truncate(end);
    // The parts have to fit in `MAX_INDEX`, so that this limit is the one
    // that stops zan.
    for i in 0..zan_pack::MAX_PARTS {
        use std::fmt::Write as _;
        write!(
            text,
            ",\n    {{\"path\": \"mathlib/{:016x}.ltar\", \"size\": 1, \"blake3\": \"{hash}\"}}",
            i + 0x100
        )
        .unwrap();
    }
    text.push_str("\n  ]\n}\n");
    assert!(text.len() < MAX_INDEX, "{}", text.len());
    let e = Index::parse(text.as_bytes()).unwrap_err().to_string();
    assert!(e.contains("`parts` has more than 100000 entries"), "{e}");
}
