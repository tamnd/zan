//! Lake's `.trace` and `.hash` files.
//!
//! Lake decides if a module is up to date from its trace: the hash of all
//! the inputs of the build (`depHash`), the input tree, the artifacts and
//! the log. This crate reads and writes these files with the same bytes as
//! Lake. The hash functions are in [`zan_hash`].
//!
//! The writer (`Json.pretty` with a line width of 80) has the same source
//! in Lake from v4.32.0 to v4.38.0-rc2. The bytes are checked against
//! files that Lake v4.36.0 wrote, in `tests/lake_files.rs`. Other tags are
//! not checked yet.
//!
//! # File rules
//!
//! - A `.trace` file is one JSON object with the keys in descending order
//!   (`synthetic`, `schemaVersion`, `outputs`, `log`, `inputs`, `depHash`)
//!   and no newline at the end.
//! - A hash is 16 lowercase hexadecimal characters. Lake does not accept
//!   uppercase in `depHash`, in a `.hash` file or in an artifact name.
//! - A file with no `schemaVersion` has its `depHash` as a decimal string.
//!   A bare number is a stub that is never up to date.
//!
//! # Environment variables in traces
//!
//! From the Lake source of v4.32.0 to v4.38.0-rc2, two environment
//! variables change a trace:
//!
//! - `LEAN_GITHASH`: if it is set and not empty, Lake uses it in place of
//!   the commit of the toolchain in the Lean input of each module trace.
//! - `MACOSX_DEPLOYMENT_TARGET`: on macOS only, it enters the traces of
//!   the C compile jobs (`.c.o` files), not the trace of a module. If it is
//!   not set, Lake uses `99.0`.
//!
//! Other variables (`LAKE_*`, `ELAN_TOOLCHAIN`, `LEAN_PATH`) do not enter
//! a trace.

mod error;
mod file;
mod format;
pub mod json;

pub use error::Error;
pub use file::{
    Artifact, Form, Input, InputValue, SCHEMA_VERSION, TraceFile, output_artifacts, parse_hash,
    read_hash_file, write_hash_file,
};
