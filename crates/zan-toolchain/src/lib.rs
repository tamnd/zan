//! Lean toolchains for zan.
//!
//! This crate finds the release for a toolchain name, installs it into the
//! store, lists the installed toolchains and removes them.
//!
//! - [`resolve`] parses a name with elan's grammar, replaces a channel with
//!   the newest release of the channel, and finds the archive for the
//!   platform in the catalogue.
//! - [`install`] downloads the archive, checks its SHA-256 while it reads,
//!   extracts it, makes the files store objects and moves the toolchain
//!   into `toolchains-v1/<dir>` with one rename.
//! - [`installed`] lists the toolchains of zan and of elan.
//! - [`uninstall`] removes a toolchain that zan installed. The objects stay
//!   in the store until garbage collection.
//!
//! zan never writes to the toolchains of elan.

mod dirs;
mod error;
mod install;
mod list;
mod receipt;
mod resolve;
mod uninstall;

pub use dirs::Dirs;
pub use error::Error;
pub use install::{Event, Installed, Outcome, install};
pub use list::{InstalledToolchain, Source, installed};
pub use receipt::{RECEIPT, Receipt};
pub use resolve::{Target, canonical, parse, resolve};
pub use uninstall::{Removed, uninstall};

/// The directory in the store that holds the toolchains.
pub const TOOLCHAINS: &str = "toolchains-v1";
