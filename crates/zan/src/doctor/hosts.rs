//! `zan doctor --network`: can zan reach the hosts that it downloads from?
//!
//! zan sends one GET to the root of each host, with the proxy variables and
//! the certificates of the other commands, and reads only the response
//! headers. Any HTTP status counts as an answer, because DNS, the
//! connection, the proxy and TLS all worked. Each request has short
//! timeouts and no retries, and the requests run in parallel.

use std::time::{Duration, Instant};

use zan_http::{Client, Config, ErrorKind, Mirrors};

use super::{Check, Doctor};

/// The time to open a connection, including TLS.
const CONNECT: Duration = Duration::from_secs(3);

/// The time to wait for the response headers.
const READ: Duration = Duration::from_secs(4);

/// A host that zan downloads from.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Host {
    /// What zan gets from the host, for example `toolchains`.
    what: String,
    /// The root URL of the host, for example `https://github.com/`.
    url: String,
}

/// The settings of the HTTP client for a quick check: the settings of the
/// other commands, with short timeouts and one attempt.
pub(super) fn quick(mut config: Config) -> Config {
    config.connect_timeout = CONNECT;
    config.read_timeout = READ;
    config.attempts = 1;
    config
}

/// Check each host. This does nothing without `--network`, and with
/// `--offline` the release check says why there are no network checks.
pub(super) fn reach(d: &mut Doctor<'_>) {
    if !d.args.network || d.global.offline {
        return;
    }
    // The network settings check reports a bad setting.
    let Ok(config) = crate::net::config(d.global) else {
        return;
    };
    let hosts = hosts(d, &config.mirrors);
    for check in probe_all(&quick(config), &hosts) {
        d.push(check);
    }
}

/// The hosts of the toolchains, the release list, the nightlies, Reservoir
/// and the Mathlib cache. The variables of Lake and Mathlib change the last
/// two. A mirror stands in for its upstream host, and each other mirror is
/// in the list too. zan does not check a mirror for ssh or on the disk.
fn hosts(d: &Doctor<'_>, mirrors: &Mirrors) -> Vec<Host> {
    let lookup = |name: &str| std::env::var(name).ok();
    let reservoir =
        zan_cache_lake::config::LakeEnv::from_lookup(lookup, d.home.as_deref()).reservoir_api;
    let mathlib = zan_cache_mathlib::location::Settings::from_lookup(lookup).map_or_else(
        |_| zan_cache_mathlib::location::DEFAULT_BASE_URL.to_owned(),
        |(settings, _)| settings.get_url.unwrap_or(settings.base_url),
    );
    let upstream = [
        ("toolchains", zan_catalogue::LEAN4_TEMPLATE),
        ("release list", zan_catalogue::upstream::INDEX_URL),
        ("nightlies", zan_catalogue::LEAN4_NIGHTLY_TEMPLATE),
        ("Reservoir", reservoir.as_str()),
        ("Mathlib cache", mathlib.as_str()),
    ];
    list(&upstream, mirrors)
}

/// Each host one time, for the URLs that zan asks for `upstream`, and for
/// the mirrors.
fn list(upstream: &[(&str, &str)], mirrors: &Mirrors) -> Vec<Host> {
    let asked = upstream
        .iter()
        .map(|(what, url)| match mirrors.find(url) {
            Some(found) => (format!("mirror for {what}"), found.url),
            None => ((*what).to_owned(), (*url).to_owned()),
        })
        .chain(
            mirrors
                .iter()
                .map(|(upstream, url)| (format!("mirror of {upstream}"), url.to_owned())),
        );
    let mut hosts: Vec<Host> = Vec::new();
    for (what, url) in asked {
        let Some(url) = origin(&url) else {
            continue;
        };
        if url.starts_with("http") && !hosts.iter().any(|h| h.url == url) {
            hosts.push(Host { what, url });
        }
    }
    hosts
}

/// The root URL of `url`: `https://host[:port]/`.
fn origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let host = rest.split(['/', '?', '#']).next()?;
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    (!host.is_empty()).then(|| format!("{scheme}://{host}/"))
}

/// Check all hosts at the same time. The checks keep the order of `hosts`.
fn probe_all(config: &Config, hosts: &[Host]) -> Vec<Check> {
    std::thread::scope(|scope| {
        let threads: Vec<_> = hosts
            .iter()
            .map(|host| scope.spawn(move || probe(config, host)))
            .collect();
        threads
            .into_iter()
            .zip(hosts)
            .map(|(thread, host)| {
                thread.join().unwrap_or_else(|_| {
                    Check::fail(
                        "network",
                        "host",
                        format!("the check of {} stopped", host.url),
                    )
                })
            })
            .collect()
    })
}

/// Send one GET to `host` and read the response headers.
fn probe(config: &Config, host: &Host) -> Check {
    let name = host
        .url
        .split_once("://")
        .map_or(host.url.as_str(), |(_, rest)| rest.trim_end_matches('/'));
    let start = Instant::now();
    let result =
        Client::new(config.clone()).and_then(|client| client.get(&host.url).send().map(drop));
    let ms = start.elapsed().as_millis();
    let error = match result {
        Ok(()) => None,
        Err(e) => match e.kind() {
            // The server answered, so the connection and TLS work.
            ErrorKind::Status(_)
            | ErrorKind::NotFound(_)
            | ErrorKind::Auth(_)
            | ErrorKind::RateLimited(_)
            | ErrorKind::Redirect
            | ErrorKind::RedirectToUpstream { .. } => None,
            _ => Some(e),
        },
    };
    let Some(e) = error else {
        return Check::ok(
            "network",
            "host",
            format!("{name} answers ({}, {ms} ms)", host.what),
        );
    };
    let fix = match e.kind() {
        ErrorKind::Tls => {
            "if a proxy changes the certificates, give its certificate with --cert, ZAN_CA_BUNDLE or SSL_CERT_FILE; also check the clock"
        }
        ErrorKind::Proxy => "check HTTPS_PROXY, HTTP_PROXY, ALL_PROXY and NO_PROXY",
        _ => "check the network connection, the firewall and the proxy variables",
    };
    Check::fail("network", "host", format!("{e} ({})", host.what))
        .fix(fix)
        .code(e.code())
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    use zan_errors::Code;

    use super::super::Status;
    use super::*;

    #[test]
    fn origins() {
        assert_eq!(
            origin(zan_catalogue::LEAN4_TEMPLATE).as_deref(),
            Some("https://releases.lean-lang.org/")
        );
        assert_eq!(
            origin("https://user:pw@cache.example.org:8443/a?b#c").as_deref(),
            Some("https://cache.example.org:8443/")
        );
        assert_eq!(origin("cache.example.org"), None);
    }

    #[test]
    fn a_mirror_stands_in_for_its_host() {
        let mut mirrors = Mirrors::default();
        for (upstream, url) in [
            ("https://up.example/a", "https://me:pw@m.example/x"),
            ("https://git.example", "https://g.example/y"),
            ("https://ssh.example", "ssh://git@g.example"),
            ("https://disk.example", "file:///srv/git"),
        ] {
            mirrors.add(upstream, url).unwrap();
        }
        let upstream = [
            ("A", "https://up.example/a/{tag}/f"),
            ("B", "https://up.example/b"),
        ];
        let hosts: Vec<(String, String)> = list(&upstream, &mirrors)
            .into_iter()
            .map(|h| (h.what, h.url))
            .collect();
        let pair = |what: &str, url: &str| (what.to_owned(), url.to_owned());
        assert_eq!(
            hosts,
            [
                pair("mirror for A", "https://m.example/"),
                pair("B", "https://up.example/"),
                pair("mirror of https://git.example", "https://g.example/"),
            ]
        );
    }

    fn local() -> Config {
        Config {
            allow_http: true,
            ..quick(Config::default())
        }
    }

    #[test]
    fn a_host_that_answers_is_reachable() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 1024];
            let _ = stream.read(&mut request).unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
        });
        let host = Host {
            what: "toolchains".to_owned(),
            url,
        };
        let checks = probe_all(&local(), &[host]);
        server.join().unwrap();
        assert_eq!(checks[0].status, Status::Ok, "{checks:?}");
        assert!(
            checks[0].detail.contains("answers (toolchains, "),
            "{checks:?}"
        );
    }

    #[test]
    fn a_closed_port_is_a_problem() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        drop(listener);
        let check = probe(
            &local(),
            &Host {
                what: "toolchains".to_owned(),
                url,
            },
        );
        assert_eq!(check.status, Status::Fail, "{check:?}");
        assert!(check.code.is_some_and(|c| c != Code::Internal), "{check:?}");
        assert!(check.detail.ends_with("(toolchains)"), "{check:?}");
        assert!(check.fix.unwrap().contains("network connection"));
    }
}
