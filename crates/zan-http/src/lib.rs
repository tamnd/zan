//! The HTTP client of zan.
//!
//! Every network request in zan goes through this crate. A [`Client`] holds
//! one connection pool and one current-thread Tokio runtime. The runtime
//! runs only while a caller waits for data, so a command that makes no
//! request pays nothing for it.
//!
//! [`Get::send`] gives a [`Body`] that implements [`std::io::Read`]. The
//! body retries transient failures with backoff and jitter, continues with
//! `Range` and `If-Range` after a failure in the middle of the body, detects
//! stalls and stops at a size limit. Redirects go only to HTTPS URLs, and
//! credentials never go to a different host.
//!
//! zan uses `http://` only for this computer: `localhost`, `127.0.0.0/8`
//! and `::1`. Plain HTTP over a network lets anyone on the way change the
//! data, and some files, such as Mathlib's `.ltar` files, have no hash that
//! zan could check. A request to this computer never goes through a proxy
//! (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`), and it does not follow a
//! redirect to another computer.
//!
//! [`Config::mirrors`] can name a [mirror](Mirrors) for an upstream URL
//! prefix. Then zan asks only the mirror, and gives it no credentials of
//! the upstream server.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

mod body;
mod config;
mod error;
mod exchange;
mod mirror;
mod retry;
pub mod sigv4;
mod tls;

pub use body::{Body, Progress};
pub use bytes::Bytes;
pub use config::Config;
pub use error::{Error, ErrorKind, redact_url};
pub use exchange::{ERROR_BODY_LIMIT, Exchange, Reply};
pub use mirror::{Mirrored, Mirrors};
pub use reqwest::{Method, header};
pub use sigv4::{Credentials, CredentialsError};

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use bytes::Bytes;
use reqwest::Url;
use reqwest::header::{
    AUTHORIZATION, COOKIE, HeaderMap, HeaderName, HeaderValue, PROXY_AUTHORIZATION,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::error::redact;

/// The maximum number of redirects for one request.
pub const MAX_REDIRECTS: usize = 5;

/// Whether `url` is an `http://` or `https://` URL of this computer:
/// `localhost`, an address in `127.0.0.0/8`, or `::1`. zan uses `http://`
/// only for these.
///
/// ```
/// use zan_http::is_loopback;
/// assert!(is_loopback("http://127.0.0.1:8080/f"));
/// assert!(is_loopback("http://[::1]/"));
/// assert!(is_loopback("http://LocalHost:80"));
/// assert!(!is_loopback("http://mirror.example.org/"));
/// assert!(!is_loopback("http://127.0.0.1.example.org/"));
/// ```
pub fn is_loopback(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| url_is_loopback(&url))
}

fn url_is_loopback(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    // An IPv6 host keeps its brackets in `host_str`.
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    host.eq_ignore_ascii_case("localhost") || host.parse::<IpAddr>().is_ok_and(|a| a.is_loopback())
}

/// The HTTP client. Make one for each process and share it.
#[derive(Debug)]
pub struct Client {
    http: reqwest::Client,
    /// The client for this computer, with no proxy. Made on first use.
    direct: OnceLock<reqwest::Client>,
    /// The clients that follow no redirect, for other computers and for
    /// this computer. Made on first use.
    stay: [OnceLock<reqwest::Client>; 2],
    runtime: tokio::runtime::Runtime,
    config: Config,
    global: Arc<Semaphore>,
    hosts: Mutex<HashMap<String, Arc<Semaphore>>>,
}

/// The URL of a request after the checks of [`Client::check`].
#[derive(Debug)]
pub(crate) struct Target {
    /// The URL to ask, which is on a mirror if there is one.
    pub(crate) url: Url,
    /// The text to show for the URL.
    pub(crate) shown: String,
    /// The upstream prefix that the mirror stands in for.
    pub(crate) mirror_of: Option<String>,
}

impl Target {
    pub(crate) fn error(&self, kind: ErrorKind) -> Error {
        Error::new(kind, self.shown.clone()).with_mirror_of(self.mirror_of.clone())
    }
}

/// The permits for one open request: one for the host, one for the process.
type Permits = (OwnedSemaphorePermit, OwnedSemaphorePermit);

impl Client {
    /// Make a client. This does not open a connection.
    pub fn new(config: Config) -> Result<Self, Error> {
        let setup = |e: Box<dyn std::error::Error + Send + Sync>| {
            Error::new(ErrorKind::Setup, String::new()).with_source(e)
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .map_err(|e| setup(e.into()))?;
        let http = build(&config, false, true)?;
        Ok(Self {
            http,
            direct: OnceLock::new(),
            stay: [OnceLock::new(), OnceLock::new()],
            runtime,
            global: Arc::new(Semaphore::new(config.global.max(1))),
            hosts: Mutex::new(HashMap::new()),
            config,
        })
    }

    /// The client for `url`: the client with no proxy for this computer,
    /// and the shared one for all others. Without `follow`, it is a client
    /// that follows no redirect. [`Client::check`] makes the client before
    /// the first request that needs it.
    pub(crate) fn http_for(&self, url: &Url, follow: bool) -> &reqwest::Client {
        self.slot(url_is_loopback(url), follow)
            .and_then(OnceLock::get)
            .unwrap_or(&self.http)
    }

    /// The place of the client that [`build`] makes on first use, or
    /// `None` for the shared client.
    fn slot(&self, loopback: bool, follow: bool) -> Option<&OnceLock<reqwest::Client>> {
        match (loopback, follow) {
            (false, true) => None,
            (true, true) => Some(&self.direct),
            (false, false) => Some(&self.stay[0]),
            (true, false) => Some(&self.stay[1]),
        }
    }

    /// The settings of this client.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Start a GET request.
    pub fn get(&self, url: &str) -> Get<'_> {
        Get {
            client: self,
            url: url.to_owned(),
            method: Method::GET,
            payload: None,
            headers: HeaderMap::new(),
            limit: None,
            follow: true,
        }
    }

    /// Start a POST request that sends `payload` as the request body.
    ///
    /// zan retries a POST like a GET, so use it only for requests that do
    /// not change data on the server, such as the Reservoir request that
    /// turns a list of hashes into download URLs. The body of the response
    /// cannot continue with `Range` after a failure, so a failure in the
    /// middle of it is an error.
    pub fn post(&self, url: &str, payload: impl Into<Vec<u8>>) -> Get<'_> {
        Get {
            method: Method::POST,
            payload: Some(Bytes::from(payload.into())),
            ..self.get(url)
        }
    }

    /// Parse and check a URL, and find its mirror.
    fn check(&self, url: &str, follow: bool) -> Result<Target, Error> {
        let (url, mirror_of) = mirror::resolve(&self.config.mirrors, url)?;
        let target = Target {
            shown: redact(&url),
            url,
            mirror_of,
        };
        self.admit(target, follow, self.config.allow_http)
    }

    /// Refuse a request in offline mode, and a plain HTTP request to
    /// another computer unless `allow_http` is set. Make the client for
    /// the request if it does not exist yet.
    fn admit(&self, target: Target, follow: bool, allow_http: bool) -> Result<Target, Error> {
        if self.config.offline {
            return Err(target.error(ErrorKind::Offline));
        }
        let loopback = url_is_loopback(&target.url);
        match target.url.scheme() {
            "https" => {}
            "http" if allow_http || loopback => {}
            _ => return Err(target.error(ErrorKind::Insecure)),
        }
        if let Some(slot) = self.slot(loopback, follow)
            && slot.get().is_none()
        {
            // Two threads can both get here. Then one of the clients is
            // dropped, which does no harm.
            let _ = slot.set(build(&self.config, loopback, follow)?);
        }
        Ok(target)
    }

    async fn permits(&self, host: &str) -> Permits {
        let for_host = {
            let mut hosts = self.hosts.lock().unwrap_or_else(PoisonError::into_inner);
            let semaphore = hosts
                .entry(host.to_owned())
                .or_insert_with(|| Arc::new(Semaphore::new(self.config.per_host.max(1))));
            Arc::clone(semaphore)
        };
        // Always take the global permit first, so that two requests cannot
        // wait for each other.
        let global = Arc::clone(&self.global)
            .acquire_owned()
            .await
            .expect("the semaphore is never closed");
        let host = for_host
            .acquire_owned()
            .await
            .expect("the semaphore is never closed");
        (host, global)
    }
}

/// Make a reqwest client. With `direct`, the client uses no proxy and
/// follows redirects only to this computer. Without `follow`, it follows no
/// redirect.
fn build(config: &Config, direct: bool, follow: bool) -> Result<reqwest::Client, Error> {
    let setup = |e: Box<dyn std::error::Error + Send + Sync>| {
        Error::new(ErrorKind::Setup, String::new()).with_source(e)
    };
    let allow_http = config.allow_http;
    let mirrors = config.mirrors.clone();
    let policy = if follow {
        reqwest::redirect::Policy::custom(move |attempt| {
            let scheme = attempt.url().scheme();
            // The first URL in the list is the request, not a redirect.
            if attempt.previous().len() > MAX_REDIRECTS {
                attempt.error("too many redirects")
            } else if let Some(refused) = mirrors.refuse_redirect(attempt.url()) {
                attempt.error(refused)
            } else if direct && !url_is_loopback(attempt.url()) {
                // This client has no proxy, so it must not leave this computer.
                attempt.error("a redirect from this computer to another computer")
            } else if scheme == "https" || (allow_http && scheme == "http") {
                attempt.follow()
            } else {
                attempt.error("a redirect to a URL that is not HTTPS")
            }
        })
    } else {
        reqwest::redirect::Policy::none()
    };
    let mut builder = reqwest::Client::builder()
        .user_agent(config.user_agent.clone())
        .connect_timeout(config.connect_timeout)
        .read_timeout(config.read_timeout)
        .redirect(policy)
        .referer(false)
        .http2_adaptive_window(true)
        .pool_max_idle_per_host(config.per_host)
        .tcp_nodelay(true);
    if direct {
        builder = builder.no_proxy();
    }
    tls::configure(builder, config)?
        .build()
        .map_err(|e| setup(e.into()))
}

/// A request that is not sent yet. [`Client::get`] and [`Client::post`]
/// make one.
#[derive(Debug)]
pub struct Get<'c> {
    client: &'c Client,
    url: String,
    method: Method,
    payload: Option<Bytes>,
    headers: HeaderMap,
    limit: Option<u64>,
    follow: bool,
}

impl<'c> Get<'c> {
    /// Add a header. zan does not send it to a different host after a
    /// redirect if it is `Authorization` or `Cookie`. It never sends these
    /// to a mirror.
    #[must_use]
    pub fn header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        self.headers.insert(name, value);
        self
    }

    /// Stop with [`ErrorKind::TooLarge`] if the body is larger than `limit`.
    #[must_use]
    pub fn limit(mut self, limit: impl Into<Option<u64>>) -> Self {
        self.limit = limit.into();
        self
    }

    /// Send the request and wait for the response headers.
    ///
    /// Transient failures are retried. The [`Body`] retries failures that
    /// come later.
    pub fn send(mut self) -> Result<Body<'c>, Error> {
        let client = self.client;
        let target = client.check(&self.url, self.follow)?;
        if target.mirror_of.is_some() {
            // They are for the upstream server.
            for name in [AUTHORIZATION, PROXY_AUTHORIZATION, COOKIE] {
                self.headers.remove(name);
            }
        }
        let mut body = Body::new(client, target, self.headers, self.limit)
            .with_payload(self.method, self.payload)
            .with_follow(self.follow);
        client.runtime.block_on(body.open())?;
        Ok(body)
    }

    /// Send the request and read the whole body.
    pub fn bytes(self) -> Result<Vec<u8>, Error> {
        self.send()?.read_all()
    }

    /// Send the request, but do not follow a redirect. Give the `Location`
    /// header of a redirect (301, 302, 303, 307 or 308) as the server sent
    /// it, or `None` for a response that is not a redirect. zan does not
    /// read the body.
    pub fn location(mut self) -> Result<Option<String>, Error> {
        self.follow = false;
        Ok(self.send()?.location)
    }
}
