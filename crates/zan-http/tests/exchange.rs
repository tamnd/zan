//! `Client::exchange`, the signed requests of `zan cache put`, against a
//! local server.

mod common;

use std::fmt::Write as _;
use std::time::Duration;

use common::server::{Reply, Server};
use sha2::{Digest, Sha256};
use zan_http::header::{CONTENT_TYPE, HeaderValue};
use zan_http::{Client, Config, Credentials, ERROR_BODY_LIMIT, ErrorKind, Method};

fn config() -> Config {
    Config {
        allow_http: true,
        backoff_base: Duration::from_millis(1),
        backoff_max: Duration::from_millis(5),
        ..Config::default()
    }
}

fn client() -> Client {
    Client::new(config()).unwrap()
}

fn credentials() -> Credentials {
    Credentials::from_user("AKIDEXAMPLE:wJalrXUtnFEMI", Some("session-token")).unwrap()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

#[test]
fn a_signed_put_has_the_headers_of_sigv4() {
    let server = Server::start(|_, _| Reply::status(200));
    let body = b"artifact bytes".to_vec();
    let reply = client()
        .exchange(Method::PUT, &server.url("/bucket/a%20b/c.art"))
        .header(
            CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        )
        .body(body.clone())
        .sign(&credentials())
        .send()
        .unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(reply.attempts, 1);
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "PUT");
    assert_eq!(request.body, body);
    assert_eq!(
        request.header("x-amz-content-sha256"),
        Some(hex(&Sha256::digest(&body)).as_str())
    );
    assert_eq!(
        request.header("x-amz-security-token"),
        Some("session-token")
    );
    let date = request.header("x-amz-date").unwrap();
    assert_eq!(date.len(), 16, "{date}");
    let auth = request.header("authorization").unwrap();
    let scope = format!("Credential=AKIDEXAMPLE/{}/auto/s3/aws4_request", &date[..8]);
    assert!(auth.starts_with("AWS4-HMAC-SHA256 "), "{auth}");
    assert!(auth.contains(&scope), "{auth}");
    assert!(
        auth.contains(
            "SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date;x-amz-security-token"
        ),
        "{auth}"
    );
    assert!(!auth.contains("wJalrXUtnFEMI"), "{auth}");
}

#[test]
fn a_redirect_comes_back_and_is_not_followed() {
    let server = Server::start(|_, _| Reply::redirect("/elsewhere"));
    let reply = client()
        .exchange(Method::PUT, &server.url("/a"))
        .body(b"x".to_vec())
        .sign(&credentials())
        .send()
        .unwrap();
    assert_eq!(reply.status, 302);
    assert!(reply.is_redirect());
    let requests = server.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(requests[0].path, "/a");
}

#[test]
fn a_busy_server_gets_a_new_signed_attempt() {
    let server = Server::start(|n, _| {
        if n == 0 {
            Reply::status(503)
        } else {
            Reply::ok(b"done")
        }
    });
    let reply = client()
        .exchange(Method::GET, &server.url("/a"))
        .sign(&credentials())
        .send()
        .unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(reply.attempts, 2);
    assert_eq!(&reply.body[..], b"done");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|r| r.header("authorization").is_some()));
}

#[test]
fn the_last_busy_reply_comes_back() {
    let server = Server::start(|_, _| Reply::status(503));
    let reply = client()
        .exchange(Method::HEAD, &server.url("/a"))
        .send()
        .unwrap();
    assert_eq!(reply.status, 503);
    assert_eq!(reply.attempts, config().attempts);
}

#[test]
fn a_signed_request_does_not_go_over_plain_http_to_another_computer() {
    // `allow_http` is set, but not for a signed request. Nothing listens
    // at this name, and zan must not try.
    let e = client()
        .exchange(Method::PUT, "http://cache.invalid/a.art")
        .sign(&credentials())
        .send()
        .unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::Insecure);
}

#[test]
fn offline_sends_nothing() {
    let server = Server::start(|_, _| Reply::status(200));
    let offline = Client::new(Config {
        offline: true,
        ..config()
    })
    .unwrap();
    let e = offline
        .exchange(Method::PUT, &server.url("/a"))
        .sign(&credentials())
        .send()
        .unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::Offline);
    assert!(server.requests().is_empty());
}

#[test]
fn bodies_have_limits() {
    let big = vec![b'x'; 100 * 1024];
    let error_body = big.clone();
    let server = Server::start(move |_, request| {
        if request.path == "/error" {
            Reply {
                body: error_body.clone(),
                ..Reply::status(400)
            }
        } else {
            Reply::ok(&error_body)
        }
    });
    let reply = client()
        .exchange(Method::PUT, &server.url("/error"))
        .send()
        .unwrap();
    assert_eq!(reply.status, 400);
    assert_eq!(reply.body.len() as u64, ERROR_BODY_LIMIT);
    let e = client()
        .exchange(Method::GET, &server.url("/ok"))
        .limit(1024)
        .send()
        .unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::TooLarge(1024));
    let reply = client()
        .exchange(Method::GET, &server.url("/ok"))
        .limit(big.len() as u64)
        .send()
        .unwrap();
    assert_eq!(reply.body.len(), big.len());
}
