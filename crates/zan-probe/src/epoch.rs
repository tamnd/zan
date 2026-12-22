//! Probe epochs: one probe source for each range of Lake versions.
//!
//! Lake's loader API changes between releases. The probe has one source,
//! `probe/epoch-N/Main.lean`, for each range of toolchains that share the
//! API, and [`KNOWN`] maps each toolchain that zan tested to its epoch.

/// The probe source of one epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Epoch {
    /// The epoch number, as in `probe/epoch-N/`.
    pub number: u8,
    /// The text of `Main.lean`.
    pub source: &'static str,
}

impl Epoch {
    /// The BLAKE3 hash of the source. It is part of the cache key, so a
    /// new source in a new zan probes each lakefile again.
    pub fn source_hash(&self) -> blake3::Hash {
        blake3::hash(self.source.as_bytes())
    }
}

/// Every epoch of this zan.
pub const EPOCHS: &[Epoch] = &[Epoch {
    number: 1,
    source: include_str!("../probe/epoch-1/Main.lean"),
}];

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

/// The toolchains that zan tested with the probe, and their epochs.
///
/// Spec 07.1.6 puts `probe_epoch` in the per-toolchain format table of the
/// catalogue. This table holds the rows until the catalogue has them.
pub const KNOWN: &[Known] = &[Known {
    release: "v4.38.0-rc2",
    githash: "f0762daa887268d43a6198ba4c4eed7f8e3ad59b",
    epoch: 1,
}];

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_known_toolchain_has_a_source() {
        for known in KNOWN {
            assert!(get(known.epoch).is_some(), "{}", known.release);
            assert_eq!(known.githash.len(), 40, "{}", known.release);
        }
    }

    #[test]
    fn the_source_names_its_epoch() {
        for epoch in EPOCHS {
            let line = format!("def epoch : Nat := {}", epoch.number);
            assert!(epoch.source.contains(&line), "epoch {}", epoch.number);
            assert!(
                epoch
                    .source
                    .contains("def schema : String := \"zan-probe/1\"")
            );
        }
    }

    #[test]
    fn an_unknown_commit_has_no_epoch() {
        assert_eq!(
            for_githash("f0762daa887268d43a6198ba4c4eed7f8e3ad59b").map(|e| e.number),
            Some(1)
        );
        assert!(for_githash("0000000000000000000000000000000000000000").is_none());
    }
}
