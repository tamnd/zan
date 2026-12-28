//! What the engine does differently for each Lake tag.
//!
//! The engine builds a module as `Module.buildLean` and `buildAction` in
//! `src/lake/Lake/Build/Module.lean` and `Common.lean` of the tag do. The
//! rules of each tag here come from a line by line read of the Lake and
//! Lean sources of the tag. The workflows `build_engine` and
//! `build_engine_real` compare the files with those of a real Lake build
//! for each tag. For any other tag the build goes to Lake.

use zan_trace::Epoch;

/// The rules of one Lake tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Profile {
    /// The tag, such as `v4.37.1`.
    pub tag: &'static str,
    /// The epoch of the traces of the tag.
    pub epoch: Epoch,
    /// Lake checks after the build that the modification time of the
    /// source did not change, and else fails the module with
    /// [`crate::lean::changed_text`]. v4.37.0 added the check.
    pub checks_source_time: bool,
    /// `buildAction` deletes the old trace before the build. v4.37.0 added
    /// this. Before, a failed build leaves the old trace. The engine always
    /// removes it first, and writes it again when a build fails.
    pub deletes_trace_first: bool,
    /// When the output of `lean` is not UTF-8, the error of Lean names the
    /// command and the stream. v4.37.0 changed `IO.Process.output` to do
    /// this. See [`crate::lean::not_text_error`].
    pub names_output_stream: bool,
}

/// The tags that the engine builds for.
///
/// - v4.35.0 and v4.36.0: `buildAction` keeps the old trace until the build
///   is done, and `Module.buildLean` has no check of the source time. The
///   two differ for `compiler.postponeCompile`, which goes to Lake, and in
///   when they remove the old `.hash` files.
/// - v4.37.0 and v4.37.1, which have the same Lake: `buildAction` deletes
///   the old trace first, `Module.buildLean` checks the source time after
///   the run of `lean`, the error for output that is not UTF-8 names the
///   stream, and a trace has the warnings about the indirect imports.
/// - v4.38.0-rc2: as v4.37, but a trace has no warnings about the indirect
///   imports, and the setup file has only the `.olean` of a plain import.
const PROFILES: [Profile; 5] = [
    Profile {
        tag: "v4.35.0",
        epoch: Epoch::V4_33,
        checks_source_time: false,
        deletes_trace_first: false,
        names_output_stream: false,
    },
    Profile {
        tag: "v4.36.0",
        epoch: Epoch::V4_36,
        checks_source_time: false,
        deletes_trace_first: false,
        names_output_stream: false,
    },
    Profile {
        tag: "v4.37.0",
        epoch: Epoch::V4_37,
        checks_source_time: true,
        deletes_trace_first: true,
        names_output_stream: true,
    },
    Profile {
        tag: "v4.37.1",
        epoch: Epoch::V4_37,
        checks_source_time: true,
        deletes_trace_first: true,
        names_output_stream: true,
    },
    Profile {
        tag: "v4.38.0-rc2",
        epoch: Epoch::V4_38,
        checks_source_time: true,
        deletes_trace_first: true,
        names_output_stream: true,
    },
];

impl Profile {
    /// The profile of a toolchain tag, or `None` if the engine does not
    /// build for it.
    ///
    /// ```
    /// use zan_build::Profile;
    /// assert!(Profile::for_tag("v4.37.1").is_some());
    /// assert!(Profile::for_tag("v4.34.0").is_none());
    /// ```
    pub fn for_tag(tag: &str) -> Option<Profile> {
        PROFILES.iter().copied().find(|p| p.tag == tag)
    }

    /// Whether the trace of a module has the warnings about the module
    /// system of its indirect imports. Only v4.37 has them.
    pub(crate) fn saves_import_warnings(&self) -> bool {
        self.epoch == Epoch::V4_37
    }

    /// Whether Lake removes the `.hash` files of a module only after `lean`
    /// made the new files, so that a failed build leaves them. v4.36.0
    /// removes them before.
    pub(crate) fn clears_hashes_last(&self) -> bool {
        self.epoch == Epoch::V4_33
    }

    /// Whether the setup file of a module file has only the `.olean` of a
    /// plain import. v4.38 added this (`elabOnlyImports`).
    pub(crate) fn imports_only_oleans(&self) -> bool {
        self.epoch == Epoch::V4_38
    }

    /// The tags that the engine builds for.
    pub fn tags() -> impl Iterator<Item = &'static str> {
        PROFILES.iter().map(|p| p.tag)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_tag_has_its_epoch() {
        for tag in Profile::tags() {
            let profile = Profile::for_tag(tag).unwrap();
            assert_eq!(Epoch::for_tag(tag), Some(profile.epoch), "{tag}");
        }
        assert!(Profile::for_tag("v4.38.0-rc1").is_none());
    }
}
