//! Lean's runtime hash functions.
//!
//! These are ports of `hash_str` in `src/runtime/hash.cpp` and of
//! `lean_uint64_mix_hash` in `src/include/lean/lean.h`.

const M: u64 = 0xc6a4_a793_5bd1_e995;
const R: u32 = 47;

/// The seed that Lean uses for `String` and `ByteArray` hashes.
pub const SEED: u64 = 11;

/// MurmurHash64A, as Lean's runtime computes it.
///
/// Lean reads the 8-byte blocks in little-endian order. All platforms that
/// Lean supports are little-endian, so this function always does the same.
pub fn murmur64a(data: &[u8], seed: u64) -> u64 {
    let len = data.len() as u64;
    let mut h = seed ^ len.wrapping_mul(M);

    let (blocks, tail) = data.as_chunks::<8>();
    for block in blocks {
        let mut k = u64::from_le_bytes(*block);
        k = k.wrapping_mul(M);
        k ^= k >> R;
        k = k.wrapping_mul(M);
        h ^= k;
        h = h.wrapping_mul(M);
    }

    if !tail.is_empty() {
        for (i, &b) in tail.iter().enumerate() {
            h ^= u64::from(b) << (8 * i);
        }
        h = h.wrapping_mul(M);
    }

    h ^= h >> R;
    h = h.wrapping_mul(M);
    h ^= h >> R;
    h
}

/// Lean's `mixHash`.
///
/// This is not the MurmurHash64A block step. The second multiplication is an
/// XOR with the constant, as in `lean_uint64_mix_hash`.
pub const fn mix(h: u64, k: u64) -> u64 {
    let mut k = k.wrapping_mul(M);
    k ^= k >> R;
    k ^= M;
    let h = h ^ k;
    h.wrapping_mul(M)
}

/// Lean's `hash` for a `String`: MurmurHash64A of the UTF-8 bytes, seed 11.
pub fn str_hash(s: &str) -> u64 {
    murmur64a(s.as_bytes(), SEED)
}

/// Lean's `hash` for a `ByteArray`: MurmurHash64A of the bytes, seed 11.
pub fn bytes_hash(b: &[u8]) -> u64 {
    murmur64a(b, SEED)
}

/// Lean's `hash` for a `Bool`.
pub const fn bool_hash(b: bool) -> u64 {
    if b { 11 } else { 13 }
}

/// Lean's `hash` for an `Option`, given the hash of the value if there is one.
pub const fn option_hash(value: Option<u64>) -> u64 {
    match value {
        None => 11,
        Some(h) => mix(h, 13),
    }
}

/// Lean's `hash` for a `List` or an `Array`, given the hashes of the items.
pub fn list_hash(items: impl IntoIterator<Item = u64>) -> u64 {
    items.into_iter().fold(7, mix)
}

/// A component of a Lean `Name`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamePart<'a> {
    /// A string component, as in `.str p s`.
    Str(&'a str),
    /// A number component, as in `.num p n`.
    Num(u128),
}

/// The hash of `Name.anonymous`.
pub const ANONYMOUS_NAME_HASH: u64 = 1723;

/// Lean's `Name.hash`, given the components from the root.
///
/// A number component that does not fit in a `UInt64` hashes as 17, as in Lean.
pub fn name_hash<'a>(parts: impl IntoIterator<Item = NamePart<'a>>) -> u64 {
    parts
        .into_iter()
        .fold(ANONYMOUS_NAME_HASH, |h, part| match part {
            NamePart::Str(s) => mix(h, str_hash(s)),
            NamePart::Num(n) => mix(h, u64::try_from(n).unwrap_or(17)),
        })
}

/// Lean's `Name.hash` for a dotted name such as `TAOCP.Basic`.
///
/// Each component is a string. This function does not handle escaped names
/// such as `«a.b»`.
pub fn dotted_name_hash(name: &str) -> u64 {
    if name.is_empty() {
        return ANONYMOUS_NAME_HASH;
    }
    name_hash(name.split('.').map(NamePart::Str))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_input() {
        // h = 11 ^ 0, then the final mix only.
        let mut h: u64 = 11;
        h ^= h >> R;
        h = h.wrapping_mul(M);
        h ^= h >> R;
        assert_eq!(murmur64a(b"", 11), h);
    }

    #[test]
    fn every_tail_length_is_distinct() {
        let data = b"0123456789abcdef";
        let mut seen = std::collections::HashSet::new();
        for n in 0..=data.len() {
            assert!(seen.insert(murmur64a(&data[..n], SEED)), "length {n}");
        }
    }

    #[test]
    fn bool_and_option() {
        assert_eq!(bool_hash(true), 11);
        assert_eq!(bool_hash(false), 13);
        assert_eq!(option_hash(None), 11);
        assert_eq!(option_hash(Some(5)), mix(5, 13));
    }

    #[test]
    fn list_folds_from_seven() {
        assert_eq!(list_hash([]), 7);
        assert_eq!(list_hash([1, 2]), mix(mix(7, 1), 2));
    }

    #[test]
    fn names() {
        assert_eq!(dotted_name_hash(""), 1723);
        assert_eq!(
            dotted_name_hash("TAOCP.Basic"),
            mix(mix(1723, str_hash("TAOCP")), str_hash("Basic"))
        );
        assert_eq!(
            name_hash([NamePart::Str("a"), NamePart::Num(3)]),
            mix(mix(1723, str_hash("a")), 3)
        );
        assert_eq!(
            name_hash([NamePart::Num(u128::from(u64::MAX) + 1)]),
            mix(1723, 17)
        );
    }
}
