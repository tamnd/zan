//! Lake's `.trace` and `.hash` files.
//!
//! Lake decides if a module is up to date from its trace: the hash of all
//! the inputs of the build (`depHash`), the input tree, the artifacts and
//! the log. This crate reads and writes these files with the same bytes as
//! Lake, and computes the trace of a module ([`module_trace`]). The hash
//! functions are in [`zan_hash`].
//!
//! The writer (`Json.pretty` with a line width of 80) has the same source
//! in Lake from v4.32.0 to v4.38.0-rc2. The bytes are checked against
//! files that each Lake tag of [`Epoch::tested_tags`] wrote, in
//! `tests/lake_files.rs`.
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
//!   the links of shared libraries and executables from v4.34.0
//!   ([`exe_trace`]). It does not enter the trace of a module, of an object
//!   file or of a static library.
//!
//! Other variables (`LAKE_*`, `ELAN_TOOLCHAIN`, `LEAN_PATH`) do not enter
//! a trace.
//!
//! # Module traces
//!
//! [`module_trace`] gives [`Outcome::Known`] only when zan knows every
//! input. A wrong "up to date" is worse than no answer, so each doubt gives
//! [`Outcome::Unknown`] with a reason:
//!
//! - a Lake tag that was not compared with real traces ([`Epoch`]);
//! - native libraries that enter the trace;
//! - `compiler.postponeCompile` in the module or in an import;
//! - a platform that is not known, for `platformIndependent = false`.
//!
//! A module whose library or package depends on a custom target gives
//! [`Outcome::Recorded`]: the subtree of the target comes from the trace on
//! the disk. A recorded trace must not decide that a module is up to date,
//! and the importers of the module are recorded too.
//!
//! The module trace was compared with `lake build` of each tag of
//! [`Epoch::tested_tags`], from v4.32.0 to v4.38.0-rc2, in
//! `tests/module_traces.rs`.
//!
//! # Workspace traces
//!
//! [`trace_workspace`] computes the trace of each module of the targets
//! of a workspace ([`Target`]) and of their imports, and compares it with
//! the `.trace` file on the disk. A module is known only if Lake gives each
//! of its imports artifacts that are known before Lake runs.
//!
//! It also follows what `lake build` does with each module ([`Action`]):
//! up to date, restored from an archive or from Lake's artifact cache,
//! built, or built only if an import changes. The importers get the hashes
//! that Lake gives them: from the `.hash` files, from the bytes of the
//! artifacts, or from the cache. The rules are in the `fetch` module.
//!
//! [`trace_workspace_with`] keeps the result of each module in a trace
//! index with the facts of the files that it read, and takes it from there
//! in the next run if nothing changed. The rules are in the `index` and
//! `probe` modules.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

mod ahead;
mod answer;
mod codec;
mod epoch;
mod error;
mod fetch;
mod file;
mod format;
mod import;
mod index;
pub mod json;
mod known;
mod module;
mod name;
mod native;
mod options;
mod probe;
pub mod setup;
mod tree;
mod warning;
mod workspace;

pub use epoch::Epoch;
pub use error::Error;
pub use fetch::{Action, Restore, Shown};
pub use file::{
    Artifact, Form, Input, InputValue, SCHEMA_VERSION, TraceFile, module_outputs, output_artifacts,
    parse_hash, read_hash_file, write_hash_file,
};
pub use import::{ExportInfo, ImportInfo, ModuleArtifacts, ResolvedImport};
pub use index::{IndexConfig, IndexStats, SETTLE};
pub use known::{
    KnownDep, KnownJob, UNKNOWN_WIDGET_LAKEFILE, WIDGET_TARGET, is_checked_for_facets,
    is_known_widget_lakefile, lakefile_digest,
};
pub use module::{
    ExtraDep, ModuleInput, Outcome, Toolchain, Unknown, module_trace, postpones_compile,
    recorded_extra_dep,
};
pub use name::{name_hash, quick_cmp};
pub use native::{
    Compile, ExeInputs, ExeLink, Link, LinkReport, Make, Native, NativeReports, ObjectReport,
    StaticLib, exe_only_link_args, exe_trace, made_with_messages, object_trace, static_trace,
    trace_native,
};
pub use options::{LeanOptions, OptionValue};
pub use tree::BuildTrace;
pub use warning::import_warning;
pub use workspace::{
    Class, Copies, Difference, Executable, Glob, IndexWrite, Library, Package, Report, Target,
    Workspace, cache_may_have_outputs, trace_workspace, trace_workspace_later,
    trace_workspace_timed, trace_workspace_with,
};
