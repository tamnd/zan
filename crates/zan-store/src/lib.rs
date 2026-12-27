//! The content-addressed store of zan.
//!
//! The store is a directory, by default `~/.cache/zan`. This crate manages
//! the parts that hold files:
//!
//! - `objects-v1/<ab>/<id>`: immutable files. The name is the BLAKE3-256 of
//!   the content, as 64 hex digits, with the suffix `.x` for an executable
//!   file. The first 2 digits are a shard directory.
//! - `trees-v1/<id>.tree`: trees. A tree is the sorted list of the entries
//!   of one directory hierarchy, in a canonical text form. Its name is the
//!   BLAKE3-256 of that form. See [`Tree`].
//! - `tmp/`: staging. Each new object, tree and directory is first written
//!   here and then renamed into its place, so that a reader sees nothing or
//!   the complete result.
//!
//! The rules:
//!
//! 1. An object never changes after it is in `objects-v1`. It is read-only.
//! 2. Each publish is one rename from `tmp/`, which is on the same file
//!    system as the buckets.
//! 3. Data is checked before it becomes an object. [`Store::put_reader`]
//!    can compare the BLAKE3 with an expected id.
//! 4. Readers take no locks. Many processes can add objects at the same time,
//!    because two writers of one object write the same bytes.
//!
//! [`Store::adopt`] makes objects from a directory that is already on the
//! same file system, for example an extracted toolchain, with hard links
//! (clones on macOS for the files that dyld loads) and no second copy of
//! the data. [`Store::publish`] then moves the
//! directory into its place with one rename. [`Store::checkout`] makes a
//! tree appear at a path through a [`zan_fs::Linker`], which uses clones,
//! hard links or copies.
//!
//! A shared directory ([`SharedDir`]) is a directory in a bucket that zan
//! builds one time in `tmp/`, moves into place and marks complete with a
//! marker file. Many projects then read it, under a lock that gc also
//! takes.
//!
//! `cc-objects-v1` has the object files of modules that a build compiled
//! before (see [`Store::compiled`]). A project gets a clone or a copy of
//! such a file, never a hard link.
//!
//! [`Store::prune`] and [`Store::clean`] remove data under the exclusive
//! store lock (`.lock`), and [`disk_usage`] measures the store. A writer
//! that uses an object or a tree again holds the prune lock
//! (`.prune.lock`) shared for a short time, and prune holds it exclusively
//! while it deletes. So a prune never deletes an object that a writer just
//! found and linked.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

mod adopt;
mod checkout;
mod compiled;
mod error;
mod id;
mod maintain;
mod share;
mod shared_dir;
mod store;
mod tree;
mod usage;
mod work;

pub use adopt::Adopted;
pub use checkout::Checkout;
pub use compiled::{COMPILED_AGE, CompiledFile};
pub use error::Error;
pub use id::{ObjectId, ParseIdError, TreeId};
pub use maintain::{
    BUCKETS, Cleaned, GRACE, MARKERS, PruneOptions, Pruned, StoreLock, TMP_AGE, disk_bytes,
    own_bytes, remove_tree,
};
pub use shared_dir::{SHARED_LOCK_EXT, SHARED_MARKER_EXT, SharedBuild, SharedDir, SharedSweep};
pub use store::{OBJECT_MTIME, Object, Staging, Store};
pub use tree::{Entry, Node, Reason, Tree, TreeError};
pub use usage::{BucketUsage, DirUsage, StoreUsage, Usage, disk_usage, store_usage};
pub use work::WorkDir;

/// The layout version of the top level of the store, in the `VERSION` file.
pub const VERSION: u32 = 1;

/// The directory of the objects.
pub const OBJECTS: &str = "objects-v1";

/// The directory of the trees.
pub const TREES: &str = "trees-v1";

/// The staging directory.
pub const TMP: &str = "tmp";

/// The directory of the installed toolchains.
pub const TOOLCHAINS: &str = "toolchains-v1";

/// The directory of the Mathlib cache.
pub const MATHLIB: &str = "mathlib-v1";

/// The directory of the unpacked Mathlib build trees. Projects hard link
/// their build files from here. Each tree is a directory, so the bucket is
/// not [`TREES`], which holds manifest files.
pub const MATHLIB_TREES: &str = "mathlib-trees-v1";

/// The directory of the Mathlib build trees that projects clone their
/// build files from. These trees are not read-only, because a clone is a
/// file of its own, so they are not in [`MATHLIB_TREES`].
pub const MATHLIB_CLONE_TREES: &str = "mathlib-clone-trees-v1";

/// The default Lake cache directory (`LAKE_CACHE_DIR`).
pub const LAKE: &str = "lake-v1";

/// The directory of the answers of the `lake` proxy, for example the
/// output of `lake --version` for each toolchain.
pub const LAKE_PROXY: &str = "lake-proxy-v1";

/// The directory of the tools that zan downloads or builds.
pub const TOOLS: &str = "tools-v1";

/// The tools that `zan tool run` built. It has one bucket of shared
/// directories (see [`SharedDir`]) for each toolchain.
pub const TOOL_RUNS: &str = "tools-v1/run";

/// The directory of the files that a C compiler made from the `.c` files of
/// Lean modules. See [`Store::compiled`].
pub const COMPILED: &str = "cc-objects-v1";

/// The directory of small indexes and cached answers, for example the
/// answers of the Reservoir API in `index-v1/reservoir/` and the Mathlib
/// module hashes in `index-v1/mathlib-hashes/`.
pub const INDEX: &str = "index-v1";

/// The lock file that a prune holds exclusively while it deletes objects
/// and trees. Writers hold it shared while they use an object or a tree
/// that is in the store.
pub(crate) const PRUNE_LOCK: &str = ".prune.lock";
