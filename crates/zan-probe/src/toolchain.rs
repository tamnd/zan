//! The toolchain that the probe uses.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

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
}

impl Toolchain {
    /// Open the toolchain in `dir`.
    ///
    /// zan reads the Git commit from the header of `lib/lean/Init.olean`.
    /// This does not start `lean`, so it is fast enough for each cache
    /// lookup.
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
        Ok(Self { dir, githash })
    }

    /// Use the toolchain in `dir` with a commit that the caller knows, for
    /// example from the catalogue.
    pub fn with_githash(dir: impl Into<PathBuf>, githash: impl Into<String>) -> Self {
        Self {
            dir: dir.into(),
            githash: githash.into(),
        }
    }

    /// The toolchain directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The Git commit of the toolchain's Lean, as `lean --githash` prints it.
    pub fn githash(&self) -> &str {
        &self.githash
    }

    /// A program in `bin/`.
    pub(crate) fn bin(&self, name: &str) -> PathBuf {
        self.dir
            .join("bin")
            .join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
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
        assert!(Toolchain::open(dir.path().join("missing")).is_err());
    }
}
