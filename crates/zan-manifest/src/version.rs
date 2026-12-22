//! The schema version of a manifest.
//!
//! This file is a translation of `StdVer.parse` in
//! `src/lake/Lake/Util/Version.lean` from Lean 4 (Copyright (c) 2024 Mac
//! Malone, Apache-2.0).

use std::cmp::Ordering;
use std::fmt;

use crate::json::saturating_nat;

/// The schema version of a manifest, such as `1.3.0`.
///
/// The versions before `1.0.0` were whole numbers. Version `7` is `0.7.0`.
/// Each part saturates at `u64::MAX`, which changes no comparison with a
/// real version.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Version {
    /// The major version.
    pub major: u64,
    /// The minor version.
    pub minor: u64,
    /// The patch version.
    pub patch: u64,
    /// The text after `-`, or an empty string. Lake reads `1.3.0-foo` as
    /// `1.3.0`.
    pub suffix: String,
}

impl Version {
    /// The version that Lake writes, from Lean v4.35.0-rc3 on.
    pub const LAKE: Version = Version::new(1, 3, 0);

    /// A version with no suffix.
    pub const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Version {
            major,
            minor,
            patch,
            suffix: String::new(),
        }
    }

    /// The major, minor and patch version, without the suffix.
    pub fn core(&self) -> (u64, u64, u64) {
        (self.major, self.minor, self.patch)
    }

    /// Parse a version as `StdVer.parse` of Lake does.
    ///
    /// ```
    /// use zan_manifest::Version;
    ///
    /// assert_eq!(Version::parse("1.3.0").unwrap(), Version::new(1, 3, 0));
    /// assert_eq!(Version::parse("1.4.0-rc1").unwrap().suffix, "rc1");
    /// assert!(Version::parse("1.3").is_err());
    /// ```
    ///
    /// # Errors
    ///
    /// The error is the message of Lake.
    pub fn parse(text: &str) -> Result<Version, String> {
        // `parseVerComponents`: parts of ASCII letters, digits and `*`,
        // split at `.`.
        let end = text
            .char_indices()
            .find(|&(_, c)| !(c.is_ascii_alphanumeric() || c == '*' || c == '.'))
            .map_or(text.len(), |(i, _)| i);
        let parts: Vec<&str> = text[..end].split('.').collect();
        let [major, minor, patch] = parts[..] else {
            return Err(format!(
                "invalid version core: incorrect number of components: got {}, expected 3",
                parts.len()
            ));
        };
        let number = |what: &str, part: &str| {
            if !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()) {
                Ok(saturating_nat(part))
            } else {
                Err(format!(
                    "invalid version core: invalid {what} version: expected numeral, got '{part}'"
                ))
            }
        };
        let mut version = Version::new(
            number("major", major)?,
            number("minor", minor)?,
            number("patch", patch)?,
        );
        // `parseSpecialDescr`: `-` and the text up to white space, as
        // `Char.isWhitespace` of Lean finds it.
        let mut rest = &text[end..];
        if let Some(after) = rest.strip_prefix('-') {
            let stop = after.find([' ', '\t', '\r', '\n']).unwrap_or(after.len());
            if stop == 0 {
                return Err("invalid version: '-' suffix cannot be empty".to_owned());
            }
            after[..stop].clone_into(&mut version.suffix);
            rest = &after[stop..];
        }
        if !rest.is_empty() {
            return Err(format!("unexpected characters at end of version: {rest}"));
        }
        Ok(version)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.suffix.is_empty() {
            write!(f, "-{}", self.suffix)?;
        }
        Ok(())
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Version {
    /// `StdVer.compare`: a version with a suffix comes before the same
    /// version without one.
    fn cmp(&self, other: &Self) -> Ordering {
        self.core().cmp(&other.core()).then_with(|| {
            match (self.suffix.is_empty(), other.suffix.is_empty()) {
                (true, true) => Ordering::Equal,
                (false, true) => Ordering::Less,
                (true, false) => Ordering::Greater,
                (false, false) => self.suffix.cmp(&other.suffix),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_like_lake() {
        let err = |text: &str| Version::parse(text).unwrap_err();
        assert_eq!(Version::parse("01.3.0").unwrap(), Version::new(1, 3, 0));
        assert_eq!(
            Version::parse("1.99999999999999999999.0").unwrap().minor,
            u64::MAX
        );
        assert_eq!(
            Version::parse("1.3.0-rc1").unwrap().to_string(),
            "1.3.0-rc1"
        );
        assert_eq!(
            Version::parse("1.3.0-rc1 x").unwrap_err(),
            "unexpected characters at end of version:  x"
        );
        assert_eq!(
            err("1.3"),
            "invalid version core: incorrect number of components: got 2, expected 3"
        );
        assert_eq!(
            err("7"),
            "invalid version core: incorrect number of components: got 1, expected 3"
        );
        assert_eq!(
            err(""),
            "invalid version core: incorrect number of components: got 1, expected 3"
        );
        assert_eq!(
            err("v1.3.0"),
            "invalid version core: invalid major version: expected numeral, got 'v1'"
        );
        assert_eq!(
            err("1..0"),
            "invalid version core: invalid minor version: expected numeral, got ''"
        );
        assert_eq!(
            err("1.3.0+build"),
            "unexpected characters at end of version: +build"
        );
        assert_eq!(err("1.3.0-"), "invalid version: '-' suffix cannot be empty");
        assert_eq!(
            err("1.3.0- x"),
            "invalid version: '-' suffix cannot be empty"
        );
    }

    #[test]
    fn order_like_lake() {
        let v = |text: &str| Version::parse(text).unwrap();
        assert!(v("1.3.0-rc1") < v("1.3.0"));
        assert!(v("1.3.0-a") < v("1.3.0-b"));
        assert!(v("1.2.9") < v("1.3.0-rc1"));
    }
}
