//! A build engine that runs `lean` on the modules of a Lake workspace and
//! writes the same files as `lake build`.
//!
//! `zan build` uses the engine when `ZAN_BUILD_ENGINE` is `native`. When
//! the engine meets a case that it does not model, it stops and the caller
//! must give the build to Lake ([`Outcome::Fallback`]). The caller also
//! gives the build to Lake before the engine starts when a library needs
//! more than its modules, such as `extraDepTargets`, `precompileModules`
//! or native libraries, because the engine does not see these. One custom
//! target is an exception: `widgetJsAll` of a ProofWidgets lakefile that
//! zan knows. When Lake runs no command for it, the caller gives the hash
//! of its job in [`Library::extra_dep`], and the engine builds the
//! modules. This lets the engine build a project that uses Mathlib.
//! The first build after a clone also goes to Lake when Lake can download
//! a build of a dependency (Reservoir or a GitHub release), because the
//! engine uses no network.
//!
//! The engine builds only the modules of `lean_lib` targets, for the Lake
//! tags of [`Profile::tags`]. For each module it writes the files that
//! `Module.buildLean` writes: the `.olean` and the other artifacts (from
//! `lean`), the setup file, the `.hash` files and the `.trace` file. A Lake
//! that runs after the engine finds these modules up to date.
//!
//! ```no_run
//! # fn config() -> zan_build::Config { unimplemented!() }
//! let config = config();
//! match zan_build::build(&config, &|event| eprintln!("{}: {:?}", event.module, event.kind)) {
//!     zan_build::Outcome::Done { summary, .. } => assert!(summary.is_success()),
//!     zan_build::Outcome::Fallback(reason) => eprintln!("Lake builds: {reason}"),
//! }
//! ```
//!
//! The engine starts a `lean` process only when the memory of the running
//! ones and the estimate for the new one are inside [`Config::memory`].
//! The estimate comes from the last builds ([`Config::history`]), or from
//! the size of the files that the module imports.
//!
//! This crate does not print, does not read environment variables and does
//! not exit. The caller takes the build lock ([`lock`]) and gives the
//! environment of Lake in [`Config::env`].

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

mod admission;
mod children;
mod config;
mod engine;
mod error;
mod history;
pub mod lean;
pub mod lock;
mod memory;
mod outputs;
mod profile;
mod setup;
mod warnings;

pub use children::Usage;
pub use config::{Config, Library, Package, Target};
pub use engine::{Event, Killed, Kind, Outcome, Summary, Timing, build};
pub use error::Error;
pub use lean::{Level, LogEntry};
pub use memory::Limit;
pub use profile::Profile;
