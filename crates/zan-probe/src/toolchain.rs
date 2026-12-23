//! The toolchain that the probe uses.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use zan_version::{LeanRelease, Pre};

use crate::error::Error;

/// The first bytes of each `.olean` file.
const OLEAN_MAGIC: &[u8; 5] = b"olean";

/// The length of the fixed `.olean` header.
const OLEAN_HEADER: usize = 88;

/// A toolchain directory, with the Git commit of its Lean.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toolchain {
    dir: PathBuf,
    githash: String,
    release: Option<LeanRelease>,
}

impl Toolchain {
    /// Open the toolchain in `dir`.
    ///
    /// zan reads the Git commit and the Lean version from the header of
    /// `lib/lean/Init.olean`. This does not start `lean`, so it is fast
    /// enough for each cache lookup.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, Error> {
        let dir = dir.into();
        let path = dir.join("lib").join("lean").join("Init.olean");
        let mut header = [0; OLEAN_HEADER];
        File::open(&path)
            .and_then(|mut f| f.read_exact(&mut header))
            .map_err(Error::io("read", &path))?;
        let githash = githash_of(&header).ok_or_else(|| Error::Toolchain {
            dir: dir.clone(),
            message: format!("{} has no Lean commit in its header", path.display()),
        })?;
        let release = release_of(&header);
        Ok(Self {
            dir,
            githash,
            release,
        })
    }

    /// Use the toolchain in `dir` with a commit that the caller knows, for
    /// example from the catalogue. zan does not know the release, so it
    /// cannot pick an epoch for an unknown commit. Use
    /// [`Toolchain::with_release`] to give it.
    pub fn with_githash(dir: impl Into<PathBuf>, githash: impl Into<String>) -> Self {
        Self {
            dir: dir.into(),
            githash: githash.into(),
            release: None,
        }
    }

    /// The same toolchain with the release `release`, for example
    /// `v4.38.0-rc2`.
    #[must_use]
    pub fn with_release(mut self, release: LeanRelease) -> Self {
        self.release = Some(release);
        self
    }

    /// The toolchain directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The Git commit of the toolchain's Lean, as `lean --githash` prints it.
    pub fn githash(&self) -> &str {
        &self.githash
    }

    /// The Lean release, if zan knows it.
    ///
    /// A nightly or a local build has a version such as
    /// `4.39.0-nightly-2026-12-21`. zan puts it before `v4.39.0-rc1` and
    /// after each `v4.38` release.
    pub fn release(&self) -> Option<&LeanRelease> {
        self.release.as_ref()
    }

    /// A program in `bin/`.
    pub(crate) fn bin(&self, name: &str) -> PathBuf {
        self.dir
            .join("bin")
            .join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
    }

    /// `PATH` with `bin/` first, as in `lake env`. A lakefile that starts
    /// `lean` then gets this toolchain, also when no `lean` is on `PATH`.
    pub(crate) fn path_env(&self) -> Option<std::ffi::OsString> {
        let old = std::env::var_os("PATH").unwrap_or_default();
        let dirs = std::iter::once(self.dir.join("bin")).chain(std::env::split_paths(&old));
        std::env::join_paths(dirs).ok()
    }

    /// `lib/lean/`, with the `.olean` files and the shared libraries.
    pub(crate) fn lib_dir(&self) -> PathBuf {
        self.dir.join("lib").join("lean")
    }
}

/// The Git commit in an `.olean` header: 40 hex digits at bytes 40 to 80.
fn githash_of(header: &[u8; OLEAN_HEADER]) -> Option<String> {
    if &header[..5] != OLEAN_MAGIC {
        return None;
    }
    let text = &header[40..80];
    let end = text.iter().position(|&b| b == 0).unwrap_or(text.len());
    let text = std::str::from_utf8(&text[..end]).ok()?;
    (text.len() == 40 && text.bytes().all(|b| b.is_ascii_hexdigit())).then(|| text.to_owned())
}

/// The Lean version in an `.olean` header: text at bytes 7 to 40, for
/// example `4.38.0-rc2`.
fn release_of(header: &[u8; OLEAN_HEADER]) -> Option<LeanRelease> {
    let text = &header[7..40];
    let end = text.iter().position(|&b| b == 0).unwrap_or(text.len());
    parse_release(std::str::from_utf8(&text[..end]).ok()?)
}

/// Parse the Lean version of a header. A version with a suffix that is not
/// `-rcN` or `-mN` is a build between two releases. It sorts before each
/// pre-release of its version.
fn parse_release(version: &str) -> Option<LeanRelease> {
    let release = LeanRelease::parse(&format!("v{version}"));
    if release.packed().is_some() {
        return Some(release);
    }
    let core = version.split_once('-')?.0;
    match LeanRelease::parse(&format!("v{core}")) {
        LeanRelease::Version {
            major,
            minor,
            patch,
            pre: Pre::Release,
        } => Some(LeanRelease::Version {
            major,
            minor,
            patch,
            pre: Pre::M(0),
        }),
        _ => None,
    }
}

/// The platform of this zan build, for example `x86_64-linux`.
///
/// The cache key holds it, so that a cache directory shared by two
/// machines does not mix their outputs.
pub fn platform() -> String {
    format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn header(githash: &str) -> [u8; OLEAN_HEADER] {
        let mut h = [0; OLEAN_HEADER];
        h[..5].copy_from_slice(OLEAN_MAGIC);
        h[5] = 2;
        h[7..19].copy_from_slice(b"4.38.0-rc2\0\0");
        h[40..40 + githash.len()].copy_from_slice(githash.as_bytes());
        h
    }

    #[test]
    fn reads_the_commit_from_the_header() {
        let h = header("f0762daa887268d43a6198ba4c4eed7f8e3ad59b");
        assert_eq!(
            githash_of(&h).as_deref(),
            Some("f0762daa887268d43a6198ba4c4eed7f8e3ad59b")
        );
    }

    #[test]
    fn a_bad_header_has_no_commit() {
        let mut h = header("f0762daa887268d43a6198ba4c4eed7f8e3ad59b");
        h[0] = b'x';
        assert_eq!(githash_of(&h), None);
        assert_eq!(githash_of(&header("abc")), None);
        assert_eq!(githash_of(&header(&"g".repeat(40))), None);
    }

    #[test]
    fn reads_the_release_from_the_header() {
        let h = header("f0762daa887268d43a6198ba4c4eed7f8e3ad59b");
        assert_eq!(release_of(&h), Some(LeanRelease::parse("v4.38.0-rc2")));
        assert_eq!(parse_release("4.32.0"), Some(LeanRelease::parse("v4.32.0")));
    }

    #[test]
    fn a_nightly_comes_between_two_releases() {
        let nightly = parse_release("4.39.0-nightly-2026-12-21").unwrap();
        assert!(nightly > LeanRelease::parse("v4.38.0"));
        assert!(nightly < LeanRelease::parse("v4.39.0-rc1"));
        assert_eq!(parse_release("x.y"), None);
        assert_eq!(parse_release("nightly-2026-12-21"), None);
    }

    #[test]
    fn opens_a_toolchain_directory() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("lib").join("lean");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(
            lib.join("Init.olean"),
            header("f0762daa887268d43a6198ba4c4eed7f8e3ad59b"),
        )
        .unwrap();
        let t = Toolchain::open(dir.path()).unwrap();
        assert_eq!(t.githash(), "f0762daa887268d43a6198ba4c4eed7f8e3ad59b");
        assert_eq!(t.release(), Some(&LeanRelease::parse("v4.38.0-rc2")));
        assert!(Toolchain::open(dir.path().join("missing")).is_err());
    }
}
