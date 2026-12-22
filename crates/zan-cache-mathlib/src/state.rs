//! The record of the last `get` that left nothing to do.
//!
//! A full `get` reads every source, every `.ltar` header and every trace.
//! For Mathlib that is about 27,000 files, and it takes seconds. When a
//! `get` ends with every file in place, zan writes a record to
//! `.lake/zan/mathlib-cache-v1` in the project. The record has the stamp
//! (size, times and inode) of each file and directory that the result
//! depends on:
//!
//! - the toolchain and manifest files of the project and of Mathlib, and
//!   Mathlib's `lakefile.lean`;
//! - each package directory, and the paths that tell zan where the sources
//!   of each library are;
//! - each directory with sources that the hashes read;
//! - each directory with the trace of a module;
//! - the directory of the `.ltar` files.
//!
//! For Mathlib this is about 2,700 paths, against 27,000 files for the
//! full `get`. The next `get` with the same arguments stats these paths.
//! If all stamps are equal, there is nothing to do. If one differs, zan
//! does the full `get` and writes a new record.
//!
//! The record has no stamp for single files in these directories. So it
//! does not see a file that a program writes in place, without a rename.
//! Lean, `leantar` and `git` do not write files that way. Lake writes a
//! trace in place only after Lean wrote the `.olean` next to it.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use crate::stamp::Stamp;

/// The record, relative to the project.
pub(crate) const FILE: &str = ".lake/zan/mathlib-cache-v1";

/// The first bytes of a record. The last byte is the version of the format.
const MAGIC: &[u8; 8] = b"zanmlc\0\x01";

/// One path, relative to the project, and its stamp.
pub(crate) type Entry = (PathBuf, Stamp);

/// The key of a record: what must be the same for the record to count.
/// zan compares it byte by byte.
pub(crate) fn key(parts: &[&[u8]]) -> Vec<u8> {
    let mut key = Vec::new();
    key.extend_from_slice(env!("CARGO_PKG_VERSION").as_bytes());
    for part in parts {
        key.extend_from_slice(&(part.len() as u64).to_le_bytes());
        key.extend_from_slice(part);
    }
    key
}

/// Check the record in the project `root`. If its key is `key` and no
/// stamp changed, give the number of modules of the `get` that wrote it.
pub(crate) fn check(root: &Path, key: &[u8], jobs: usize) -> Option<u64> {
    let bytes = fs::read(root.join(FILE)).ok()?;
    let (found, modules, entries) = decode(&bytes)?;
    if found != key {
        return None;
    }
    unchanged(root, &entries, jobs).then_some(modules)
}

/// Write the record. A record that zan cannot write only means that the
/// next `get` does the full work.
pub(crate) fn save(root: &Path, key: &[u8], modules: u64, mut entries: Vec<Entry>) {
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries.dedup_by(|a, b| a.0 == b.0);
    let Some(bytes) = encode(key, modules, &entries) else {
        return;
    };
    let file = root.join(FILE);
    if let Some(dir) = file.parent()
        && fs::create_dir_all(dir).is_ok()
    {
        let _ = zan_fs::write_atomic(&file, &bytes);
    }
}

/// Remove the record, so that the next `get` does the full work.
pub(crate) fn forget(root: &Path) {
    let _ = fs::remove_file(root.join(FILE));
}

/// The fewest stats for one thread. A thread costs about as much to start
/// as some hundred stats, and on a busy host each thread waits for a CPU.
const STATS_PER_THREAD: usize = 1024;

/// Each path in `entries` still has its stamp. Up to `jobs` threads stat
/// them.
fn unchanged(root: &Path, entries: &[(String, Stamp)], jobs: usize) -> bool {
    let changed = AtomicBool::new(false);
    let size = entries.len().div_ceil(jobs.max(1)).max(STATS_PER_THREAD);
    let check = |chunk: &[(String, Stamp)]| {
        for (path, stamp) in chunk {
            if changed.load(Ordering::Relaxed) {
                return;
            }
            if Stamp::of(&root.join(path)) != *stamp {
                changed.store(true, Ordering::Relaxed);
                return;
            }
        }
    };
    thread::scope(|scope| {
        let mut chunks = entries.chunks(size);
        let first = chunks.next();
        for chunk in chunks {
            scope.spawn(move || check(chunk));
        }
        if let Some(chunk) = first {
            check(chunk);
        }
    });
    !changed.load(Ordering::Relaxed)
}

/// The record as bytes:
///
/// ```text
/// magic            8 bytes
/// key length       u32, then the key
/// modules          u64
/// entries          u64
/// each entry       shared u16, rest u16, rest bytes, stamp 48 bytes
/// ```
///
/// `shared` is the number of bytes at the start of the path that are the
/// same as in the path before it. The paths are sorted, so this is most of
/// each path. All numbers are little endian. A path that is not UTF-8
/// gives `None`.
fn encode(key: &[u8], modules: u64, entries: &[Entry]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(64 + entries.len() * (Stamp::BYTES + 24));
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&u32::try_from(key.len()).ok()?.to_le_bytes());
    out.extend_from_slice(key);
    out.extend_from_slice(&modules.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u64).to_le_bytes());
    let mut last = "";
    for (path, stamp) in entries {
        let path = path.to_str()?;
        let mut shared = last
            .bytes()
            .zip(path.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        while !path.is_char_boundary(shared) {
            shared -= 1;
        }
        let rest = &path.as_bytes()[shared..];
        out.extend_from_slice(&u16::try_from(shared).ok()?.to_le_bytes());
        out.extend_from_slice(&u16::try_from(rest.len()).ok()?.to_le_bytes());
        out.extend_from_slice(rest);
        out.extend_from_slice(&stamp.to_bytes());
        last = path;
    }
    Some(out)
}

/// The key, the number of modules and the entries of a record.
type Decoded<'a> = (&'a [u8], u64, Vec<(String, Stamp)>);

/// The parts of a record, or `None` if the bytes are not a record.
fn decode(bytes: &[u8]) -> Option<Decoded<'_>> {
    let mut input = Reader { bytes };
    if input.take(MAGIC.len())? != MAGIC {
        return None;
    }
    let key_len = usize::try_from(u32::from_le_bytes(input.array()?)).ok()?;
    let key = input.take(key_len)?;
    let modules = u64::from_le_bytes(input.array()?);
    let count = usize::try_from(u64::from_le_bytes(input.array()?)).ok()?;
    // Each entry has at least a stamp, so a bad count cannot make a huge
    // vector.
    if count > input.bytes.len() / Stamp::BYTES {
        return None;
    }
    let mut entries: Vec<(String, Stamp)> = Vec::with_capacity(count);
    let mut last = String::new();
    for _ in 0..count {
        let shared = usize::from(u16::from_le_bytes(input.array()?));
        let rest = usize::from(u16::from_le_bytes(input.array()?));
        let rest = std::str::from_utf8(input.take(rest)?).ok()?;
        if shared > last.len() || !last.is_char_boundary(shared) {
            return None;
        }
        let mut path = String::with_capacity(shared + rest.len());
        path.push_str(&last[..shared]);
        path.push_str(rest);
        let stamp = Stamp::from_bytes(&input.array()?);
        last.clone_from(&path);
        entries.push((path, stamp));
    }
    input.bytes.is_empty().then_some((key, modules, entries))
}

/// Bytes that [`decode`] reads from the start.
struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if n > self.bytes.len() {
            return None;
        }
        let (head, tail) = self.bytes.split_at(n);
        self.bytes = tail;
        Some(head)
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(dir: &Path, names: &[&str]) -> Vec<Entry> {
        names
            .iter()
            .map(|name| (PathBuf::from(name), Stamp::of(&dir.join(name))))
            .collect()
    }

    #[test]
    fn records_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let list = entries(dir.path(), &["a/b/c", "a/b/d", "a/é", "a/éf", "z"]);
        let bytes = encode(b"key", 7, &list).unwrap();
        let (key, modules, decoded) = decode(&bytes).unwrap();
        assert_eq!((key, modules), (&b"key"[..], 7));
        let names: Vec<&str> = decoded.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(names, ["a/b/c", "a/b/d", "a/é", "a/éf", "z"]);
        assert!(decode(&bytes[..bytes.len() - 1]).is_none());
        let mut extra = bytes.clone();
        extra.push(0);
        assert!(decode(&extra).is_none());
        assert!(decode(b"zanmlc\0\x02").is_none());
    }

    #[test]
    fn a_change_or_another_key_fails_the_check() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("d")).unwrap();
        fs::write(root.join("d/a"), "a").unwrap();
        let list = entries(root, &["d", "d/a", "gone"]);
        save(root, b"k", 3, list);
        assert_eq!(check(root, b"k", 4), Some(3));
        assert_eq!(check(root, b"other", 4), None);

        fs::write(root.join("gone"), "here").unwrap();
        assert_eq!(check(root, b"k", 4), None);
        fs::remove_file(root.join("gone")).unwrap();
        assert_eq!(check(root, b"k", 1), Some(3));

        fs::remove_file(root.join("d/a")).unwrap();
        assert_eq!(check(root, b"k", 4), None);
        forget(root);
        assert!(!root.join(FILE).exists());
    }
}
