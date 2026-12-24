//! The Lake versions whose module trace zan computes.
//!
//! An epoch is a range of Lake tags with the same module trace and the
//! same rules for the outputs in Lake's artifact cache. zan trusts
//! an epoch only for the tags that were compared with traces from a real
//! `lake build`. Every other tag, also a new patch release of a known
//! minor version, gives "unknown, ask Lake".

/// A group of Lake tags with the same module trace and cache rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Epoch {
    /// v4.32.0 to v4.32.2: the module trace holds a `{module}:deps` node
    /// with the `deps` and `libs` inputs. Imports have no `.ir.sig` file.
    V4_32,
    /// v4.33.0 to v4.35.0: `deps` and `libs` are top-level inputs, and the
    /// import artifacts of a module file include the `.ir.sig` file. The
    /// outputs of a module in the cache must name its `.c` file.
    V4_33,
    /// v4.36.0: as v4.33, but the outputs of a module in the cache can
    /// leave out the `.c` file.
    V4_36,
    /// v4.37.x: as v4.36, but the library `extraDep` input is a leaf,
    /// because Lake now registers it as a job.
    V4_37,
    /// v4.38 release candidates: as v4.37, and module files have the
    /// `imports (leanir)` input in `deps`.
    V4_38,
}

/// The Lake tags that were compared with real traces, and their epochs.
const TESTED: &[(&str, Epoch)] = &[
    ("v4.32.0", Epoch::V4_32),
    ("v4.32.1", Epoch::V4_32),
    ("v4.32.2", Epoch::V4_32),
    ("v4.33.0", Epoch::V4_33),
    ("v4.33.1", Epoch::V4_33),
    ("v4.34.0", Epoch::V4_33),
    ("v4.34.1", Epoch::V4_33),
    ("v4.35.0", Epoch::V4_33),
    ("v4.36.0", Epoch::V4_36),
    ("v4.37.0", Epoch::V4_37),
    // Lake has no change from v4.37.0: the tag changes only the version
    // number and the OpenSSL of the release build.
    ("v4.37.1", Epoch::V4_37),
    ("v4.38.0-rc2", Epoch::V4_38),
];

impl Epoch {
    /// The epoch of a toolchain tag such as `v4.36.0`, or `None` if the tag
    /// was not tested.
    ///
    /// ```
    /// use zan_trace::Epoch;
    /// assert_eq!(Epoch::for_tag("v4.36.0"), Some(Epoch::V4_36));
    /// assert_eq!(Epoch::for_tag("v4.36.1"), None);
    /// ```
    pub fn for_tag(tag: &str) -> Option<Epoch> {
        TESTED.iter().find(|(t, _)| *t == tag).map(|(_, e)| *e)
    }

    /// The tested tags, oldest first.
    pub fn tested_tags() -> impl Iterator<Item = &'static str> {
        TESTED.iter().map(|(t, _)| *t)
    }

    /// Whether `MACOSX_DEPLOYMENT_TARGET` enters the links on macOS with
    /// this tested tag (`buildLeanExeSync` from v4.34.0). The epoch
    /// [`Epoch::V4_33`] has tags of both kinds.
    pub(crate) fn links_have_deployment_target(tag: &str) -> bool {
        let new = Epoch::for_tag(tag).is_some_and(|e| e != Epoch::V4_32);
        new && !tag.starts_with("v4.33.")
    }

    /// Whether the import artifacts of a module file include `.ir.sig`.
    pub(crate) const fn has_ir_sig(self) -> bool {
        !matches!(self, Epoch::V4_32)
    }

    /// Whether the outputs of a module in the cache can leave out `c`
    /// (`ModuleOutputDescrs.c?`).
    pub(crate) const fn c_is_optional(self) -> bool {
        !matches!(self, Epoch::V4_32 | Epoch::V4_33)
    }

    /// Whether the library `extraDep` input is a leaf with no inputs.
    pub(crate) const fn lib_extra_dep_is_leaf(self) -> bool {
        matches!(self, Epoch::V4_37 | Epoch::V4_38)
    }

    /// Whether `deps` of a module file has the `imports (leanir)` input.
    pub(crate) const fn has_ir_sig_imports(self) -> bool {
        matches!(self, Epoch::V4_38)
    }

    /// Whether `lake setup-file` loads the imports of a module file at
    /// `.server` (`importLevel isModule (inServer := true)`). Before
    /// v4.37.0, Lake loads them at `.exported`.
    pub(crate) const fn setup_is_in_server(self) -> bool {
        matches!(self, Epoch::V4_37 | Epoch::V4_38)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_tested_tags_have_an_epoch() {
        assert_eq!(Epoch::for_tag("v4.32.0"), Some(Epoch::V4_32));
        assert_eq!(Epoch::for_tag("v4.32.2"), Some(Epoch::V4_32));
        assert_eq!(Epoch::for_tag("v4.33.0"), Some(Epoch::V4_33));
        assert_eq!(Epoch::for_tag("v4.35.0"), Some(Epoch::V4_33));
        assert_eq!(Epoch::for_tag("v4.36.0"), Some(Epoch::V4_36));
        assert_eq!(Epoch::for_tag("v4.37.0"), Some(Epoch::V4_37));
        assert_eq!(Epoch::for_tag("v4.37.1"), Some(Epoch::V4_37));
        assert_eq!(Epoch::for_tag("v4.38.0-rc2"), Some(Epoch::V4_38));
        for tag in [
            "v4.32.3",
            "v4.35.0-rc4",
            "v4.37.2",
            "v4.38.0-rc1",
            "v4.38.0",
            "4.36.0",
            "",
        ] {
            assert_eq!(Epoch::for_tag(tag), None, "{tag}");
        }
        assert_eq!(Epoch::tested_tags().count(), 12);
    }
}
