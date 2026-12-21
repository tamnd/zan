//! The versions of zan itself.
//!
//! zan uses Semantic Versioning, so a version is `MAJOR.MINOR.PATCH` with an
//! optional pre-release part after `-`, for example `0.1.0` or `0.2.0-rc.1`.
//! The order is the order of Semantic Versioning 2.0.

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

use crate::Error;

/// A version of zan.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Version {
    /// The major, minor and patch numbers.
    pub numbers: [u64; 3],
    /// The pre-release part without the `-`, or an empty string.
    pub pre: String,
}

impl Version {
    /// The version of this binary.
    pub fn current() -> Self {
        env!("CARGO_PKG_VERSION")
            .parse()
            .expect("the package version is a valid version")
    }

    /// Tell if this is a pre-release, for example `0.2.0-rc.1`.
    pub fn is_pre_release(&self) -> bool {
        !self.pre.is_empty()
    }

    /// The release tag on GitHub, for example `v0.1.0`.
    pub fn tag(&self) -> String {
        format!("v{self}")
    }
}

impl FromStr for Version {
    type Err = Error;

    /// Parse `0.1.0`, `v0.1.0` or `0.2.0-rc.1`. Build metadata after `+` is
    /// ignored.
    fn from_str(text: &str) -> Result<Self, Error> {
        let bad = || Error::BadVersion(text.to_owned());
        let rest = text.trim();
        let rest = rest.strip_prefix('v').unwrap_or(rest);
        let rest = rest.split_once('+').map_or(rest, |(v, _)| v);
        let (core, pre) = rest.split_once('-').unwrap_or((rest, ""));
        let mut numbers = [0u64; 3];
        let mut parts = core.split('.');
        for number in &mut numbers {
            let part = parts.next().ok_or_else(bad)?;
            if part.is_empty()
                || !part.bytes().all(|b| b.is_ascii_digit())
                || (part.len() > 1 && part.starts_with('0'))
            {
                return Err(bad());
            }
            *number = part.parse().map_err(|_| bad())?;
        }
        let pre_ok = pre
            .split('.')
            .all(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
        if parts.next().is_some() || (rest.contains('-') && !pre_ok) {
            return Err(bad());
        }
        Ok(Self {
            numbers,
            pre: pre.to_owned(),
        })
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [major, minor, patch] = self.numbers;
        write!(f, "{major}.{minor}.{patch}")?;
        if !self.pre.is_empty() {
            write!(f, "-{}", self.pre)?;
        }
        Ok(())
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.numbers.cmp(&other.numbers).then_with(|| {
            match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => compare_pre(&self.pre, &other.pre),
            }
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Compare two pre-release parts, one identifier at a time. A numeric
/// identifier comes before an alphanumeric one, and a shorter list comes
/// first when all its identifiers are equal.
fn compare_pre(a: &str, b: &str) -> Ordering {
    let mut a = a.split('.');
    let mut b = b.split('.');
    loop {
        match (a.next(), b.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                let order = match (x.parse::<u64>(), y.parse::<u64>()) {
                    (Ok(x), Ok(y)) => x.cmp(&y),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => x.cmp(y),
                };
                if order != Ordering::Equal {
                    return order;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        text.parse().unwrap()
    }

    #[test]
    fn parse_and_display() {
        assert_eq!(v("0.1.0").to_string(), "0.1.0");
        assert_eq!(v("v0.1.0").to_string(), "0.1.0");
        assert_eq!(v("1.2.3-rc.1+abc").to_string(), "1.2.3-rc.1");
        assert_eq!(v("0.1.0").tag(), "v0.1.0");
        assert!(v("0.2.0-rc.1").is_pre_release());
        for bad in [
            "",
            "1",
            "1.2",
            "1.2.3.4",
            "01.2.3",
            "1.x.3",
            "1.2.3-",
            "1.2.3-a..b",
        ] {
            assert!(bad.parse::<Version>().is_err(), "{bad}");
        }
        assert_eq!(Version::current().to_string(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn order() {
        let sorted = [
            "0.0.2",
            "0.1.0-alpha",
            "0.1.0-alpha.1",
            "0.1.0-alpha.beta",
            "0.1.0-beta.2",
            "0.1.0-beta.11",
            "0.1.0-rc.1",
            "0.1.0",
            "0.1.1",
            "0.10.0",
            "1.0.0",
        ];
        for pair in sorted.windows(2) {
            assert!(v(pair[0]) < v(pair[1]), "{} < {}", pair[0], pair[1]);
        }
    }
}
