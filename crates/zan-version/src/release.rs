//! Lean release names and their order.

use std::cmp::Ordering;
use std::fmt;

/// A pre-release marker of a version.
///
/// The order is `m1 < m5 < rc1 < rc2 < rc10 < release`. Numbers compare as
/// numbers. Lake compares them as strings, so for Lake `rc10 < rc2`. zan does
/// not copy that behavior in its own decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Pre {
    /// A milestone, `-mN`. Only early Lean 4 releases use it.
    M(u16),
    /// A release candidate, `-rcN`.
    Rc(u16),
    /// A stable release, with no marker.
    Release,
}

/// The largest pre-release number that fits in the packed form.
pub const MAX_PRE: u16 = (1 << 14) - 1;

/// A Lean release tag, such as `v4.37.1` or `nightly-2026-12-20`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LeanRelease {
    /// `v4.37.1`, `v4.38.0-rc2` or `v4.0.0-m1`.
    Version {
        /// The major number.
        major: u16,
        /// The minor number.
        minor: u16,
        /// The patch number.
        patch: u16,
        /// The pre-release marker.
        pre: Pre,
    },
    /// `nightly-2026-12-20` or `nightly-2026-12-20-rev1`.
    Nightly {
        /// The date as the number `yyyymmdd`.
        date: u32,
        /// The revision. A nightly with no `-revK` has revision 0.
        rev: u8,
    },
    /// `pr-release-12345`.
    Pr {
        /// The pull request number.
        number: u32,
    },
    /// Any other tag. zan compares these as strings.
    Other(Box<str>),
}

/// The kind of a release. Releases of different kinds do not compare.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A version release or pre-release.
    Version,
    /// A nightly build.
    Nightly,
    /// A pull request build.
    Pr,
    /// Any other tag.
    Other,
}

impl LeanRelease {
    /// Parse a release tag.
    ///
    /// A tag that is not exactly in a known form is [`LeanRelease::Other`].
    /// This keeps the text form exact: `parse(s).to_string() == s` for all `s`.
    pub fn parse(s: &str) -> LeanRelease {
        parse_version(s)
            .or_else(|| parse_nightly(s))
            .or_else(|| parse_pr(s))
            .unwrap_or_else(|| LeanRelease::Other(s.into()))
    }

    /// The kind of the release.
    pub fn kind(&self) -> Kind {
        match self {
            LeanRelease::Version { .. } => Kind::Version,
            LeanRelease::Nightly { .. } => Kind::Nightly,
            LeanRelease::Pr { .. } => Kind::Pr,
            LeanRelease::Other(_) => Kind::Other,
        }
    }

    /// True for a stable version release, with no pre-release marker.
    pub fn is_stable(&self) -> bool {
        matches!(
            self,
            LeanRelease::Version {
                pre: Pre::Release,
                ..
            }
        )
    }

    /// The version packed into a `u64` that sorts in release order.
    ///
    /// Bits from the top: 16 major, 16 minor, 16 patch, 2 marker kind
    /// (0 is `m`, 1 is `rc`, 3 is a release) and 14 marker number. Returns
    /// `None` for a release that is not a version.
    pub fn packed(&self) -> Option<u64> {
        let LeanRelease::Version {
            major,
            minor,
            patch,
            pre,
        } = *self
        else {
            return None;
        };
        let (kind, n) = match pre {
            Pre::M(n) => (0u64, n),
            Pre::Rc(n) => (1, n),
            Pre::Release => (3, 0),
        };
        Some(
            (u64::from(major) << 48)
                | (u64::from(minor) << 32)
                | (u64::from(patch) << 16)
                | (kind << 14)
                | u64::from(n & MAX_PRE),
        )
    }
}

impl PartialOrd for LeanRelease {
    /// Compare two releases of the same kind. Releases of different kinds
    /// give `None`, as in Lake.
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        use LeanRelease::{Nightly, Other, Pr, Version};
        match (self, other) {
            (Version { .. }, Version { .. }) => self.packed().partial_cmp(&other.packed()),
            (Nightly { date: d1, rev: r1 }, Nightly { date: d2, rev: r2 }) => {
                Some((d1, r1).cmp(&(d2, r2)))
            }
            (Pr { number: a }, Pr { number: b }) => Some(a.cmp(b)),
            (Other(a), Other(b)) => Some(a.cmp(b)),
            _ => None,
        }
    }
}

impl fmt::Display for LeanRelease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LeanRelease::Version {
                major,
                minor,
                patch,
                pre,
            } => {
                write!(f, "v{major}.{minor}.{patch}")?;
                match pre {
                    Pre::M(n) => write!(f, "-m{n}"),
                    Pre::Rc(n) => write!(f, "-rc{n}"),
                    Pre::Release => Ok(()),
                }
            }
            LeanRelease::Nightly { date, rev } => {
                write!(
                    f,
                    "nightly-{:04}-{:02}-{:02}",
                    date / 10000,
                    date / 100 % 100,
                    date % 100
                )?;
                if *rev > 0 {
                    write!(f, "-rev{rev}")?;
                }
                Ok(())
            }
            LeanRelease::Pr { number } => write!(f, "pr-release-{number}"),
            LeanRelease::Other(s) => f.write_str(s),
        }
    }
}

/// Parse a decimal number with no sign and no leading zero.
fn number<T: std::str::FromStr>(s: &str) -> Option<T> {
    let ok =
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && (s == "0" || !s.starts_with('0'));
    if ok { s.parse().ok() } else { None }
}

fn parse_version(s: &str) -> Option<LeanRelease> {
    let rest = s.strip_prefix('v')?;
    let (core, pre) = match rest.split_once('-') {
        Some((core, marker)) => {
            let pre = if let Some(n) = marker.strip_prefix("rc") {
                Pre::Rc(number(n)?)
            } else {
                Pre::M(number(marker.strip_prefix('m')?)?)
            };
            (core, pre)
        }
        None => (rest, Pre::Release),
    };
    if let Pre::M(n) | Pre::Rc(n) = pre
        && n > MAX_PRE
    {
        return None;
    }
    let mut parts = core.split('.');
    let major = number(parts.next()?)?;
    let minor = number(parts.next()?)?;
    let patch = number(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some(LeanRelease::Version {
        major,
        minor,
        patch,
        pre,
    })
}

fn fixed_digits(s: &str, n: usize) -> Option<u32> {
    if s.len() == n && s.bytes().all(|b| b.is_ascii_digit()) {
        s.parse().ok()
    } else {
        None
    }
}

fn parse_nightly(s: &str) -> Option<LeanRelease> {
    let rest = s.strip_prefix("nightly-")?;
    let (date, rev) = if rest.len() > 10 {
        let (date, suffix) = rest.split_at_checked(10)?;
        let rev: u8 = number(suffix.strip_prefix("-rev")?)?;
        if rev == 0 {
            return None;
        }
        (date, rev)
    } else {
        (rest, 0)
    };
    let b = date.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let year = fixed_digits(&date[0..4], 4)?;
    let month = fixed_digits(&date[5..7], 2)?;
    let day = fixed_digits(&date[8..10], 2)?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some(LeanRelease::Nightly {
        date: year * 10000 + month * 100 + day,
        rev,
    })
}

fn parse_pr(s: &str) -> Option<LeanRelease> {
    let number = number(s.strip_prefix("pr-release-")?)?;
    Some(LeanRelease::Pr { number })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> LeanRelease {
        LeanRelease::parse(s)
    }

    #[test]
    fn parses_versions() {
        assert_eq!(
            v("v4.37.1"),
            LeanRelease::Version {
                major: 4,
                minor: 37,
                patch: 1,
                pre: Pre::Release
            }
        );
        assert_eq!(
            v("v4.38.0-rc2"),
            LeanRelease::Version {
                major: 4,
                minor: 38,
                patch: 0,
                pre: Pre::Rc(2)
            }
        );
        assert_eq!(
            v("v4.0.0-m1"),
            LeanRelease::Version {
                major: 4,
                minor: 0,
                patch: 0,
                pre: Pre::M(1)
            }
        );
        assert!(v("v4.37.1").is_stable());
        assert!(!v("v4.38.0-rc2").is_stable());
    }

    #[test]
    fn parses_nightlies_and_prs() {
        assert_eq!(
            v("nightly-2026-12-20"),
            LeanRelease::Nightly {
                date: 2026 * 10000 + 12 * 100 + 20,
                rev: 0
            }
        );
        assert_eq!(
            v("nightly-2026-12-20-rev1"),
            LeanRelease::Nightly {
                date: 2026 * 10000 + 12 * 100 + 20,
                rev: 1
            }
        );
        assert_eq!(v("pr-release-12345"), LeanRelease::Pr { number: 12345 });
    }

    #[test]
    fn odd_forms_are_other() {
        for s in [
            "4.37.1",
            "v4.37",
            "v4.37.1.2",
            "v04.37.1",
            "v4.37.1-rc",
            "v4.37.1-rc02",
            "v4.37.1-beta1",
            "v4.37.1-rc16384",
            "v70000.0.0",
            "nightly-2026-13-01",
            "nightly-2026-12-20-rev0",
            "nightly-2026-12-20-rev",
            "nightly-2026-1-20",
            // The tenth byte is in the middle of a letter.
            "nightly-2026-12-1é",
            "nightly",
            "pr-release-",
            "pr-release-012",
            "stable",
            "",
        ] {
            assert_eq!(v(s), LeanRelease::Other(s.into()), "{s}");
        }
    }

    #[test]
    fn display_round_trips() {
        for s in [
            "v4.37.1",
            "v4.38.0-rc2",
            "v4.0.0-m1",
            "v4.10.0-rc10",
            "nightly-2026-12-20",
            "nightly-2026-01-02-rev3",
            "pr-release-1",
            "v4.37.1-rc02",
            "anything",
        ] {
            assert_eq!(v(s).to_string(), s);
        }
    }

    #[test]
    fn version_order() {
        let order = [
            "v4.0.0-m1",
            "v4.0.0-m5",
            "v4.0.0-rc1",
            "v4.0.0",
            "v4.9.0",
            "v4.10.0-rc2",
            "v4.10.0-rc10",
            "v4.10.0",
            "v4.10.1",
            "v4.37.1",
            "v4.38.0-rc1",
            "v4.38.0-rc2",
            "v4.38.0",
            "v5.0.0-rc1",
        ];
        for pair in order.windows(2) {
            assert!(v(pair[0]) < v(pair[1]), "{} < {}", pair[0], pair[1]);
            assert!(v(pair[0]).packed() < v(pair[1]).packed());
        }
    }

    #[test]
    fn nightly_order() {
        assert!(v("nightly-2026-12-19") < v("nightly-2026-12-20"));
        assert!(v("nightly-2026-12-20") < v("nightly-2026-12-20-rev1"));
        assert!(v("nightly-2026-12-20-rev2") < v("nightly-2026-12-20-rev10"));
        assert!(v("nightly-2026-12-20-rev10") < v("nightly-2026-12-21"));
    }

    #[test]
    fn kinds_do_not_compare() {
        assert_eq!(v("v4.37.1").partial_cmp(&v("nightly-2026-12-20")), None);
        assert_eq!(v("pr-release-1").partial_cmp(&v("v4.37.1")), None);
        assert_eq!(v("x").partial_cmp(&v("v4.37.1")), None);
        assert_eq!(v("a").partial_cmp(&v("b")), Some(Ordering::Less));
        assert_eq!(
            v("pr-release-2").partial_cmp(&v("pr-release-10")),
            Some(Ordering::Less)
        );
    }

    #[test]
    fn packing_layout() {
        assert_eq!(
            v("v4.37.1").packed(),
            Some((4 << 48) | (37 << 32) | (1 << 16) | (3 << 14))
        );
        assert_eq!(
            v("v4.38.0-rc2").packed(),
            Some((4 << 48) | (38 << 32) | (1 << 14) | 2)
        );
        assert_eq!(v("nightly-2026-12-20").packed(), None);
    }
}
