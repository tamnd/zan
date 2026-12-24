//! Probe epochs: one probe source for each range of Lake versions.
//!
//! Lake's loader API changes between releases. zan builds the probe of
//! epoch N from `probe/epoch-N/Compat.lean`, which has the few definitions
//! that differ, followed by `probe/Probe.lean`, which every epoch shares.
//! [`KNOWN`] maps each toolchain that zan tested to its epoch.

use zan_version::LeanRelease;

/// The probe source of one epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Epoch {
    /// The epoch number, as in `probe/epoch-N/`.
    pub number: u8,
    /// The text of `Main.lean`: the epoch part, then the shared part.
    pub source: &'static str,
}

impl Epoch {
    /// The BLAKE3 hash of the source. It is part of the cache key, so a
    /// new source in a new zan probes each lakefile again.
    pub fn source_hash(&self) -> blake3::Hash {
        blake3::hash(self.source.as_bytes())
    }
}

macro_rules! epoch {
    ($n:literal) => {
        Epoch {
            number: $n,
            source: concat!(
                include_str!(concat!("../probe/epoch-", $n, "/Compat.lean")),
                include_str!("../probe/Probe.lean"),
            ),
        }
    };
}

/// Every epoch of this zan, from the oldest Lake to the newest.
pub const EPOCHS: &[Epoch] = &[epoch!(1), epoch!(2), epoch!(3)];

/// The pseudo-epoch of the configuration that Lake's `translate-config`
/// gives. It is not a probe. Its number and its text go into the cache key
/// in place of an epoch, so that its outputs do not mix with probe outputs.
/// Change the text when the conversion of Lake's TOML changes.
pub(crate) const LAKE: Epoch = Epoch {
    number: 0,
    source: "lake translate-config toml, zan conversion 1",
};

/// A toolchain with a known probe epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Known {
    /// The release, for example `v4.38.0-rc2`.
    pub release: &'static str,
    /// The output of `lean --githash`.
    pub githash: &'static str,
    /// The epoch.
    pub epoch: u8,
}

macro_rules! known {
    ($($release:literal $githash:literal $epoch:literal,)*) => {
        &[$(Known { release: $release, githash: $githash, epoch: $epoch },)*]
    };
}

/// The toolchains that zan tested with the probe, and their epochs, from
/// the oldest to the newest.
///
/// v4.33.0-rc2 is not in the list: it has the same commit as v4.33.0.
///
/// Spec 07.1.6 puts `probe_epoch` in the per-toolchain format table of the
/// catalogue. This table holds the rows until the catalogue has them.
pub const KNOWN: &[Known] = known![
    "v4.32.0-rc1" "b4812ae53eea93439ad5dce5a5c26591c31cb697" 1,
    "v4.32.0" "8c9756b28d64dab099da31a4c09229a9e6a2ef35" 1,
    "v4.32.1" "f054605aea4b840552cca2e725580bffd1e1b704" 1,
    "v4.32.2" "f3b06c705e6c85f5314019d5d3baab0fec5b580c" 1,
    "v4.33.0-rc1" "62eed1db4d67327ec8120be05f1a1b0847d74561" 1,
    "v4.33.0" "d8b18978322de05a8f3dba51ef03cf5461676c17" 1,
    "v4.33.1" "819816b2e0a3bf405af45ae5c7af2491d8f5bee6" 1,
    "v4.34.0-rc1" "3447a668783dbce1a8fdb97101dd067687b2b418" 1,
    "v4.34.0-rc2" "6a10ac8c22beadecabdbb0919c2b50214762f91d" 1,
    "v4.34.0" "293d5d0c0c3f3dded4688b3ccd6a33939ac5102b" 1,
    "v4.34.1" "5045d0056413266e57c625dcd7c365b10e377c52" 1,
    "v4.35.0-rc1" "86c6347c75e39ec18c40e25ed2143b71a6e04a0a" 1,
    "v4.35.0-rc2" "11acb17ec6b07a8f9e9173e6845197929540936b" 1,
    "v4.35.0-rc3" "470d5ce1400764999581fd26d5d72b00d990b0f4" 2,
    "v4.35.0-rc4" "c29b6dda4f7c20e3eeaa717c4e565663c5cfa364" 2,
    "v4.35.0" "eb6cafb7290e8bd5f2937522d8d804f58f02bafc" 2,
    "v4.36.0-rc1" "c9afcddf514a6772bd4d649f7cfc04eff0b9f15e" 2,
    "v4.36.0-rc2" "b35cb10cf2ced51a2fd1880cfdbf75c71ab7a35a" 2,
    "v4.36.0" "611c117bfaf7b7ae1cfcf246ce6fba31e8f509e9" 2,
    "v4.37.0-rc1" "0b77e12952ad39077d80d8bd6b66d601f225c321" 3,
    "v4.37.0-rc2" "97c12b4b3a30da846df0acb6ea9bedffa21428ea" 3,
    "v4.37.0" "8ace68f13a4e75a6379035dc8cb6366221ca8c1d" 3,
    "v4.37.1" "6be762c4573d467cf3159beda61a8e74cc269a36" 3,
    "v4.38.0-rc1" "4b0b4e960f459d46bcc702df65fcda065cba602f" 3,
    "v4.38.0-rc2" "f0762daa887268d43a6198ba4c4eed7f8e3ad59b" 3,
];

/// The epoch with the number `number`.
pub(crate) fn get(number: u8) -> Option<&'static Epoch> {
    EPOCHS.iter().find(|e| e.number == number)
}

/// The epoch for the toolchain whose Lean has the commit `githash`.
pub fn for_githash(githash: &str) -> Option<&'static Epoch> {
    KNOWN
        .iter()
        .find(|k| k.githash == githash)
        .and_then(|k| get(k.epoch))
}

/// The known toolchain with the newest release that is not newer than
/// `release`. zan tries its epoch for a toolchain that it does not know,
/// because Lake changes little from one release to the next. A release
/// older than each known one has none: zan does not support it.
pub fn nearest_older(release: &LeanRelease) -> Option<&'static Known> {
    KNOWN
        .iter()
        .filter_map(|k| {
            let r = LeanRelease::parse(k.release);
            (r <= *release).then_some((r, k))
        })
        .max_by(|(a, _), (b, _)| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(_, k)| k)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_known_toolchain_has_a_source() {
        for known in KNOWN {
            assert!(get(known.epoch).is_some(), "{}", known.release);
            assert_eq!(known.githash.len(), 40, "{}", known.release);
            assert!(
                LeanRelease::parse(known.release).packed().is_some(),
                "{}",
                known.release
            );
        }
    }

    #[test]
    fn known_toolchains_are_in_order_and_epochs_do_not_go_back() {
        for pair in KNOWN.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            assert!(
                LeanRelease::parse(a.release) < LeanRelease::parse(b.release),
                "{} before {}",
                a.release,
                b.release
            );
            assert!(a.epoch <= b.epoch, "{} and {}", a.release, b.release);
        }
        let mut hashes: Vec<_> = KNOWN.iter().map(|k| k.githash).collect();
        hashes.sort_unstable();
        hashes.dedup();
        assert_eq!(hashes.len(), KNOWN.len());
    }

    #[test]
    fn the_source_names_its_epoch() {
        for epoch in EPOCHS {
            let line = format!("def epoch : Nat := {}", epoch.number);
            assert!(epoch.source.contains(&line), "epoch {}", epoch.number);
            assert!(epoch.source.starts_with("/-\nCopyright"));
            // A change of the shared part gives each epoch a new hash.
            let shared = include_str!("../probe/Probe.lean");
            assert!(epoch.source.ends_with(shared), "epoch {}", epoch.number);
            assert!(
                epoch
                    .source
                    .contains("def schema : String := \"zan-probe/1\"")
            );
        }
        assert!(get(LAKE.number).is_none());
    }

    #[test]
    fn an_unknown_commit_has_no_epoch() {
        assert_eq!(
            for_githash("f0762daa887268d43a6198ba4c4eed7f8e3ad59b").map(|e| e.number),
            Some(3)
        );
        assert!(for_githash("0000000000000000000000000000000000000000").is_none());
        // The first releases of epochs 2 and 3.
        let epoch = |release: &str| {
            let k = KNOWN.iter().find(|k| k.release == release).unwrap();
            for_githash(k.githash).map(|e| e.number)
        };
        assert_eq!(epoch("v4.35.0-rc2"), Some(1));
        assert_eq!(epoch("v4.35.0-rc3"), Some(2));
        assert_eq!(epoch("v4.36.0"), Some(2));
        assert_eq!(epoch("v4.37.0-rc1"), Some(3));
    }

    #[test]
    fn an_unknown_release_takes_the_nearest_older_epoch() {
        let newest = KNOWN.last().unwrap();
        let next = LeanRelease::parse("v99.0.0");
        assert_eq!(nearest_older(&next), Some(newest));
        let oldest = KNOWN.first().unwrap();
        assert_eq!(
            nearest_older(&LeanRelease::parse(oldest.release)),
            Some(oldest)
        );
        assert_eq!(nearest_older(&LeanRelease::parse("v4.0.0")), None);
        // An rc that is not out yet takes the epoch of the release before.
        let rc = nearest_older(&LeanRelease::parse("v4.36.0-rc3")).unwrap();
        assert_eq!((rc.release, rc.epoch), ("v4.36.0-rc2", 2));
        assert_eq!(
            nearest_older(&LeanRelease::parse("nightly-2026-12-21")),
            None
        );
    }
}
