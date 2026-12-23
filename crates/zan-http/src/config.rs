//! The settings of the HTTP client.

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use crate::error::{Error, ErrorKind};
use crate::mirror::Mirrors;

/// The settings of a [`Client`](crate::Client).
///
/// [`Config::default`] gives the values of the specification. Tests use
/// shorter times.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Refuse all requests. Each request fails with `Z0101`.
    pub offline: bool,
    /// The `User-Agent` header. The default is `zan/<version>`.
    pub user_agent: String,
    /// The time to open a connection, including TLS.
    pub connect_timeout: Duration,
    /// The longest time between two reads. `ZAN_HTTP_TIMEOUT` sets it in
    /// seconds.
    pub read_timeout: Duration,
    /// The length of the window for the stall check.
    pub stall_window: Duration,
    /// The minimum rate in bytes per second. A body that is slower than this
    /// for one whole window has stalled.
    pub stall_rate: u64,
    /// The number of attempts before zan stops. An attempt that receives
    /// data resets the count.
    pub attempts: u32,
    /// The base of the backoff. The delay before retry `n` is a random time
    /// between zero and `backoff_base * 2^n`.
    pub backoff_base: Duration,
    /// The longest backoff delay.
    pub backoff_max: Duration,
    /// The longest `Retry-After` that zan waits for. A server that asks for
    /// a longer wait gives an error immediately.
    pub max_retry_after: Duration,
    /// The maximum number of open requests to one host.
    pub per_host: usize,
    /// The maximum number of open requests in the process.
    pub global: usize,
    /// Use the certificate store of the operating system on Linux too.
    /// macOS and Windows always use it. The zan command sets it from
    /// `--native-tls` and `ZAN_NATIVE_TLS`.
    pub native_tls: bool,
    /// A PEM file with more root certificates. `SSL_CERT_FILE` sets it, and
    /// `--cert` and `ZAN_CA_BUNDLE` of the zan command replace it.
    pub cert_file: Option<PathBuf>,
    /// Allow `http://` URLs to any host, and redirects to them. Only tests
    /// set this. Without it, zan takes `http://` only for this computer
    /// (see [`is_loopback`](crate::is_loopback)), and never in a redirect.
    pub allow_http: bool,
    /// The servers that zan asks in place of upstream servers. The zan
    /// command sets it from `--mirror` and `ZAN_MIRROR`.
    pub mirrors: Mirrors,
    /// The shortest time between two progress reports.
    pub progress_interval: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            offline: false,
            user_agent: concat!("zan/", env!("CARGO_PKG_VERSION")).to_owned(),
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(30),
            stall_window: Duration::from_secs(15),
            stall_rate: 1024,
            attempts: 5,
            backoff_base: Duration::from_millis(250),
            backoff_max: Duration::from_secs(30),
            max_retry_after: Duration::from_secs(60),
            per_host: 64,
            global: 256,
            native_tls: false,
            cert_file: None,
            allow_http: false,
            mirrors: Mirrors::default(),
            progress_interval: Duration::from_millis(100),
        }
    }
}

impl Config {
    /// Make a configuration from the default values and the environment.
    ///
    /// `lookup` gives the value of an environment variable, for example
    /// `std::env::var_os`. This function reads `ZAN_HTTP_TIMEOUT` and
    /// `SSL_CERT_FILE`. An empty value is the same as no value. The command
    /// line parses `ZAN_NATIVE_TLS`, so that all flags of zan accept the same
    /// values.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<OsString>) -> Result<Self, Error> {
        let get = |name: &str| lookup(name).filter(|v| !v.is_empty());
        let mut config = Self::default();
        if let Some(value) = get("ZAN_HTTP_TIMEOUT") {
            let seconds = value
                .to_str()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|&n| n > 0)
                .ok_or_else(|| setting("ZAN_HTTP_TIMEOUT", &value, "a number of seconds"))?;
            config.read_timeout = Duration::from_secs(seconds);
        }
        if let Some(value) = get("SSL_CERT_FILE") {
            config.cert_file = Some(PathBuf::from(value));
        }
        Ok(config)
    }
}

fn setting(name: &'static str, value: &OsString, want: &'static str) -> Error {
    Error::new(
        ErrorKind::Setting {
            name,
            value: value.to_string_lossy().into_owned(),
            want,
        },
        String::new(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    fn defaults() {
        let config = Config::from_lookup(lookup(&[])).unwrap();
        assert_eq!(config, Config::default());
        assert!(config.user_agent.starts_with("zan/"));
        assert_eq!(config.attempts, 5);
    }

    #[test]
    fn environment() {
        let config = Config::from_lookup(lookup(&[
            ("ZAN_HTTP_TIMEOUT", "5"),
            ("ZAN_NATIVE_TLS", "1"),
            ("SSL_CERT_FILE", "/etc/ca.pem"),
        ]))
        .unwrap();
        assert_eq!(config.read_timeout, Duration::from_secs(5));
        // The command line sets it, not this function.
        assert!(!config.native_tls);
        assert_eq!(config.cert_file, Some(PathBuf::from("/etc/ca.pem")));
        let config = Config::from_lookup(lookup(&[("ZAN_HTTP_TIMEOUT", "")])).unwrap();
        assert_eq!(config.read_timeout, Duration::from_secs(30));
    }

    #[test]
    fn bad_values() {
        for (name, value) in [("ZAN_HTTP_TIMEOUT", "abc"), ("ZAN_HTTP_TIMEOUT", "0")] {
            let e = Config::from_lookup(lookup(&[(name, value)])).unwrap_err();
            assert_eq!(e.code(), zan_errors::Code::SettingInvalid);
            assert!(e.to_string().contains(name), "{e}");
        }
    }
}
