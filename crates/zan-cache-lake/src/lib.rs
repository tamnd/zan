//! Download build outputs from a Lake cache service.
//!
//! Lake (from Lean v4.37) can download the build outputs of a package from a
//! cache service. There are two kinds of service. Reservoir is the package
//! registry of Lean. An S3 service is a plain bucket, for example
//! `https://lakecache.mathlib.org`. This crate is the `get` side of that
//! protocol, for `zan cache get`:
//!
//! 1. [`Getter::fetch_revision`] downloads the mappings file of a Git
//!    revision and reads it into a [`CacheMap`]. Each line maps the input
//!    hash of a build step to the artifacts that the step made.
//! 2. [`Getter::write_outputs`] writes one outputs file for each line, as
//!    Lake does.
//! 3. [`Getter::download`] downloads the artifacts that are not in the
//!    Lake cache, checks the Lake hash of each one, adds it to the store of
//!    zan and links it into the Lake cache.
//!
//! The files go where Lake looks for them (see [`LakeCache`]), so a later
//! `lake build` restores the outputs from the cache and compiles nothing.
//!
//! [`stage`] and [`Unstager`] move build outputs between the Lake cache and
//! a staging directory, as `lake cache stage` and `lake cache unstage` do.
//!
//! [`Putter`] uploads build outputs to an S3 service, as `lake cache put`
//! and `lake cache put-staged` do.
//!
//! [`config`] finds the services as Lake finds them: from the Lake system
//! configuration, from the packages, and from the old environment
//! variables.
//!
//! The protocol follows `Lake/Config/Cache.lean`, `Lake/Load/Toml.lean`
//! and `Lake/CLI/Main.lean` of Lean v4.38 (Copyright (c) 2025 Mac Malone,
//! Apache-2.0).

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

pub mod config;
mod descr;
mod error;
mod get;
mod layout;
mod map;
mod profile;
mod put;
mod service;
mod stage;

pub use descr::ArtifactDescr;
pub use error::Error;
pub use get::{Downloaded, Fetched, Getter, RevisionQuery};
pub use layout::LakeCache;
pub use map::{CacheMap, Loaded};
pub use profile::{ContentHash, LakeCacheProfile};
pub use put::{
    ARTIFACT_CONTENT_TYPE, Artifacts, MAPPINGS_CONTENT_TYPE, MappingsOutcome, Put, Putter,
};
pub use service::{Endpoints, Scope, Service, host_platform, toolchain_dir};
pub use stage::{
    OutputsOrigin, Problem, STAGING_OUTPUTS_FILE, Staged, StagingDir, Unstaged, Unstager,
    read_mappings, stage, staged_artifacts,
};
pub use zan_reservoir::{
    DEFAULT_API as DEFAULT_RESERVOIR_API, HEADERS as RESERVOIR_HEADERS, uri_encode,
};
