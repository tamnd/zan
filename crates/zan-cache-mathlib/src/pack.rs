//! The `.hash` files of a build tree in one file.
//!
//! The tree of Mathlib has about 61,000 `.hash` files of about 20 bytes.
//! Lake writes them in place, so each link into a project copies them.
//! When they are not in the page cache, these reads take most of a link:
//! on ext4 a cold link took 12 s, and the threads spent 36 s on the
//! `.hash` files. So zan also writes all of them into one file at the root
//! of the tree, [`PACK`], when it builds the tree. A link reads that file
//! one time.
//! For the pack, zan reads the `.hash` files of each module right after
//! `leantar` unpacks the module, while the files are still in memory.
//!
//! The file starts with [`MAGIC`] and the id of its tree, so that zan does
//! not use a pack that was copied from another tree. Then each entry has
//! the path relative to the tree, with `/` between its parts, and the
//! bytes of the file. The id, each path and each file have their length
//! first, in 4 bytes, little endian. The last 32 bytes are the BLAKE3 hash
//! of all bytes before them. A pack that does not match its hash or its
//! tree is damaged, and zan then reads the single files.
//!
//! Each path must be relative, with no `..`, and end in `.hash`. zan only
//! looks up the paths of the tree in a pack. It never opens or writes a
//! path that it read from a pack.
//!
//! A tree from an older zan has no pack, and its links read the single
//! files.

use std::collections::HashMap;
use std::fs;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

/// The file of the pack, relative to the tree.
pub(crate) const PACK: &str = "zan-hashes-v1";

/// The first bytes of a pack.
const MAGIC: &[u8] = b"zan hashes v1\n";

/// The length of the BLAKE3 hash at the end of a pack.
const HASH_LEN: usize = 32;

/// The `.hash` files of a tree, from its [`PACK`].
#[derive(Debug)]
pub(crate) struct Pack {
    /// The text of the pack.
    bytes: Vec<u8>,
    /// Where the bytes of each file are in `bytes`, by the path of the
    /// file relative to the tree.
    files: HashMap<PathBuf, Range<usize>>,
}

impl Pack {
    /// Read the pack of the tree `id` at `tree`. The result is `None` when
    /// the tree has no pack, or when zan cannot read it or it is damaged.
    pub(crate) fn read(tree: &Path, id: &str) -> Option<Self> {
        Self::parse(fs::read(tree.join(PACK)).ok()?, id)
    }

    /// The pack of the tree `id` with the text `bytes`, or `None` if the
    /// text is damaged or is the pack of another tree.
    pub(crate) fn parse(bytes: Vec<u8>, id: &str) -> Option<Self> {
        let end = bytes.len().checked_sub(HASH_LEN)?;
        if !bytes.starts_with(MAGIC) || end < MAGIC.len() {
            return None;
        }
        if blake3::hash(&bytes[..end]).as_bytes()[..] != bytes[end..] {
            return None;
        }
        let mut at = MAGIC.len();
        if bytes[field(&bytes[..end], &mut at)?] != *id.as_bytes() {
            return None;
        }
        let mut files = HashMap::new();
        while at < end {
            let path = field(&bytes[..end], &mut at)?;
            let path = parse_path(std::str::from_utf8(&bytes[path]).ok()?)?;
            let data = field(&bytes[..end], &mut at)?;
            if files.insert(path, data).is_some() {
                return None;
            }
        }
        Some(Self { bytes, files })
    }

    /// The bytes of the file at `path`, relative to the tree.
    pub(crate) fn get(&self, path: &Path) -> Option<&[u8]> {
        self.files.get(path).map(|range| &self.bytes[range.clone()])
    }

    /// The number of files.
    pub(crate) fn len(&self) -> usize {
        self.files.len()
    }
}

/// Read one field at `at` in `bytes`: a length of 4 bytes and as many
/// bytes. The result is where the bytes are, and `at` moves past them.
fn field(bytes: &[u8], at: &mut usize) -> Option<Range<usize>> {
    let len_end = at.checked_add(4)?;
    let len: [u8; 4] = bytes.get(*at..len_end)?.try_into().ok()?;
    let end = len_end.checked_add(usize::try_from(u32::from_le_bytes(len)).ok()?)?;
    if end > bytes.len() {
        return None;
    }
    *at = end;
    Some(len_end..end)
}

/// The path of a file in a pack, with `/` between its parts. Each part
/// must be a plain name, so that the path cannot leave the tree, and the
/// path must end in `.hash`.
fn parse_path(text: &str) -> Option<PathBuf> {
    let mut path = PathBuf::with_capacity(text.len());
    for part in text.split('/') {
        if part.is_empty() || part == "." || part == ".." || part.contains('\\') {
            return None;
        }
        path.push(part);
    }
    is_hash(&path).then_some(path)
}

/// The file name of `path` ends in `.hash`, and there is a name before it.
fn is_hash(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "hash")
}

/// The path relative to the tree with `/` between its parts, or `None` if
/// a part is not a plain name in UTF-8 or the path does not end in
/// `.hash`.
fn path_text(path: &Path) -> Option<String> {
    if !is_hash(path) {
        return None;
    }
    let mut parts = Vec::new();
    for component in path.components() {
        let Component::Normal(part) = component else {
            return None;
        };
        let part = part.to_str()?;
        if part.contains('/') || part.contains('\\') {
            return None;
        }
        parts.push(part);
    }
    Some(parts.join("/"))
}

/// The text of the pack of the tree `id` with `files`: each path,
/// relative to the tree, with the bytes of the file. The result is `None`
/// if zan cannot write a path or a length in the pack. The tree then has
/// no pack.
pub(crate) fn encode(id: &str, files: &[(PathBuf, Vec<u8>)]) -> Option<Vec<u8>> {
    // The size of the pack, so that the bytes grow only one time. A path
    // in the pack is about as long as the path here.
    let size = files
        .iter()
        .map(|(path, data)| 8 + path.as_os_str().len() + data.len());
    let mut bytes = Vec::with_capacity(MAGIC.len() + 4 + id.len() + size.sum::<usize>() + HASH_LEN);
    bytes.extend_from_slice(MAGIC);
    put(&mut bytes, id.as_bytes())?;
    for (path, data) in files {
        put(&mut bytes, path_text(path)?.as_bytes())?;
        put(&mut bytes, data)?;
    }
    let hash = blake3::hash(&bytes);
    bytes.extend_from_slice(hash.as_bytes());
    Some(bytes)
}

/// Add the length of `part` and `part` to `bytes`.
fn put(bytes: &mut Vec<u8>, part: &[u8]) -> Option<()> {
    bytes.extend_from_slice(&u32::try_from(part.len()).ok()?.to_le_bytes());
    bytes.extend_from_slice(part);
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0123abcd";

    fn files() -> Vec<(PathBuf, Vec<u8>)> {
        vec![
            (
                PathBuf::from(".lake/packages/mathlib/.lake/build/lib/lean/Mathlib/A.olean.hash"),
                b"12345678901234567890".to_vec(),
            ),
            (PathBuf::from("b/C.ilean.hash"), Vec::new()),
        ]
    }

    /// A pack of the tree [`ID`] with `body` after the id, with the right
    /// hash at the end.
    fn sealed(body: &[u8]) -> Vec<u8> {
        let mut bytes = MAGIC.to_vec();
        put(&mut bytes, ID.as_bytes()).unwrap();
        bytes.extend_from_slice(body);
        let hash = blake3::hash(&bytes);
        bytes.extend_from_slice(hash.as_bytes());
        bytes
    }

    fn entry(path: &str, data: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        put(&mut bytes, path.as_bytes()).unwrap();
        put(&mut bytes, data).unwrap();
        bytes
    }

    #[test]
    fn a_pack_gives_back_each_file() {
        let pack = Pack::parse(encode(ID, &files()).unwrap(), ID).unwrap();
        assert_eq!(pack.len(), 2);
        for (path, data) in files() {
            assert_eq!(pack.get(&path), Some(&data[..]), "{}", path.display());
        }
        assert_eq!(pack.get(Path::new("b/D.ilean.hash")), None);
    }

    #[test]
    fn a_pack_with_no_files_is_valid() {
        assert_eq!(Pack::parse(encode(ID, &[]).unwrap(), ID).unwrap().len(), 0);
    }

    #[test]
    fn the_pack_of_another_tree_is_not_used() {
        let bytes = encode(ID, &files()).unwrap();
        assert!(Pack::parse(bytes.clone(), "0123abce").is_none());
        assert!(Pack::parse(bytes, "0123abc").is_none());
    }

    #[test]
    fn a_changed_or_short_pack_is_damaged() {
        let bytes = encode(ID, &files()).unwrap();
        for at in [0, MAGIC.len() + 2, bytes.len() / 2, bytes.len() - 1] {
            let mut changed = bytes.clone();
            changed[at] ^= 1;
            assert!(Pack::parse(changed, ID).is_none(), "byte {at}");
        }
        for len in [0, 10, MAGIC.len() + HASH_LEN - 1, bytes.len() - 1] {
            assert!(
                Pack::parse(bytes[..len].to_vec(), ID).is_none(),
                "length {len}"
            );
        }
    }

    // The hash at the end matches, but the entries are wrong.
    #[test]
    fn a_pack_with_wrong_entries_is_damaged() {
        let good = entry("a/B.olean.hash", b"1");
        assert!(Pack::parse(sealed(&good), ID).is_some());
        for bad in [
            entry("../B.olean.hash", b"1"),
            entry("a/../B.olean.hash", b"1"),
            entry("/a/B.olean.hash", b"1"),
            entry("a//B.olean.hash", b"1"),
            entry("a\\B.olean.hash", b"1"),
            entry("a/B.olean", b"1"),
            entry("", b"1"),
            [&good[..], &good[..]].concat(),
            good[..good.len() - 1].to_vec(),
        ] {
            assert!(Pack::parse(sealed(&bad), ID).is_none());
        }
    }

    #[test]
    fn a_path_that_zan_cannot_write_gives_no_pack() {
        for path in ["../a.hash", "/a.hash", "a/B.olean", ""] {
            assert!(encode(ID, &[(PathBuf::from(path), Vec::new())]).is_none());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_path_that_is_not_utf8_gives_no_pack() {
        use std::os::unix::ffi::OsStrExt;
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(b"a/\xff.hash"));
        assert!(encode(ID, &[(path, Vec::new())]).is_none());
    }
}
