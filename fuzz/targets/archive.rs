#![no_main]
//! Archives of toolchains. The input is a list of entries, and this makes
//! a tar file with a correct checksum from them, so that zan reads each
//! entry. Nothing in the archive can write outside the directory.

use std::fs;
use std::path::Path;

use libfuzzer_sys::fuzz_target;
use zan_fetch::{ExtractOptions, Limits, extract};

/// Parts of a path that make trouble.
const PARTS: [&str; 16] = [
    "top", "a", "A", "b", "c", "..", ".", "", "/", "\\", "C:", "a.", "NUL", "\u{e9}", "e\u{301}",
    "outside",
];

fuzz_target!(|data: &[u8]| {
    let root = tempfile::tempdir().expect("a directory for the test");
    fs::write(root.path().join("outside"), "safe").expect("a file next to the archive");
    let dest = root.path().join("dest");
    let options = ExtractOptions {
        limits: Limits::exact(64, 1 << 16),
        case_insensitive: data.first().is_some_and(|b| b & 1 == 1),
        ..ExtractOptions::default()
    };
    let done = extract(&*tar(data), &dest, &options);

    let text = fs::read_to_string(root.path().join("outside"));
    assert_eq!(text.expect("the file is still there"), "safe");
    let count = fs::read_dir(root.path()).expect("the directory").count();
    assert!(count <= 2, "the archive made a file outside");
    if dest.exists() {
        let mut files = 0;
        check(&dest, &dest.canonicalize().expect("a path"), &mut files);
        if let Ok(summary) = done {
            assert_eq!(files, summary.files);
        }
    }
});

/// Only files, directories and links that stay inside `dest`.
fn check(dir: &Path, dest: &Path, files: &mut u64) {
    for entry in fs::read_dir(dir).expect("a directory") {
        let path = entry.expect("an entry").path();
        let kind = fs::symlink_metadata(&path).expect("an entry").file_type();
        if kind.is_dir() {
            check(&path, dest, files);
        } else if kind.is_symlink() {
            if let Ok(target) = path.canonicalize() {
                assert!(target.starts_with(dest), "{path:?} goes to {target:?}");
            }
        } else {
            assert!(kind.is_file());
            *files += 1;
        }
    }
}

fn tar(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let [kind, a, b, c, size, rest @ ..] = data {
        data = rest;
        let name = join(&["top", part(*a), part(*b)], a & 0x80 != 0);
        let link = join(&[part(*c), part(*c >> 4), part(*b >> 4)], b & 0x80 != 0);
        let kind = match kind % 16 {
            0..=5 => b'0',
            6..=8 => b'5',
            9..=12 => b'2',
            13 => b'1',
            14 => b'3',
            _ => *kind,
        };
        let size = if matches!(kind, b'0') {
            usize::from(*size)
        } else {
            0
        };
        entry(&mut out, name.as_bytes(), kind, link.as_bytes(), size);
    }
    out.resize(out.len() + 1024, 0);
    out
}

fn part(n: u8) -> &'static str {
    PARTS[usize::from(n % 16)]
}

/// The path of the parts. With `short`, it has no last part.
fn join(parts: &[&str; 3], short: bool) -> String {
    parts[..if short { 2 } else { 3 }].join("/")
}

fn entry(out: &mut Vec<u8>, name: &[u8], kind: u8, link: &[u8], size: usize) {
    let mut block = [0; 512];
    let mut set = |at: usize, bytes: &[u8]| block[at..at + bytes.len()].copy_from_slice(bytes);
    set(0, name);
    set(100, b"0000755\0");
    set(108, b"0000000\0");
    set(116, b"0000000\0");
    set(124, format!("{size:011o}\0").as_bytes());
    set(136, b"14000000000\0");
    set(148, b"        ");
    set(156, &[kind]);
    set(157, link);
    set(257, b"ustar\x0000");
    let sum: u32 = block.iter().map(|&b| u32::from(b)).sum();
    block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    out.extend_from_slice(&block);
    out.resize(out.len() + size.next_multiple_of(512), b'x');
}
