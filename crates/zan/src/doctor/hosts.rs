//! `zan doctor --network`: can zan reach the hosts that it downloads from?
//!
//! zan sends one GET to the root of each host, with the proxy variables and
//! the certificates of the other commands, and reads only the response
//! headers. Any HTTP status counts as an answer, because DNS, the
//! connection, the proxy and TLS all worked. Each request has a short time
//! limit and no retries, and the requests run in parallel.
//!
//! zan checks the hosts that the other commands ask with the same settings.
//! A mirror of `--mirror` or `ZAN_MIRROR` stands in for its upstream host,
//! so zan does not ask that upstream host. zan does not check an ssh or a
//! file mirror, and the line says that.

use std::error::Error;
use std::path::Path;
use std::time::{Duration, Instant};

use zan_http::{Client, Config, ErrorKind, Mirrors};

use super::{Check, Doctor};

/// The time to wait for the response headers of a host. It includes the DNS
/// lookup, the connection and TLS, with the work of zan for them. On a
/// computer that has no free CPU, that work can take some seconds.
const LIMIT: Duration = Duration::from_secs(10);

/// A host that zan downloads from, or a mirror that zan does not check.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Host {
    /// What zan gets from the host, for example `toolchains` or `mirror of
    /// releases.lean-lang.org/lean4 for toolchains`.
    what: Vec<String>,
    /// The root URL of an HTTP host, for example `https://github.com/`. For
    /// a mirror that zan does not check, the URL of the mirror.
    url: String,
    /// The host is an HTTP host. zan does not check an ssh or a file mirror.
    http: bool,
}

/// The settings of the HTTP client for a quick check: the settings of the
/// other commands, with a short time limit and one attempt.
pub(super) fn quick(mut config: Config) -> Config {
    config.connect_timeout = LIMIT;
    config.read_timeout = LIMIT;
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
    let (http, other): (Vec<Host>, Vec<Host>) = hosts(d.home.as_deref(), &config.mirrors)
        .into_iter()
        .partition(|h| h.http);
    for check in probe_all(quick(config), &http) {
        d.push(check);
    }
    for host in other {
        d.push(Check::warn(
            "network",
            "host",
            format!(
                "{} is not checked ({}): zan checks only HTTP mirrors",
                host.url,
                host.what.join("; ")
            ),
        ));
    }
}

/// The hosts of the toolchains, the nightlies, Reservoir and the Mathlib
/// cache. The variables of Lake and Mathlib change the last two. A mirror
/// stands in for its upstream host, and each other mirror is in the list
/// too.
///
/// The release list of `release.lean-lang.org` is not in the list, because
/// no command of zan asks it now: the toolchains come from the catalogue in
/// zan. The releases of zan have their own check.
fn hosts(home: Option<&Path>, mirrors: &Mirrors) -> Vec<Host> {
    let lookup = |name: &str| std::env::var(name).ok();
    let reservoir = zan_cache_lake::config::LakeEnv::from_lookup(lookup, home).reservoir_api;
    let mathlib = zan_cache_mathlib::location::Settings::from_lookup(lookup).map_or_else(
        |_| zan_cache_mathlib::location::DEFAULT_BASE_URL.to_owned(),
        |(settings, _)| settings.get_url.unwrap_or(settings.base_url),
    );
    let upstream = [
        ("toolchains", zan_catalogue::LEAN4_TEMPLATE),
        ("nightlies", zan_catalogue::LEAN4_NIGHTLY_TEMPLATE),
        ("Reservoir", reservoir.as_str()),
        ("Mathlib cache", mathlib.as_str()),
    ];
    list(&upstream, mirrors)
}

/// Each host one time, for the URLs that zan asks for `upstream`, and for
/// the mirrors. A host that serves more than one URL of `upstream` names
/// all of them.
fn list(upstream: &[(&str, &str)], mirrors: &Mirrors) -> Vec<Host> {
    let mut hosts: Vec<Host> = Vec::new();
    for (what, url) in upstream {
        match mirrors.find(url) {
            Some(found) => {
                let base = mirrors
                    .iter()
                    .find(|(prefix, _)| *prefix == found.upstream)
                    .map_or(found.url.as_str(), |(_, base)| base);
                let what = format!("mirror of {} for {what}", plain(&found.upstream));
                add(&mut hosts, base, what, true);
            }
            None => add(&mut hosts, url, (*what).to_owned(), true),
        }
    }
    for (prefix, base) in mirrors.iter() {
        add(
            &mut hosts,
            base,
            format!("mirror of {}", plain(prefix)),
            false,
        );
    }
    hosts
}

/// Add the host of `url` to `hosts`. If the host is in the list already,
/// add `what` to it only with `merge`.
fn add(hosts: &mut Vec<Host>, url: &str, what: String, merge: bool) {
    let (url, http) = match origin(url) {
        Some(root) if root.starts_with("https://") || root.starts_with("http://") => (root, true),
        _ => (zan_http::redact_url(url), false),
    };
    match hosts.iter_mut().find(|h| h.url == url) {
        Some(host) if merge && !host.what.contains(&what) => host.what.push(what),
        Some(_) => {}
        None => hosts.push(Host {
            what: vec![what],
            url,
            http,
        }),
    }
}

/// An upstream prefix without its scheme, for example
/// `releases.lean-lang.org/lean4`.
fn plain(prefix: &str) -> &str {
    prefix.split_once("://").map_or(prefix, |(_, rest)| rest)
}

/// The root URL of `url`: `https://host[:port]/`.
fn origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let host = rest.split(['/', '?', '#']).next()?;
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    (!host.is_empty()).then(|| format!("{scheme}://{host}/"))
}

/// Check all hosts at the same time. The checks keep the order of `hosts`.
///
/// All hosts use one client, which zan makes before the first request. So
/// the time that a line shows does not include the start of the client.
fn probe_all(config: Config, hosts: &[Host]) -> Vec<Check> {
    let client = match Client::new(config) {
        Ok(client) => client,
        Err(e) => {
            return vec![
                Check::fail("network", "host", format!("cannot check the hosts: {e}"))
                    .fix("check the settings --cert, ZAN_CA_BUNDLE and SSL_CERT_FILE")
                    .code(e.code()),
            ];
        }
    };
    let client = &client;
    std::thread::scope(|scope| {
        let threads: Vec<_> = hosts
            .iter()
            .map(|host| scope.spawn(move || probe(client, host)))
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
fn probe(client: &Client, host: &Host) -> Check {
    let name = host
        .url
        .split_once("://")
        .map_or(host.url.as_str(), |(_, rest)| rest.trim_end_matches('/'));
    let start = Instant::now();
    let result = client.get(&host.url).send().map(drop);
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
            format!("{name} answers ({}, {ms} ms)", host.what.join("; ")),
        );
    };
    // The host can be slow, but this computer or the network can be too, so
    // the message does not say that the server stopped.
    let message = if matches!(e.kind(), ErrorKind::Timeout) {
        let limit = client.config().read_timeout.as_secs();
        format!("{name} gave no answer in {limit} seconds")
    } else if matches!(e.kind(), ErrorKind::Unreachable) {
        // The first cause says if the DNS lookup or the connection failed.
        format!("{e}: {}", first_cause(&e))
    } else {
        e.to_string()
    };
    let fix = match e.kind() {
        ErrorKind::Tls => {
            "if a proxy changes the certificates, give its certificate with --cert, ZAN_CA_BUNDLE or SSL_CERT_FILE; also check the clock"
        }
        ErrorKind::Proxy => "check HTTPS_PROXY, HTTP_PROXY, ALL_PROXY and NO_PROXY",
        _ => {
            "check the network connection, the firewall and the proxy variables; if this computer is very busy, run the command again later"
        }
    };
    Check::fail(
        "network",
        "host",
        format!("{message} ({})", host.what.join("; ")),
    )
    .fix(fix)
    .code(e.code())
}

/// The last error in the chain of `error`, which is the cause of the others.
fn first_cause(error: &dyn Error) -> &dyn Error {
    let mut cause = error;
    while let Some(next) = cause.source() {
        cause = next;
    }
    cause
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
            ("https://up.example/c", "https://m.example/z"),
            ("https://git.example", "https://g.example/y"),
            ("https://ssh.example", "ssh://git@s.example/r"),
            ("https://disk.example", "file:///srv/git"),
        ] {
            mirrors.add(upstream, url).unwrap();
        }
        let upstream = [
            ("A", "https://up.example/a/{tag}/f"),
            ("B", "https://up.example/b"),
            ("C", "https://up.example/c/f"),
            ("D", "https://disk.example/d"),
        ];
        let hosts: Vec<(String, String, bool)> = list(&upstream, &mirrors)
            .into_iter()
            .map(|h| (h.what.join("; "), h.url, h.http))
            .collect();
        let host = |what: &str, url: &str, http| (what.to_owned(), url.to_owned(), http);
        assert_eq!(
            hosts,
            [
                host(
                    "mirror of up.example/a for A; mirror of up.example/c for C",
                    "https://m.example/",
                    true
                ),
                host("B", "https://up.example/", true),
                host("mirror of disk.example for D", "file:///srv/git", false),
                host("mirror of git.example", "https://g.example/", true),
                host("mirror of ssh.example", "ssh://s.example/r", false),
            ]
        );
    }

    #[test]
    fn the_release_list_is_not_a_host() {
        let hosts = hosts(None, &Mirrors::default());
        assert!(
            hosts
                .iter()
                .all(|h| !h.url.contains("release.lean-lang.org")),
            "{hosts:?}"
        );
        assert_eq!(hosts[0].url, "https://releases.lean-lang.org/");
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
            what: vec!["toolchains".to_owned()],
            url,
            http: true,
        };
        let checks = probe_all(local(), &[host]);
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
            &Client::new(local()).unwrap(),
            &Host {
                what: vec!["toolchains".to_owned()],
                url,
                http: true,
            },
        );
        assert_eq!(check.status, Status::Fail, "{check:?}");
        assert!(check.code.is_some_and(|c| c != Code::Internal), "{check:?}");
        assert!(check.detail.ends_with("(toolchains)"), "{check:?}");
        // The line gives the cause: "Connection refused (os error 111)".
        assert!(check.detail.contains("refused"), "{check:?}");
        assert!(check.fix.unwrap().contains("network connection"));
    }

    // The system accepts the connection, and no program answers.
    #[test]
    fn a_host_that_does_not_answer_is_a_problem() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let config = Config {
            read_timeout: Duration::from_secs(1),
            ..local()
        };
        let check = probe(
            &Client::new(config).unwrap(),
            &Host {
                what: vec!["toolchains".to_owned()],
                url: format!("http://{address}/"),
                http: true,
            },
        );
        assert_eq!(check.status, Status::Fail, "{check:?}");
        assert_eq!(
            check.detail,
            format!("{address} gave no answer in 1 seconds (toolchains)")
        );
        assert!(check.fix.unwrap().contains("very busy"));
    }
}
