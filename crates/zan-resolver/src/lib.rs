//! Choose the dependencies of a Lean workspace as `lake update` does.
//!
//! [`resolve`] takes the root package, the old manifest and the command
//! line, and gives the new `lake-manifest.json`, byte for byte as Lake
//! writes it. It does no I/O. The Git refs, the files of commits and of
//! the workspace, the `require`s of lakefiles and the Reservoir answers
//! come through the [`Source`] trait.
//!
//! The choices of `lake update` changed between Lean versions. An
//! [`UpdateEpoch`] names the behaviour to copy; [`UpdateEpoch::of_toolchain`]
//! gives it for a toolchain.
//!
//! When zan writes a `require` itself, [`select::select`] chooses the
//! revision whose `lean-toolchain` is the toolchain of the project.
//!
//! # Unsafe paths
//!
//! Lake builds paths from text that other people write: package names,
//! Reservoir names, `subDir`, `configFile` and `manifestFile` of manifest
//! entries, and the `packagesDir` of an old manifest. Lake does not check
//! them. A name such as `«../../x»` makes Lake clone or copy outside the
//! packages directory, and a copy first removes its target.
//!
//! The resolver refuses these paths with [`Error::UnsafePath`] (code
//! `Z0410`), and Lake does not. This is a deliberate difference. A clone
//! or a copy must be strictly inside the packages directory. `subDir`,
//! `configFile` and `manifestFile` must stay inside the package
//! directory. The old packages directory must be strictly inside the
//! workspace. A name with `/` that stays inside, such as `«a/b»`, works
//! as in Lake. See [`path::is_inside`] for the rules, and [`Step`] for
//! the checks that the code that runs the steps must add.
//!
//! The crate translates parts of Lake (`src/lake/Lake/Load/Resolve.lean`,
//! `Materialize.lean`, `Package.lean` and `Lake/Util/Git.lean`), from
//! Lean 4 (Copyright (c) 2017 Microsoft Corporation, 2022 Mac Malone,
//! Apache-2.0).

mod epoch;
mod error;
mod event;
mod git;
pub mod path;
mod require;
mod resolve;
pub mod select;
mod source;

pub use epoch::UpdateEpoch;
pub use error::{Error, PathKind};
pub use event::{Candidate, Event, Level};
pub use git::ExistingClone;
pub use require::{InputVer, Require, RequireSource};
pub use resolve::{Input, Outcome, Resolution, Root, Step, resolve};
pub use source::{ConfigLang, Location, Ref, Refs, Source, SourceError};
