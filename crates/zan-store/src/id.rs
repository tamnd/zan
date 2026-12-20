//! BLAKE3 names for objects and trees.

use std::fmt;
use std::str::FromStr;

/// The error for a string that is not 64 lowercase hex digits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseIdError(pub String);

impl fmt::Display for ParseIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "`{}` is not 64 lowercase hex digits", self.0)
    }
}

impl std::error::Error for ParseIdError {}

macro_rules! digest {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(pub [u8; 32]);

        impl $name {
            /// The BLAKE3-256 of `bytes`.
            pub fn of(bytes: &[u8]) -> Self {
                Self(*blake3::hash(bytes).as_bytes())
            }

            /// The 32 bytes of the digest.
            pub fn as_bytes(&self) -> &[u8; 32] {
                &self.0
            }

            /// The digest as 64 lowercase hex digits.
            pub fn to_hex(&self) -> String {
                hex(&self.0)
            }
        }

        impl From<blake3::Hash> for $name {
            fn from(hash: blake3::Hash) -> Self {
                Self(*hash.as_bytes())
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.to_hex())
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!(stringify!($name), "({})"), self.to_hex())
            }
        }

        impl FromStr for $name {
            type Err = ParseIdError;

            /// Parse 64 lowercase hex digits. Upper case is not accepted,
            /// because the store uses only one spelling for each name.
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                parse_hex(s).map(Self).ok_or_else(|| ParseIdError(s.to_owned()))
            }
        }
    };
}

digest! {
    /// The name of an object: the BLAKE3-256 of its bytes.
    ObjectId
}

digest! {
    /// The name of a tree: the BLAKE3-256 of its canonical form.
    TreeId
}

fn hex(bytes: &[u8; 32]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in bytes {
        out.push(char::from(DIGITS[usize::from(b >> 4)]));
        out.push(char::from(DIGITS[usize::from(b & 0xf)]));
    }
    out
}

pub(crate) fn parse_hex(s: &str) -> Option<[u8; 32]> {
    let digits = s.as_bytes();
    if digits.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (byte, pair) in out.iter_mut().zip(digits.as_chunks::<2>().0) {
        *byte = (nibble(pair[0])? << 4) | nibble(pair[1])?;
    }
    Some(out)
}

fn nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EMPTY: &str = "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262";

    #[test]
    fn empty_input_vector() {
        assert_eq!(ObjectId::of(b"").to_hex(), EMPTY);
    }

    #[test]
    fn hex_round_trip() {
        let id: ObjectId = EMPTY.parse().unwrap();
        assert_eq!(id, ObjectId::of(b""));
        assert_eq!(id.to_string(), EMPTY);
        assert_eq!(format!("{id:?}"), format!("ObjectId({EMPTY})"));
        let tree: TreeId = EMPTY.parse().unwrap();
        assert_eq!(tree.as_bytes(), id.as_bytes());
    }

    #[test]
    fn bad_hex() {
        for s in [
            "",
            "af13",
            &EMPTY.to_uppercase(),
            &format!("{EMPTY}0"),
            &EMPTY.replace('a', "g"),
        ] {
            assert!(s.parse::<ObjectId>().is_err(), "{s}");
        }
    }
}
