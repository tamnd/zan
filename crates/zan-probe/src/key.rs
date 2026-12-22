//! The cache key of one probe result (spec 8.6.3).

use std::collections::BTreeMap;
use std::path::Path;

/// The inputs that decide the probe's output.
///
/// Two loads with the same inputs give the same output, so zan can use the
/// output of the first load for the second.
#[derive(Debug, Clone)]
pub(crate) struct KeyInputs<'a> {
    pub(crate) epoch: u8,
    pub(crate) source_hash: blake3::Hash,
    pub(crate) githash: &'a str,
    pub(crate) platform: &'a str,
    pub(crate) package_dir: &'a Path,
    pub(crate) idx: u32,
    pub(crate) name: &'a str,
    pub(crate) lakefile: &'a [u8],
    /// Each file of each local import: its path and the hash of its bytes,
    /// or `None` for a file that does not exist.
    pub(crate) imports: &'a [(String, Option<blake3::Hash>)],
    pub(crate) options: &'a BTreeMap<String, String>,
    pub(crate) lean_path: &'a str,
}

impl KeyInputs<'_> {
    /// The key as 64 hex digits.
    ///
    /// Each field goes into the hash with its length in front, so that the
    /// bytes of one field cannot move into the next one.
    pub(crate) fn key(&self) -> String {
        let mut h = blake3::Hasher::new();
        field(&mut h, crate::SCHEMA.as_bytes());
        field(&mut h, &[self.epoch]);
        field(&mut h, self.source_hash.as_bytes());
        field(&mut h, self.githash.as_bytes());
        field(&mut h, self.platform.as_bytes());
        field(&mut h, self.package_dir.as_os_str().as_encoded_bytes());
        field(&mut h, &self.idx.to_le_bytes());
        field(&mut h, self.name.as_bytes());
        field(&mut h, self.lakefile);
        field(&mut h, &(self.imports.len() as u64).to_le_bytes());
        for (path, hash) in self.imports {
            field(&mut h, path.as_bytes());
            match hash {
                Some(hash) => field(&mut h, hash.as_bytes()),
                None => field(&mut h, &[]),
            }
        }
        // A `BTreeMap` iterates in key order, so `-K b=1 -K a=2` and
        // `-K a=2 -K b=1` give one key.
        field(&mut h, &(self.options.len() as u64).to_le_bytes());
        for (k, v) in self.options {
            field(&mut h, k.as_bytes());
            field(&mut h, v.as_bytes());
        }
        field(&mut h, self.lean_path.as_bytes());
        h.finalize().to_hex().to_string()
    }
}

fn field(h: &mut blake3::Hasher, bytes: &[u8]) {
    h.update(&(bytes.len() as u64).to_le_bytes());
    h.update(bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    static NO_OPTIONS: BTreeMap<String, String> = BTreeMap::new();

    fn base() -> KeyInputs<'static> {
        KeyInputs {
            epoch: 1,
            source_hash: blake3::hash(b"source"),
            githash: "f0762daa887268d43a6198ba4c4eed7f8e3ad59b",
            platform: "x86_64-linux",
            package_dir: Path::new("/w"),
            idx: 0,
            name: "",
            lakefile: b"import Lake",
            imports: &[],
            options: &NO_OPTIONS,
            lean_path: "",
        }
    }

    #[test]
    fn each_input_changes_the_key() {
        let key = base().key();
        assert_eq!(key.len(), 64);
        assert_eq!(key, base().key());
        let options: BTreeMap<_, _> = [("a".to_owned(), "1".to_owned())].into();
        let imports = [("/w/A.olean".to_owned(), Some(blake3::hash(b"x")))];
        let absent = [("/w/A.olean".to_owned(), None)];
        let mut changed = Vec::new();
        let mut k = base();
        k.epoch = 2;
        changed.push(k.key());
        let mut k = base();
        k.source_hash = blake3::hash(b"other");
        changed.push(k.key());
        let mut k = base();
        k.githash = "0000000000000000000000000000000000000000";
        changed.push(k.key());
        let mut k = base();
        k.platform = "aarch64-macos";
        changed.push(k.key());
        let mut k = base();
        k.package_dir = Path::new("/v");
        changed.push(k.key());
        let mut k = base();
        k.idx = 3;
        changed.push(k.key());
        let mut k = base();
        k.name = "batteries";
        changed.push(k.key());
        let mut k = base();
        k.lakefile = b"import Lake\n";
        changed.push(k.key());
        let mut k = base();
        k.imports = &imports;
        changed.push(k.key());
        let mut k = base();
        k.imports = &absent;
        changed.push(k.key());
        let mut k = base();
        k.options = &options;
        changed.push(k.key());
        let mut k = base();
        k.lean_path = "/w/.lake/build/lib/lean";
        changed.push(k.key());
        for (i, other) in changed.iter().enumerate() {
            assert_ne!(*other, key, "input {i}");
        }
        // A file that is there and a file that is not give two keys.
        assert_ne!(changed[8], changed[9]);
    }

    #[test]
    fn fields_do_not_run_together() {
        let a: BTreeMap<_, _> = [("ab".to_owned(), "c".to_owned())].into();
        let b: BTreeMap<_, _> = [("a".to_owned(), "bc".to_owned())].into();
        let mut ka = base();
        ka.options = &a;
        let mut kb = base();
        kb.options = &b;
        assert_ne!(ka.key(), kb.key());
    }
}
