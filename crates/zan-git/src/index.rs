//! The git index of a store tree, and the index of a package that zan
//! writes from it.
//!
//! zan reads only an index that it made itself with `read-tree` (see
//! [`crate::tree`]): version 2 or 3, SHA-1, with no extension but `TREE`.
//! For a package it changes only the stat data of each entry and the
//! checksum at the end. The entries, their order and the `TREE`
//! extension stay byte for byte.

use std::fs;
use std::os::unix::fs::MetadataExt;

use sha1::{Digest, Sha1};

/// The length of the SHA-1 checksum at the end of an index.
const HASH: usize = 20;

/// The length of the header: `DIRC`, the version and the entry count.
const HEADER: usize = 12;

/// The length of an entry before its path: the stat data (40 bytes), the
/// object id (20) and the flags (2).
const FIXED: usize = 62;

/// The flags of an entry: assume-valid, extended, and the stage.
const ASSUME_VALID: u16 = 0x8000;
const EXTENDED: u16 = 0x4000;
const STAGE: u16 = 0x3000;
const NAME_MASK: u16 = 0x0fff;

/// The mode of a regular file and of an executable file.
const FILE: u32 = 0o100_644;
const EXEC: u32 = 0o100_755;

/// An index that zan can patch.
#[derive(Debug)]
pub(crate) struct Index {
    bytes: Vec<u8>,
    entries: Vec<Entry>,
}

/// One entry of an [`Index`].
#[derive(Debug, Clone)]
pub(crate) struct Entry {
    /// The offset of the entry in the index.
    start: usize,
    /// The path, with `/` between the parts.
    pub(crate) path: Vec<u8>,
    /// The git mode: `0o100644` or `0o100755` for the files that zan can
    /// copy.
    pub(crate) mode: u32,
    /// The size, as git keeps it: the low 32 bits.
    pub(crate) size: u32,
    /// The time of the last change of the data, in seconds and nanoseconds.
    pub(crate) mtime: (u32, u32),
    /// The object id of the file.
    pub(crate) oid: [u8; HASH],
}

impl Entry {
    /// Whether the entry is a regular file, with or without the execute
    /// bit. Symbolic links and submodules are not.
    pub(crate) fn is_file(&self) -> bool {
        matches!(self.mode, FILE | EXEC)
    }

    /// Whether the entry is an executable file.
    pub(crate) fn is_exec(&self) -> bool {
        self.mode == EXEC
    }
}

/// The stat data of a file, as git keeps it in the index: each number is
/// cut to its low 32 bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stat {
    ctime: (u32, u32),
    mtime: (u32, u32),
    dev: u32,
    ino: u32,
    uid: u32,
    gid: u32,
    size: u32,
}

impl Stat {
    /// The stat data of `meta`, as git's `fill_stat_data` writes it.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "git keeps the low 32 bits of each number"
    )]
    pub(crate) fn of(meta: &fs::Metadata) -> Self {
        Self {
            ctime: (meta.ctime() as u32, meta.ctime_nsec() as u32),
            mtime: (meta.mtime() as u32, meta.mtime_nsec() as u32),
            dev: meta.dev() as u32,
            ino: meta.ino() as u32,
            uid: meta.uid(),
            gid: meta.gid(),
            size: meta.size() as u32,
        }
    }

    /// The time of the last change of the data, in seconds.
    pub(crate) fn mtime_secs(&self) -> u32 {
        self.mtime.0
    }
}

impl Index {
    /// Reads an index. Gives `None` if zan cannot patch it: it is damaged,
    /// it has another version, another hash or an extension that is not
    /// `TREE`, or an entry has a stage, an extended flag or the
    /// assume-valid flag, or an unsafe path.
    pub(crate) fn parse(bytes: Vec<u8>) -> Option<Self> {
        if bytes.len() < HEADER + HASH || &bytes[..4] != b"DIRC" {
            return None;
        }
        let version = be32(&bytes, 4)?;
        if !matches!(version, 2 | 3) {
            return None;
        }
        let body = bytes.len() - HASH;
        if Sha1::digest(&bytes[..body])[..] != bytes[body..] {
            return None;
        }
        let count = usize::try_from(be32(&bytes, 8)?).ok()?;
        // Each entry has at least its fixed part, so a bad count cannot
        // make a huge vector.
        if count > body / FIXED {
            return None;
        }
        let mut entries = Vec::with_capacity(count);
        let mut at = HEADER;
        for _ in 0..count {
            let (entry, next) = read_entry(&bytes[..body], at)?;
            entries.push(entry);
            at = next;
        }
        // Each extension: a signature, a size and the data.
        while at < body {
            let sig = bytes.get(at..at + 4)?;
            let size = usize::try_from(be32(&bytes, at + 4)?).ok()?;
            if sig != b"TREE" {
                return None;
            }
            at = at.checked_add(8 + size)?;
        }
        if at != body {
            return None;
        }
        Some(Self { bytes, entries })
    }

    /// The entries, sorted by path as git keeps them.
    pub(crate) fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The same index with the stat data `stats`, one for each entry in
    /// order, and a new checksum.
    pub(crate) fn with_stats(&self, stats: &[Stat]) -> Vec<u8> {
        assert_eq!(stats.len(), self.entries.len(), "one stat for each entry");
        let mut out = self.bytes.clone();
        for (entry, stat) in self.entries.iter().zip(stats) {
            let s = entry.start;
            // The mode at s + 24 stays: it comes from the tree.
            let words = [
                (0, stat.ctime.0),
                (4, stat.ctime.1),
                (8, stat.mtime.0),
                (12, stat.mtime.1),
                (16, stat.dev),
                (20, stat.ino),
                (28, stat.uid),
                (32, stat.gid),
                (36, stat.size),
            ];
            for (offset, value) in words {
                out[s + offset..s + offset + 4].copy_from_slice(&value.to_be_bytes());
            }
        }
        let body = out.len() - HASH;
        let sum = Sha1::digest(&out[..body]);
        out[body..].copy_from_slice(&sum);
        out
    }
}

/// Reads the entry at `at`. Gives it and the offset of the next entry.
fn read_entry(bytes: &[u8], at: usize) -> Option<(Entry, usize)> {
    let fixed = bytes.get(at..at.checked_add(FIXED)?)?;
    let flags = u16::from_be_bytes([fixed[60], fixed[61]]);
    if flags & (ASSUME_VALID | EXTENDED | STAGE) != 0 {
        return None;
    }
    let rest = bytes.get(at + FIXED..)?;
    let len = rest.iter().position(|&b| b == 0)?;
    let named = usize::from(flags & NAME_MASK);
    if named != usize::from(NAME_MASK) && named != len {
        return None;
    }
    let path = rest[..len].to_vec();
    if !safe_path(&path) {
        return None;
    }
    // The path ends with 1 to 8 NUL bytes, so that the length of the
    // entry is a multiple of 8.
    let next = at + ((FIXED + len + 8) & !7);
    if next > bytes.len() {
        return None;
    }
    let mut oid = [0; HASH];
    oid.copy_from_slice(&fixed[40..60]);
    let entry = Entry {
        start: at,
        path,
        mode: be32(fixed, 24)?,
        size: be32(fixed, 36)?,
        mtime: (be32(fixed, 8)?, be32(fixed, 12)?),
        oid,
    };
    Some((entry, next))
}

/// Whether a path from an index is safe to join to a directory: relative,
/// with no empty part, no `.` or `..` and no `.git`.
fn safe_path(path: &[u8]) -> bool {
    !path.is_empty()
        && path.split(|&b| b == b'/').all(|part| {
            !part.is_empty() && part != b"." && part != b".." && !part.eq_ignore_ascii_case(b".git")
        })
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    let word = bytes.get(at..at + 4)?;
    Some(u32::from_be_bytes([word[0], word[1], word[2], word[3]]))
}

/// The id that git gives to a file with the bytes `data`: the SHA-1 of
/// `blob <length>`, a NUL byte and the bytes.
pub(crate) fn blob_id(data: &[u8]) -> [u8; HASH] {
    let mut hasher = Sha1::new();
    hasher.update(format!("blob {}\0", data.len()).as_bytes());
    hasher.update(data);
    hasher.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An index of version 2 with the entries `(path, mode)`, all with the
    /// object of an empty file, and the extension `ext`.
    fn index(entries: &[(&str, u32)], ext: &[u8]) -> Vec<u8> {
        let mut out = b"DIRC".to_vec();
        out.extend_from_slice(&2u32.to_be_bytes());
        out.extend_from_slice(&u32::try_from(entries.len()).unwrap().to_be_bytes());
        for (path, mode) in entries {
            let start = out.len();
            out.extend_from_slice(&[0; 24]);
            out.extend_from_slice(&mode.to_be_bytes());
            out.extend_from_slice(&[0; 12]);
            out.extend_from_slice(&blob_id(b""));
            out.extend_from_slice(&u16::try_from(path.len()).unwrap().to_be_bytes());
            out.extend_from_slice(path.as_bytes());
            out.push(0);
            while !(out.len() - start).is_multiple_of(8) {
                out.push(0);
            }
        }
        out.extend_from_slice(ext);
        let sum = Sha1::digest(&out);
        out.extend_from_slice(&sum);
        out
    }

    #[test]
    fn the_id_of_an_empty_file_is_the_one_of_git() {
        let want = [
            0xe6, 0x9d, 0xe2, 0x9b, 0xb2, 0xd1, 0xd6, 0x43, 0x4b, 0x8b, 0x29, 0xae, 0x77, 0x5a,
            0xd8, 0xc2, 0xe4, 0x8c, 0x53, 0x91,
        ];
        assert_eq!(blob_id(b""), want);
    }

    #[test]
    fn reads_entries_and_keeps_the_tree_extension() {
        let tree = b"TREE\0\0\0\x04abcd";
        let bytes = index(&[("a.lean", FILE), ("b/run.sh", EXEC)], tree);
        let index = Index::parse(bytes.clone()).unwrap();
        let paths: Vec<&[u8]> = index.entries().iter().map(|e| &e.path[..]).collect();
        assert_eq!(paths, [&b"a.lean"[..], b"b/run.sh"]);
        assert!(index.entries()[1].is_exec());
        let stat = Stat {
            ctime: (1, 2),
            mtime: (3, 4),
            dev: 5,
            ino: 6,
            uid: 7,
            gid: 8,
            size: 9,
        };
        let out = index.with_stats(&[stat, stat]);
        assert_eq!(out.len(), bytes.len());
        assert!(out.windows(tree.len()).any(|w| w == tree));
        let again = Index::parse(out).unwrap();
        assert_eq!(again.entries()[0].mtime, (3, 4));
        assert_eq!(again.entries()[1].size, 9);
        assert_eq!(again.entries()[1].mode, EXEC);
    }

    #[test]
    fn refuses_what_zan_did_not_write() {
        let good = index(&[("a", FILE)], b"");
        assert!(Index::parse(good.clone()).is_some());
        let mut bad_sum = good.clone();
        *bad_sum.last_mut().unwrap() ^= 1;
        assert!(Index::parse(bad_sum).is_none());
        // A count that is too large, with a good sum.
        let mut many = good.clone();
        let body = many.len() - HASH;
        many[8..12].fill(0xff);
        let sum = Sha1::digest(&many[..body]);
        many[body..].copy_from_slice(&sum);
        assert!(Index::parse(many).is_none());
        // git writes zeros in place of the sum with `index.skipHash`.
        let mut zeros = good.clone();
        let body = zeros.len() - HASH;
        zeros[body..].fill(0);
        assert!(Index::parse(zeros).is_none());
        assert!(Index::parse(index(&[("a", FILE)], b"UNTR\0\0\0\0")).is_none());
        assert!(Index::parse(index(&[("a", FILE)], b"link\0\0\0\0")).is_none());
        for path in ["../a", "a//b", ".git/config", "a/.GIT/x", "./a"] {
            assert!(
                Index::parse(index(&[(path, FILE)], b"")).is_none(),
                "{path}"
            );
        }
        let mut v4 = good;
        v4[7] = 4;
        let body = v4.len() - HASH;
        let sum = Sha1::digest(&v4[..body]);
        v4[body..].copy_from_slice(&sum);
        assert!(Index::parse(v4).is_none());
    }
}
