//! Lake's trace hashes, ported to Rust.
//!
//! Lake decides if a module is up to date with 64-bit hashes. They are built
//! from Lean's MurmurHash64A (seed 11) and Lean's `mixHash`. zan must compute
//! the same values bit for bit, so that Lake and zan agree on each trace.
//!
//! The values in this crate were checked against `.hash` and `.trace` files
//! that Lake wrote. See `tests/lake_golden.rs`.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

mod murmur;

pub use murmur::{
    ANONYMOUS_NAME_HASH, NamePart, SEED, bool_hash, bytes_hash, dotted_name_hash, list_hash, mix,
    murmur64a, name_hash, option_hash, str_hash,
};

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

/// A Lake `Hash`: a 64-bit trace hash.
///
/// The text form is 16 lowercase hex digits with leading zeros, as in the
/// `.hash` files and in `.trace` files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Hash(pub u64);

impl Hash {
    /// `Hash.nil`: the hash of a trace with no inputs.
    pub const NIL: Hash = Hash(1723);

    /// `Hash.mix`: add the hash `other` to this hash.
    #[must_use]
    pub const fn mix(self, other: Hash) -> Hash {
        Hash(mix(self.0, other.0))
    }

    /// `Hash.ofHashable`: the hash of a value with the Lean hash `h`.
    pub const fn of_hashable(h: u64) -> Hash {
        Hash(mix(Self::NIL.0, h))
    }

    /// `Hash.ofString`: the hash of a string, with no change to line endings.
    pub fn of_str(s: &str) -> Hash {
        Self::of_hashable(str_hash(s))
    }

    /// `Hash.ofText`: the hash of text after each CRLF changes to LF.
    ///
    /// Lake uses this for `.lean` files and other text inputs.
    pub fn of_text(text: &[u8]) -> Hash {
        Self::of_bytes(&crlf_to_lf(text))
    }

    /// `Hash.ofByteArray`: the hash of the bytes of a file.
    ///
    /// Lake uses this for artifacts such as `.olean`, `.ilean`, `.c` and `.o`.
    /// The `.hash` file next to an artifact holds this value.
    pub fn of_bytes(bytes: &[u8]) -> Hash {
        Self::of_hashable(bytes_hash(bytes))
    }

    /// `Hash.ofHex?`: parse exactly 16 lowercase hex digits.
    ///
    /// Lake accepts lowercase digits only: in `isHex` (`Lake/Util/String.lean`),
    /// the branch for `'A'..'F'` comes after a test that is false for every
    /// uppercase letter. So an uppercase digit, any other character, or any
    /// other length gives `None`. Lake reads `depHash`, `.hash` files and
    /// artifact names with this rule.
    pub fn parse_hex(s: &str) -> Option<Hash> {
        if s.len() != 16 || !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return None;
        }
        u64::from_str_radix(s, 16).ok().map(Hash)
    }

    /// Fold the hashes of child traces into one trace hash.
    ///
    /// This is how Lake computes the hash of a `BuildTrace` node: start from
    /// [`Hash::NIL`] and mix each input in order.
    pub fn of_inputs(inputs: impl IntoIterator<Item = Hash>) -> Hash {
        inputs.into_iter().fold(Self::NIL, Hash::mix)
    }
}

impl fmt::Display for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

/// The error for text that is not a Lake hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidHash;

impl fmt::Display for InvalidHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a Lake hash has exactly 16 lowercase hex digits")
    }
}

impl std::error::Error for InvalidHash {}

impl FromStr for Hash {
    type Err = InvalidHash;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Hash::parse_hex(s).ok_or(InvalidHash)
    }
}

/// Lean's `String.crlfToLf`: change each `\r\n` to `\n`.
///
/// A `\r` that is not followed by `\n` does not change. The function does not
/// copy the input when there is nothing to change.
pub fn crlf_to_lf(text: &[u8]) -> Cow<'_, [u8]> {
    let Some(first) = text.windows(2).position(|w| w == b"\r\n") else {
        return Cow::Borrowed(text);
    };
    let mut out = Vec::with_capacity(text.len());
    out.extend_from_slice(&text[..first]);
    let mut i = first;
    while i < text.len() {
        if text[i] == b'\r' && text.get(i + 1) == Some(&b'\n') {
            out.push(b'\n');
            i += 2;
        } else {
            out.push(text[i]);
            i += 1;
        }
    }
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_pads_to_sixteen_digits() {
        assert_eq!(Hash::NIL.to_string(), "00000000000006bb");
        assert_eq!(Hash(u64::MAX).to_string(), "ffffffffffffffff");
    }

    #[test]
    fn parse_hex() {
        assert_eq!(Hash::parse_hex("00000000000006bb"), Some(Hash::NIL));
        assert_eq!(
            Hash::parse_hex("d689f986371e4de6"),
            Some(Hash(0xd689_f986_371e_4de6))
        );
        // Lake does not accept uppercase, so zan does not either.
        assert_eq!(Hash::parse_hex("D689F986371E4DE6"), None);
        assert_eq!(Hash::parse_hex("d689f986371e4dE6"), None);
        assert_eq!("D689F986371E4DE6".parse::<Hash>(), Err(InvalidHash));
        assert_eq!(Hash::parse_hex("6bb"), None);
        assert_eq!(Hash::parse_hex("+000000000006bb0"), None);
        assert_eq!(Hash::parse_hex("00000000000006bg"), None);
        assert_eq!(Hash::parse_hex("00000000000006bb\n"), None);
        assert_eq!("00000000000006bb".parse::<Hash>(), Ok(Hash::NIL));
        assert_eq!("x".parse::<Hash>(), Err(InvalidHash));
    }

    #[test]
    fn crlf_to_lf_matches_lean() {
        assert_eq!(&*crlf_to_lf(b""), b"");
        assert_eq!(&*crlf_to_lf(b"a\nb"), b"a\nb");
        assert!(matches!(crlf_to_lf(b"a\nb"), Cow::Borrowed(_)));
        assert_eq!(&*crlf_to_lf(b"a\r\nb\r\n"), b"a\nb\n");
        assert_eq!(&*crlf_to_lf(b"a\rb"), b"a\rb");
        assert_eq!(&*crlf_to_lf(b"\r\r\n"), b"\r\n");
        assert_eq!(&*crlf_to_lf(b"\r\n\r\n"), b"\n\n");
        assert_eq!(&*crlf_to_lf(b"x\r"), b"x\r");
    }

    #[test]
    fn text_hash_ignores_line_endings() {
        assert_eq!(Hash::of_text(b"a\r\nb\r\n"), Hash::of_text(b"a\nb\n"));
        assert_eq!(Hash::of_text(b"a\nb\n"), Hash::of_bytes(b"a\nb\n"));
        assert_ne!(Hash::of_bytes(b"a\r\nb\r\n"), Hash::of_bytes(b"a\nb\n"));
    }

    #[test]
    fn values_from_lake_traces() {
        // `isModule: false` is `ofHashable false`.
        assert_eq!(
            Hash::of_hashable(bool_hash(false)),
            Hash(0xfeef_d2a0_d3a1_847e)
        );
        // `Module.name: TAOCP.Basic` is `ofHashable` of the name.
        assert_eq!(
            Hash::of_hashable(dotted_name_hash("TAOCP.Basic")),
            Hash(0x0356_f63c_bd76_dd3c)
        );
        // `Package.id?: (some TAOCP)` is `ofHashable` of an `Option String`.
        assert_eq!(
            Hash::of_hashable(option_hash(Some(str_hash("TAOCP")))),
            Hash(0xaa10_115e_141d_daed)
        );
        // A trace with no inputs has the hash `Hash.nil`.
        assert_eq!(Hash::of_inputs([]), Hash::NIL);
    }
}
