//! From a toolchain name to an archive in the catalogue.

use std::path::{Path, PathBuf};

use zan_catalogue::{Asset, Catalogue, Origin, Platform, Release};
use zan_version::{Channel, Lookup, Remote, ToolchainName};

use crate::dirs::has_lean;
use crate::{Dirs, Error};

/// A release that zan can install, with the archive for one platform.
#[derive(Debug, Clone)]
pub struct Target<'a> {
    /// The canonical name, for example `leanprover/lean4:v4.37.1`. It
    /// names a release, never a channel.
    pub name: Remote,
    /// The channel that the user gave, if any.
    pub channel: Option<Channel>,
    /// The origin in the catalogue.
    pub origin: &'a Origin,
    /// The release in the catalogue.
    pub release: &'a Release,
    /// The archive for the platform.
    pub asset: &'a Asset,
    /// The SHA-256 of the archive.
    pub sha256: [u8; 32],
    /// The URL of the archive.
    pub url: String,
    /// A second URL of the same archive, for when the server of `url` does
    /// not answer.
    pub second_url: Option<String>,
}

impl Target<'_> {
    /// The directory name of the toolchain, for example
    /// `leanprover--lean4---v4.37.1`.
    pub fn dir_name(&self) -> String {
        self.name.dir_name()
    }

    /// Run `get` with [`url`](Self::url). If that server does not answer,
    /// run it with [`second_url`](Self::second_url). When both fail, the
    /// error is the one of the first server.
    ///
    /// A mirror of `url` is the only server that zan asks.
    pub fn on_a_server<T>(
        &self,
        client: &zan_http::Client,
        mut get: impl FnMut(&str) -> Result<T, zan_fetch::Error>,
    ) -> Result<T, zan_fetch::Error> {
        let error = match get(&self.url) {
            Err(e) if e.is_outage() => e,
            result => return result,
        };
        let has_mirror = client.config().mirrors.find(&self.url).is_some();
        match &self.second_url {
            Some(url) if !has_mirror => get(url).map_err(|e| match e {
                zan_fetch::Error::Http(_) => error,
                e => e,
            }),
            _ => Err(error),
        }
    }
}

/// Paths are toolchains if they have `bin/lean`. A linked toolchain is a
/// symbolic link in the toolchains directory of elan, as `elan toolchain
/// link` makes it.
struct FsLookup {
    elan_toolchains: Option<PathBuf>,
}

impl Lookup for FsLookup {
    fn has_lean(&self, dir: &Path) -> bool {
        has_lean(dir)
    }

    fn is_linked(&self, name: &str) -> bool {
        // elan checks `exists() && is_custom()`. For a local name that is
        // a symbolic link, also a link to a missing directory.
        self.elan_toolchains.as_ref().is_some_and(|dir| {
            dir.join(name)
                .symlink_metadata()
                .is_ok_and(|m| m.file_type().is_symlink())
        })
    }
}

/// Parse a toolchain name with elan's grammar. A relative path is relative
/// to `cwd`. This form does not know the linked toolchains of elan: use
/// [`parse_in`] when you have the directories.
pub fn parse(name: &str, cwd: &Path) -> Result<ToolchainName, Error> {
    let lookup = FsLookup {
        elan_toolchains: None,
    };
    zan_version::parse_name(name.trim(), cwd, &lookup).map_err(Error::Name)
}

/// Parse a toolchain name as [`parse`] does, and find linked toolchains in
/// the toolchains directory of elan. If `my-build` is a link there, the
/// name `my-build` is the linked toolchain, as in elan.
pub fn parse_in(name: &str, cwd: &Path, dirs: &Dirs) -> Result<ToolchainName, Error> {
    let lookup = FsLookup {
        elan_toolchains: dirs.elan_toolchains(),
    };
    zan_version::parse_name(name.trim(), cwd, &lookup).map_err(Error::Name)
}

/// Parse a name and replace a channel with the newest release of the
/// channel in the catalogue.
///
/// A name that is not a release, for example a path, is an error. A release
/// that is not in the catalogue is not an error here, so that zan can
/// uninstall it.
pub fn canonical(name: &str, cwd: &Path, catalogue: &Catalogue) -> Result<Remote, Error> {
    match parse(name, cwd)? {
        ToolchainName::Remote(remote) => resolve_channel(remote, catalogue),
        other => Err(Error::NotRelease(other.to_string())),
    }
}

/// Replace a channel with the newest release of the channel in the
/// catalogue. A name that is not a channel does not change.
pub fn resolve_channel(remote: Remote, catalogue: &Catalogue) -> Result<Remote, Error> {
    let Some(channel) = remote.channel else {
        return Ok(remote);
    };
    let origin = catalogue
        .origin(&remote.origin)
        .ok_or_else(|| Error::UnknownOrigin(remote.origin.clone()))?;
    if channel == Channel::LeanToolchain {
        return Err(Error::Channel {
            origin: remote.origin,
            channel,
        });
    }
    let release = origin.latest(channel).ok_or_else(|| Error::Channel {
        origin: remote.origin.clone(),
        channel,
    })?;
    Ok(Remote {
        origin: remote.origin,
        release: release.tag.clone(),
        channel: None,
    })
}

/// Find the archive of a toolchain for a platform.
pub fn resolve<'a>(
    name: &str,
    cwd: &Path,
    catalogue: &'a Catalogue,
    platform: Platform,
) -> Result<Target<'a>, Error> {
    let channel = match parse(name, cwd)? {
        ToolchainName::Remote(remote) => remote.channel,
        _ => None,
    };
    let name = canonical(name, cwd, catalogue)?;
    let origin = catalogue
        .origin(&name.origin)
        .ok_or_else(|| Error::UnknownOrigin(name.origin.clone()))?;
    let release = origin
        .release(&name.release)
        .ok_or_else(|| Error::UnknownRelease(name.to_string()))?;
    let asset = release
        .asset(platform)
        .ok_or_else(|| Error::NoPlatformBuild {
            name: name.to_string(),
            platform,
        })?;
    let sha256 = asset.sha256.ok_or_else(|| Error::NoChecksum {
        name: name.to_string(),
        asset: release.asset_name(platform),
    })?;
    let url = origin.url(release, platform);
    let second_url = zan_catalogue::github_url(&url);
    Ok(Target {
        name,
        channel,
        origin,
        release,
        asset,
        sha256,
        url,
        second_url,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use zan_catalogue::{LEAN4, LEAN4_NIGHTLY, embedded};

    fn cwd() -> &'static Path {
        Path::new("/nonexistent-zan-test-dir")
    }

    #[test]
    fn release() {
        let target = resolve("v4.37.1", cwd(), embedded(), Platform::Linux).unwrap();
        assert_eq!(target.name.to_string(), "leanprover/lean4:v4.37.1");
        assert_eq!(target.dir_name(), "leanprover--lean4---v4.37.1");
        assert_eq!(target.channel, None);
        assert_eq!(target.asset.size, 661_235_214);
        assert_eq!(
            target.url,
            "https://releases.lean-lang.org/lean4/v4.37.1/lean-4.37.1-linux.tar.zst"
        );
        assert_eq!(
            target.second_url.as_deref(),
            Some(
                "https://github.com/leanprover/lean4/releases/download/v4.37.1/lean-4.37.1-linux.tar.zst"
            )
        );
        // Without the `v`, and with the origin.
        for name in ["4.37.1", "leanprover/lean4:v4.37.1", " v4.37.1\n"] {
            let other = resolve(name, cwd(), embedded(), Platform::Linux).unwrap();
            assert_eq!(other.name, target.name);
        }
    }

    #[test]
    fn channels() {
        let lean4 = embedded().origin(LEAN4).unwrap();
        let stable = resolve("stable", cwd(), embedded(), Platform::Darwin).unwrap();
        assert_eq!(stable.channel, Some(Channel::Stable));
        assert_eq!(
            stable.release.tag,
            lean4.latest(Channel::Stable).unwrap().tag
        );
        let beta = canonical("beta", cwd(), embedded()).unwrap();
        assert_eq!(beta.release, lean4.latest(Channel::Beta).unwrap().tag);

        let nightly = resolve("nightly", cwd(), embedded(), Platform::Linux).unwrap();
        assert_eq!(nightly.name.origin, LEAN4_NIGHTLY);
        assert!(nightly.release.tag.starts_with("nightly-"));
        assert!(nightly.url.contains("lean4-nightly/releases/download"));
        assert_eq!(nightly.second_url, None);

        assert!(matches!(
            canonical("leanprover/lean4:lean-toolchain", cwd(), embedded()),
            Err(Error::Channel { .. })
        ));
    }

    #[test]
    fn errors() {
        let catalogue = embedded();
        let err = |name: &str| resolve(name, cwd(), catalogue, Platform::Linux).unwrap_err();
        assert!(
            matches!(err("v4.99.0"), Error::UnknownRelease(n) if n == "leanprover/lean4:v4.99.0")
        );
        assert!(matches!(err("me/lean:v1"), Error::UnknownOrigin(o) if o == "me/lean"));
        assert!(matches!(err("me/lean:stable"), Error::UnknownOrigin(_)));
        assert!(matches!(err("bad name"), Error::Name(_)));
        // As in elan, an absolute path must have `bin/lean`.
        let absolute = if cfg!(windows) {
            r"C:\abs\path"
        } else {
            "/abs/path"
        };
        assert!(matches!(err(absolute), Error::Name(_)));
        // v4.19.0 has no SHA-256 from GitHub.
        assert!(matches!(err("v4.19.0"), Error::NoChecksum { .. }));
        // A release that zan does not know can still have a canonical name.
        assert_eq!(
            canonical("v4.99.0", cwd(), catalogue).unwrap().to_string(),
            "leanprover/lean4:v4.99.0"
        );
    }
}
