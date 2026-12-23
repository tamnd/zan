//! The body of a response, as a blocking reader that retries.

use std::fmt;
use std::io::{self, Read};
use std::time::Instant;

use bytes::Bytes;
use reqwest::header::{
    CONTENT_RANGE, ETAG, HeaderMap, HeaderValue, IF_RANGE, LAST_MODIFIED, LOCATION, RANGE,
};
use reqwest::{Method, Response};

use crate::config::Config;
use crate::error::{Error, ErrorKind};
use crate::retry::{self, Failure};
use crate::{Client, Permits, Target};

/// How much of a body zan has received.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    /// The bytes received.
    pub received: u64,
    /// The size of the body, if the server gave it.
    pub total: Option<u64>,
    /// The body is complete.
    pub done: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Open,
    Done,
    Failed,
}

/// The body of a response. It implements [`Read`].
///
/// If the connection fails in the middle of the body, the body sends the
/// request again with `Range: bytes=N-` and continues. If the first
/// response had an `ETag` or a `Last-Modified` header, the new request also
/// has `If-Range`. Then a `200` instead of a `206` means that the file
/// changed, and the read fails with [`ErrorKind::Changed`]. Without a
/// validator, the body skips the first `N` bytes of a `200`.
///
/// A body of known size is complete at its last byte, also if the
/// connection then fails before the clean end. A `416` to a resumed request
/// with `Content-Range: bytes */N`, where `N` is the bytes received and no
/// other size was known, also means that the body is complete. Any other `416` to a resumed request is
/// [`ErrorKind::Changed`] or [`ErrorKind::BadRange`]: the caller has the
/// first bytes already, so only the caller can start again from the first
/// byte (see [`ErrorKind::needs_restart`]).
///
/// A read error holds an [`Error`]. Use [`Error::from_io`] to get it back.
pub struct Body<'c> {
    client: &'c Client,
    target: Target,
    method: Method,
    payload: Option<Bytes>,
    headers: HeaderMap,
    limit: Option<u64>,
    response: Option<Response>,
    chunk: Bytes,
    received: u64,
    total: Option<u64>,
    validator: Option<HeaderValue>,
    etag: Option<String>,
    skip: u64,
    attempts: u32,
    failures: u32,
    pace: Pace,
    progress: Option<Box<dyn FnMut(Progress) + 'c>>,
    reported: Option<Instant>,
    state: State,
    permits: Option<Permits>,
    follow: bool,
    pub(crate) location: Option<String>,
}

impl fmt::Debug for Body<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Body")
            .field("url", &self.target.shown)
            .field("received", &self.received)
            .field("total", &self.total)
            .field("attempts", &self.attempts)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl<'c> Body<'c> {
    pub(crate) fn new(
        client: &'c Client,
        target: Target,
        headers: HeaderMap,
        limit: Option<u64>,
    ) -> Self {
        Self {
            client,
            target,
            method: Method::GET,
            payload: None,
            headers,
            limit,
            response: None,
            chunk: Bytes::new(),
            received: 0,
            total: None,
            validator: None,
            etag: None,
            skip: 0,
            attempts: 0,
            failures: 0,
            pace: Pace::new(Instant::now()),
            progress: None,
            reported: None,
            state: State::Open,
            permits: None,
            follow: true,
            location: None,
        }
    }

    /// Follow no redirect, and keep the `Location` of a redirect.
    pub(crate) fn with_follow(mut self, follow: bool) -> Self {
        self.follow = follow;
        self
    }

    /// Send `method` with the body `payload` instead of a GET.
    pub(crate) fn with_payload(mut self, method: Method, payload: Option<Bytes>) -> Self {
        self.method = method;
        self.payload = payload;
        self
    }

    /// Call `callback` while the body is read. The calls are at least
    /// [`Config::progress_interval`] apart. The last call has `done` set.
    #[must_use]
    pub fn on_progress(mut self, callback: impl FnMut(Progress) + 'c) -> Self {
        self.progress = Some(Box::new(callback));
        self
    }

    /// The size of the body, if the server gave it.
    pub fn total(&self) -> Option<u64> {
        self.total
    }

    /// The bytes received so far.
    pub fn received(&self) -> u64 {
        self.received
    }

    /// The number of requests sent so far.
    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    /// The URL, without credentials and without the query.
    pub fn url(&self) -> &str {
        &self.target.shown
    }

    /// The `ETag` header of the response, weak or strong. Send it back in
    /// `If-None-Match` to ask whether the file changed. A server that
    /// agrees answers 304, which is [`ErrorKind::NotModified`].
    pub fn etag(&self) -> Option<&str> {
        self.etag.as_deref()
    }

    /// Read the rest of the body.
    pub fn read_all(&mut self) -> Result<Vec<u8>, Error> {
        let capacity = self.total.unwrap_or(0).min(1 << 26);
        let mut out = Vec::with_capacity(usize::try_from(capacity).unwrap_or(0));
        self.read_to_end(&mut out).map_err(|e| {
            Error::from_io(e)
                .unwrap_or_else(|e| self.target.error(ErrorKind::Transport).with_source(e))
        })?;
        Ok(out)
    }

    pub(crate) async fn open(&mut self) -> Result<(), Error> {
        let host = self.target.url.host_str().unwrap_or_default().to_owned();
        self.permits = Some(self.client.permits(&host).await);
        self.connect().await
    }

    /// Send requests until one gives a response that zan can use.
    async fn connect(&mut self) -> Result<(), Error> {
        loop {
            let failure = match self.request().await {
                Ok(response) => match self.accept(response) {
                    Ok(()) => return Ok(()),
                    Err(failure) => failure,
                },
                Err(failure) => failure,
            };
            self.fail(failure).await?;
        }
    }

    async fn request(&mut self) -> Result<Response, Failure> {
        let mut request = self
            .client
            .http_for(&self.target.url, self.follow)
            .request(self.method.clone(), self.target.url.clone())
            .headers(self.headers.clone());
        if let Some(payload) = &self.payload {
            request = request.body(payload.clone());
        }
        if self.received > 0 {
            request = request.header(RANGE, format!("bytes={}-", self.received));
            if let Some(validator) = &self.validator {
                request = request.header(IF_RANGE, validator.clone());
            }
        }
        self.attempts += 1;
        request.send().await.map_err(Failure::from_reqwest)
    }

    fn accept(&mut self, response: Response) -> Result<(), Failure> {
        let status = response.status().as_u16();
        let length = response.content_length();
        match status {
            200 => {
                if self.received == 0 {
                    self.validator = validator(response.headers());
                    self.etag = response
                        .headers()
                        .get(ETAG)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                } else if self.validator.is_some() {
                    return Err(Failure::new(ErrorKind::Changed));
                } else {
                    self.skip = self.received;
                }
                self.total = length;
            }
            206 if self.received > 0 => {
                let (start, total) =
                    content_range(response.headers()).ok_or(Failure::new(ErrorKind::BadRange))?;
                if start != self.received {
                    return Err(Failure::new(ErrorKind::BadRange));
                }
                self.total = total.or_else(|| length.map(|n| start + n));
            }
            416 if self.received > 0 => {
                // The range starts at the end of the body. With `If-Range`
                // the validator matched, or the server sends a `200`.
                return match unsatisfied_range(response.headers()) {
                    // zan knew another size: the file changed.
                    Some(total) if self.total.is_some_and(|t| t != total) => {
                        Err(Failure::new(ErrorKind::Changed))
                    }
                    Some(total) if total == self.received => {
                        // No response: `next` ends the body.
                        self.total = Some(total);
                        Ok(())
                    }
                    Some(_) => Err(Failure::new(ErrorKind::Changed)),
                    None => Err(Failure::new(ErrorKind::BadRange)),
                };
            }
            304 => return Err(Failure::new(ErrorKind::NotModified)),
            301 | 302 | 303 | 307 | 308 if !self.follow => {
                self.location = response
                    .headers()
                    .get(LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                self.total = length;
            }
            _ => return Err(Failure::from_status(status, response.headers())),
        }
        if let (Some(limit), Some(total)) = (self.limit, self.total)
            && total > limit
        {
            return Err(Failure::new(ErrorKind::TooLarge(limit)));
        }
        self.pace = Pace::new(Instant::now());
        self.response = Some(response);
        Ok(())
    }

    /// Record a failed attempt. Wait before the next attempt, or give the
    /// error if zan must stop.
    async fn fail(&mut self, failure: Failure) -> Result<(), Error> {
        self.response = None;
        self.failures += 1;
        let config = &self.client.config;
        // A request with a body cannot continue with `Range`.
        let resumable = self.payload.is_none() || self.received == 0;
        let wait = if failure.kind.is_transient() && resumable && self.failures < config.attempts {
            retry::delay(config, self.failures, failure.retry_after)
        } else {
            None
        };
        match wait {
            Some(wait) => {
                tokio::time::sleep(wait).await;
                Ok(())
            }
            None => Err(self.error(failure)),
        }
    }

    fn error(&self, failure: Failure) -> Error {
        let error = self
            .target
            .error(failure.kind)
            .with_attempts(self.attempts)
            .with_reset(failure.reset);
        match failure.source {
            Some(source) => error.with_source(source),
            None => error,
        }
    }

    /// The next part of the body, or `None` at the end.
    async fn next(&mut self) -> Result<Option<Bytes>, Error> {
        let client = self.client;
        loop {
            let Some(response) = self.response.as_mut() else {
                self.connect().await?;
                if self.response.is_none() {
                    // A `416` said that zan has the whole body.
                    return Ok(None);
                }
                continue;
            };
            let failure = match read(response, &mut self.pace, &client.config).await {
                Ok(Some(mut bytes)) => {
                    if self.skip > 0 {
                        let n = usize::try_from(self.skip)
                            .unwrap_or(usize::MAX)
                            .min(bytes.len());
                        drop(bytes.split_to(n));
                        self.skip -= n as u64;
                        if bytes.is_empty() {
                            continue;
                        }
                    }
                    let len = bytes.len() as u64;
                    if let Some(limit) = self.limit
                        && self.received + len > limit
                    {
                        return Err(self.error(Failure::new(ErrorKind::TooLarge(limit))));
                    }
                    self.received += len;
                    self.failures = 0;
                    return Ok(Some(bytes));
                }
                Ok(None) if self.skip > 0 => {
                    return Err(self.error(Failure::new(ErrorKind::Changed)));
                }
                Ok(None) => match self.total {
                    Some(total) if self.received < total => Failure::new(ErrorKind::Truncated),
                    _ => {
                        self.response = None;
                        return Ok(None);
                    }
                },
                // Only the end of the body failed, for example the end of
                // an HTTP/2 stream. A request for the rest gets a `416`.
                Err(_) if self.skip == 0 && self.total == Some(self.received) => {
                    self.response = None;
                    return Ok(None);
                }
                Err(failure) => failure,
            };
            self.fail(failure).await?;
        }
    }

    fn report(&mut self, done: bool) {
        let Some(callback) = self.progress.as_mut() else {
            return;
        };
        let now = Instant::now();
        let interval = self.client.config.progress_interval;
        if !done
            && self
                .reported
                .is_some_and(|t| now.duration_since(t) < interval)
        {
            return;
        }
        self.reported = Some(now);
        callback(Progress {
            received: self.received,
            total: self.total,
            done,
        });
    }
}

impl Read for Body<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.chunk.is_empty() {
            match self.state {
                State::Open => {}
                State::Done => return Ok(0),
                State::Failed => return Err(io::Error::other("the download failed before")),
            }
            let client = self.client;
            match client.runtime.block_on(self.next()) {
                Ok(Some(bytes)) => {
                    self.chunk = bytes;
                    self.report(false);
                }
                Ok(None) => {
                    self.state = State::Done;
                    self.permits = None;
                    self.report(true);
                }
                Err(e) => {
                    self.state = State::Failed;
                    self.permits = None;
                    return Err(e.into_io());
                }
            }
        }
        let n = buf.len().min(self.chunk.len());
        buf[..n].copy_from_slice(&self.chunk.split_to(n));
        Ok(n)
    }
}

/// Wait for the next part of the body, with the read timeout and the stall
/// check.
async fn read(
    response: &mut Response,
    pace: &mut Pace,
    config: &Config,
) -> Result<Option<Bytes>, Failure> {
    loop {
        let deadline = tokio::time::Instant::from_std(pace.deadline(config));
        match tokio::time::timeout_at(deadline, response.chunk()).await {
            Ok(Ok(Some(bytes))) => {
                let now = Instant::now();
                pace.data(now, bytes.len());
                if pace.stalled(now, config) {
                    return Err(Failure::new(ErrorKind::Stall));
                }
                return Ok(Some(bytes));
            }
            Ok(Ok(None)) => return Ok(None),
            Ok(Err(e)) => return Err(Failure::from_reqwest(e)),
            Err(_) => {
                let now = Instant::now();
                if now >= pace.last + config.read_timeout {
                    return Err(Failure::new(ErrorKind::Timeout));
                }
                if pace.stalled(now, config) {
                    return Err(Failure::new(ErrorKind::Stall));
                }
            }
        }
    }
}

/// The data of one response over time, for the read timeout and the stall
/// check.
#[derive(Debug, Clone, Copy)]
struct Pace {
    last: Instant,
    window_start: Instant,
    window_bytes: u64,
}

impl Pace {
    fn new(now: Instant) -> Self {
        Self {
            last: now,
            window_start: now,
            window_bytes: 0,
        }
    }

    fn data(&mut self, now: Instant, len: usize) {
        self.last = now;
        self.window_bytes += len as u64;
    }

    fn deadline(&self, config: &Config) -> Instant {
        (self.last + config.read_timeout).min(self.window_start + config.stall_window)
    }

    /// At the end of a window, tell if the window had too little data and
    /// start a new window.
    fn stalled(&mut self, now: Instant, config: &Config) -> bool {
        if now.duration_since(self.window_start) < config.stall_window {
            return false;
        }
        let need = u128::from(config.stall_rate) * config.stall_window.as_millis() / 1000;
        let stalled = u128::from(self.window_bytes) < need;
        self.window_start = now;
        self.window_bytes = 0;
        stalled
    }
}

/// The value for `If-Range`: a strong `ETag`, else `Last-Modified`.
fn validator(headers: &HeaderMap) -> Option<HeaderValue> {
    if let Some(etag) = headers.get(ETAG)
        && !etag.as_bytes().starts_with(b"W/")
    {
        return Some(etag.clone());
    }
    headers.get(LAST_MODIFIED).cloned()
}

/// Parse `Content-Range: bytes START-END/TOTAL`. Give the start and the
/// total, which is `None` for `*`.
fn content_range(headers: &HeaderMap) -> Option<(u64, Option<u64>)> {
    let value = headers.get(CONTENT_RANGE)?.to_str().ok()?;
    let rest = value.trim().strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end: u64 = end.trim().parse().ok()?;
    if end < start {
        return None;
    }
    let total = match total.trim() {
        "*" => None,
        total => {
            let total: u64 = total.parse().ok()?;
            if end >= total {
                return None;
            }
            Some(total)
        }
    };
    Some((start, total))
}

/// Parse `Content-Range: bytes */TOTAL`, which comes with a `416`. Give
/// the total.
fn unsatisfied_range(headers: &HeaderMap) -> Option<u64> {
    let value = headers.get(CONTENT_RANGE)?.to_str().ok()?;
    value.trim().strip_prefix("bytes */")?.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn range(value: &str) -> Option<(u64, Option<u64>)> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_RANGE, HeaderValue::from_str(value).unwrap());
        content_range(&headers)
    }

    #[test]
    fn content_ranges() {
        assert_eq!(range("bytes 500-999/1000"), Some((500, Some(1000))));
        assert_eq!(range("bytes 0-0/1"), Some((0, Some(1))));
        assert_eq!(range("bytes 5-9/*"), Some((5, None)));
        assert_eq!(range("bytes 5-4/10"), None);
        assert_eq!(range("bytes 5-10/10"), None);
        assert_eq!(range("bytes */10"), None);
        assert_eq!(range("items 0-1/2"), None);
        assert_eq!(content_range(&HeaderMap::new()), None);
    }

    #[test]
    fn unsatisfied_ranges() {
        let parse = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(CONTENT_RANGE, HeaderValue::from_str(value).unwrap());
            unsatisfied_range(&headers)
        };
        assert_eq!(parse("bytes */11752"), Some(11752));
        assert_eq!(parse(" bytes */0 "), Some(0));
        assert_eq!(parse("bytes */*"), None);
        assert_eq!(parse("bytes 0-9/10"), None);
        assert_eq!(parse("items */10"), None);
        assert_eq!(unsatisfied_range(&HeaderMap::new()), None);
    }

    #[test]
    fn validators() {
        let mut headers = HeaderMap::new();
        assert_eq!(validator(&headers), None);
        headers.insert(LAST_MODIFIED, HeaderValue::from_static("Tue, 1 Dec 2026"));
        headers.insert(ETAG, HeaderValue::from_static("W/\"weak\""));
        assert_eq!(validator(&headers).unwrap(), "Tue, 1 Dec 2026");
        headers.insert(ETAG, HeaderValue::from_static("\"strong\""));
        assert_eq!(validator(&headers).unwrap(), "\"strong\"");
    }

    #[test]
    fn pace() {
        let config = Config {
            stall_window: Duration::from_secs(10),
            stall_rate: 100,
            ..Config::default()
        };
        let start = Instant::now();
        let mut pace = Pace::new(start);
        assert_eq!(pace.deadline(&config), start + Duration::from_secs(10));
        pace.data(start + Duration::from_secs(1), 999);
        assert!(!pace.stalled(start + Duration::from_secs(9), &config));
        assert!(pace.stalled(start + Duration::from_secs(10), &config));
        let next = start + Duration::from_secs(10);
        pace.data(next, 1000);
        assert!(!pace.stalled(next + Duration::from_secs(10), &config));
    }
}
