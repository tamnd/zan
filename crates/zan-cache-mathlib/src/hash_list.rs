//! The module hashes of a full `get`, saved for the commits of the
//! packages.
//!
//! A full `get` reads each source of Mathlib and its packages to compute
//! the hashes: about 9,200 files, which take 0.17 s on a 4-core Linux
//! host. The hashes depend only on the bytes of these files and on the
//! entry of the search path that has each library. When each package that
//! has a library is a clean clone at the commit of the manifest, the
//! commits give the bytes. zan then saves the hashes in a file in the
//! store, and a later `get` with the same commits reads that file in place
//! of the sources.
//!
//! The caller says which clones are clean, for example the clones that
//! `zan new` made in the same run (see [`crate::Options::clean`]). zan
//! does not check the files itself, because that costs as much as the
//! hashes.
//!
//! The key of a list has the version of zan and of these rules, the cache
//! key of the Mathlib checkout ([`Key`]), the root hash, the toolchain of
//! the project, and for each root of the cache the entry of the search
//! path that has it, with the commit of that entry. The name of the file is a hash of the
//! key. The file has the full key, and zan compares it byte by byte.

use std::fs;
use std::path::{Component, Path, PathBuf};

use zan_hash::bytes_hash;
use zan_imports::{Name, Part};

use crate::error::Error;
use crate::hash::{Hashes, Module, root_hash};
use crate::key::Key;
use crate::project::{Project, TOOLCHAIN};

/// The directory of the lists in the `index-v1` bucket of the store.
pub const DIR: &str = "mathlib-hashes";

/// The version of the rules that give the hashes and the names of the
/// `.ltar` files. Change it when a change of zan gives other hashes for
/// the same files. Version 2 reads the generation and the roots from the
/// checkout: version 1 took generation 5 for each Mathlib.
const RULES: u64 = 2;

/// The first bytes of a list. The last byte is the version of the format.
const MAGIC: &[u8; 8] = b"zanmlh\0\x01";

/// The key of the list for `project`, or `None` if a root of the cache is
/// in an entry of the search path that is not in `clean` at the commit of
/// the manifest. `clean` has the directory of each clean clone, relative to
/// the project, and its commit.
pub(crate) fn key(
    project: &Project,
    clean: &[(PathBuf, String)],
) -> Result<Option<Vec<u8>>, Error> {
    let mathlib = project.root().join(project.mathlib_dir());
    let cache_key = Key::read(&mathlib)?;
    let mut parts: Vec<Vec<u8>> = vec![
        env!("CARGO_PKG_VERSION").as_bytes().to_vec(),
        RULES.to_le_bytes().to_vec(),
        cache_key.generation.to_le_bytes().to_vec(),
        cache_key.roots.join("\0").into_bytes(),
    ];
    for root in &cache_key.roots {
        let Some(entry) = project.source_dir(&Name::from_strs([root.as_str()])) else {
            parts.push(root.as_bytes().to_vec());
            continue;
        };
        let Some(rev) = project.git_rev(entry) else {
            return Ok(None);
        };
        let entry_parts = normal(entry);
        let is_clean = clean
            .iter()
            .any(|(dir, commit)| commit == rev && entry_parts.starts_with(normal(dir)));
        if !is_clean {
            return Ok(None);
        }
        let Some(entry) = entry.to_str() else {
            return Ok(None);
        };
        parts.push(format!("{root}\0{entry}\0{rev}").into_bytes());
    }
    let root = root_hash(&mathlib, cache_key.generation)?;
    parts.push(root.to_le_bytes().to_vec());
    let toolchain = project.root().join(TOOLCHAIN);
    let toolchain = fs::read(&toolchain).map_err(|e| Error::io("read", &toolchain, e))?;
    parts.push(toolchain.trim_ascii().to_vec());
    let mut key = Vec::new();
    for part in &parts {
        key.extend_from_slice(&(part.len() as u64).to_le_bytes());
        key.extend_from_slice(part);
    }
    Ok(Some(key))
}

/// The path without `.` parts, so that `./a` and `a` compare equal.
fn normal(path: &Path) -> PathBuf {
    path.components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect()
}

/// The file of the list with `key` in `dir`.
fn file(dir: &Path, key: &[u8]) -> PathBuf {
    dir.join(format!("{:016x}", bytes_hash(key)))
}

/// The saved list with `key`, if there is one and it is whole.
pub(crate) fn load(dir: &Path, key: &[u8]) -> Option<Hashes> {
    let bytes = fs::read(file(dir, key)).ok()?;
    decode(&bytes, key)
}

/// Save the list. A list that zan cannot write only means that the next
/// `get` computes the hashes again.
pub(crate) fn save(dir: &Path, key: &[u8], hashes: &Hashes) {
    let Some(bytes) = encode(key, hashes) else {
        return;
    };
    if fs::create_dir_all(dir).is_ok() {
        let _ = zan_fs::write_atomic(&file(dir, key), &bytes);
    }
}

/// The list as bytes:
///
/// ```text
/// magic            8 bytes
/// key              u32 length, then the bytes
/// modules          u32 count, then for each: name, hash u64
/// missing sources  u32 count, then for each: u32 length, UTF-8 path
/// uncovered roots  u32 count, then for each: name
/// name             shared u8, rest u8, then for each part of the rest:
///                  kind u8 (0 string, 1 number), u32 length, bytes
/// ```
///
/// `shared` is the number of parts at the start of the name that are the
/// same as in the name before it in the same list. The modules are sorted
/// by name, so this is most of each name. All numbers are little endian. A
/// path that is not UTF-8 or a name with more than 255 parts gives `None`.
fn encode(key: &[u8], hashes: &Hashes) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(32 * hashes.modules.len() + key.len() + 64);
    out.extend_from_slice(MAGIC);
    put_bytes(&mut out, key)?;
    put_len(&mut out, hashes.modules.len())?;
    let mut last: &[Part] = &[];
    for module in &hashes.modules {
        put_name(&mut out, &module.name, last)?;
        out.extend_from_slice(&module.hash.to_le_bytes());
        last = module.name.parts();
    }
    put_len(&mut out, hashes.missing_sources.len())?;
    for path in &hashes.missing_sources {
        put_bytes(&mut out, path.to_str()?.as_bytes())?;
    }
    put_len(&mut out, hashes.uncovered.len())?;
    let mut last: &[Part] = &[];
    for name in &hashes.uncovered {
        put_name(&mut out, name, last)?;
        last = name.parts();
    }
    Some(out)
}

fn put_len(out: &mut Vec<u8>, len: usize) -> Option<()> {
    out.extend_from_slice(&u32::try_from(len).ok()?.to_le_bytes());
    Some(())
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> Option<()> {
    put_len(out, bytes.len())?;
    out.extend_from_slice(bytes);
    Some(())
}

fn put_name(out: &mut Vec<u8>, name: &Name, last: &[Part]) -> Option<()> {
    let parts = name.parts();
    let shared = parts.iter().zip(last).take_while(|(a, b)| a == b).count();
    out.push(u8::try_from(shared).ok()?);
    out.push(u8::try_from(parts.len() - shared).ok()?);
    for part in &parts[shared..] {
        let (kind, text) = match part {
            Part::Str(text) => (0, text),
            Part::Num(text) => (1, text),
        };
        out.push(kind);
        put_bytes(out, text.as_bytes())?;
    }
    Some(())
}

/// The list from [`encode`], if its key is `key`.
fn decode(bytes: &[u8], key: &[u8]) -> Option<Hashes> {
    let mut r = Reader { bytes };
    if r.take(MAGIC.len())? != MAGIC || r.bytes_field()? != key {
        return None;
    }
    let mut hashes = Hashes::default();
    let count = r.len()?;
    hashes.modules.reserve(count.min(bytes.len()));
    let mut last: Vec<Part> = Vec::new();
    for _ in 0..count {
        let name = r.name(&last)?;
        let hash = u64::from_le_bytes(r.array()?);
        last = name.parts().to_vec();
        hashes.modules.push(Module { name, hash });
    }
    for _ in 0..r.len()? {
        let path = std::str::from_utf8(r.bytes_field()?).ok()?;
        hashes.missing_sources.push(PathBuf::from(path));
    }
    let mut last: Vec<Part> = Vec::new();
    for _ in 0..r.len()? {
        let name = r.name(&last)?;
        last = name.parts().to_vec();
        hashes.uncovered.push(name);
    }
    r.bytes.is_empty().then_some(hashes)
}

/// Reads the fields of [`encode`] from the front of `bytes`.
struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.bytes.len() < n {
            return None;
        }
        let (head, rest) = self.bytes.split_at(n);
        self.bytes = rest;
        Some(head)
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }

    fn len(&mut self) -> Option<usize> {
        usize::try_from(u32::from_le_bytes(self.array()?)).ok()
    }

    fn bytes_field(&mut self) -> Option<&'a [u8]> {
        let n = self.len()?;
        self.take(n)
    }

    fn name(&mut self, last: &[Part]) -> Option<Name> {
        let [shared, rest] = self.array()?;
        let mut parts = last.get(..usize::from(shared))?.to_vec();
        for _ in 0..rest {
            let [kind] = self.array()?;
            let text = std::str::from_utf8(self.bytes_field()?).ok()?.to_owned();
            parts.push(match kind {
                0 => Part::Str(text),
                1 => Part::Num(text),
                _ => return None,
            });
        }
        Some(Name::from_parts(parts))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hashes() -> Hashes {
        let num = Name::from_parts(vec![
            Part::Str("Mathlib".to_owned()),
            Part::Num("2".to_owned()),
        ]);
        Hashes {
            modules: vec![
                Module {
                    name: Name::from_strs(["Mathlib"]),
                    hash: 1,
                },
                Module { name: num, hash: 2 },
                Module {
                    name: Name::from_strs(["Mathlib", "A", "B"]),
                    hash: u64::MAX,
                },
                Module {
                    name: Name::from_strs(["Mathlib", "A", "C"]),
                    hash: 3,
                },
            ],
            missing_sources: vec![PathBuf::from(".lake/packages/x/X.lean")],
            uncovered: vec![Name::from_strs(["Mathlib", "Z"])],
        }
    }

    #[test]
    fn lists_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let want = hashes();
        save(dir.path(), b"key", &want);
        let got = load(dir.path(), b"key").unwrap();
        assert_eq!(got.modules, want.modules);
        assert_eq!(got.missing_sources, want.missing_sources);
        assert_eq!(got.uncovered, want.uncovered);
        // Another key has no list.
        assert!(load(dir.path(), b"other").is_none());
    }

    #[test]
    fn a_damaged_list_or_another_key_is_not_used() {
        let bytes = encode(b"key", &hashes()).unwrap();
        assert!(decode(&bytes, b"key").is_some());
        assert!(decode(&bytes, b"kez").is_none());
        for n in [0, 9, bytes.len() / 2, bytes.len() - 1] {
            assert!(decode(&bytes[..n], b"key").is_none(), "{n}");
        }
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(decode(&longer, b"key").is_none());
        // The same file name for another key: the key in the file counts.
        let dir = tempfile::tempdir().unwrap();
        fs::write(file(dir.path(), b"other"), bytes).unwrap();
        assert!(load(dir.path(), b"other").is_none());
    }
}
