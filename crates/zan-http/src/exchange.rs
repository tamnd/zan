//! Requests that change data on a server, such as the uploads of
//! `zan cache put`, and requests that ask about such data.
//!
//! An [`Exchange`] gives the status, the headers and the body of the
//! response as a [`Reply`]. It does not follow a redirect, because a
//! signed request must not go to a different URL. It does not use a
//! mirror, because a mirror must not get the credentials of the upstream
//! server. A signed request goes only over HTTPS, or over plain HTTP to
//! this computer.

use std::time::SystemTime;

use bytes::Bytes;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, Response, Url};

use crate::error::{Error, ErrorKind, redact};
use crate::retry::{self, Failure};
use crate::sigv4::{self, Credentials};
use crate::{Client, Target, redact_url};

/// The largest body of a response that is not a success, in bytes. zan
/// keeps only the start of a longer body.
pub const ERROR_BODY_LIMIT: u64 = 64 * 1024;

/// A request that is not sent yet. [`Client::exchange`] makes one.
#[derive(Debug)]
pub struct Exchange<'c> {
    client: &'c Client,
    method: Method,
    url: String,
    headers: HeaderMap,
    payload: Option<Bytes>,
    credentials: Option<Credentials>,
    limit: u64,
}

/// The response to an [`Exchange`].
#[derive(Debug, Clone)]
pub struct Reply {
    /// The HTTP status.
    pub status: u16,
    /// The response headers.
    pub headers: HeaderMap,
    /// The body. For a status that is not 2xx, only the first
    /// [`ERROR_BODY_LIMIT`] bytes.
    pub body: Bytes,
    /// The number of requests that zan sent.
    pub attempts: u32,
}

impl Reply {
    /// Whether the status is 2xx.
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// Whether the status is a redirect (3xx).
    pub fn is_redirect(&self) -> bool {
        (300..400).contains(&self.status)
    }
}

impl Client {
    /// Start a request with any method. See [`Exchange`].
    pub fn exchange(&self, method: Method, url: &str) -> Exchange<'_> {
        Exchange {
            client: self,
            method,
            url: url.to_owned(),
            headers: HeaderMap::new(),
            payload: None,
            credentials: None,
            limit: ERROR_BODY_LIMIT,
        }
    }

    /// Check a URL for a request that does not use a mirror. A signed
    /// request can use plain HTTP only to this computer, also when
    /// [`crate::Config::allow_http`] is set.
    fn check_direct(&self, url: &str, signed: bool) -> Result<Target, Error> {
        let parsed = Url::parse(url)
            .map_err(|e| Error::new(ErrorKind::BadUrl, redact_url(url)).with_source(e))?;
        let target = Target {
            shown: redact(&parsed),
            url: parsed,
            mirror_of: None,
        };
        self.admit(target, false, self.config.allow_http && !signed)
    }
}

impl Exchange<'_> {
    /// Add a header.
    #[must_use]
    pub fn header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        self.headers.insert(name, value);
        self
    }

    /// Send `payload` as the body of the request.
    #[must_use]
    pub fn body(mut self, payload: impl Into<Bytes>) -> Self {
        self.payload = Some(payload.into());
        self
    }

    /// Sign the request with AWS Signature Version 4, as
    /// `curl --aws-sigv4 aws:amz:auto:s3` does. zan signs each attempt
    /// again, so that the time in the signature is current.
    #[must_use]
    pub fn sign(mut self, credentials: &Credentials) -> Self {
        self.credentials = Some(credentials.clone());
        self
    }

    /// Stop with [`ErrorKind::TooLarge`] if the body of a 2xx response is
    /// larger than `limit`. The default is [`ERROR_BODY_LIMIT`].
    #[must_use]
    pub fn limit(mut self, limit: u64) -> Self {
        self.limit = limit;
        self
    }

    /// Send the request and read the response.
    ///
    /// zan retries a failed connection and a status that it retries (408,
    /// 425, 429, 500, 502, 503 and 504) with backoff. After the last
    /// attempt, such a status comes back as a [`Reply`]. Each other status
    /// comes back as a [`Reply`] at once, also a redirect.
    ///
    /// # Errors
    ///
    /// The URL is not valid or not allowed, the connection failed after all
    /// attempts, or a 2xx body is larger than the limit.
    pub fn send(self) -> Result<Reply, Error> {
        let client = self.client;
        let target = client.check_direct(&self.url, self.credentials.is_some())?;
        let payload_sha256 = self
            .credentials
            .as_ref()
            .map(|_| sigv4::sha256_hex(self.payload.as_deref().unwrap_or_default()));
        client.runtime.block_on(async {
            let host = target.url.host_str().unwrap_or_default().to_owned();
            let _permits = client.permits(&host).await;
            let config = &client.config;
            let mut attempts = 0;
            loop {
                attempts += 1;
                let failure = match self.request(&target, payload_sha256.as_deref()).await {
                    Ok(response) => {
                        let status = response.status().as_u16();
                        let wait = (retry::is_retried_status(status) && attempts < config.attempts)
                            .then(|| {
                                retry::delay(
                                    config,
                                    attempts,
                                    retry::retry_after(response.headers()),
                                )
                            })
                            .flatten();
                        let Some(wait) = wait else {
                            return self.read(response, &target, attempts).await;
                        };
                        tokio::time::sleep(wait).await;
                        continue;
                    }
                    Err(failure) => failure,
                };
                let wait = (failure.kind.is_transient() && attempts < config.attempts)
                    .then(|| retry::delay(config, attempts, failure.retry_after))
                    .flatten();
                match wait {
                    Some(wait) => tokio::time::sleep(wait).await,
                    None => return Err(fail(&target, failure, attempts)),
                }
            }
        })
    }

    async fn request(
        &self,
        target: &Target,
        payload_sha256: Option<&str>,
    ) -> Result<Response, Failure> {
        let mut headers = self.headers.clone();
        if let (Some(credentials), Some(sha256)) = (&self.credentials, payload_sha256) {
            sigv4::sign(
                credentials,
                self.method.as_str(),
                &target.url,
                &mut headers,
                sha256,
                SystemTime::now(),
            );
        }
        let mut request = self
            .client
            .http_for(&target.url, false)
            .request(self.method.clone(), target.url.clone())
            .headers(headers);
        if let Some(payload) = &self.payload {
            request = request.body(payload.clone());
        }
        request.send().await.map_err(Failure::from_reqwest)
    }

    async fn read(
        &self,
        mut response: Response,
        target: &Target,
        attempts: u32,
    ) -> Result<Reply, Error> {
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let success = (200..300).contains(&status);
        let limit = if success {
            self.limit
        } else {
            ERROR_BODY_LIMIT
        };
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| fail(target, Failure::from_reqwest(e), attempts))?
        {
            let room = limit - body.len();
            if chunk.len() > room {
                if success {
                    return Err(target
                        .error(ErrorKind::TooLarge(self.limit))
                        .with_attempts(attempts));
                }
                body.extend_from_slice(&chunk[..room]);
                break;
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Reply {
            status,
            headers,
            body: Bytes::from(body),
            attempts,
        })
    }
}

fn fail(target: &Target, failure: Failure, attempts: u32) -> Error {
    let error = target
        .error(failure.kind)
        .with_attempts(attempts)
        .with_reset(failure.reset);
    match failure.source {
        Some(source) => error.with_source(source),
        None => error,
    }
}
