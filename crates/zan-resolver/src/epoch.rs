//! The versions of `lake update` that zan copies.

use zan_manifest::Format;
use zan_version::lake::{Date, ToolchainVer};

/// A range of Lake versions in which `lake update` makes the same choices.
///
/// Each variant starts at a change in Lake. The doc comment of each variant
/// names the Lake commit and the first tag that has it. The order of the
/// variants is the order of time, so `epoch >= UpdateEpoch::CopyPaths` asks
/// whether a Lake has the change of [`UpdateEpoch::CopyPaths`].
///
/// zan knows the Lake of Lean v4.32.0 to v4.38.x. [`UpdateEpoch::of_toolchain`]
/// gives `None` for other toolchains.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum UpdateEpoch {
    /// Lean v4.32 and v4.33. A new clone checks out the default branch of
    /// the remote when the `require` has no revision. Branches come before
    /// tags of the same name. The manifest is version `1.2.0`.
    V4_32,
    /// Lean v4.34. `lake update NAME` fails when no `require` and no
    /// manifest entry has the name. Lake commit `05a6ddfb52`, first in
    /// v4.34.0-rc1.
    NameCheck,
    /// Lean v4.35.0-rc1 and v4.35.0-rc2. Lake fetches the revision with
    /// `git fetch origin REV`. A `require` with no revision gets `master`,
    /// whatever the default branch is. Tags come before branches of the same
    /// name. A short commit hash no longer works. Lake commit `029e0bff04`,
    /// first in v4.35.0-rc1.
    FetchRevisions,
    /// Lean v4.35.0-rc3 to v4.36. A path `require` can have `copy = true`.
    /// The manifest is version `1.3.0`. Lake commit `ec845599d4`, first in
    /// v4.36.0-rc1 and copied to v4.35.0-rc3.
    CopyPaths,
    /// Lean v4.37. `lake update --keep-toolchain` takes the `require`s of the
    /// root first, as `lake update` does. Before, an inherited entry could
    /// win over a `require` of the root, and two `require`s with the same
    /// name gave one entry. Lake commit `1684651e84`, first in v4.37.0-rc1.
    RootFirst,
    /// Lean v4.38. An empty `lake-manifest.json` is the same as no file.
    /// Lake commit `c6cdbf248a`, first in v4.38.0-rc1.
    EmptyManifest,
}

/// The dates of the commits that start an epoch, and the epoch that starts.
/// A nightly of the same date can have the change or not.
const NIGHTLY_CHANGES: [(Date, UpdateEpoch); 5] = [
    (date(2026, 8, 1), UpdateEpoch::NameCheck),
    (date(2026, 8, 17), UpdateEpoch::FetchRevisions),
    (date(2026, 9, 17), UpdateEpoch::CopyPaths),
    (date(2026, 10, 27), UpdateEpoch::RootFirst),
    (date(2026, 12, 11), UpdateEpoch::EmptyManifest),
];

/// The last nightly that zan was checked against.
const LAST_NIGHTLY: Date = date(2026, 12, 22);

const fn date(year: u64, month: u64, day: u64) -> Date {
    Date { year, month, day }
}

impl UpdateEpoch {
    /// The newest epoch.
    pub const LATEST: UpdateEpoch = UpdateEpoch::EmptyManifest;

    /// The epoch of the Lake in a toolchain.
    ///
    /// The result is `None` for a release before v4.32.0 or after v4.38.x,
    /// for a nightly before the first change in the table or after the last
    /// nightly that zan knows, for a nightly of the day of a change, and for
    /// other toolchains.
    ///
    /// ```
    /// use zan_resolver::UpdateEpoch;
    /// use zan_version::lake::ToolchainVer;
    ///
    /// let epoch = |name: &str| UpdateEpoch::of_toolchain(&ToolchainVer::parse(name));
    /// assert_eq!(epoch("leanprover/lean4:v4.32.0"), Some(UpdateEpoch::V4_32));
    /// assert_eq!(epoch("leanprover/lean4:v4.35.0-rc2"), Some(UpdateEpoch::FetchRevisions));
    /// assert_eq!(epoch("leanprover/lean4:v4.35.0-rc3"), Some(UpdateEpoch::CopyPaths));
    /// assert_eq!(epoch("leanprover/lean4:v4.38.0-rc2"), Some(UpdateEpoch::EmptyManifest));
    /// assert_eq!(epoch("leanprover/lean4:v4.31.0"), None);
    /// assert_eq!(epoch("leanprover/lean4:nightly-2026-09-17"), None);
    /// assert_eq!(epoch("leanprover/lean4:nightly-2026-09-18"), Some(UpdateEpoch::CopyPaths));
    /// ```
    pub fn of_toolchain(toolchain: &ToolchainVer) -> Option<UpdateEpoch> {
        match toolchain {
            ToolchainVer::Release(ver) => {
                let core = ver.core;
                if core.major != 4 {
                    return None;
                }
                let rc = match ver.special.as_str() {
                    "" => None,
                    special => Some(special.strip_prefix("rc")?.parse::<u64>().ok()?),
                };
                match core.minor {
                    32 if rc.is_some() => None,
                    32 | 33 => Some(UpdateEpoch::V4_32),
                    34 => Some(UpdateEpoch::NameCheck),
                    35 if rc.is_some_and(|rc| rc < 3) => Some(UpdateEpoch::FetchRevisions),
                    35 | 36 => Some(UpdateEpoch::CopyPaths),
                    37 => Some(UpdateEpoch::RootFirst),
                    38 => Some(UpdateEpoch::EmptyManifest),
                    _ => None,
                }
            }
            ToolchainVer::Nightly { date, .. } => {
                if *date > LAST_NIGHTLY || *date <= NIGHTLY_CHANGES[0].0 {
                    return None;
                }
                let mut epoch = None;
                for (day, next) in NIGHTLY_CHANGES {
                    if *date == day {
                        return None;
                    }
                    if *date > day {
                        epoch = Some(next);
                    }
                }
                epoch
            }
            ToolchainVer::Pr(_) | ToolchainVer::Other(_) => None,
        }
    }

    /// `lake update NAME` fails when the name is not a `require` of the
    /// root and not an entry of the manifest.
    pub fn checks_names(self) -> bool {
        self >= UpdateEpoch::NameCheck
    }

    /// Lake fetches each revision from the remote, and a missing revision
    /// is `master`.
    pub fn fetches_revisions(self) -> bool {
        self >= UpdateEpoch::FetchRevisions
    }

    /// A path `require` can copy the directory into the packages directory.
    pub fn copies_paths(self) -> bool {
        self >= UpdateEpoch::CopyPaths
    }

    /// The `require`s of the root come first, also with `--keep-toolchain`.
    pub fn root_first(self) -> bool {
        self >= UpdateEpoch::RootFirst
    }

    /// An empty `lake-manifest.json` is the same as no file.
    pub fn empty_manifest_is_missing(self) -> bool {
        self >= UpdateEpoch::EmptyManifest
    }

    /// The format of the manifest that Lake writes.
    pub fn format(self) -> Format {
        if self.copies_paths() {
            Format::V1_3
        } else {
            Format::V1_2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn epoch(name: &str) -> Option<UpdateEpoch> {
        UpdateEpoch::of_toolchain(&ToolchainVer::parse(name))
    }

    #[test]
    fn releases() {
        assert_eq!(epoch("v4.31.0"), None);
        assert_eq!(epoch("v4.32.0-rc1"), None);
        assert_eq!(epoch("v4.32.0"), Some(UpdateEpoch::V4_32));
        assert_eq!(epoch("v4.33.1"), Some(UpdateEpoch::V4_32));
        assert_eq!(epoch("v4.34.0-rc1"), Some(UpdateEpoch::NameCheck));
        assert_eq!(epoch("v4.35.0-rc1"), Some(UpdateEpoch::FetchRevisions));
        assert_eq!(epoch("v4.35.0-rc3"), Some(UpdateEpoch::CopyPaths));
        assert_eq!(epoch("v4.35.0"), Some(UpdateEpoch::CopyPaths));
        assert_eq!(epoch("v4.36.2"), Some(UpdateEpoch::CopyPaths));
        assert_eq!(epoch("v4.37.0-rc1"), Some(UpdateEpoch::RootFirst));
        assert_eq!(epoch("v4.37.1"), Some(UpdateEpoch::RootFirst));
        assert_eq!(epoch("v4.38.0-rc2"), Some(UpdateEpoch::EmptyManifest));
        assert_eq!(epoch("v4.39.0-rc1"), None);
        assert_eq!(epoch("v5.0.0"), None);
        assert_eq!(epoch("v4.36.0-beta"), None);
    }

    #[test]
    fn nightlies() {
        assert_eq!(epoch("nightly-2026-07-31"), None);
        assert_eq!(epoch("nightly-2026-08-01"), None);
        assert_eq!(epoch("nightly-2026-08-02"), Some(UpdateEpoch::NameCheck));
        assert_eq!(epoch("nightly-2026-08-17"), None);
        assert_eq!(
            epoch("nightly-2026-08-18"),
            Some(UpdateEpoch::FetchRevisions)
        );
        assert_eq!(epoch("nightly-2026-10-26"), Some(UpdateEpoch::CopyPaths));
        assert_eq!(
            epoch("nightly-2026-12-12"),
            Some(UpdateEpoch::EmptyManifest)
        );
        assert_eq!(
            epoch("nightly-2026-12-22"),
            Some(UpdateEpoch::EmptyManifest)
        );
        assert_eq!(epoch("nightly-2026-12-23"), None);
        assert_eq!(epoch("leanprover/lean4-pr-releases:pr-release-1"), None);
    }

    #[test]
    fn formats() {
        assert_eq!(UpdateEpoch::V4_32.format(), Format::V1_2);
        assert_eq!(UpdateEpoch::FetchRevisions.format(), Format::V1_2);
        assert_eq!(UpdateEpoch::CopyPaths.format(), Format::V1_3);
        assert_eq!(UpdateEpoch::LATEST.format(), Format::V1_3);
    }
}
