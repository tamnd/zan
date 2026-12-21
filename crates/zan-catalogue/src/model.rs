//! The data of the catalogue and the lookups on it.

use std::cmp::Ordering;
use std::fmt;

use zan_version::{Channel, LeanRelease};

use crate::Platform;

/// The toolchain catalogue: each known release of each origin, with the
/// size and the SHA-256 of each `.tar.zst` asset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Catalogue {
    /// The time of generation, in Unix seconds.
    pub generated_at: i64,
    /// The `ETag` of the release index at generation, if the server sent one.
    pub index_etag: Option<String>,
    /// The origins, for example `leanprover/lean4`.
    pub origins: Vec<Origin>,
}

/// The releases of one origin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    /// The origin, for example `leanprover/lean4`.
    pub name: String,
    /// The URL of an asset, with the placeholders `{tag}`, `{version}` and
    /// `{platform}`.
    pub url_template: String,
    /// The releases, newest first.
    pub releases: Vec<Release>,
}

/// One release of an origin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// The tag, for example `v4.37.1` or `nightly-2026-12-20`.
    pub tag: String,
    /// The version in the asset names, for example `4.37.1` or
    /// `4.39.0-nightly-2026-12-20`.
    pub version: String,
    /// The list of the release index that has the release: stable, beta or
    /// nightly.
    pub channel: Channel,
    /// The time of the release, in Unix seconds.
    pub created_at: i64,
    /// The `.tar.zst` assets, sorted by platform. A release can have no
    /// asset for a platform.
    pub assets: Vec<Asset>,
}

/// One `.tar.zst` asset of a release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Asset {
    /// The platform.
    pub platform: Platform,
    /// The size of the archive in bytes.
    pub size: u64,
    /// The SHA-256 of the archive. `None` if GitHub publishes no digest for
    /// the asset and the generator did not compute one. GitHub publishes
    /// digests for releases since v4.20.0.
    pub sha256: Option<[u8; 32]>,
    /// True if the generator computed the SHA-256 from a download, because
    /// GitHub publishes no digest for the asset.
    pub computed: bool,
    /// What the archive contains, if the generator extracted it.
    pub unpacked: Option<Unpacked>,
}

/// What an archive contains after extraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unpacked {
    /// The sum of the sizes of the regular files.
    pub size: u64,
    /// The number of files, directories and symlinks.
    pub entries: u32,
    /// The BLAKE3 of the canonical tree of the extracted directory, as in
    /// `zan-store`.
    pub tree: [u8; 32],
}

/// A catalogue that breaks a rule of the format.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Invalid {
    /// Two origins have the same name.
    DuplicateOrigin(String),
    /// An origin has two releases with the same tag.
    DuplicateRelease {
        /// The origin.
        origin: String,
        /// The tag.
        tag: String,
    },
    /// A release has two assets for one platform, or the assets are not
    /// sorted by platform.
    AssetOrder {
        /// The tag of the release.
        tag: String,
    },
    /// A release is in a channel that is not a list of the release index.
    Channel {
        /// The tag of the release.
        tag: String,
    },
    /// A URL template does not have the `{platform}` placeholder.
    Template(String),
}

impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Invalid::DuplicateOrigin(origin) => write!(f, "the origin `{origin}` is listed twice"),
            Invalid::DuplicateRelease { origin, tag } => {
                write!(f, "the release `{tag}` of `{origin}` is listed twice")
            }
            Invalid::AssetOrder { tag } => {
                write!(f, "the assets of `{tag}` are not sorted by platform")
            }
            Invalid::Channel { tag } => write!(f, "the release `{tag}` has a bad channel"),
            Invalid::Template(t) => write!(f, "the URL template `{t}` has no `{{platform}}`"),
        }
    }
}

impl std::error::Error for Invalid {}

impl Catalogue {
    /// Check the rules of the format.
    pub fn validate(&self) -> Result<(), Invalid> {
        for (i, origin) in self.origins.iter().enumerate() {
            if self.origins[..i].iter().any(|o| o.name == origin.name) {
                return Err(Invalid::DuplicateOrigin(origin.name.clone()));
            }
            origin.validate()?;
        }
        Ok(())
    }

    /// The origin with this name.
    pub fn origin(&self, name: &str) -> Option<&Origin> {
        self.origins.iter().find(|o| o.name == name)
    }

    /// The number of assets in all releases of all origins.
    pub fn asset_count(&self) -> usize {
        self.origins
            .iter()
            .flat_map(|o| &o.releases)
            .map(|r| r.assets.len())
            .sum()
    }
}

impl Origin {
    fn validate(&self) -> Result<(), Invalid> {
        if !self.url_template.contains("{platform}") {
            return Err(Invalid::Template(self.url_template.clone()));
        }
        let mut tags: Vec<&str> = self.releases.iter().map(|r| r.tag.as_str()).collect();
        tags.sort_unstable();
        if let Some(pair) = tags.windows(2).find(|w| w[0] == w[1]) {
            return Err(Invalid::DuplicateRelease {
                origin: self.name.clone(),
                tag: pair[0].to_owned(),
            });
        }
        for release in &self.releases {
            if release.channel == Channel::LeanToolchain {
                return Err(Invalid::Channel {
                    tag: release.tag.clone(),
                });
            }
            if !release
                .assets
                .windows(2)
                .all(|w| w[0].platform < w[1].platform)
            {
                return Err(Invalid::AssetOrder {
                    tag: release.tag.clone(),
                });
            }
        }
        Ok(())
    }

    /// The release with this tag.
    pub fn release(&self, tag: &str) -> Option<&Release> {
        self.releases.iter().find(|r| r.tag == tag)
    }

    /// The newest release of a channel, in `zan-version` order.
    ///
    /// Tags that do not compare with the others, for example a tag in an
    /// unknown form, are skipped.
    pub fn latest(&self, channel: Channel) -> Option<&Release> {
        let mut best: Option<(&Release, LeanRelease)> = None;
        for release in self.releases.iter().filter(|r| r.channel == channel) {
            let parsed = LeanRelease::parse(&release.tag);
            if matches!(parsed, LeanRelease::Other(_)) {
                continue;
            }
            let newer = match &best {
                None => true,
                Some((_, current)) => parsed.partial_cmp(current) == Some(Ordering::Greater),
            };
            if newer {
                best = Some((release, parsed));
            }
        }
        best.map(|(release, _)| release)
    }

    /// The download URL of the asset of a release for a platform.
    pub fn url(&self, release: &Release, platform: Platform) -> String {
        self.url_template
            .replace("{tag}", &release.tag)
            .replace("{version}", &release.version)
            .replace("{platform}", platform.as_str())
    }
}

impl Release {
    /// The asset for a platform.
    pub fn asset(&self, platform: Platform) -> Option<&Asset> {
        self.assets.iter().find(|a| a.platform == platform)
    }

    /// The file name of the asset for a platform.
    pub fn asset_name(&self, platform: Platform) -> String {
        format!("lean-{}-{}.tar.zst", self.version, platform.as_str())
    }
}
