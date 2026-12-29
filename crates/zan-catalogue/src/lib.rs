//! The toolchain catalogue of zan.
//!
//! `release.lean-lang.org` lists the Lean releases, but it has no sizes and
//! no checksums. The catalogue adds them: for each release it records the
//! size and the SHA-256 of each `.tar.zst` asset, from the digest that
//! GitHub publishes for the asset. For some assets it also records what the
//! archive contains: the unpacked size, the number of entries and the tree
//! hash.
//!
//! The zan binary embeds a catalogue, which [`embedded`] returns. The
//! generator in `zan-dev` makes it again from the upstream data, and a
//! scheduled CI job opens a pull request when it changes. zan installs a
//! toolchain only if the SHA-256 of the archive is the one in the
//! catalogue, so a mirror or a changed asset cannot change what zan
//! installs.
//!
//! This crate does no I/O. [`upstream`] parses the release index and the
//! GitHub release API, and [`codec`] reads and writes the binary form.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

pub mod codec;
mod error;
mod model;
mod platform;
pub mod upstream;

use std::sync::OnceLock;

pub use codec::{DecodeError, DecodeReason, decode, encode, to_text};
pub use error::Error;
pub use model::{Asset, Catalogue, Invalid, Origin, Release, Unpacked};
pub use platform::{Platform, split_asset_name};

/// The origin of the stable releases and the release candidates.
pub const LEAN4: &str = "leanprover/lean4";

/// The origin of the nightly builds.
pub const LEAN4_NIGHTLY: &str = "leanprover/lean4-nightly";

/// The asset URL template of [`LEAN4`].
pub const LEAN4_TEMPLATE: &str =
    "https://releases.lean-lang.org/lean4/{tag}/lean-{version}-{platform}.tar.zst";

/// The asset URL template of [`LEAN4_NIGHTLY`].
pub const LEAN4_NIGHTLY_TEMPLATE: &str = "https://github.com/leanprover/lean4-nightly/releases/download/{tag}/lean-{version}-{platform}.tar.zst";

/// The second URL of a [`LEAN4`] archive: its place on GitHub.
/// `releases.lean-lang.org` sends each download there. `None` if `url` is
/// not on that server.
pub fn github_url(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://releases.lean-lang.org/lean4/")?;
    Some(format!(
        "https://github.com/leanprover/lean4/releases/download/{rest}"
    ))
}

/// The binary form of the embedded catalogue.
pub const EMBEDDED: &[u8] = include_bytes!("../data/catalogue.bin");

/// The catalogue that this build of zan embeds.
pub fn embedded() -> &'static Catalogue {
    static CATALOGUE: OnceLock<Catalogue> = OnceLock::new();
    CATALOGUE.get_or_init(|| {
        // The test `embedded_catalogue_is_valid` decodes the same bytes, so
        // this cannot fail in a build that passed the tests.
        decode(EMBEDDED).expect("the embedded catalogue is valid")
    })
}
