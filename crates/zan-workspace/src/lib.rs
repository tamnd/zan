//! Find the root of a Lean workspace and load its packages.
//!
//! [`find_root`] finds the workspace root from any directory, as spec
//! 8.1.1 says. Lake does not search: it uses the current directory. zan
//! looks up the parent directories for a lakefile, and agrees with Lake
//! where Lake works. In a package of `.lake/packages`, the root is the
//! workspace that has the package in its manifest, so that a file of a
//! dependency gets the toolchain and the options of the workspace.
//!
//! [`Workspace::load`] reads the lakefile of the root, `lean-toolchain`,
//! `lake-manifest.json`, and the lakefile of each package of the manifest
//! in the packages directory. It gives one model: the packages in the
//! order of the manifest, the directory of each, what is on the disk, the
//! `require`s, and the graph that the `require`s make.
//!
//! ```no_run
//! use std::path::Path;
//! use zan_workspace::{Lakefiles, Node, Workspace, find_root};
//!
//! let found = find_root(Path::new("."), None)?;
//! for note in found.notes() {
//!     println!("{note}");
//! }
//! let toolchain = std::fs::read_to_string(found.dir.join("lean-toolchain")).ok();
//! let mut reader = Lakefiles::new(toolchain.as_deref());
//! let ws = Workspace::load(&found, &mut reader)?;
//! for edge in ws.edges(Node::Root) {
//!     println!("{} -> {:?}", edge.require.pretty_name(), edge.to);
//! }
//! # Ok::<(), zan_workspace::Error>(())
//! ```
//!
//! The crate reads each lakefile through the [`ConfigReader`] trait.
//! [`Lakefiles`] reads a `lakefile.toml` with `zan-lakefile` and a
//! `lakefile.lean` with `zan-probe`.
//!
//! The paths of the manifest come from files that other people write.
//! The crate checks them with [`zan_resolver::entry_dir`], so a package
//! directory cannot leave the workspace (Z0410).
//!
//! The crate prints nothing and reads no environment variables. The
//! caller gets the notes for the user as values.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

mod config;
mod error;
mod load;
mod root;

pub use config::{
    ConfigAt, ConfigReader, Lakefiles, PackageConfig, ProbeReader, ReadError, config_of,
    config_of_toml, lake_name, lake_version,
};
pub use error::Error;
pub use load::{Edge, Node, Package, PackageState, Workspace};
pub use root::{DEFAULT_PACKAGES_DIR, Dependency, Found, Note, canonical, find_root};
