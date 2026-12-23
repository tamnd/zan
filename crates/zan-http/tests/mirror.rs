//! The client with mirrors: only the mirror gets requests.

mod common;

use std::time::Duration;

use common::server::{Reply, Server, noise};
use zan_errors::Code;
use zan_http::header::{ACCEPT, AUTHORIZATION, COOKIE, HeaderValue};
use zan_http::{Client, Config, ErrorKind, Mirrors};

/// The upstream server of the tests. The name does not exist, so a request
/// to it fails.
const UPSTREAM: &str = "https://upstream.invalid/files";

fn client(pairs: &[(&str, &str)]) -> Client {
    let mut mirrors = Mirrors::default();
    for (upstream, url) in pairs {
        mirrors.add(upstream, url).unwrap();
    }
    Client::new(Config {
        mirrors,
        backoff_base: Duration::from_millis(1),
        backoff_max: Duration::from_millis(5),
        ..Config::default()
    })
    .unwrap()
}

#[test]
fn only_the_mirror_gets_requests() {
    let server = Server::start(|_, _| Reply::ok(b"from the mirror"));
    let client = client(&[(UPSTREAM, &server.url("/m/"))]);
    let body = client.get(&format!("{UPSTREAM}/a/f")).send().unwrap();
    assert_eq!(body.url(), server.url("/m/a/f"));
    drop(body);
    let answer = client
        .post(&format!("{UPSTREAM}/list?rev=1"), "[]")
        .bytes()
        .unwrap();
    assert_eq!(answer, b"from the mirror");
    let requests = server.requests();
    let paths: Vec<&str> = requests.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, ["/m/a/f", "/m/list?rev=1"]);
    assert_eq!(requests[1].body, b"[]");
}

#[test]
fn a_mirror_gets_no_credentials_of_the_upstream_server() {
    let server = Server::start(|_, _| Reply::ok(b"x"));
    let mirror = server.url("/m");
    let secret = || HeaderValue::from_static("Bearer secret");
    let url = "https://user:secret@upstream.invalid/files/f?X-Amz-Signature=secret&rev=1";
    let without = client(&[(UPSTREAM, &mirror)]);
    let own = client(&[(UPSTREAM, &mirror.replace("http://", "http://me:pw@"))]);
    for client in [&without, &own] {
        client
            .get(url)
            .header(AUTHORIZATION, secret())
            .header(COOKIE, secret())
            .header(ACCEPT, HeaderValue::from_static("text/plain"))
            .bytes()
            .unwrap();
    }
    let requests = server.requests();
    for request in &requests {
        assert_eq!(request.path, "/m/f?rev=1");
        assert!(!format!("{request:?}").contains("secret"), "{request:?}");
        assert_eq!(request.header("accept"), Some("text/plain"));
    }
    assert_eq!(requests[0].header("authorization"), None);
    // The user name and the password of the mirror itself: `me:pw`.
    assert_eq!(requests[1].header("authorization"), Some("Basic bWU6cHc="));
}

#[test]
fn a_miss_names_the_mirror_and_does_not_ask_upstream() {
    let server = Server::start(|_, _| Reply::status(404));
    let client = client(&[(UPSTREAM, &server.url("/m"))]);
    let e = client.get(&format!("{UPSTREAM}/f")).bytes().unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::NotFound(404));
    assert_eq!(e.code(), Code::RequestFailed);
    assert_eq!(e.mirror_of(), Some(UPSTREAM));
    assert_eq!(
        e.to_string(),
        format!(
            "{} does not exist (HTTP 404); zan uses a mirror of {UPSTREAM}",
            server.url("/m/f")
        )
    );
    assert_eq!(
        e.to_diagnostic().hints(),
        ["Add the file to the mirror, or remove the mirror from --mirror and ZAN_MIRROR"]
    );
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn a_redirect_to_an_upstream_server_is_refused() {
    let upstream = Server::start(|_, _| Reply::ok(b"upstream"));
    let target = upstream.url("/files/f");
    let mirror = Server::start(move |_, request| {
        if request.path == "/m/f" {
            Reply::redirect(&target)
        } else {
            Reply::ok(b"x")
        }
    });
    let mut mirrors = Mirrors::default();
    mirrors
        .add(&upstream.url("/files"), &mirror.url("/m"))
        .unwrap();
    let client = Client::new(Config {
        mirrors,
        allow_http: true,
        ..Config::default()
    })
    .unwrap();
    let e = client.get(&upstream.url("/files/f")).bytes().unwrap_err();
    assert_eq!(
        e.kind(),
        &ErrorKind::RedirectToUpstream {
            to: upstream.url("/files/f"),
            upstream: upstream.url("/files"),
        }
    );
    assert_eq!(
        e.to_diagnostic().hints(),
        ["Let the mirror send the file itself"]
    );
    assert_eq!(upstream.connections(), 0);
    // The other files of the upstream server have no mirror.
    assert_eq!(
        client.get(&upstream.url("/f")).bytes().unwrap(),
        b"upstream"
    );
}

/// As `releases.lean-lang.org` redirects to `github.com`, when only
/// `github.com` has a mirror.
#[test]
fn a_redirect_from_a_server_with_no_mirror_to_a_server_that_has_one() {
    let mirrored = Server::start(|_, _| Reply::ok(b"upstream"));
    let mirror = Server::start(|_, _| Reply::ok(b"mirror"));
    let target = format!("{}?sig=secret", mirrored.url("/files/f"));
    let first = Server::start(move |_, _| Reply::redirect(&target));
    let mut mirrors = Mirrors::default();
    mirrors
        .add(&mirrored.url("/files"), &mirror.url("/m"))
        .unwrap();
    let client = Client::new(Config {
        mirrors,
        allow_http: true,
        ..Config::default()
    })
    .unwrap();
    let e = client.get(&first.url("/a/f")).bytes().unwrap_err();
    assert_eq!(e.code(), Code::RequestFailed);
    assert_eq!(e.mirror_of(), None);
    assert_eq!(
        e.to_string(),
        format!(
            "{} redirects to {}, but zan asks only the mirror of {}",
            first.url("/a/f"),
            mirrored.url("/files/f"),
            mirrored.url("/files")
        )
    );
    let diagnostic = e.to_diagnostic();
    assert_eq!(
        diagnostic.hints(),
        [format!(
            "Add a mirror of {} to --mirror or ZAN_MIRROR too. For toolchains, add `toolchains=URL`",
            first.url("")
        )]
    );
    assert!(!format!("{e:?} {diagnostic:?}").contains("secret"));
    assert_eq!(first.requests().len(), 1);
    assert_eq!(mirrored.connections(), 0);
    assert_eq!(mirror.connections(), 0);
}

#[test]
fn a_download_continues_on_the_mirror() {
    let data = noise(200_000, 7);
    let sent = data.clone();
    let server = Server::start(move |i, request| {
        let reply = Reply::file(&sent, Some("\"1\""), request);
        if i == 0 { reply.cut(1000) } else { reply }
    });
    let client = client(&[(UPSTREAM, &server.url("/m"))]);
    let body = client.get(&format!("{UPSTREAM}/f")).bytes().unwrap();
    assert_eq!(body, data);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].path, "/m/f");
}

#[test]
fn offline_names_the_mirror() {
    let server = Server::start(|_, _| Reply::ok(b"x"));
    let mut mirrors = Mirrors::default();
    mirrors.add(UPSTREAM, &server.url("/m")).unwrap();
    let client = Client::new(Config {
        mirrors,
        offline: true,
        ..Config::default()
    })
    .unwrap();
    let e = client.get(&format!("{UPSTREAM}/f")).bytes().unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::Offline);
    assert!(e.to_string().contains(&server.url("/m/f")), "{e}");
    assert_eq!(server.connections(), 0);
}
