//! Find a release of zan and download its binary.

use std::ffi::OsString;

use serde_json::Value;
use zan_fetch::Sha256;
use zan_http::header::{ACCEPT, AUTHORIZATION, HeaderName, HeaderValue};
use zan_http::{Client, ErrorKind};

use crate::signature::{self, RELEASE_KEY, SIGNATURE};
use crate::{Error, Version, archive_name, binary_member};

/// The GitHub API URL of the release list of zan.
pub const DEFAULT_API: &str = "https://api.github.com/repos/tamnd/zan/releases";

/// The page of the newest release of zan. It redirects to the page of the
/// release tag, and the GitHub API rate limit does not count it.
pub const DEFAULT_LATEST: &str = "https://github.com/tamnd/zan/releases/latest";

/// The URL with one directory for each release tag of zan.
pub const DEFAULT_DOWNLOAD: &str = "https://github.com/tamnd/zan/releases/download";

/// A copy of the releases of zan, for the days on which GitHub does not
/// answer. It has the form of [`DEFAULT_DOWNLOAD`], and its file `latest` is
/// the tag of the newest release.
pub const DEFAULT_MIRROR: &str = "https://releases.zan.tamnd.com";

/// The largest release archive that zan downloads.
pub const MAX_ARCHIVE: u64 = 256 << 20;

const MAX_LIST: u64 = 16 << 20;
const MAX_SUMS: u64 = 1 << 20;
const MAX_PAGE: u64 = 1 << 20;
const MAX_SIGNATURE: u64 = 64 << 10;
const MAX_TAG: u64 = 1 << 10;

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
    /// The page that redirects to the tag of the newest release, in the
    /// form of [`DEFAULT_LATEST`]. With `None`, zan asks only the release
    /// list.
    pub latest: Option<String>,
    /// A copy of the releases, in the form of [`DEFAULT_MIRROR`]. zan asks
    /// it only if the server of `download` does not answer, and only for
    /// signed releases.
    pub mirror: Option<String>,
    /// The public key that the signature of a release must match, as
    /// minisign writes it.
    pub key: String,
}

impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Source")
            .field("api", &self.api)
            .field("download", &self.download)
            .field("token", &self.token.as_ref().map(|_| "<hidden>"))
            .field("latest", &self.latest)
            .field("mirror", &self.mirror)
            .field("key", &self.key)
            .finish()
    }
}

impl Source {
    /// Make the source from the environment and the receipt.
    ///
    /// `ZAN_INSTALLER_DOWNLOAD_URL` sets the download URL. Without it, zan
    /// uses the URL in the receipt, then the GitHub releases of zan.
    /// `ZAN_RELEASES_URL` sets the release list. Then zan does not ask
    /// github.com for the newest release. `ZAN_GITHUB_TOKEN` or
    /// `GITHUB_TOKEN` sets the token. `ZAN_RELEASE_KEY` sets the public key
    /// for a download URL with builds that somebody else signed. Only the
    /// GitHub releases with the key of zan have a mirror.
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
        let download = download.trim_end_matches('/');
        let api = var("ZAN_RELEASES_URL");
        let key = var("ZAN_RELEASE_KEY");
        Self {
            mirror: ([DEFAULT_DOWNLOAD, DEFAULT_MIRROR].contains(&download) && key.is_none())
                .then(|| DEFAULT_MIRROR.to_owned()),
            latest: api.is_none().then(|| DEFAULT_LATEST.to_owned()),
            api: api.unwrap_or_else(|| DEFAULT_API.to_owned()),
            download: download.to_owned(),
            token: var("ZAN_GITHUB_TOKEN").or_else(|| var("GITHUB_TOKEN")),
            key: key.unwrap_or_else(|| RELEASE_KEY.to_owned()),
        }
    }

    /// The URL of a file of the release `version`.
    pub fn file_url(&self, version: &Version, file: &str) -> String {
        file_url(&self.download, version, file)
    }

    /// Find the newest release that has an archive for `target`. It is
    /// never older than `current`, the running zan.
    ///
    /// zan first asks the page of the newest release, which redirects to
    /// its tag, and checks that the checksum file of that release names
    /// the archive. The GitHub API rate limit does not count this page.
    /// zan asks the release list of the API only if this gives no answer,
    /// if `current` is a pre-release, or if the source has no such page.
    ///
    /// In the list, zan skips drafts. It skips pre-releases such as
    /// `0.2.0-rc.1` too, unless `current` is a pre-release.
    ///
    /// If GitHub gives no answer at all, zan asks the mirror of the source.
    /// If the user has set a mirror of the page, but not of the API, zan
    /// asks only the page on that mirror.
    pub fn latest(
        &self,
        client: &Client,
        target: &str,
        current: &Version,
    ) -> Result<Version, Error> {
        let asset = archive_name(target);
        let redirect = match self.ask_page(client, &asset, current) {
            Ok(version) => return Ok(version),
            Err(why) => why,
        };
        let mirrors = &client.config().mirrors;
        if let (Some(page), Some(message)) = (&self.latest, &redirect)
            && mirrors.find(page).is_some()
            && mirrors.find(&self.api).is_none()
        {
            return Err(Error::LatestOnMirror(message.clone()));
        }
        let list = match self.ask_list(client, &asset, current) {
            Ok(version) => return Ok(version),
            Err(e) => e,
        };
        if redirect.is_some()
            && (list.is_outage() || list.is_rate_limited())
            && let Some(version) = self.ask_mirror(client, target, current)
        {
            return Ok(version);
        }
        Err(match (redirect, list) {
            (None, list) if !list.is_rate_limited() => list,
            (redirect, list) => Error::Latest {
                redirect,
                list: Box::new(list),
            },
        })
    }

    /// The mirror of this source. A mirror that the user has set for the
    /// releases comes first: then zan asks no other server.
    fn mirror(&self, client: &Client) -> Option<&str> {
        let config = client.config();
        self.mirror
            .as_deref()
            .filter(|_| !config.offline && config.mirrors.find(&self.download).is_none())
    }

    /// Ask the mirror for the newest release. zan checks the signature here,
    /// so the mirror cannot name a version that does not exist.
    fn ask_mirror(&self, client: &Client, target: &str, current: &Version) -> Option<Version> {
        let mirror = self.mirror(client)?;
        let body = client
            .get(&format!("{mirror}/latest"))
            .limit(MAX_TAG)
            .bytes()
            .ok()?;
        let version = version_of_tag(std::str::from_utf8(&body).ok()?.trim())?;
        if version <= *current {
            return Some(current.clone());
        }
        if !signature::is_signed(&version) {
            return None;
        }
        self.checksum_at(mirror, client, &version, target).ok()?;
        Some(version)
    }

    /// Run `get` with the download URL. If that server does not answer, run
    /// it with the mirror. All files of one `get` come from one server.
    fn on_a_server<T>(
        &self,
        client: &Client,
        version: &Version,
        get: impl Fn(&str) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let signed = signature::is_signed(version);
        if !signed && let Some(found) = client.config().mirrors.find(&self.download) {
            return Err(Error::NotSigned {
                version: version.to_string(),
                upstream: found.upstream,
            });
        }
        let error = match get(&self.download) {
            Err(e) if signed && e.is_outage() => e,
            result => return result,
        };
        let Some(mirror) = self.mirror(client) else {
            return Err(error);
        };
        get(mirror).map_err(|e| match e {
            Error::Http(_) | Error::UnknownVersion(_) => error,
            e => e,
        })
    }

    /// Ask the page of the newest release. The error is why the page gave
    /// no answer, or `None` if zan did not ask it.
    fn ask_page(
        &self,
        client: &Client,
        asset: &str,
        current: &Version,
    ) -> Result<Version, Option<String>> {
        let Some(page) = &self.latest else {
            return Err(None);
        };
        // The page never gives a pre-release.
        if current.is_pre_release() || client.config().offline {
            return Err(None);
        }
        // No token: it is only for the API.
        let location = client
            .get(page)
            .limit(MAX_PAGE)
            .location()
            .map_err(|e| Some(e.to_string()))?
            .ok_or_else(|| Some(format!("{page} did not redirect to a release")))?;
        // A mirror can give the redirect of GitHub, or one to itself.
        let on_mirror = || {
            let found = client.config().mirrors.find(page)?;
            tag_from_location(&found.url, &location)
        };
        let version = tag_from_location(page, &location)
            .or_else(on_mirror)
            .ok_or_else(|| {
                let shown: String = location.chars().take(200).collect();
                Some(format!(
                    "{page} redirected to {shown}, which is not a release of zan"
                ))
            })?;
        if version <= *current {
            return Ok(current.clone());
        }
        let sums = client
            .get(&self.file_url(&version, "sha256.sum"))
            .limit(MAX_SUMS)
            .bytes()
            .map_err(|e| Some(format!("zan {version} is the newest release, but {e}")))?;
        if find_checksum(&String::from_utf8_lossy(&sums), asset).is_none() {
            return Err(Some(format!(
                "zan {version} is the newest release, but it has no `{asset}`"
            )));
        }
        Ok(version)
    }

    /// Ask the release list in the form of the GitHub API.
    fn ask_list(&self, client: &Client, asset: &str, current: &Version) -> Result<Version, Error> {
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
        let newest = newest(releases, asset, current).ok_or(Error::NoRelease)?;
        Ok(newest.max(current.clone()))
    }

    /// The SHA-256 of the archive of `version` for `target`, from the
    /// checksum file of the release. zan checks the signature of that file
    /// first.
    pub fn checksum(
        &self,
        client: &Client,
        version: &Version,
        target: &str,
    ) -> Result<Sha256, Error> {
        self.on_a_server(client, version, |server| {
            self.checksum_at(server, client, version, target)
        })
    }

    fn checksum_at(
        &self,
        server: &str,
        client: &Client,
        version: &Version,
        target: &str,
    ) -> Result<Sha256, Error> {
        let sums = client
            .get(&file_url(server, version, "sha256.sum"))
            .limit(MAX_SUMS)
            .bytes()
            .map_err(|e| match e.kind() {
                ErrorKind::NotFound(_) => Error::UnknownVersion(version.to_string()),
                _ => Error::Http(e),
            })?;
        self.check_signature(server, client, version, &sums)?;
        let asset = archive_name(target);
        find_checksum(&String::from_utf8_lossy(&sums), &asset).ok_or(Error::NoChecksum { asset })
    }

    /// Check the signature of `sums`, the checksum file of `version`. The
    /// releases up to zan 0.5.0 have none.
    fn check_signature(
        &self,
        server: &str,
        client: &Client,
        version: &Version,
        sums: &[u8],
    ) -> Result<(), Error> {
        if !signature::is_signed(version) {
            return Ok(());
        }
        let bad = |message: String| Error::Signature {
            version: version.to_string(),
            message,
        };
        let signature = client
            .get(&file_url(server, version, SIGNATURE))
            .limit(MAX_SIGNATURE)
            .bytes()
            .map_err(|e| match e.kind() {
                ErrorKind::NotFound(_) => bad(format!("the release has no `{SIGNATURE}`")),
                _ => Error::Http(e),
            })?;
        signature::verify(&self.key, version, sums, &signature).map_err(bad)
    }

    /// Download the archive of `version` for `target`, check it against the
    /// checksum file of the release and give the binary in it.
    pub fn download(
        &self,
        client: &Client,
        version: &Version,
        target: &str,
    ) -> Result<Release, Error> {
        self.on_a_server(client, version, |server| {
            self.download_at(server, client, version, target)
        })
    }

    fn download_at(
        &self,
        server: &str,
        client: &Client,
        version: &Version,
        target: &str,
    ) -> Result<Release, Error> {
        let unknown = |e: zan_http::Error| match e.kind() {
            ErrorKind::NotFound(_) => Error::UnknownVersion(version.to_string()),
            _ => Error::Http(e),
        };
        let asset = archive_name(target);
        let expected = self.checksum_at(server, client, version, target)?;
        let get = || {
            client
                .get(&file_url(server, version, &asset))
                .limit(MAX_ARCHIVE)
                .bytes()
        };
        // A body that cannot continue gets one more download.
        let data = match get() {
            Err(e) if e.kind().needs_restart() => get(),
            result => result,
        }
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
            mirror: (server != self.download).then(|| server.to_owned()),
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
    /// The mirror that gave the files, if the first server did not answer.
    pub mirror: Option<String>,
}

impl std::fmt::Debug for Release {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Release")
            .field("version", &self.version)
            .field("asset", &self.asset)
            .field("sha256", &self.sha256)
            .field("binary", &format_args!("{} bytes", self.binary.len()))
            .field("mirror", &self.mirror)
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

/// The version in the `Location` of a redirect from `page`, the page of the
/// newest release. zan accepts only a URL on the same host, or a path, that
/// is the page of a release tag next to `page`: for
/// `https://github.com/tamnd/zan/releases/latest`, it is
/// `https://github.com/tamnd/zan/releases/tag/v0.1.0`.
fn tag_from_location(page: &str, location: &str) -> Option<Version> {
    let after_scheme = page.find("://")? + 3;
    let origin_end = page[after_scheme..]
        .find('/')
        .map_or(page.len(), |at| after_scheme + at);
    let (origin, page_path) = page.split_at(origin_end);
    let dir = page_path.strip_suffix("latest")?;
    let path = if location.starts_with("//") {
        return None;
    } else if location.starts_with('/') {
        location
    } else {
        location
            .strip_prefix(origin)
            .filter(|rest| rest.starts_with('/'))?
    };
    let tag = path.strip_prefix(dir)?.strip_prefix("tag/")?;
    version_of_tag(tag)
}

/// The version of a release tag such as `v0.6.0`.
fn version_of_tag(tag: &str) -> Option<Version> {
    if tag.contains(['/', '?', '#', '%']) || !tag.starts_with('v') {
        return None;
    }
    tag.parse().ok()
}

/// The URL of a file of the release `version` on `server`.
fn file_url(server: &str, version: &Version, file: &str) -> String {
    format!("{server}/{}/{file}", version.tag())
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
    fn locations() {
        let page = DEFAULT_LATEST;
        let tag = |location: &str| tag_from_location(page, location).map(|v| v.to_string());
        let good = "https://github.com/tamnd/zan/releases/tag/v0.0.9";
        assert_eq!(tag(good).as_deref(), Some("0.0.9"));
        assert_eq!(
            tag("/tamnd/zan/releases/tag/v0.1.0-rc.1").as_deref(),
            Some("0.1.0-rc.1")
        );
        for bad in [
            "https://evil.example/tamnd/zan/releases/tag/v0.0.9",
            "https://github.com.evil.example/tamnd/zan/releases/tag/v0.0.9",
            "http://github.com/tamnd/zan/releases/tag/v0.0.9",
            "//github.com/tamnd/zan/releases/tag/v0.0.9",
            "https://github.com/other/zan/releases/tag/v0.0.9",
            "https://github.com/tamnd/zan/releases/tag/nightly",
            "https://github.com/tamnd/zan/releases/tag/0.0.9",
            "https://github.com/tamnd/zan/releases/tag/v0.0.9/x",
            "https://github.com/tamnd/zan/releases/tag/v0.0.9?x=1",
            "https://github.com/tamnd/zan/releases/tag/v0.0.%39",
            "https://github.com/tamnd/zan/releases",
            "https://github.com/login",
            "tag/v0.0.9",
            "",
        ] {
            assert_eq!(tag(bad), None, "{bad}");
        }
        let local = "http://127.0.0.1:8080/r/latest";
        assert_eq!(
            tag_from_location(local, "http://127.0.0.1:8080/r/tag/v1.2.3").map(|v| v.to_string()),
            Some("1.2.3".to_owned())
        );
        assert_eq!(
            tag_from_location(local, "http://127.0.0.1:8081/r/tag/v1.2.3"),
            None
        );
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
        assert_eq!(s.latest.as_deref(), Some(DEFAULT_LATEST));
        assert_eq!(s.key, RELEASE_KEY);
        let own = Source::from_lookup(vars(&[("ZAN_RELEASE_KEY", "RWS")]), None);
        assert_eq!(own.key, "RWS");
        assert_eq!(s.mirror.as_deref(), Some(DEFAULT_MIRROR));
        assert_eq!(own.mirror, None);
        let s2 = Source::from_lookup(
            vars(&[("ZAN_RELEASES_URL", "https://r.example/list")]),
            None,
        );
        assert_eq!(s2.api, "https://r.example/list");
        assert_eq!(s2.latest, None);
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
        assert_eq!(s.mirror, None);
        assert!(!format!("{s:?}").contains("\"t\""));
        let s = Source::from_lookup(
            vars(&[("ZAN_INSTALLER_DOWNLOAD_URL", "https://o.example")]),
            Some("https://m.example/zan"),
        );
        assert_eq!(s.download, "https://o.example");
    }
}
