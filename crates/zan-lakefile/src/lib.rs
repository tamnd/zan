//! `lakefile.toml` as Lake reads it, and the files that Lake writes for a
//! new package.
//!
//! [`Lakefile::parse`] reads a `lakefile.toml` with the rules of a Lake
//! release. It gives the same configuration, the same defaults and the same
//! errors as `loadTomlConfig` of that release, from Lean v4.30.0. The rules
//! changed in some releases, so the caller gives the release, which
//! [`LakeVersion::of_toolchain`] gets from `lean-toolchain`.
//!
//! ```
//! use zan_lakefile::{LakeVersion, Lakefile};
//!
//! let text = "name = \"hello\"\nsrcDir = 1\n";
//! let err = Lakefile::parse("lakefile.toml", text, LakeVersion::new(36)).unwrap_err();
//! assert_eq!(err.to_string(), "lakefile.toml:2:9: expected string");
//! ```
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
//! [`Lakefile::add_require`], [`Lakefile::remove_require`] and the other
//! edit methods change the `[[require]]` entries for `zan add`,
//! `zan remove` and `zan upgrade`. They change only the bytes of the entry,
//! and parse the new text again to check that Lake reads the wanted
//! change and nothing else.
//!
//! [`set_lean_require_rev`] changes the revision of one `require` in a
//! `lakefile.lean`, for `zan upgrade`, when it can read that `require`
//! completely. [`lean_requires`] lists the `require` commands of a
//! `lakefile.lean`. [`lean_require_line`] gives the `require` line that
//! `zan add` shows for a `lakefile.lean`.
//!
//! This crate does no I/O. Each file says which Lean file it comes from
//! (Apache-2.0).

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

mod decode;
mod edit;
mod error;
mod field;
mod lake;
mod lakefile;
mod lean_edit;
mod lean_name;
mod model;
mod name;
mod template;
mod toml;
mod unknown;
mod ver;
mod version;

pub use edit::{Change, EditError, Edited, KeyChange, NewRequire, NewSource, Pin};
pub use error::{DecodeError, LakefileError, NameError};
pub use lake::LakeVersion;
pub use lakefile::Lakefile;
pub use lean_edit::{
    LeanEditError, LeanEdited, LeanRefusal, LeanRequire, LeanRevPlace, lean_require_line,
    lean_require_names, lean_requires, set_lean_require_rev,
};
pub use lean_name::{LeanName, NamePart};
pub use model::{
    CacheKind, CacheService, Config, FieldValue, Fields, Glob, LeanOption, OptionValue, Pattern,
    Require, RequireVersion, Source, Target, TargetKind,
};
pub use name::{Name, PackageName, quote};
pub use template::{CONFIG_FILES, File, Lang, Options, Plan, Template, plan};
pub use unknown::{UnknownKey, nearest};
pub use ver::{Comparator, CompareOp, InputVer, StdVer, VerRange};
pub use version::lean_version;
