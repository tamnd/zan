//! The files that Lake writes for a new package.
//!
//! `zan new` and `zan init` must write the same files as `lake new` and
//! `lake init`. [`plan`] gives these files for a package name, a template
//! and a toolchain. The caller writes them and makes the git repository.
//!
//! ```
//! use zan_lakefile::{Lang, Options, PackageName, Template, plan};
//!
//! let name = PackageName::parse("hello").unwrap();
//! let options = Options {
//!     name: &name,
//!     template: Template::Lib,
//!     lang: Lang::Toml,
//!     toolchain: "leanprover/lean4:v4.36.0",
//!     mathlib_rev: None,
//! };
//! let plan = plan(&options, |_| false);
//! assert_eq!(plan.files[1].path.to_str(), Some("lakefile.toml"));
//! assert!(plan.files[1].contents.contains("defaultTargets = [\"Hello\"]"));
//! ```
//!
//! This crate does no I/O. Each file says which Lean file it comes from
//! (Apache-2.0).

mod error;
mod name;
mod template;
mod version;

pub use error::NameError;
pub use name::{Name, PackageName, quote};
pub use template::{CONFIG_FILES, File, Lang, Options, Plan, Template, plan};
pub use version::lean_version;
