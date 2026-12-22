//! Saved Reservoir answers in `<store>/index-v1/reservoir/`.
//!
//! Each answer is one file, named by the BLAKE3 hash of the request URL.
//! The first line is a JSON header with the URL, the time of the answer in
//! seconds since the Unix epoch and the `ETag`, if the server gave one. The
//! rest of the file is the answer as the server sent it.
//!
//! ```text
//! {"url": "https://reservoir.lean-lang.org/api/v1/packages/o/p", "time": 1798000000, "etag": null}
//! {"data": {"name": "p", ...}}
//! ```
//!
//! zan checks the answer again each time it reads the file. A file that
//! zan cannot read as an answer counts as no file.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use zan_manifest::json::{self, Number, Value};

use crate::check;
use crate::error::Error;

/// The longest `ETag` that zan keeps.
const MAX_ETAG: usize = 1024;

/// One saved answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    /// The time of the answer, in seconds since the Unix epoch.
    pub(crate) time: u64,
    /// The `ETag` of the answer.
    pub(crate) etag: Option<String>,
    /// The answer.
    pub(crate) body: String,
}

impl Entry {
    /// Whether the answer is younger than `max_age` at the time `now`. An
    /// answer from the future is not fresh.
    pub(crate) fn is_fresh(&self, now: u64, max_age: Duration) -> bool {
        self.time <= now && now - self.time < max_age.as_secs()
    }
}

/// The current time in seconds since the Unix epoch.
pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Keep an `ETag` only if zan can send it back as a header.
pub(crate) fn usable_etag(etag: Option<&str>) -> Option<String> {
    etag.filter(|e| !e.is_empty() && check::text(e, MAX_ETAG).is_ok())
        .map(str::to_owned)
}

/// The file for the answer to `url`.
pub(crate) fn path(dir: &Path, url: &str) -> PathBuf {
    dir.join(format!("{}.json", blake3::hash(url.as_bytes()).to_hex()))
}

/// Read the saved answer to `url`. A missing file, a file in the wrong
/// format and a file for a different URL all give `None`.
pub(crate) fn read(path: &Path, url: &str) -> Result<Option<Entry>, Error> {
    let text = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io("read", path)(e)),
    };
    Ok(parse(&text, url))
}

fn parse(text: &[u8], url: &str) -> Option<Entry> {
    let text = std::str::from_utf8(text).ok()?;
    let (header, body) = text.split_once('\n')?;
    let Value::Object(header) = json::parse(header).ok()? else {
        return None;
    };
    if !matches!(header.get("url"), Some(Value::String(u)) if u == url) {
        return None;
    }
    let time = match header.get("time") {
        Some(Value::Number(n)) => n.as_u64()?,
        _ => return None,
    };
    let etag = match header.get("etag") {
        None | Some(Value::Null) => None,
        Some(Value::String(e)) => Some(usable_etag(Some(e))?),
        Some(_) => return None,
    };
    Some(Entry {
        time,
        etag,
        body: body.to_owned(),
    })
}

/// Save the answer to `url`. A reader sees the old file or the new one.
pub(crate) fn write(path: &Path, url: &str, entry: &Entry) -> Result<(), Error> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(Error::io("create directory", dir))?;
    }
    zan_fs::write_atomic(path, render(url, entry).as_bytes())?;
    Ok(())
}

fn render(url: &str, entry: &Entry) -> String {
    let mut header = BTreeMap::new();
    header.insert("url".to_owned(), Value::String(url.to_owned()));
    header.insert("time".to_owned(), Value::Number(Number::from(entry.time)));
    header.insert(
        "etag".to_owned(),
        entry.etag.clone().map_or(Value::Null, Value::String),
    );
    format!("{}\n{}", Value::Object(header).render(), entry.body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(etag: Option<&str>) -> Entry {
        Entry {
            time: 1_798_000_000,
            etag: etag.map(str::to_owned),
            body: "{\"data\":\n [1]}".to_owned(),
        }
    }

    #[test]
    fn round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let url = "https://r/api/v1/packages/o/p";
        let file = path(&dir.path().join("reservoir"), url);
        assert_eq!(read(&file, url).unwrap(), None);
        for etag in [None, Some("W/\"a b\"")] {
            let e = entry(etag);
            write(&file, url, &e).unwrap();
            assert_eq!(read(&file, url).unwrap(), Some(e));
        }
        // The same file read for another URL is no answer.
        assert_eq!(read(&file, "https://r/other").unwrap(), None);
    }

    #[test]
    fn the_header_is_one_line() {
        let text = render("u", &entry(Some("\"x\"")));
        assert_eq!(
            text,
            "{\"url\": \"u\", \"time\": 1798000000, \"etag\": \"\\\"x\\\"\"}\n{\"data\":\n [1]}"
        );
    }

    #[test]
    fn bad_files_are_no_answer() {
        for text in [
            &b""[..],
            b"\xff\n[]",
            b"[]\n[]",
            b"{\"url\": \"u\"}\n[]",
            b"{\"url\": \"u\", \"time\": -1}\n[]",
            b"{\"url\": \"u\", \"time\": 1, \"etag\": 5}\n[]",
            b"{\"url\": \"u\", \"time\": 1, \"etag\": \"\"}\n[]",
            b"{\"url\": \"u\", \"time\": 1}",
        ] {
            assert_eq!(
                parse(text, "u"),
                None,
                "{:?}",
                String::from_utf8_lossy(text)
            );
        }
        assert!(parse(b"{\"url\": \"u\", \"time\": 1}\n[]", "u").is_some());
    }

    #[test]
    fn fresh_answers() {
        let e = entry(None);
        let hour = Duration::from_secs(3600);
        assert!(e.is_fresh(e.time, hour));
        assert!(e.is_fresh(e.time + 3599, hour));
        assert!(!e.is_fresh(e.time + 3600, hour));
        assert!(!e.is_fresh(e.time - 1, hour));
        assert!(!e.is_fresh(e.time, Duration::ZERO));
    }

    #[test]
    fn etags_that_zan_keeps() {
        assert_eq!(usable_etag(Some("W/\"v2\"")), Some("W/\"v2\"".to_owned()));
        assert_eq!(usable_etag(Some("")), None);
        assert_eq!(usable_etag(Some("a\nb")), None);
        assert_eq!(usable_etag(None), None);
    }
}
