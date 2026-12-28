//! Lean names and the import header of Lean source files.
//!
//! This crate does no I/O.
//!
//! - [`Name`] is a hierarchical Lean name. [`Name::parse`] reads a name as
//!   `String.toName` of Lean does, and `Display` prints it as
//!   `Name.toString` does.
//! - [`parse`] is a port of `Lean.parseImports'`, the parser that Lake uses
//!   to find the imports of a module. It gives the same imports and the same
//!   errors as Lean.
//!
//! The code is a translation of Lean 4 sources (Apache-2.0). Each file says
//! which Lean file it comes from.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

mod chars;
mod name;
mod parse;

pub use name::{Name, Part};
pub use parse::{Header, Import, ParseError, parse, parse_with_end};
