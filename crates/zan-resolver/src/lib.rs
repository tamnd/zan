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
mod source;

pub use epoch::UpdateEpoch;
pub use error::Error;
pub use event::{Candidate, Event, Level};
pub use git::ExistingClone;
pub use require::{InputVer, Require, RequireSource};
pub use resolve::{Input, Outcome, Resolution, Root, Step, resolve};
pub use source::{ConfigLang, Location, Ref, Refs, Source, SourceError};
