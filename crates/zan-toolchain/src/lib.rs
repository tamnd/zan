//! Lean toolchains for zan.
//!
//! This crate finds the release for a toolchain name, installs it into the
//! store, lists the installed toolchains and removes them.
//!
//! - [`active`] finds the active toolchain of a directory in the order of
//!   elan: the `+toolchain` argument, the environment, the overrides,
//!   `lean-toolchain`, `leanpkg.toml` and the default.
//! - [`resolve`] parses a name with elan's grammar, replaces a channel with
//!   the newest release of the channel, and finds the archive for the
//!   platform in the catalogue.
//! - [`install`] downloads the archive, checks its SHA-256 while it reads,
//!   extracts it, makes the files store objects and moves the toolchain
//!   into `toolchains-v1/<dir>` with one rename.
//! - [`installed`] lists the toolchains of zan and of elan.
//! - [`uninstall`] removes a toolchain that zan installed. The objects stay
//!   in the store until the next prune.
//! - [`plan`] finds the toolchains that no root names and that nobody used
//!   in the last days, and [`remove`] removes one of them. [`mark_used`]
//!   records the last use of a toolchain.
//! - [`repair_links`] replaces the hard links that an older zan made for
//!   the programs and libraries of a toolchain on macOS.
//! - [`changed_sources`] finds the source files of Lean that an editor
//!   changed in a toolchain, and [`install`] puts the right files back.
//!
//! - [`Settings`] reads the default toolchain and the directory overrides
//!   of zan and elan, and [`set_default`] and [`set_override`] change the
//!   files of zan.
//! - [`pin`] writes the `lean-toolchain` file of a project.
//! - [`elan`] makes the output of `elan dump-state`, `elan show`,
//!   `elan toolchain list` and `elan toolchain gc --json` for zan's `elan`
//!   proxy, and reads and writes elan's `settings.toml` for
//!   `elan default` and `elan override`.
//!
//! zan never writes to the toolchains of elan. The commands of zan never
//! write the settings of elan: only the `elan` proxy does, when the user
//! runs `elan default` or `elan override`.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

mod active;
mod changed;
mod channel_file;
mod dirs;
pub mod elan;
mod error;
mod gc;
mod install;
mod link;
mod list;
mod pin;
pub mod projects;
mod receipt;
mod repair;
mod resolve;
mod settings;
mod uninstall;

pub use active::{Active, Check, Reason, Request, Resolution, active, canonical_dir, locate};
pub use changed::{ChangedSource, changed_sources};
pub use channel_file::{ChannelFileError, GitHub, channel_file, follow};
pub use dirs::Dirs;
pub use error::Error;
pub use gc::{
    Candidate, Decision, GcRequest, KEEP_DAYS, KnownProject, Plan, Root, RootKind, USED,
    known_projects, last_used, mark_used, plan, project_users, remove, remove_stale_stamps, roots,
};
pub use install::{Event, Installed, Outcome, install, install_file, install_until};
pub use link::{ElanLink, elan_links, links_to, not_found};
pub use list::{InstalledToolchain, Source, installed};
pub use pin::{Pinned, check_pin, pin, project_root};
pub use receipt::{RECEIPT, Receipt};
pub use repair::{Repaired, hard_linked, repair_links};
pub use resolve::{Target, canonical, parse, parse_in, resolve, resolve_channel};
pub use settings::{
    KEYS, Key, OVERRIDES_TOML, Owner, Settings, ZAN_TOML, ZanToml, set_default, set_override,
    string_array, table_array, unknown_keys,
};
pub use uninstall::{Removed, uninstall};

/// The directory in the store that holds the toolchains.
pub const TOOLCHAINS: &str = zan_store::TOOLCHAINS;
