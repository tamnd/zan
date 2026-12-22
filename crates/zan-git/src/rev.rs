//! Git commit ids.

use std::fmt;
use std::str::FromStr;

use crate::error::Error;

/// A git commit id: 40 hex digits (SHA-1) or 64 hex digits (SHA-256), in
/// lower case.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Rev(String);

impl Rev {
    /// Checks a commit id. Upper case digits become lower case.
    ///
    /// ```
    /// let rev: zan_git::Rev = "0123456789ABCDEF0123456789abcdef01234567".parse()?;
    /// assert_eq!(rev.as_str(), "0123456789abcdef0123456789abcdef01234567");
    /// assert!("main".parse::<zan_git::Rev>().is_err());
    /// # Ok::<(), zan_git::Error>(())
    /// ```
    pub fn parse(text: &str) -> Result<Self, Error> {
        if matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit()) {
            Ok(Self(text.to_ascii_lowercase()))
        } else {
            Err(Error::BadRev {
                rev: text.chars().take(80).collect(),
            })
        }
    }

    /// The id as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Rev {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Error> {
        Self::parse(s)
    }
}

impl fmt::Display for Rev {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_full_hex_ids_are_revs() {
        Rev::parse(&"a".repeat(40)).unwrap();
        Rev::parse(&"0".repeat(64)).unwrap();
        for bad in ["", "abc", &"g".repeat(40), &"a".repeat(41), "-n", "HEAD"] {
            assert!(Rev::parse(bad).is_err(), "{bad}");
        }
    }
}
