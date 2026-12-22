//! The error type of `zan-http`.

use std::fmt;
use std::io;

use zan_errors::{Code, Diagnostic};

type Source = Box<dyn std::error::Error + Send + Sync>;

/// What went wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorKind {
    /// Offline mode is on.
    Offline,
    /// The URL is not valid.
    BadUrl,
    /// The URL is not an HTTPS URL.
    Insecure,
    /// TLS certificate verification failed.
    Tls,
    /// The proxy rejected the request.
    Proxy,
    /// zan could not connect to the host.
    Unreachable,
    /// The server sent no data for longer than the read timeout.
    Timeout,
    /// The body was slower than the minimum rate for one whole window.
    Stall,
    /// The server closed the connection before the end of the body.
    Truncated,
    /// The connection failed for a different reason.
    Transport,
    /// The server redirected too many times, or to a URL that is not HTTPS.
    Redirect,
    /// The server returned a status that zan does not retry, or the
    /// retries did not help.
    Status(u16),
    /// The server returned 404 or 410.
    NotFound(u16),
    /// The server returned 401 or 403.
    Auth(u16),
    /// The server returned 429, or 403 with a rate limit header.
    RateLimited(u16),
    /// The body is larger than the limit.
    TooLarge(u64),
    /// The file changed on the server during the download.
    Changed,
    /// The server sent a `Content-Range` that does not match the request.
    BadRange,
    /// The server answered 304: the copy that the request named with
    /// `If-None-Match` or `If-Modified-Since` is still current. This is not
    /// a failure, but the response has no body.
    NotModified,
    /// A setting is not valid.
    Setting {
        /// The name of the setting.
        name: &'static str,
        /// The value of the setting.
        value: String,
        /// What a valid value looks like.
        want: &'static str,
    },
    /// zan could not make the HTTP client.
    Setup,
}

impl ErrorKind {
    /// Whether zan tries again after this error.
    pub fn is_transient(&self) -> bool {
        match self {
            ErrorKind::Unreachable
            | ErrorKind::Timeout
            | ErrorKind::Stall
            | ErrorKind::Truncated
            | ErrorKind::Transport => true,
            ErrorKind::Status(status) | ErrorKind::RateLimited(status) => {
                crate::retry::is_retried_status(*status)
            }
            _ => false,
        }
    }
}

/// An error from a request.
#[derive(Debug)]
pub struct Error {
    kind: ErrorKind,
    url: String,
    attempts: u32,
    source: Option<Source>,
}

impl Error {
    pub(crate) fn new(kind: ErrorKind, url: String) -> Self {
        Self {
            kind,
            url,
            attempts: 0,
            source: None,
        }
    }

    pub(crate) fn with_source(mut self, source: impl Into<Source>) -> Self {
        self.source = Some(source.into());
        self
    }

    pub(crate) fn with_attempts(mut self, attempts: u32) -> Self {
        self.attempts = attempts;
        self
    }

    /// What went wrong.
    pub fn kind(&self) -> &ErrorKind {
        &self.kind
    }

    /// The URL, without credentials and without the query.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The number of requests that zan sent.
    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    /// Get the error back from an I/O error that a [`Body`](crate::Body)
    /// returned. Any other I/O error comes back unchanged.
    pub fn from_io(error: io::Error) -> Result<Self, io::Error> {
        if !error
            .get_ref()
            .is_some_and(<dyn std::error::Error + Send + Sync>::is::<Self>)
        {
            return Err(error);
        }
        let inner = error.into_inner().expect("the error has an inner error");
        Ok(*inner
            .downcast::<Self>()
            .expect("the inner error is an Error"))
    }

    pub(crate) fn into_io(self) -> io::Error {
        io::Error::other(self)
    }

    fn host(&self) -> &str {
        let rest = self.url.split_once("://").map_or(&*self.url, |(_, r)| r);
        rest.split('/').next().unwrap_or(rest)
    }

    /// The zan error code for this error.
    pub fn code(&self) -> Code {
        match self.kind {
            ErrorKind::Offline => Code::OfflineMissing,
            ErrorKind::Tls => Code::TlsVerify,
            ErrorKind::Proxy => Code::ProxyConfig,
            ErrorKind::Unreachable => Code::HostUnreachable,
            ErrorKind::Auth(_) => Code::AuthRequired,
            ErrorKind::RateLimited(_) => Code::RateLimited,
            ErrorKind::TooLarge(_) => Code::VerifyFailed,
            ErrorKind::Setting { .. } => Code::SettingInvalid,
            ErrorKind::Setup => Code::Internal,
            _ => Code::RequestFailed,
        }
    }

    /// Make a diagnostic with the code, the message, the causes and a hint.
    pub fn to_diagnostic(&self) -> Diagnostic {
        let mut diagnostic = Diagnostic::new(self.code(), self.to_string());
        if self.attempts > 1 {
            diagnostic = diagnostic.detail(format!("zan sent {} requests", self.attempts));
        }
        if let Some(source) = &self.source {
            diagnostic = diagnostic.cause_chain(source.as_ref());
        }
        let hint = match self.kind {
            ErrorKind::Offline => "Run the same command once without --offline",
            ErrorKind::Tls if cfg!(target_os = "linux") => {
                "Set ZAN_NATIVE_TLS=1 to use the system certificate store. Behind a proxy with its own certificate, give the certificate file with --cert, ZAN_CA_BUNDLE or SSL_CERT_FILE"
            }
            ErrorKind::Tls => {
                "Behind a proxy with its own certificate, give the certificate file with --cert, ZAN_CA_BUNDLE or SSL_CERT_FILE"
            }
            ErrorKind::Proxy => "Check HTTPS_PROXY, HTTP_PROXY, ALL_PROXY and NO_PROXY",
            ErrorKind::Unreachable => "Check the network connection and the proxy settings",
            ErrorKind::RateLimited(_) => "Wait a few minutes and run the command again",
            ErrorKind::Auth(_) | ErrorKind::NotFound(_) => "Check the URL and the credentials",
            ErrorKind::Setting { .. } | ErrorKind::BadUrl | ErrorKind::Insecure => {
                return diagnostic;
            }
            _ => "Run the command again. If the error stays, report it",
        };
        diagnostic.hint(hint)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let url = &self.url;
        match &self.kind {
            ErrorKind::Offline => write!(f, "offline mode is on, so zan cannot download {url}"),
            ErrorKind::BadUrl => write!(f, "`{url}` is not a valid URL"),
            ErrorKind::Insecure => write!(f, "zan uses only HTTPS, and {url} is not an HTTPS URL"),
            ErrorKind::Tls => write!(f, "could not verify the TLS certificate of {}", self.host()),
            ErrorKind::Proxy => write!(f, "the proxy rejected the request for {url}"),
            ErrorKind::Unreachable => write!(f, "could not connect to {}", self.host()),
            ErrorKind::Timeout => write!(f, "the server stopped sending data for {url}"),
            ErrorKind::Stall => write!(f, "the download of {url} is too slow and stalled"),
            ErrorKind::Truncated => write!(
                f,
                "the server closed the connection before the end of {url}"
            ),
            ErrorKind::Transport => write!(f, "the connection failed during the request for {url}"),
            ErrorKind::Redirect => write!(
                f,
                "{url} redirects too many times or to a URL that is not HTTPS"
            ),
            ErrorKind::Status(status) => write!(f, "{url} returned HTTP {status}"),
            ErrorKind::NotFound(status) => write!(f, "{url} does not exist (HTTP {status})"),
            ErrorKind::Auth(status) => write!(f, "{url} needs authentication (HTTP {status})"),
            ErrorKind::RateLimited(status) => write!(
                f,
                "{} rate limited the request (HTTP {status})",
                self.host()
            ),
            ErrorKind::TooLarge(limit) => {
                write!(f, "{url} is larger than the expected {limit} bytes")
            }
            ErrorKind::Changed => write!(
                f,
                "the file at {url} changed on the server during the download"
            ),
            ErrorKind::BadRange => write!(f, "the server sent a wrong range for {url}"),
            ErrorKind::NotModified => write!(f, "{url} did not change (HTTP 304)"),
            ErrorKind::Setting { name, value, want } => {
                write!(f, "the value `{value}` of {name} is not valid; use {want}")
            }
            ErrorKind::Setup => f.write_str("could not make the HTTP client"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_deref()
            .map(|e| e as &(dyn std::error::Error + 'static))
    }
}

/// Find an error of type `T` in a chain. This also looks inside I/O errors,
/// because `io::Error::source` skips the error that it holds.
pub(crate) fn find<'a, T: std::error::Error + 'static>(
    error: &'a (dyn std::error::Error + 'static),
) -> Option<&'a T> {
    let mut next = Some(error);
    while let Some(e) = next {
        if let Some(found) = e.downcast_ref::<T>() {
            return Some(found);
        }
        if let Some(inner) = e.downcast_ref::<io::Error>().and_then(io::Error::get_ref) {
            next = Some(inner as &(dyn std::error::Error + 'static));
            continue;
        }
        next = e.source();
    }
    None
}

/// Remove the credentials and the query from a URL, so that it is safe to
/// show.
pub(crate) fn redact(url: &reqwest::Url) -> String {
    let mut url = url.clone();
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

/// The URL without its user name, password, query and fragment, so that it
/// is safe to show in an error or a log. A text that is not a valid URL
/// loses the same parts.
///
/// ```
/// use zan_http::redact_url;
/// assert_eq!(
///     redact_url("http://user:token@mirror.example/a?sig=s"),
///     "http://mirror.example/a"
/// );
/// assert_eq!(redact_url("http://user:token@bad host/a#f"), "http://bad host/a");
/// ```
pub fn redact_url(url: &str) -> String {
    if let Ok(parsed) = reqwest::Url::parse(url) {
        return redact(&parsed);
    }
    let url = &url[..url.find(['?', '#']).unwrap_or(url.len())];
    let Some(at) = url.find("://") else {
        return url.to_owned();
    };
    let rest = &url[at + 3..];
    let end = rest.find('/').unwrap_or(rest.len());
    match rest[..end].rfind('@') {
        Some(user) => format!("{}{}", &url[..at + 3], &rest[user + 1..]),
        None => url.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_removes_secrets() {
        let url =
            reqwest::Url::parse("https://user:pw@example.com/a/b?X-Amz-Signature=s#f").unwrap();
        assert_eq!(redact(&url), "https://example.com/a/b");
    }

    #[test]
    fn io_round_trip() {
        let e = Error::new(ErrorKind::Stall, "https://example.com/x".into()).with_attempts(3);
        let back = Error::from_io(e.into_io()).unwrap();
        assert_eq!(back.kind(), &ErrorKind::Stall);
        assert_eq!(back.attempts(), 3);
        let other = io::Error::other("other");
        assert!(Error::from_io(other).is_err());
    }

    #[test]
    fn find_looks_inside_io() {
        #[derive(Debug)]
        struct Inner;
        impl fmt::Display for Inner {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("inner")
            }
        }
        impl std::error::Error for Inner {}
        let io = io::Error::other(Inner);
        assert!(find::<Inner>(&io).is_some());
        assert!(find::<fmt::Error>(&io).is_none());
    }

    #[test]
    fn codes_and_messages() {
        let url = "https://cache.example.org/f".to_owned();
        let cases = [
            (ErrorKind::Offline, Code::OfflineMissing),
            (ErrorKind::Tls, Code::TlsVerify),
            (ErrorKind::Unreachable, Code::HostUnreachable),
            (ErrorKind::Auth(401), Code::AuthRequired),
            (ErrorKind::RateLimited(429), Code::RateLimited),
            (ErrorKind::TooLarge(10), Code::VerifyFailed),
            (ErrorKind::NotFound(404), Code::RequestFailed),
            (ErrorKind::Stall, Code::RequestFailed),
        ];
        for (kind, code) in cases {
            let e = Error::new(kind, url.clone());
            assert_eq!(e.code(), code);
            let d = e.to_diagnostic();
            assert_eq!(d.code(), code);
            assert_ne!(d.message(), "");
        }
        let e = Error::new(ErrorKind::Unreachable, url);
        assert_eq!(e.to_string(), "could not connect to cache.example.org");
    }
}
