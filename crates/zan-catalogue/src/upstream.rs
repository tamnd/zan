//! Readers for the upstream data: the release index at
//! `release.lean-lang.org` and the GitHub release API.

use std::fmt;

use serde_json::Value;
use zan_version::Channel;

/// The URL of the Lean release index.
pub const INDEX_URL: &str = "https://release.lean-lang.org/";

/// The release index of `release.lean-lang.org`.
///
/// The index lists the releases of `leanprover/lean4` in the `stable` and
/// `beta` lists and the releases of `leanprover/lean4-nightly` in the
/// `nightly` list. It has no sizes and no checksums.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Index {
    /// The stable releases, in the order of the index (newest first).
    pub stable: Vec<IndexEntry>,
    /// The pre-releases, in the order of the index.
    pub beta: Vec<IndexEntry>,
    /// The nightly builds, in the order of the index.
    pub nightly: Vec<IndexEntry>,
}

/// One release in the index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexEntry {
    /// The tag, for example `v4.37.1`.
    pub name: String,
    /// The time of the release, in Unix seconds.
    pub created_at: Option<i64>,
    /// The assets. Some old nightly builds have none.
    pub assets: Vec<IndexAsset>,
}

/// One asset of a release in the index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexAsset {
    /// The file name.
    pub name: String,
    /// The download URL.
    pub url: String,
}

/// One asset of a GitHub release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubAsset {
    /// The file name.
    pub name: String,
    /// The size in bytes.
    pub size: u64,
    /// The SHA-256 from the `digest` field, if GitHub has one.
    pub sha256: Option<[u8; 32]>,
    /// The download URL for a browser.
    pub url: String,
}

/// Upstream data that zan cannot read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatError {
    /// The source, for example `the release index`.
    pub source: &'static str,
    /// What is wrong.
    pub detail: String,
}

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} is not valid: {}", self.source, self.detail)
    }
}

impl std::error::Error for FormatError {}

const INDEX: &str = "the release index";
const GITHUB: &str = "the GitHub release";

fn bad(source: &'static str, detail: impl Into<String>) -> FormatError {
    FormatError {
        source,
        detail: detail.into(),
    }
}

impl Index {
    /// Parse the JSON of the index.
    pub fn parse(json: &[u8]) -> Result<Index, FormatError> {
        let value: Value = serde_json::from_slice(json).map_err(|e| bad(INDEX, e.to_string()))?;
        match value.get("version").and_then(Value::as_str) {
            Some("1") => {}
            other => return Err(bad(INDEX, format!("unknown version {other:?}"))),
        }
        let list = |key: &str| -> Result<Vec<IndexEntry>, FormatError> {
            let Some(items) = value.get(key).and_then(Value::as_array) else {
                return Err(bad(INDEX, format!("no `{key}` list")));
            };
            items.iter().map(parse_entry).collect()
        };
        Ok(Index {
            stable: list("stable")?,
            beta: list("beta")?,
            nightly: list("nightly")?,
        })
    }

    /// The entries of a channel.
    pub fn list(&self, channel: Channel) -> &[IndexEntry] {
        match channel {
            Channel::Stable => &self.stable,
            Channel::Beta => &self.beta,
            Channel::Nightly => &self.nightly,
            Channel::LeanToolchain => &[],
        }
    }
}

fn parse_entry(item: &Value) -> Result<IndexEntry, FormatError> {
    let name = item
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| bad(INDEX, "a release has no name"))?;
    let created_at = match item.get("created_at") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_str()
                .and_then(parse_rfc3339)
                .ok_or_else(|| bad(INDEX, format!("`{name}` has a bad created_at")))?,
        ),
    };
    let mut assets = Vec::new();
    if let Some(list) = item.get("assets") {
        let list = list
            .as_array()
            .ok_or_else(|| bad(INDEX, format!("`{name}` has bad assets")))?;
        for asset in list {
            let field = |key: &str| {
                asset
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| bad(INDEX, format!("an asset of `{name}` has no {key}")))
            };
            assets.push(IndexAsset {
                name: field("name")?,
                url: field("browser_download_url")?,
            });
        }
    }
    Ok(IndexEntry {
        name: name.to_owned(),
        created_at,
        assets,
    })
}

/// Parse the assets of a GitHub release from the JSON of
/// `GET /repos/{owner}/{repo}/releases/tags/{tag}`.
pub fn parse_github_release(json: &[u8]) -> Result<Vec<GithubAsset>, FormatError> {
    let value: Value = serde_json::from_slice(json).map_err(|e| bad(GITHUB, e.to_string()))?;
    let assets = value
        .get("assets")
        .and_then(Value::as_array)
        .ok_or_else(|| bad(GITHUB, "no `assets` list"))?;
    assets
        .iter()
        .map(|asset| {
            let name = asset
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| bad(GITHUB, "an asset has no name"))?;
            let size = asset
                .get("size")
                .and_then(Value::as_u64)
                .ok_or_else(|| bad(GITHUB, format!("`{name}` has no size")))?;
            let sha256 = match asset.get("digest") {
                None | Some(Value::Null) => None,
                Some(d) => Some(
                    d.as_str()
                        .and_then(|d| d.strip_prefix("sha256:"))
                        .and_then(parse_hex32)
                        .ok_or_else(|| bad(GITHUB, format!("`{name}` has a bad digest")))?,
                ),
            };
            let url = asset
                .get("browser_download_url")
                .and_then(Value::as_str)
                .unwrap_or_default();
            Ok(GithubAsset {
                name: name.to_owned(),
                size,
                sha256,
                url: url.to_owned(),
            })
        })
        .collect()
}

/// Parse 64 hex digits.
pub fn parse_hex32(s: &str) -> Option<[u8; 32]> {
    let s = s.as_bytes();
    if s.len() != 64 {
        return None;
    }
    let digit = |c: u8| char::from(c).to_digit(16);
    let mut out = [0u8; 32];
    for (byte, &[high, low]) in out.iter_mut().zip(s.as_chunks::<2>().0) {
        // Two hex digits are at most 255.
        #[allow(clippy::cast_possible_truncation)]
        let value = (digit(high)? * 16 + digit(low)?) as u8;
        *byte = value;
    }
    Some(out)
}

/// Parse a UTC time in the form `2026-12-20T06:22:20Z` into Unix seconds.
pub fn parse_rfc3339(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() != 20 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[19] != b'Z' {
        return None;
    }
    if b[13] != b':' || b[16] != b':' {
        return None;
    }
    let num = |range: std::ops::Range<usize>| -> Option<i64> {
        let part = &s[range];
        part.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| part.parse().ok())
            .flatten()
    };
    let (year, month, day) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hour, minute, second) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2000-01-01T00:00:00Z"), Some(946_684_800));
        assert_eq!(parse_rfc3339("2026-12-20T06:22:20Z"), Some(1_797_747_740));
        assert_eq!(parse_rfc3339("2024-02-29T23:59:59Z"), Some(1_709_251_199));
        assert_eq!(parse_rfc3339("2023-02-29T00:00:00Z"), None);
        assert_eq!(parse_rfc3339("2026-12-20T06:22:20+01:00"), None);
        assert_eq!(parse_rfc3339("2026-13-20T06:22:20Z"), None);
        assert_eq!(parse_rfc3339("2026-+2-20T06:22:20Z"), None);
    }

    #[test]
    fn hex() {
        let h = "dd354d8f12414de3ca9c53290c70c38f4272bd6d6c9b659da24fd3438873bea1";
        let bytes = parse_hex32(h).unwrap();
        assert_eq!(crate::codec::hex(&bytes), h);
        assert_eq!(parse_hex32(&h.to_uppercase()), Some(bytes));
        assert_eq!(parse_hex32(&h[1..]), None);
        assert_eq!(parse_hex32(&h.replace('d', "g")), None);
    }

    #[test]
    fn index() {
        let json = br#"{"version":"1",
            "stable":[{"name":"v4.37.1","created_at":"2026-12-17T11:26:56Z","assets":[
                {"name":"lean-4.37.1-linux.tar.zst","browser_download_url":"https://r/lean-4.37.1-linux.tar.zst"}]}],
            "beta":[],
            "nightly":[{"name":"nightly-2022-02-10","created_at":"2022-02-09T20:21:11Z"}]}"#;
        let index = Index::parse(json).unwrap();
        assert_eq!(index.stable[0].name, "v4.37.1");
        assert_eq!(
            index.stable[0].assets[0].url,
            "https://r/lean-4.37.1-linux.tar.zst"
        );
        assert_eq!(index.nightly[0].assets, []);
        assert_eq!(index.list(Channel::Beta), []);
        assert!(Index::parse(br#"{"version":"2","stable":[],"beta":[],"nightly":[]}"#).is_err());
        assert!(Index::parse(br#"{"version":"1","stable":[]}"#).is_err());
        assert!(Index::parse(b"<html>").is_err());
    }

    #[test]
    fn github() {
        let json = br#"{"tag_name":"v4.36.0","assets":[
            {"name":"lean-4.36.0-linux.tar.zst","size":607649028,
             "digest":"sha256:2b7ab1ed8b92d2e6abfaf41344823b510064dbc9c0260cac73eb496ab2dea6eb",
             "browser_download_url":"https://github.com/x"},
            {"name":"old.zip","size":1,"digest":null}]}"#;
        let assets = parse_github_release(json).unwrap();
        assert_eq!(assets.len(), 2);
        assert_eq!(assets[0].size, 607_649_028);
        assert_eq!(assets[0].sha256.unwrap()[0], 0x2b);
        assert_eq!(assets[1].sha256, None);
        let bad = br#"{"assets":[{"name":"a","size":1,"digest":"md5:00"}]}"#;
        assert!(parse_github_release(bad).is_err());
    }
}
