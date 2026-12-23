//! Package and version lookups, with the cache.

use std::path::{Path, PathBuf};
use std::time::Duration;

use zan_http::header::{HeaderValue, IF_NONE_MATCH};
use zan_http::{Client, ErrorKind};
use zan_manifest::json::{self, Value};
use zan_store::Store;

use crate::api::{response_data, uri_encode, with_headers};
use crate::cache::{self, Entry};
use crate::error::Error;
use crate::model::{self, Package, Version};

/// The largest package answer that zan reads. A real one is about 1 KiB.
pub const MAX_PACKAGE: u64 = 1 << 20;

/// The largest version list that zan reads. The list of Mathlib is about
/// 400 KiB.
pub const MAX_VERSIONS: u64 = 16 << 20;

/// How long a saved answer is good for, as in the specification (08.4.2).
pub const MAX_AGE: Duration = Duration::from_hours(1);

/// Looks up packages in a Reservoir index and saves the answers in the
/// store.
///
/// A saved answer that is younger than [`MAX_AGE`] is used with no request.
/// In offline mode ([`zan_http::Config::offline`]) zan uses a saved answer
/// of any age, and gives [`Error::Offline`] if it has none.
///
/// ```no_run
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let http = zan_http::Client::new(zan_http::Config::default())?;
/// let store = zan_store::Store::open("/tmp/zan-store")?;
/// let api = zan_reservoir::api_url(|name| std::env::var(name).ok());
/// let reservoir = zan_reservoir::Reservoir::new(&http, api, &store);
/// if let Some(package) = reservoir.package("leanprover-community", "batteries")? {
///     let versions = reservoir.versions("leanprover-community", "batteries")?;
///     assert_eq!(package.name, "batteries");
///     assert!(!versions.is_empty());
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct Reservoir<'a> {
    http: &'a Client,
    api: String,
    dir: PathBuf,
    max_age: Duration,
    refresh: bool,
}

impl<'a> Reservoir<'a> {
    /// Make a client for the API at `api`, for example the value of
    /// [`api_url`](crate::api_url).
    pub fn new(http: &'a Client, api: impl Into<String>, store: &Store) -> Self {
        Self {
            http,
            api: api.into(),
            dir: store.root().join(zan_store::INDEX).join("reservoir"),
            max_age: MAX_AGE,
            refresh: false,
        }
    }

    /// Use saved answers that are younger than `max_age`. The default is
    /// [`MAX_AGE`].
    #[must_use]
    pub fn max_age(mut self, max_age: Duration) -> Self {
        self.max_age = max_age;
        self
    }

    /// Ask the server even if a saved answer is young enough. Offline mode
    /// still uses the saved answer.
    #[must_use]
    pub fn refresh(mut self, refresh: bool) -> Self {
        self.refresh = refresh;
        self
    }

    /// The API URL.
    pub fn api(&self) -> &str {
        &self.api
    }

    /// Get a package, as Lake does for a `require` with a scope. An unknown
    /// package gives `None`.
    pub fn package(&self, scope: &str, name: &str) -> Result<Option<Package>, Error> {
        self.lookup(&Ask {
            package: format!("{scope}/{name}"),
            url: format!(
                "{}/packages/{}/{}",
                self.api,
                uri_encode(scope),
                uri_encode(name)
            ),
            limit: MAX_PACKAGE,
            missing_ok: true,
            read: model::package,
        })
    }

    /// Get the versions of a package, newest first. An unknown package is
    /// an error here, as in Lake.
    pub fn versions(&self, scope: &str, name: &str) -> Result<Vec<Version>, Error> {
        let found = self.lookup(&Ask {
            package: format!("{scope}/{name}"),
            url: format!(
                "{}/packages/{}/{}/versions",
                self.api,
                uri_encode(scope),
                uri_encode(name)
            ),
            limit: MAX_VERSIONS,
            missing_ok: false,
            read: model::versions,
        })?;
        Ok(found.unwrap_or_default())
    }

    /// The URL that the server for `url` has: on a mirror, or `url`. The
    /// saved answers and the messages use it. It has no password.
    fn shown(&self, url: &str) -> String {
        self.http.config().mirrors.find(url).map_or_else(
            || url.to_owned(),
            |mirrored| zan_http::redact_url(&mirrored.url),
        )
    }

    /// Use the saved answer or ask the server.
    fn lookup<T>(&self, ask: &Ask<T>) -> Result<Option<T>, Error> {
        let shown = self.shown(&ask.url);
        let file = cache::path(&self.dir, &shown);
        // A saved answer that no longer passes the checks counts as none.
        let saved = cache::read(&file, &shown)?.and_then(|entry| {
            let data = response_data(decode(entry.body.as_bytes()).ok()?).ok()?;
            (ask.read)(&data).ok().map(|found| (entry, found))
        });
        let offline = self.http.config().offline;
        match saved {
            Some((entry, found))
                if offline || (!self.refresh && entry.is_fresh(cache::now(), self.max_age)) =>
            {
                Ok(Some(found))
            }
            None if offline => Err(Error::Offline {
                package: ask.package.clone(),
                url: shown,
            }),
            saved => self.fetch(ask, &shown, &file, saved),
        }
    }

    /// Ask the server. With a saved answer that has an `ETag`, the server
    /// can answer 304 to say that the saved answer is still good.
    ///
    /// The API answers 404 for an unknown package. A mirror also answers
    /// 404 for a package that it did not copy, so that is an error.
    fn fetch<T>(
        &self,
        ask: &Ask<T>,
        shown: &str,
        file: &Path,
        saved: Option<(Entry, T)>,
    ) -> Result<Option<T>, Error> {
        let mut request = with_headers(self.http.get(&ask.url)).limit(ask.limit);
        if let Some(etag) = saved.as_ref().and_then(|(entry, _)| entry.etag.as_deref())
            && let Ok(value) = HeaderValue::from_str(etag)
        {
            request = request.header(IF_NONE_MATCH, value);
        }
        let http = |source: zan_http::Error| Error::Http {
            package: ask.package.clone(),
            source: Box::new(source),
        };
        let mut body = match request.send() {
            Ok(body) => body,
            Err(e) => {
                let not_modified = matches!(e.kind(), ErrorKind::NotModified);
                let missing =
                    matches!(e.kind(), ErrorKind::NotFound(404)) && e.mirror_of().is_none();
                return match saved {
                    Some((mut entry, found)) if not_modified => {
                        entry.time = cache::now();
                        cache::write(file, shown, &entry)?;
                        Ok(Some(found))
                    }
                    _ if missing && ask.missing_ok => Ok(None),
                    _ => Err(http(e)),
                };
            }
        };
        let bytes = body.read_all().map_err(http)?;
        let bad = |message: String| Error::BadData {
            url: shown.to_owned(),
            message,
        };
        let data = match response_data(decode(&bytes).map_err(bad)?) {
            Ok(data) => data,
            Err(error) if ask.missing_ok && error.is_not_found() => return Ok(None),
            Err(error) => {
                return Err(Error::Api {
                    package: ask.package.clone(),
                    error,
                });
            }
        };
        let found = (ask.read)(&data).map_err(bad)?;
        let entry = Entry {
            time: cache::now(),
            etag: cache::usable_etag(body.etag()),
            body: String::from_utf8(bytes).map_err(|_| bad(NOT_UTF8.to_owned()))?,
        };
        cache::write(file, shown, &entry)?;
        Ok(Some(found))
    }
}

/// One lookup.
struct Ask<T> {
    /// The scope and the name, for messages.
    package: String,
    url: String,
    limit: u64,
    /// Whether an unknown package gives `None` instead of an error.
    missing_ok: bool,
    read: fn(&Value) -> Result<T, String>,
}

const NOT_UTF8: &str = "the answer is not UTF-8";

/// Read an answer as JSON.
fn decode(bytes: &[u8]) -> Result<Value, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| NOT_UTF8.to_owned())?;
    json::parse(text).map_err(|e| format!("the answer is not JSON: {e}"))
}
