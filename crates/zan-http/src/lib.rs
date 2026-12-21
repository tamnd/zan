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

mod body;
mod config;
mod error;
mod retry;
mod tls;

pub use body::{Body, Progress};
pub use config::Config;
pub use error::{Error, ErrorKind};
pub use reqwest::header;

use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, Mutex, PoisonError};

use bytes::Bytes;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, Url};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::error::redact;

/// The maximum number of redirects for one request.
pub const MAX_REDIRECTS: usize = 5;

/// The HTTP client. Make one for each process and share it.
#[derive(Debug)]
pub struct Client {
    http: reqwest::Client,
    runtime: tokio::runtime::Runtime,
    config: Config,
    global: Arc<Semaphore>,
    hosts: Mutex<HashMap<String, Arc<Semaphore>>>,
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
        let allow_http = config.allow_http;
        let policy = reqwest::redirect::Policy::custom(move |attempt| {
            let scheme = attempt.url().scheme();
            // The first URL in the list is the request, not a redirect.
            if attempt.previous().len() > MAX_REDIRECTS {
                attempt.error("too many redirects")
            } else if scheme == "https" || (allow_http && scheme == "http") {
                attempt.follow()
            } else {
                attempt.error("a redirect to a URL that is not HTTPS")
            }
        });
        let builder = reqwest::Client::builder()
            .user_agent(config.user_agent.clone())
            .connect_timeout(config.connect_timeout)
            .read_timeout(config.read_timeout)
            .redirect(policy)
            .referer(false)
            .http2_adaptive_window(true)
            .pool_max_idle_per_host(config.per_host)
            .tcp_nodelay(true);
        let http = tls::configure(builder, &config)?
            .build()
            .map_err(|e| setup(e.into()))?;
        Ok(Self {
            http,
            runtime,
            global: Arc::new(Semaphore::new(config.global.max(1))),
            hosts: Mutex::new(HashMap::new()),
            config,
        })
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

    /// Parse and check a URL. Give the URL and the text to show for it.
    fn check(&self, url: &str) -> Result<(Url, String), Error> {
        let parsed = Url::parse(url)
            .map_err(|e| Error::new(ErrorKind::BadUrl, url.to_owned()).with_source(e))?;
        let shown = redact(&parsed);
        if self.config.offline {
            return Err(Error::new(ErrorKind::Offline, shown));
        }
        match parsed.scheme() {
            "https" => {}
            "http" if self.config.allow_http => {}
            _ => return Err(Error::new(ErrorKind::Insecure, shown)),
        }
        Ok((parsed, shown))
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
}

impl<'c> Get<'c> {
    /// Add a header. zan does not send it to a different host after a
    /// redirect if it is `Authorization` or `Cookie`.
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
    pub fn send(self) -> Result<Body<'c>, Error> {
        let client = self.client;
        let (url, shown) = client.check(&self.url)?;
        let mut body = Body::new(client, url, shown, self.headers, self.limit)
            .with_payload(self.method, self.payload);
        client.runtime.block_on(body.open())?;
        Ok(body)
    }

    /// Send the request and read the whole body.
    pub fn bytes(self) -> Result<Vec<u8>, Error> {
        let mut body = self.send()?;
        let capacity = body.total().unwrap_or(0).min(1 << 26);
        let mut out = Vec::with_capacity(usize::try_from(capacity).unwrap_or(0));
        body.read_to_end(&mut out).map_err(|e| {
            Error::from_io(e).unwrap_or_else(|e| {
                Error::new(ErrorKind::Transport, body.url().to_owned()).with_source(e)
            })
        })?;
        Ok(out)
    }
}
