//! Which failures zan retries, and how long it waits before it does.

use std::hash::{BuildHasher, RandomState};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::{HeaderMap, RETRY_AFTER};

use crate::config::Config;
use crate::error::{ErrorKind, find};
use crate::mirror::RefusedRedirect;

/// One failed attempt.
#[derive(Debug)]
pub(crate) struct Failure {
    pub(crate) kind: ErrorKind,
    pub(crate) retry_after: Option<Duration>,
    /// When a rate limit ends, in seconds since 1970, or 0 if the server
    /// did not tell it. A `u32` keeps [`crate::Error`] small.
    pub(crate) reset: u32,
    pub(crate) source: Option<Box<dyn std::error::Error + Send + Sync>>,
}

impl Failure {
    pub(crate) fn new(kind: ErrorKind) -> Self {
        Self {
            kind,
            retry_after: None,
            reset: 0,
            source: None,
        }
    }

    pub(crate) fn from_reqwest(error: reqwest::Error) -> Self {
        if let Some(refused) = find::<RefusedRedirect>(&error) {
            // The message of this kind says all, so it has no source.
            return Self::new(ErrorKind::RedirectToUpstream {
                to: refused.to.clone(),
                upstream: refused.upstream.clone(),
            });
        }
        let kind = if find::<rustls::Error>(&error).is_some() {
            ErrorKind::Tls
        } else if error.is_redirect() {
            ErrorKind::Redirect
        } else if error.is_builder() {
            ErrorKind::BadUrl
        } else if error.is_timeout() {
            ErrorKind::Timeout
        } else if error.is_connect() {
            ErrorKind::Unreachable
        } else {
            ErrorKind::Transport
        };
        Self {
            kind,
            retry_after: None,
            reset: 0,
            source: Some(Box::new(error)),
        }
    }

    pub(crate) fn from_status(status: u16, headers: &HeaderMap) -> Self {
        let kind = match status {
            403 if rate_limited(headers) => ErrorKind::RateLimited(status),
            401 | 403 => ErrorKind::Auth(status),
            404 | 410 => ErrorKind::NotFound(status),
            407 => ErrorKind::Proxy,
            429 => ErrorKind::RateLimited(status),
            _ => ErrorKind::Status(status),
        };
        let reset = match kind {
            ErrorKind::RateLimited(_) => rate_limit_reset(headers).unwrap_or(0),
            _ => 0,
        };
        Self {
            kind,
            retry_after: retry_after(headers),
            reset,
            source: None,
        }
    }
}

/// The statuses that zan retries.
pub(crate) fn is_retried_status(status: u16) -> bool {
    matches!(status, 408 | 425 | 429 | 500 | 502 | 503 | 504)
}

fn rate_limited(headers: &HeaderMap) -> bool {
    headers
        .get("x-ratelimit-remaining")
        .is_some_and(|v| v.as_bytes() == b"0")
}

/// When a rate limit ends, in seconds since 1970: `X-RateLimit-Reset`, as
/// GitHub sends it, or else `Retry-After` from now.
fn rate_limit_reset(headers: &HeaderMap) -> Option<u32> {
    let reset = headers
        .get("x-ratelimit-reset")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u32>().ok());
    if reset.is_some() {
        return reset;
    }
    let at = SystemTime::now().checked_add(retry_after(headers)?)?;
    u32::try_from(at.duration_since(UNIX_EPOCH).ok()?.as_secs()).ok()
}

/// Read `Retry-After` as a number of seconds. zan ignores the date form.
pub(crate) fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?;
    value.trim().parse::<u64>().ok().map(Duration::from_secs)
}

/// The delay before the next attempt, after `failures` failed attempts in a
/// row. `None` means that zan must not wait that long and stops now.
pub(crate) fn delay(
    config: &Config,
    failures: u32,
    retry_after: Option<Duration>,
) -> Option<Duration> {
    let exponent = failures.saturating_sub(1).min(31);
    let ceiling = config
        .backoff_base
        .saturating_mul(1 << exponent)
        .min(config.backoff_max);
    let nanos = u64::try_from(ceiling.as_nanos()).unwrap_or(u64::MAX);
    let jitter = Duration::from_nanos(random() % nanos.saturating_add(1));
    match retry_after {
        Some(wait) if wait > config.max_retry_after => None,
        Some(wait) => Some(wait.max(jitter)),
        None => Some(jitter),
    }
}

/// A random number from the hasher keys of the standard library. This is
/// enough for jitter, and it needs no dependency.
fn random() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    RandomState::new().hash_one(COUNTER.fetch_add(1, Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    #[test]
    fn statuses() {
        let none = HeaderMap::new();
        for status in [408, 425, 429, 500, 502, 503, 504] {
            assert!(is_retried_status(status), "{status}");
            assert!(Failure::from_status(status, &none).kind.is_transient());
        }
        for status in [400, 401, 403, 404, 407, 410, 416, 501] {
            assert!(
                !Failure::from_status(status, &none).kind.is_transient(),
                "{status}"
            );
        }
        assert_eq!(
            Failure::from_status(404, &none).kind,
            ErrorKind::NotFound(404)
        );
        assert_eq!(Failure::from_status(403, &none).kind, ErrorKind::Auth(403));
        let mut limited = HeaderMap::new();
        limited.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));
        assert_eq!(
            Failure::from_status(403, &limited).kind,
            ErrorKind::RateLimited(403)
        );
    }

    #[test]
    fn retry_after_seconds() {
        let mut headers = HeaderMap::new();
        assert_eq!(retry_after(&headers), None);
        headers.insert(RETRY_AFTER, HeaderValue::from_static(" 7 "));
        assert_eq!(retry_after(&headers), Some(Duration::from_secs(7)));
        headers.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
        );
        assert_eq!(retry_after(&headers), None);
    }

    #[test]
    fn backoff_is_bounded() {
        let config = Config::default();
        for failures in 1..40 {
            let ceiling = config
                .backoff_base
                .saturating_mul(1 << (failures - 1).min(31))
                .min(config.backoff_max);
            for _ in 0..50 {
                let d = delay(&config, failures, None).unwrap();
                assert!(d <= ceiling, "{failures}: {d:?} > {ceiling:?}");
            }
        }
        assert_eq!(
            delay(&config, 1, Some(Duration::from_secs(5))),
            Some(Duration::from_secs(5))
        );
        assert_eq!(delay(&config, 1, Some(Duration::from_secs(61))), None);
    }

    #[test]
    fn jitter_varies() {
        let config = Config::default();
        let samples: Vec<Duration> = (0..20).map(|_| delay(&config, 5, None).unwrap()).collect();
        assert!(samples.iter().any(|d| *d != samples[0]));
    }
}
