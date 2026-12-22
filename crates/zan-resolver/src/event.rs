//! The messages that `lake update` prints while it works.

use std::fmt;

use zan_imports::Name;
use zan_version::lake::ToolchainVer;

/// How important an [`Event`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Level {
    /// Lake prints the message with `info:`.
    Info,
    /// Lake prints the message with `warning:`.
    Warning,
    /// A message of zan that Lake does not print, with `note:`.
    Note,
}

/// A toolchain that a package asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The toolchain.
    pub toolchain: ToolchainVer,
    /// The package with the toolchain.
    pub source: Name,
    /// The manifest of the package has `fixedToolchain`.
    pub fixed: bool,
}

/// A message of the resolver that is not an error.
///
/// `Display` gives the text of Lake for the same message. Paths in the
/// text are relative to the workspace directory, where Lake prints
/// absolute paths. The resolver does not make the messages of the Git
/// layer, for example `materializing new dependency`, and it does not make
/// the messages about the restart after a toolchain update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The workspace has no manifest.
    NoPreviousManifest {
        /// The name of the root package.
        root: String,
    },
    /// Lake cannot read the manifest of the workspace and makes a new one.
    IgnoredManifest {
        /// The name of the root package.
        root: String,
        /// The manifest.
        file: String,
        /// Why Lake cannot read it.
        reason: String,
    },
    /// The packages directory moved.
    PackagesDirChanged {
        /// The old directory.
        old: String,
        /// The new directory.
        new: String,
    },
    /// A dependency has no manifest.
    MissingManifest {
        /// The name of the dependency.
        package: String,
        /// The manifest that is not there.
        file: String,
    },
    /// Lake cannot read the manifest of a dependency.
    BadManifest {
        /// The name of the dependency.
        package: String,
        /// The manifest.
        file: String,
        /// Why Lake cannot read it.
        reason: String,
    },
    /// A Reservoir version range chose a version.
    UsingVersion {
        /// The scope and the name of the package.
        full_name: String,
        /// The version.
        version: String,
        /// The commit of the version.
        revision: String,
    },
    /// A package has `lakefile.lean` and `lakefile.toml`.
    BothConfigs {
        /// The name of the package.
        package: String,
        /// The Lean file, which Lake uses.
        lean: String,
        /// The TOML file.
        toml: String,
    },
    /// The root and its dependencies ask for toolchains that do not agree,
    /// so Lake keeps the toolchain.
    ToolchainClash {
        /// The best candidate first, if there is one, then the candidates
        /// that clash with it.
        candidates: Vec<Candidate>,
    },
    /// The toolchain is already the best one.
    ToolchainUpToDate,
    /// No package has a `lean-toolchain`.
    ToolchainNoInfo,
    /// Lake writes a new toolchain and must restart.
    ToolchainUpdate {
        /// The new toolchain.
        toolchain: ToolchainVer,
    },
    /// Lake's order of two versions decided a choice, and zan's order
    /// would choose another way. Lake compares the suffixes of versions as
    /// text, so `v4.40.0-rc10` comes before `v4.40.0-rc2`. The resolver
    /// follows Lake, so that the files are the files that Lake writes.
    /// Lake does not print this message: with `--lake-compat` the caller
    /// does not show it (see [`Event::from_lake`]).
    LakeOrder {
        /// The version that Lake puts first.
        first: String,
        /// The version that Lake puts second.
        second: String,
    },
}

impl Event {
    /// The level of the message.
    pub fn level(&self) -> Level {
        match self {
            Event::IgnoredManifest { .. }
            | Event::MissingManifest { .. }
            | Event::BadManifest { .. }
            | Event::ToolchainClash { .. } => Level::Warning,
            Event::LakeOrder { .. } => Level::Note,
            _ => Level::Info,
        }
    }

    /// Whether Lake prints the message too.
    pub fn from_lake(&self) -> bool {
        !matches!(self, Event::LakeOrder { .. })
    }
}

impl fmt::Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Event::NoPreviousManifest { root } => {
                write!(f, "{root}: no previous manifest, creating one from scratch")
            }
            Event::IgnoredManifest { root, file, reason } => write!(
                f,
                "{root}: ignoring previous manifest because it failed to load: {file}: {reason}"
            ),
            Event::PackagesDirChanged { old, new } => write!(
                f,
                "workspace packages directory changed; renaming '{old}' to '{new}'"
            ),
            Event::MissingManifest { package, file } => {
                write!(f, "{package}: ignoring missing manifest:\n  {file}")
            }
            Event::BadManifest {
                package,
                file,
                reason,
            } => write!(
                f,
                "{package}: ignoring manifest because it failed to load: {file}: {reason}"
            ),
            Event::UsingVersion {
                full_name,
                version,
                revision,
            } => write!(
                f,
                "{full_name}: using version `{version}` at revision `{revision}`"
            ),
            Event::BothConfigs {
                package,
                lean,
                toml,
            } => write!(
                f,
                "{package}: {lean} and {toml} are both present; using {lean}"
            ),
            Event::ToolchainClash { candidates } => {
                f.write_str("toolchain not updated; multiple toolchain candidates:")?;
                for c in candidates {
                    let fixed = if c.fixed { " (fixed toolchain)" } else { "" };
                    write!(f, "\n  {}\n    from {}{fixed}", c.toolchain, c.source)?;
                }
                Ok(())
            }
            Event::ToolchainUpToDate => f.write_str("toolchain not updated; already up-to-date"),
            Event::ToolchainNoInfo => {
                f.write_str("toolchain not updated; no toolchain information found")
            }
            Event::ToolchainUpdate { toolchain } => {
                write!(f, "updating toolchain to '{toolchain}'")
            }
            Event::LakeOrder { first, second } => {
                write!(f, "Lake orders {first} before {second}; zan followed Lake")
            }
        }
    }
}
