//! The toolchain that the probe uses.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use zan_version::{LeanRelease, Pre};

use crate::error::Error;

/// The first bytes of each `.olean` file.
const OLEAN_MAGIC: &[u8; 5] = b"olean";

/// The bytes of an `.olean` file that zan reads: the longest header that it
/// knows.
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
    /// enough for each cache lookup. From v4.4.0 to v4.13.0, the header has
    /// no Lean version. If the header has no commit where zan looks, as the
    /// one before v4.4.0, zan asks `lean --githash`.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, Error> {
        let dir = dir.into();
        let path = dir.join("lib").join("lean").join("Init.olean");
        let mut header = [0; OLEAN_HEADER];
        File::open(&path)
            .and_then(|mut f| f.read_exact(&mut header))
            .map_err(Error::io("read", &path))?;
        let (githash, release) = match Header::of(&header) {
            Some(Header::V1) => (commit(&header[6..48]), None),
            Some(Header::V2) => match commit(&header[40..80]) {
                Some(githash) => (Some(githash), release_of(&header)),
                None => (ask_lean(&dir), None),
            },
            Some(Header::Unknown) => (ask_lean(&dir), None),
            None => (None, None),
        };
        let githash = githash.ok_or_else(|| Error::Toolchain {
            dir: dir.clone(),
            message: format!("{} has no Lean commit in its header", path.display()),
        })?;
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

/// The form of an `.olean` header. Byte 5 is its number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Header {
    /// From v4.4.0 to v4.13.0: the commit at bytes 6 to 48.
    V1,
    /// From v4.14.0-rc1: the Lean version at bytes 7 to 40, then the commit
    /// to byte 80. The number is 2 to v4.36, 4 in v4.37.0 and 5 in
    /// v4.38.0-rc2, and the places of the version and the commit stay the
    /// same. zan also reads a larger number in this form, and asks `lean` if
    /// it finds no commit there.
    V2,
    /// The form before v4.4.0, which has no commit.
    Unknown,
}

impl Header {
    /// The form of `header`, or `None` if it is not one of an `.olean`.
    fn of(header: &[u8; OLEAN_HEADER]) -> Option<Self> {
        (&header[..5] == OLEAN_MAGIC).then_some(match header[5] {
            0 => Self::Unknown,
            1 => Self::V1,
            _ => Self::V2,
        })
    }
}

/// The Git commit in `text`: 40 hex digits, then only NUL bytes.
fn commit(text: &[u8]) -> Option<String> {
    let end = text.iter().position(|&b| b == 0).unwrap_or(text.len());
    let text = std::str::from_utf8(&text[..end]).ok()?;
    (text.len() == 40 && text.bytes().all(|b| b.is_ascii_hexdigit())).then(|| text.to_owned())
}

/// The Git commit that the `lean` of the toolchain in `dir` prints.
fn ask_lean(dir: &Path) -> Option<String> {
    let lean = dir
        .join("bin")
        .join(format!("lean{}", std::env::consts::EXE_SUFFIX));
    let output = Command::new(lean)
        .arg("--githash")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    commit(output.stdout.trim_ascii())
}

/// The Lean version in a [`Header::V2`]: text at bytes 7 to 40, for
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
        h[5] = 5;
        h[7..19].copy_from_slice(b"4.38.0-rc2\0\0");
        h[40..40 + githash.len()].copy_from_slice(githash.as_bytes());
        h
    }

    /// The start of an `Init.olean` of v4.4.0 to v4.13.0: the magic, the
    /// number 1, the commit in 42 bytes, the base address, then data.
    fn old_header(githash: &str) -> [u8; OLEAN_HEADER] {
        let mut h = [0xa5; OLEAN_HEADER];
        h[..5].copy_from_slice(OLEAN_MAGIC);
        h[5] = 1;
        h[6..48].fill(0);
        h[6..6 + githash.len()].copy_from_slice(githash.as_bytes());
        h
    }

    /// A toolchain directory whose `Init.olean` starts with `header`.
    fn toolchain(header: &[u8]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("lib").join("lean");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(lib.join("Init.olean"), header).unwrap();
        dir
    }

    #[test]
    fn a_bad_header_has_no_commit() {
        let mut h = header("f0762daa887268d43a6198ba4c4eed7f8e3ad59b");
        h[0] = b'x';
        for h in [h, header("abc"), header(&"g".repeat(40)), old_header("abc")] {
            let dir = toolchain(&h);
            let error = Toolchain::open(dir.path()).unwrap_err().to_string();
            assert!(error.contains("no Lean commit in its header"), "{error}");
        }
    }

    #[test]
    fn opens_a_toolchain_with_the_old_header() {
        let v4_9_0 = "8f9843a4a5fe1b0c2f24c74097f296e2818771ee";
        let dir = toolchain(&old_header(v4_9_0));
        let t = Toolchain::open(dir.path()).unwrap();
        assert_eq!(t.githash(), v4_9_0);
        assert_eq!(t.release(), None);
    }

    #[cfg(unix)]
    #[test]
    fn asks_lean_for_the_commit_if_the_header_has_none() {
        use std::os::unix::fs::PermissionsExt;

        let mut h = [0; OLEAN_HEADER];
        h[..5].copy_from_slice(OLEAN_MAGIC);
        h[5] = 3;
        let dir = toolchain(&h);
        assert!(Toolchain::open(dir.path()).is_err());

        let githash = "a".repeat(40);
        let bin = dir.path().join("bin");
        let lean = bin.join("lean");
        std::fs::create_dir(&bin).unwrap();
        let script = format!("#!/bin/sh\n[ \"$*\" = --githash ] && echo {githash}\n");
        std::fs::write(&lean, script).unwrap();
        std::fs::set_permissions(&lean, std::fs::Permissions::from_mode(0o755)).unwrap();
        let t = Toolchain::open(dir.path()).unwrap();
        assert_eq!(t.githash(), githash);
        assert_eq!(t.release(), None);
    }

    /// The headers of the `Init.olean` of v4.36.0, v4.37.0 and v4.38.0-rc2
    /// have the numbers 2, 4 and 5, with the same places. The number 9 is
    /// for a later Lean that keeps them.
    #[test]
    fn reads_each_number_of_the_new_header() {
        for (number, version, githash) in [
            (2, "4.36.0", "611c117bfaf7b7ae1cfcf246ce6fba31e8f509e9"),
            (4, "4.37.0", "8ace68f13a4e75a6379035dc8cb6366221ca8c1d"),
            (5, "4.38.0-rc2", "f0762daa887268d43a6198ba4c4eed7f8e3ad59b"),
            (9, "4.40.0", "0123456789abcdef0123456789abcdef01234567"),
        ] {
            let mut h = [0; OLEAN_HEADER];
            h[..5].copy_from_slice(OLEAN_MAGIC);
            h[5] = number;
            h[6] = 1;
            h[7..7 + version.len()].copy_from_slice(version.as_bytes());
            h[40..80].copy_from_slice(githash.as_bytes());
            h[80..88].copy_from_slice(&[0, 0, 0x0c, 0xb3, 0xc8, 0x03, 0, 0]);
            let dir = toolchain(&h);
            let t = Toolchain::open(dir.path()).unwrap();
            assert_eq!(t.githash(), githash, "number {number}");
            let release = LeanRelease::parse(&format!("v{version}"));
            assert_eq!(t.release(), Some(&release), "number {number}");
        }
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
        let dir = toolchain(&header("f0762daa887268d43a6198ba4c4eed7f8e3ad59b"));
        let t = Toolchain::open(dir.path()).unwrap();
        assert_eq!(t.githash(), "f0762daa887268d43a6198ba4c4eed7f8e3ad59b");
        assert_eq!(t.release(), Some(&LeanRelease::parse("v4.38.0-rc2")));
        assert!(Toolchain::open(dir.path().join("missing")).is_err());
    }
}
