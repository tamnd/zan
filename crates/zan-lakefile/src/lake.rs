//! The release of Lake whose rules the decoder follows.

use std::fmt;

/// The release of Lake whose rules the decoder follows, given by the minor
/// version of Lean 4: `36` is Lake of Lean v4.36.x.
///
/// The rules changed in some releases, so the decoder takes the release. A
/// release candidate counts as its release: v4.35.0-rc1 is `35`. A nightly
/// or a custom toolchain counts as [`LakeVersion::NEWEST`].
///
/// ```
/// use zan_lakefile::LakeVersion;
///
/// assert_eq!(LakeVersion::of_toolchain("leanprover/lean4:v4.30.0-rc1"), Some(LakeVersion::OLDEST));
/// assert_eq!(LakeVersion::of_toolchain("leanprover/lean4:v4.38.0-rc2"), Some(LakeVersion::new(38)));
/// assert_eq!(LakeVersion::of_toolchain("v4.29.1"), None);
/// assert_eq!(
///     LakeVersion::of_toolchain("leanprover/lean4:nightly-2026-12-01"),
///     Some(LakeVersion::NEWEST)
/// );
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LakeVersion(u32);

impl LakeVersion {
    /// The oldest release that zan knows: v4.30.0. This is the oldest Lean
    /// of a project that zan itself reads or writes.
    pub const OLDEST: LakeVersion = LakeVersion(30);

    /// The newest rules that the decoder knows. They are the rules of Lake
    /// v4.38.0-rc2.
    pub const NEWEST: LakeVersion = LakeVersion(u32::MAX);

    /// The release with this minor version of Lean 4.
    pub fn new(minor: u32) -> LakeVersion {
        LakeVersion(minor)
    }

    /// The minor version, or `None` for [`LakeVersion::NEWEST`].
    pub fn minor(self) -> Option<u32> {
        (self != Self::NEWEST).then_some(self.0)
    }

    /// The release of Lake in the toolchain with this name, as in
    /// `lean-toolchain`. `None` for a release of Lean before
    /// [`LakeVersion::OLDEST`].
    pub fn of_toolchain(toolchain: &str) -> Option<LakeVersion> {
        let Some(version) = crate::lean_version(toolchain.trim()) else {
            return Some(Self::NEWEST);
        };
        let mut parts = version.split(['.', '-']);
        let major: u32 = parts.next()?.parse().ok()?;
        let minor: u32 = parts.next()?.parse().ok()?;
        match major {
            0..=3 => None,
            4 if minor < Self::OLDEST.0 => None,
            4 => Some(LakeVersion(minor)),
            _ => Some(Self::NEWEST),
        }
    }

    /// True if these rules are those of release `4.minor` or a later one.
    pub(crate) fn at_least(self, minor: u32) -> bool {
        self.0 >= minor
    }
}

impl fmt::Display for LakeVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.minor() {
            Some(minor) => write!(f, "v4.{minor}"),
            None => f.write_str("newest"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toolchains_give_the_minor_version() {
        let of = LakeVersion::of_toolchain;
        assert_eq!(of("v4.30.0"), Some(LakeVersion::OLDEST));
        assert_eq!(
            of("leanprover/lean4:v4.30.0-rc1"),
            Some(LakeVersion::OLDEST)
        );
        assert_eq!(of("leanprover/lean4:v4.29.1"), None);
        assert_eq!(of("leanprover/lean4:v4.36.0\n"), Some(LakeVersion::new(36)));
        assert_eq!(of("leanprover/lean4:v5.0.0"), Some(LakeVersion::NEWEST));
        assert_eq!(of("leanprover/lean4:v3.4.0"), None);
        assert_eq!(of("mytoolchain"), Some(LakeVersion::NEWEST));
        assert_eq!(of("fork/lean4:v4.9.0"), Some(LakeVersion::NEWEST));
        assert_eq!(
            of("leanprover/lean4:nightly-2024-06-30"),
            Some(LakeVersion::NEWEST)
        );
        assert!(LakeVersion::NEWEST.at_least(38));
        assert!(!LakeVersion::new(31).at_least(32));
        assert_eq!(LakeVersion::new(31).to_string(), "v4.31");
    }
}
