//! Find a release of zan and download its binary.

use std::ffi::OsString;

use serde_json::Value;
use zan_fetch::Sha256;
use zan_http::header::{ACCEPT, AUTHORIZATION, HeaderName, HeaderValue};
use zan_http::{Client, ErrorKind};

use crate::{Error, Version, archive_name, binary_member};

/// The GitHub API URL of the release list of zan.
pub const DEFAULT_API: &str = "https://api.github.com/repos/tamnd/zan/releases";

/// The URL with one directory for each release tag of zan.
pub const DEFAULT_DOWNLOAD: &str = "https://github.com/tamnd/zan/releases/download";

/// The largest release archive that zan downloads.
pub const MAX_ARCHIVE: u64 = 256 << 20;

const MAX_LIST: u64 = 16 << 20;
const MAX_SUMS: u64 = 1 << 20;

/// Where zan finds releases.
#[derive(Clone, PartialEq, Eq)]
pub struct Source {
    /// The URL of the release list, in the form of the GitHub API.
    pub api: String,
    /// The URL with one directory for each release tag, for example
    /// `<download>/v0.1.0/sha256.sum`.
    pub download: String,
    /// A GitHub token for the release list. zan sends it only to the API.
    pub token: Option<String>,
}

impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Source")
            .field("api", &self.api)
            .field("download", &self.download)
            .field("token", &self.token.as_ref().map(|_| "<hidden>"))
            .finish()
    }
}

impl Source {
    /// Make the source from the environment and the receipt.
    ///
    /// `ZAN_INSTALLER_DOWNLOAD_URL` sets the download URL. Without it, zan
    /// uses the URL in the receipt, then the GitHub releases of zan.
    /// `ZAN_RELEASES_URL` sets the release list. `ZAN_GITHUB_TOKEN` or
    /// `GITHUB_TOKEN` sets the token.
    pub fn from_lookup(
        lookup: impl Fn(&str) -> Option<OsString>,
        receipt_url: Option<&str>,
    ) -> Self {
        let var = |name: &str| {
            lookup(name)
                .and_then(|v| v.into_string().ok())
                .filter(|v| !v.is_empty())
        };
        let download = var("ZAN_INSTALLER_DOWNLOAD_URL")
            .or_else(|| receipt_url.map(str::to_owned))
            .unwrap_or_else(|| DEFAULT_DOWNLOAD.to_owned());
        Self {
            api: var("ZAN_RELEASES_URL").unwrap_or_else(|| DEFAULT_API.to_owned()),
            download: download.trim_end_matches('/').to_owned(),
            token: var("ZAN_GITHUB_TOKEN").or_else(|| var("GITHUB_TOKEN")),
        }
    }

    /// The URL of a file of the release `version`.
    pub fn file_url(&self, version: &Version, file: &str) -> String {
        format!("{}/{}/{file}", self.download, version.tag())
    }

    /// Find the newest release that has an archive for `target`.
    ///
    /// zan skips drafts. It skips pre-releases such as `0.2.0-rc.1` too,
    /// unless `current` is a pre-release.
    pub fn latest(
        &self,
        client: &Client,
        target: &str,
        current: &Version,
    ) -> Result<Version, Error> {
        let url = format!("{}?per_page=100", self.api);
        let mut get = client
            .get(&url)
            .header(
                ACCEPT,
                HeaderValue::from_static("application/vnd.github+json"),
            )
            .header(
                HeaderName::from_static("x-github-api-version"),
                HeaderValue::from_static("2022-11-28"),
            )
            .limit(MAX_LIST);
        if let Some(token) = &self.token
            && self.api.starts_with("https://api.github.com/")
            && let Ok(mut value) = HeaderValue::from_str(&format!("Bearer {token}"))
        {
            value.set_sensitive(true);
            get = get.header(AUTHORIZATION, value);
        }
        let body = get.bytes()?;
        let releases = parse_releases(&body).map_err(|message| Error::ReleaseList {
            url: url.clone(),
            message,
        })?;
        newest(releases, &archive_name(target), current).ok_or(Error::NoRelease)
    }

    /// Download the archive of `version` for `target`, check it against the
    /// checksum file of the release and give the binary in it.
    pub fn download(
        &self,
        client: &Client,
        version: &Version,
        target: &str,
    ) -> Result<Release, Error> {
        let unknown = |e: zan_http::Error| match e.kind() {
            ErrorKind::NotFound(_) => Error::UnknownVersion(version.to_string()),
            _ => Error::Http(e),
        };
        let asset = archive_name(target);
        let sums = client
            .get(&self.file_url(version, "sha256.sum"))
            .limit(MAX_SUMS)
            .bytes()
            .map_err(unknown)?;
        let expected = find_checksum(&String::from_utf8_lossy(&sums), &asset).ok_or_else(|| {
            Error::NoChecksum {
                asset: asset.clone(),
            }
        })?;
        let data = client
            .get(&self.file_url(version, &asset))
            .limit(MAX_ARCHIVE)
            .bytes()
            .map_err(unknown)?;
        let actual = Sha256::of(&data);
        if actual != expected {
            return Err(Error::Checksum {
                asset,
                expected: expected.to_string(),
                actual: actual.to_string(),
            });
        }
        let binary = crate::extract(&asset, &data, &binary_member(target))?;
        Ok(Release {
            version: version.clone(),
            asset,
            sha256: actual,
            binary,
        })
    }
}

/// A downloaded and checked release.
#[derive(Clone)]
pub struct Release {
    /// The version of the release.
    pub version: Version,
    /// The file name of the archive.
    pub asset: String,
    /// The SHA-256 of the archive.
    pub sha256: Sha256,
    /// The bytes of the `zan` binary from the archive.
    pub binary: Vec<u8>,
}

impl std::fmt::Debug for Release {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Release")
            .field("version", &self.version)
            .field("asset", &self.asset)
            .field("sha256", &self.sha256)
            .field("binary", &format_args!("{} bytes", self.binary.len()))
            .finish()
    }
}

/// Parse a release list in the form of the GitHub API. Each item gives the
/// version and the asset names. zan skips drafts and tags that are not
/// versions.
pub fn parse_releases(body: &[u8]) -> Result<Vec<(Version, Vec<String>)>, String> {
    let value: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    let items = value.as_array().ok_or("it is not a JSON list")?;
    let mut out = Vec::new();
    for item in items {
        if item.get("draft").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(version) = item
            .get("tag_name")
            .and_then(Value::as_str)
            .and_then(|tag| tag.parse::<Version>().ok())
        else {
            continue;
        };
        let assets = item
            .get("assets")
            .and_then(Value::as_array)
            .map_or_else(Vec::new, |assets| {
                assets
                    .iter()
                    .filter_map(|a| a.get("name").and_then(Value::as_str))
                    .map(str::to_owned)
                    .collect()
            });
        out.push((version, assets));
    }
    Ok(out)
}

/// Pick the newest release that has `asset`. A version with a pre-release
/// part, such as `0.2.0-rc.1`, counts only if `current` has one too. The
/// `prerelease` flag of GitHub does not count: zan 0.0.2 has the flag, and
/// zan 0.0.3 does not, but both are versions without a pre-release part.
fn newest(
    releases: Vec<(Version, Vec<String>)>,
    asset: &str,
    current: &Version,
) -> Option<Version> {
    let allow_pre = current.is_pre_release();
    releases
        .into_iter()
        .filter(|(version, assets)| {
            (allow_pre || !version.is_pre_release()) && assets.iter().any(|a| a == asset)
        })
        .map(|(version, _)| version)
        .max()
}

/// Find the SHA-256 of `asset` in a checksum file.
///
/// Each line is `<hex>  <file>`, the output of `sha256sum`. A `*` before the
/// file name (binary mode) is accepted. So is a directory before the name:
/// the `sha256.sum` of zan 0.0.2 has `*dist/zan-x86_64-pc-windows-msvc.zip`.
pub fn find_checksum(text: &str, asset: &str) -> Option<Sha256> {
    text.lines().find_map(|line| {
        let (hex, name) = line.trim().split_once(char::is_whitespace)?;
        let name = name.trim_start();
        let name = name.strip_prefix('*').unwrap_or(name);
        let name = name.rsplit(['/', '\\']).next().unwrap_or(name);
        (name == asset).then(|| hex.parse().ok()).flatten()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums() {
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let text =
            format!("{a}  zan-x.tar.gz\n{b} *zan-w.zip\r\n{a} *dist/zan-d.zip\nnot a line\n");
        assert_eq!(find_checksum(&text, "zan-x.tar.gz").unwrap().to_string(), a);
        assert_eq!(find_checksum(&text, "zan-w.zip").unwrap().to_string(), b);
        assert_eq!(find_checksum(&text, "zan-d.zip").unwrap().to_string(), a);
        assert!(find_checksum(&text, "zan-y.tar.gz").is_none());
        assert!(find_checksum("xyz  zan-x.tar.gz\n", "zan-x.tar.gz").is_none());
    }

    #[test]
    fn releases() {
        let body = br#"[
            {"tag_name": "v0.2.0", "draft": true, "assets": [{"name": "a"}]},
            {"tag_name": "v0.1.0", "draft": false, "assets": [{"name": "a"}, {"name": "b"}]},
            {"tag_name": "nightly", "assets": []},
            {"tag_name": "v0.1.1-rc.1"}
        ]"#;
        let list = parse_releases(body).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].0.to_string(), "0.1.0");
        assert_eq!(list[0].1, ["a", "b"]);
        assert_eq!(list[1].1.len(), 0);
        assert!(parse_releases(b"{}").is_err());
    }

    #[test]
    fn from_a_github_pre_release_to_a_release() {
        let body = br#"[
            {"tag_name": "v0.0.3", "prerelease": false, "assets": [{"name": "z.tar.gz"}]},
            {"tag_name": "v0.0.2", "prerelease": true, "assets": [{"name": "z.tar.gz"}]},
            {"tag_name": "v0.0.4-rc.1", "prerelease": true, "assets": [{"name": "z.tar.gz"}]},
            {"tag_name": "v0.0.5", "assets": [{"name": "other.zip"}]}
        ]"#;
        let v = |text: &str| text.parse::<Version>().unwrap();
        let list = parse_releases(body).unwrap();
        let pick = |current: &str| newest(list.clone(), "z.tar.gz", &v(current));
        assert_eq!(pick("0.0.2"), Some(v("0.0.3")));
        assert_eq!(pick("0.0.3"), Some(v("0.0.3")));
        assert_eq!(pick("0.0.3-rc.1"), Some(v("0.0.4-rc.1")));
        assert_eq!(newest(list, "none", &v("0.0.2")), None);
    }

    #[test]
    fn source() {
        let vars = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| OsString::from(v))
            }
        };
        let s = Source::from_lookup(vars(&[]), None);
        assert_eq!(s.api, DEFAULT_API);
        assert_eq!(s.download, DEFAULT_DOWNLOAD);
        let v: Version = "0.1.0".parse().unwrap();
        assert_eq!(
            s.file_url(&v, "sha256.sum"),
            "https://github.com/tamnd/zan/releases/download/v0.1.0/sha256.sum"
        );
        let s = Source::from_lookup(
            vars(&[("GITHUB_TOKEN", "t")]),
            Some("https://m.example/zan/"),
        );
        assert_eq!(s.download, "https://m.example/zan");
        assert!(!format!("{s:?}").contains("\"t\""));
        let s = Source::from_lookup(
            vars(&[("ZAN_INSTALLER_DOWNLOAD_URL", "https://o.example")]),
            Some("https://m.example/zan"),
        );
        assert_eq!(s.download, "https://o.example");
    }
}
