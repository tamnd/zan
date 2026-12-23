//! Lean release ordering and the elan toolchain name grammar.
//!
//! This crate does no I/O. [`LeanRelease`] parses and orders release tags.
//! [`parse_name`] turns a toolchain name into its canonical form, as elan
//! does. The [`lake`] module has the versions, ranges and toolchain order of
//! Lake itself.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

pub mod lake;
mod name;
mod release;

pub use name::{
    Channel, DEFAULT_ORIGIN, Lookup, NameError, Remote, ToolchainName, dir_name, from_dir_name,
    looks_like_path, match_grammar, parse_name, parse_resolved,
};
pub use release::{Kind, LeanRelease, MAX_PRE, Pre};
