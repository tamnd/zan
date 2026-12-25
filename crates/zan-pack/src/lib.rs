//! The bundle of `zan pack`: one file with all that a computer with no
//! network needs to open a Lean project.
//!
//! A bundle is a tar file with no compression. Its first entry,
//! `bundle.json`, is the [`Index`]: it lists each other entry with its size
//! and its BLAKE3. The other entries are the parts, in a fixed order:
//!
//! | Path | Content |
//! |---|---|
//! | `zan/<platform>/zan` | the zan binary (`zan.exe` on Windows) |
//! | `git/<repo id>/<commit>.pack` | the objects of a pinned commit |
//! | `toolchains/<archive>` | the toolchain archive as Lean publishes it |
//! | `mathlib/<hash>.ltar` | the build files of one Mathlib module |
//!
//! The tar has only what the index says: [`Reader`] makes each header from
//! the index and compares it with the 512 bytes in the file. So a bundle
//! can have no link, no other path, no second entry for a path and no
//! extension header, and no number from a header has an effect.
//!
//! # What the checks prove
//!
//! A bundle comes from another person, so [`Reader`] takes nothing in it as
//! true. It proves that the parts are the ones of the index, and
//! [`Index::id`] names the index. The maker and the receiver can compare
//! the two ids. The index itself proves nothing about where the parts come
//! from. The caller has to check:
//!
//! - a toolchain archive against the SHA-256 in the catalogue of zan;
//! - a Git pack with [`zan_git::Quarantine`], against the pinned commit;
//! - the names of the `.ltar` files against the sources. Nothing can check
//!   the content of these files, so they are only as trustworthy as the
//!   person who made the bundle;
//! - the zan binaries are never run or installed by an import.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

mod error;
mod index;
mod platform;
mod reader;
mod tar;
mod writer;

pub use error::Error;
pub use index::{
    Archive, Commit, FORMAT, Id, Index, Kind, MAX_INDEX, MAX_PART, MAX_PARTS, MAX_ZAN, Part,
    git_path, ltar_path, toolchain_path, zan_path,
};
pub use platform::{parse_platform, platform_name, zan_target};
pub use reader::Reader;
pub use tar::packed_size;
pub use writer::Writer;

/// The name of the first entry of a bundle, the [`Index`].
pub const INDEX: &str = "bundle.json";
