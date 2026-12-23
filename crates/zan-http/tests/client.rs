//! The client against a local server that fails in controlled ways.

mod common;

use std::io::Read;
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::server::{Reply, Server, noise};
use zan_errors::Code;
use zan_http::header::{AUTHORIZATION, HeaderValue};
use zan_http::{Client, Config, Error, ErrorKind, MAX_REDIRECTS, Progress};

/// The test configuration: `http://` is allowed and the waits are short.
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

fn read_all(client: &Client, url: &str) -> Result<Vec<u8>, Error> {
    let mut body = client.get(url).send()?;
    let mut out = Vec::new();
    body.read_to_end(&mut out)
        .map_err(|e| Error::from_io(e).unwrap())?;
    Ok(out)
}

#[test]
fn get_sends_user_agent() {
    let server = Server::start(|_, _| Reply::ok(b"hello"));
    let body = client().get(&server.url("/a")).bytes().unwrap();
    assert_eq!(body, b"hello");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path, "/a");
    let agent = requests[0].header("user-agent").unwrap();
    assert_eq!(agent, concat!("zan/", env!("CARGO_PKG_VERSION")));
}

#[test]
fn offline_sends_nothing() {
    let server = Server::start(|_, _| Reply::ok(b"x"));
    let client = Client::new(Config {
        offline: true,
        ..config()
    })
    .unwrap();
    let e = client.get(&server.url("/a")).bytes().unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::Offline);
    assert_eq!(e.code(), Code::OfflineMissing);
    assert!(e.to_string().contains("/a"), "{e}");
    assert_eq!(server.connections(), 0);
}

#[test]
fn http_only_for_this_computer() {
    let server = Server::start(|_, _| Reply::ok(b"x"));
    let client = Client::new(Config {
        allow_http: false,
        ..config()
    })
    .unwrap();
    // The server is on 127.0.0.1.
    assert_eq!(client.get(&server.url("/a")).bytes().unwrap(), b"x");
    let localhost = server.url("/b").replace("127.0.0.1", "localhost");
    assert_eq!(client.get(&localhost).bytes().unwrap(), b"x");
    for url in [
        "http://example.invalid/a",
        "http://127.0.0.1.example.invalid/a",
        "http://10.0.0.1/a",
    ] {
        let e = client.get(url).bytes().unwrap_err();
        assert_eq!(e.kind(), &ErrorKind::Insecure, "{url}");
        assert!(e.to_string().contains("HTTPS"), "{e}");
    }
    assert_eq!(server.requests().len(), 2);
    let e = client.get("not a url").bytes().unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::BadUrl);
}

#[test]
fn redirect_to_http_is_refused() {
    // Not even to this computer, so that no server can send zan from
    // `https://` to plain HTTP.
    let server = Server::start(|_, request| {
        if request.path == "/a" {
            Reply::redirect("/b")
        } else {
            Reply::ok(b"x")
        }
    });
    let client = Client::new(Config {
        allow_http: false,
        ..config()
    })
    .unwrap();
    let e = client.get(&server.url("/a")).bytes().unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::Redirect);
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn urls_in_errors_have_no_secrets() {
    let server = Server::start(|_, _| Reply::status(404));
    let url = server
        .url("/f?X-Amz-Signature=secret")
        .replace("http://", "http://user:pw@");
    let e = client().get(&url).bytes().unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::NotFound(404));
    let text = e.to_string();
    assert!(!text.contains("secret") && !text.contains("pw"), "{text}");
}

#[test]
fn retries_transient_statuses() {
    for status in [408, 425, 429, 500, 502, 503, 504] {
        let server = Server::start(move |i, _| {
            if i < 2 {
                Reply::status(status)
            } else {
                Reply::ok(b"done")
            }
        });
        let body = client().get(&server.url("/a")).bytes().unwrap();
        assert_eq!(body, b"done", "{status}");
        assert_eq!(server.requests().len(), 3, "{status}");
    }
}

#[test]
fn does_not_retry_other_statuses() {
    let cases = [
        (400, ErrorKind::Status(400), Code::RequestFailed),
        (401, ErrorKind::Auth(401), Code::AuthRequired),
        (403, ErrorKind::Auth(403), Code::AuthRequired),
        (404, ErrorKind::NotFound(404), Code::RequestFailed),
        (407, ErrorKind::Proxy, Code::ProxyConfig),
        (410, ErrorKind::NotFound(410), Code::RequestFailed),
        (416, ErrorKind::Status(416), Code::RequestFailed),
        (501, ErrorKind::Status(501), Code::RequestFailed),
    ];
    for (status, kind, code) in cases {
        let server = Server::start(move |_, _| Reply::status(status));
        let e = client().get(&server.url("/a")).bytes().unwrap_err();
        assert_eq!(e.kind(), &kind);
        assert_eq!(e.code(), code);
        assert_eq!(e.attempts(), 1);
        assert_eq!(server.requests().len(), 1, "{status}");
    }
}

#[test]
fn rate_limit_header_on_403() {
    let server = Server::start(|_, _| Reply::status(403).header("X-RateLimit-Remaining", "0"));
    let e = client().get(&server.url("/a")).bytes().unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::RateLimited(403));
    assert_eq!(e.code(), Code::RateLimited);
    assert_eq!(e.rate_limit_reset(), None);
}

#[test]
fn rate_limit_reset() {
    let server = Server::start(|_, _| {
        Reply::status(403)
            .header("X-RateLimit-Remaining", "0")
            .header("X-RateLimit-Reset", "2000000000")
    });
    let e = client().get(&server.url("/a")).bytes().unwrap_err();
    assert_eq!(
        e.rate_limit_reset(),
        Some(std::time::UNIX_EPOCH + Duration::from_secs(2_000_000_000))
    );
    // `Retry-After` counts from now. A 429 is retried, so allow one attempt.
    let server = Server::start(|_, _| Reply::status(429).header("Retry-After", "600"));
    let client = Client::new(Config {
        attempts: 1,
        ..config()
    })
    .unwrap();
    let before = std::time::SystemTime::now();
    let e = client.get(&server.url("/a")).bytes().unwrap_err();
    let reset = e.rate_limit_reset().unwrap();
    // The reset time has whole seconds, so it can be up to 1 s early.
    let left = reset.duration_since(before).unwrap();
    assert!(left >= Duration::from_secs(599) && left < Duration::from_mins(11));
    // Another 403 has no reset time.
    let server = Server::start(|_, _| Reply::status(403).header("X-RateLimit-Reset", "1"));
    let e = client.get(&server.url("/a")).bytes().unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::Auth(403));
    assert_eq!(e.rate_limit_reset(), None);
}

#[test]
fn location_does_not_follow() {
    let server = Server::start(|_, request| match request.path.as_str() {
        "/latest" => Reply::redirect("https://elsewhere.example/tag/v1").header("X", "y"),
        "/temp" => Reply::status(307).header("Location", "/b"),
        "/none" => Reply::status(302),
        "/page" => Reply::ok(b"page"),
        _ => Reply::status(404),
    });
    let client = client();
    let at = |path: &str| client.get(&server.url(path)).location();
    assert_eq!(
        at("/latest").unwrap().as_deref(),
        Some("https://elsewhere.example/tag/v1")
    );
    assert_eq!(at("/temp").unwrap().as_deref(), Some("/b"));
    assert_eq!(at("/none").unwrap(), None);
    assert_eq!(at("/page").unwrap(), None);
    let e = at("/gone").unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::NotFound(404));
    // Only the asked paths: nothing followed a redirect.
    let paths: Vec<_> = server.requests().into_iter().map(|r| r.path).collect();
    assert_eq!(paths, ["/latest", "/temp", "/none", "/page", "/gone"]);
    // The same client still follows redirects for a plain request.
    let server = Server::start(|_, request| match request.path.as_str() {
        "/a" => Reply::redirect("/b"),
        _ => Reply::ok(b"b"),
    });
    assert_eq!(client.get(&server.url("/a")).bytes().unwrap(), b"b");
}

#[test]
fn stops_after_the_attempts() {
    let server = Server::start(|_, _| Reply::status(503));
    let e = client().get(&server.url("/a")).bytes().unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::Status(503));
    assert_eq!(e.code(), Code::RequestFailed);
    assert_eq!(e.attempts(), 5);
    assert_eq!(server.requests().len(), 5);
    let diagnostic = e.to_diagnostic();
    assert!(
        diagnostic
            .details()
            .iter()
            .any(|d| d.contains("5 requests"))
    );
}

#[test]
fn honours_retry_after() {
    let server = Server::start(|i, _| {
        if i == 0 {
            Reply::status(429).header("Retry-After", "1")
        } else {
            Reply::ok(b"x")
        }
    });
    let start = Instant::now();
    client().get(&server.url("/a")).bytes().unwrap();
    assert!(start.elapsed() >= Duration::from_secs(1));
    let server = Server::start(|_, _| Reply::status(503).header("Retry-After", "3600"));
    let e = client().get(&server.url("/a")).bytes().unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::Status(503));
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn connection_refused_is_unreachable() {
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let e = client()
        .get(&format!("http://127.0.0.1:{port}/a"))
        .bytes()
        .unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::Unreachable);
    assert_eq!(e.code(), Code::HostUnreachable);
    assert_eq!(e.attempts(), 5);
}

#[test]
fn resumes_with_range_and_if_range() {
    let data = noise(2 << 20, 1);
    let file = data.clone();
    let server = Server::start(move |i, request| {
        let reply = Reply::file(&file, Some("\"v1\""), request);
        if i == 0 { reply.cut(700_000) } else { reply }
    });
    let body = client().get(&server.url("/big")).bytes().unwrap();
    assert!(body == data);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].header("range"), None);
    assert_eq!(requests[1].header("range"), Some("bytes=700000-"));
    assert_eq!(requests[1].header("if-range"), Some("\"v1\""));
}

#[test]
fn resumes_many_times_while_data_arrives() {
    let data = noise(1 << 20, 2);
    let file = data.clone();
    // Each response sends 100 KiB and stops. That is more failures than
    // the attempts, but each attempt gets data, so the count starts again.
    let server =
        Server::start(move |_, request| Reply::file(&file, Some("\"v1\""), request).cut(100 << 10));
    let body = client().get(&server.url("/big")).bytes().unwrap();
    assert!(body == data);
    assert_eq!(server.requests().len(), 11);
}

#[test]
fn uses_last_modified_without_etag() {
    const MODIFIED: &str = "Tue, 01 Dec 2026 10:00:00 GMT";
    let data = noise(300_000, 3);
    let file = data.clone();
    let server = Server::start(move |i, request| {
        let start = request
            .header("range")
            .and_then(|r| r.strip_prefix("bytes="))
            .and_then(|r| r.strip_suffix('-'))
            .and_then(|r| r.parse::<usize>().ok());
        let reply = match start {
            Some(start) if request.header("if-range") == Some(MODIFIED) => {
                let mut reply = Reply::ok(&file[start..]).header(
                    "Content-Range",
                    &format!("bytes {start}-{}/{}", file.len() - 1, file.len()),
                );
                reply.status = 206;
                reply
            }
            _ => Reply::ok(&file),
        };
        let reply = reply.header("Last-Modified", MODIFIED);
        if i == 0 { reply.cut(100_000) } else { reply }
    });
    let body = client().get(&server.url("/f")).bytes().unwrap();
    assert!(body == data);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].header("range"), Some("bytes=100000-"));
    assert_eq!(requests[1].header("if-range"), Some(MODIFIED));
}

#[test]
fn skips_the_prefix_without_range_support() {
    let data = noise(500_000, 4);
    let file = data.clone();
    let server = Server::start(move |i, _| {
        let reply = Reply::ok(&file);
        if i == 0 { reply.cut(123_457) } else { reply }
    });
    let body = client().get(&server.url("/f")).bytes().unwrap();
    assert!(body == data);
    let requests = server.requests();
    assert_eq!(requests[1].header("range"), Some("bytes=123457-"));
    assert_eq!(requests[1].header("if-range"), None);
}

#[test]
fn changed_file_is_an_error() {
    let first = noise(300_000, 5);
    let second = noise(300_000, 6);
    let server = Server::start(move |i, request| {
        if i == 0 {
            Reply::file(&first, Some("\"a\""), request).cut(100_000)
        } else {
            Reply::file(&second, Some("\"b\""), request)
        }
    });
    let e = read_all(&client(), &server.url("/f")).unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::Changed);
    assert_eq!(server.requests().len(), 2);
}

#[test]
fn wrong_content_range_is_an_error() {
    let data = noise(300_000, 7);
    let server = Server::start(move |i, _| {
        if i == 0 {
            Reply::ok(&data).header("ETag", "\"a\"").cut(1000)
        } else {
            let mut reply = Reply::ok(&data[10..]).header("ETag", "\"a\"");
            reply.status = 206;
            reply.header("Content-Range", "bytes 10-299999/300000")
        }
    });
    let e = read_all(&client(), &server.url("/f")).unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::BadRange);
}

/// The size comes from the `Content-Range` of the `206`. The connection
/// fails after the last byte, before the end of the chunked body. Over
/// HTTP/1.1 with `Content-Length` the body ends at the last byte, but over
/// HTTP/2 the end is one more frame, and it can be lost in the same way.
#[test]
fn known_size_is_complete_at_the_last_byte() {
    let data = noise(300_000, 8);
    let file = data.clone();
    let server = Server::start(move |i, _| match i {
        0 => Reply::ok(&file).header("ETag", "\"a\"").cut(100_000),
        1 => {
            let mut reply = Reply::ok(&file[100_000..]).chunked(false);
            reply.status = 206;
            reply.header("Content-Range", "bytes 100000-299999/300000")
        }
        _ => Reply::status(416).header("Content-Range", "bytes */300000"),
    });
    let body = read_all(&client(), &server.url("/f")).unwrap();
    assert!(body == data);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].header("range"), Some("bytes=100000-"));
}

/// Without a size, zan asks for the rest, and the server answers that the
/// range starts at the end of the file.
#[test]
fn unknown_size_is_complete_after_a_416_at_the_end() {
    let data = noise(300_000, 9);
    let file = data.clone();
    let server = Server::start(move |i, _| match i {
        0 => Reply::ok(&file).header("ETag", "\"a\"").chunked(false),
        _ => Reply::status(416).header("Content-Range", "bytes */300000"),
    });
    let body = read_all(&client(), &server.url("/f")).unwrap();
    assert!(body == data);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].header("range"), Some("bytes=300000-"));
    assert_eq!(requests[1].header("if-range"), Some("\"a\""));
}

/// A `416` that gives a different size, or no size, does not make the
/// short body complete.
#[test]
fn other_416_to_a_resume_is_an_error() {
    let cases = [
        (Some("bytes */400000"), ErrorKind::Changed),
        (Some("bytes */200000"), ErrorKind::Changed),
        (None, ErrorKind::BadRange),
    ];
    for (range, kind) in cases {
        let data = noise(300_000, 10);
        let server = Server::start(move |i, _| match (i, range) {
            (0, _) => Reply::ok(&data).header("ETag", "\"a\"").chunked(false),
            (_, Some(range)) => Reply::status(416).header("Content-Range", range),
            (_, None) => Reply::status(416),
        });
        let e = read_all(&client(), &server.url("/f")).unwrap_err();
        assert_eq!(e.kind(), &kind, "{range:?}");
        assert!(kind.needs_restart());
        assert_eq!(server.requests().len(), 2, "{range:?}");
    }

    // No validator and a known size of 400000. The file is now 300000
    // bytes, the same as zan has, but zan must not accept the short body.
    let data = noise(400_000, 11);
    let server = Server::start(move |i, _| match i {
        0 => Reply::ok(&data).cut(300_000),
        _ => Reply::status(416).header("Content-Range", "bytes */300000"),
    });
    let e = read_all(&client(), &server.url("/f")).unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::Changed);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].header("range"), Some("bytes=300000-"));
    assert_eq!(requests[1].header("if-range"), None);
}

#[test]
fn limit_from_content_length() {
    let server = Server::start(|_, _| Reply::ok(&[0u8; 100]));
    let e = client()
        .get(&server.url("/f"))
        .limit(99)
        .bytes()
        .unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::TooLarge(99));
    assert_eq!(e.code(), Code::VerifyFailed);
    assert_eq!(server.requests().len(), 1);
    let body = client().get(&server.url("/f")).limit(100).bytes().unwrap();
    assert_eq!(body.len(), 100);
}

#[test]
fn follows_redirects_up_to_the_limit() {
    let server = Server::start(|_, request| {
        let n: usize = request.path.trim_start_matches("/r/").parse().unwrap();
        if n == 0 {
            Reply::ok(b"end")
        } else {
            Reply::redirect(&format!("/r/{}", n - 1))
        }
    });
    let client = client();
    let body = client
        .get(&server.url(&format!("/r/{MAX_REDIRECTS}")))
        .bytes()
        .unwrap();
    assert_eq!(body, b"end");
    let e = client
        .get(&server.url(&format!("/r/{}", MAX_REDIRECTS + 1)))
        .bytes()
        .unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::Redirect);
}

#[test]
fn redirect_to_other_schemes_is_refused() {
    let server = Server::start(|_, _| Reply::redirect("ftp://example.com/f"));
    let e = client().get(&server.url("/a")).bytes().unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::Redirect);
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn credentials_stay_on_the_host() {
    let other = Server::start(|_, _| Reply::ok(b"other"));
    let target = other.url("/f");
    let first = Server::start(move |_, _| Reply::redirect(&target));
    let body = client()
        .get(&first.url("/a"))
        .header(AUTHORIZATION, HeaderValue::from_static("Bearer secret"))
        .bytes()
        .unwrap();
    assert_eq!(body, b"other");
    assert_eq!(
        first.requests()[0].header("authorization"),
        Some("Bearer secret")
    );
    assert_eq!(other.requests()[0].header("authorization"), None);
}

#[test]
fn stall_is_retried() {
    let data = noise(200_000, 8);
    let file = data.clone();
    let server = Server::start(move |i, request| {
        let reply = Reply::file(&file, Some("\"s\""), request);
        if i == 0 {
            reply.pause(10_000, Duration::from_secs(3))
        } else {
            reply
        }
    });
    let client = Client::new(Config {
        stall_window: Duration::from_millis(400),
        stall_rate: 1 << 20,
        ..config()
    })
    .unwrap();
    let start = Instant::now();
    let body = client.get(&server.url("/f")).bytes().unwrap();
    assert!(body == data);
    assert!(start.elapsed() < Duration::from_secs(3));
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].header("range").is_some());
}

#[test]
fn stall_stops_after_the_attempts() {
    let server = Server::start(|_, _| Reply::ok(&[1u8; 1000]).pause(0, Duration::from_secs(2)));
    let client = Client::new(Config {
        stall_window: Duration::from_millis(100),
        ..config()
    })
    .unwrap();
    let e = read_all(&client, &server.url("/f")).unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::Stall);
    assert_eq!(e.attempts(), 5);
}

// The first reply stops for much longer than the read timeout. On a busy
// machine a later reply can also be slower than the timeout, and zan then
// tries once more. So the test does not count the requests exactly. It
// checks that zan did not wait for the end of the pause.
#[test]
fn read_timeout_is_retried() {
    let data = noise(50_000, 9);
    let file = data.clone();
    let pause = Duration::from_secs(30);
    let server = Server::start(move |i, request| {
        let reply = Reply::file(&file, Some("\"t\""), request);
        if i == 0 {
            reply.pause(1000, pause)
        } else {
            reply
        }
    });
    let client = Client::new(Config {
        read_timeout: Duration::from_secs(1),
        ..config()
    })
    .unwrap();
    let start = Instant::now();
    let body = client.get(&server.url("/f")).bytes().unwrap();
    assert!(body == data);
    assert!(start.elapsed() < pause);
    let requests = server.requests().len();
    assert!(requests >= 2, "{requests} requests");
}

#[test]
fn progress_is_reported() {
    let data = noise(1 << 20, 10);
    let server =
        Server::start(move |_, _| Reply::ok(&data).pause(500_000, Duration::from_millis(300)));
    let seen = Arc::new(Mutex::new(Vec::<Progress>::new()));
    let client = client();
    let sink = Arc::clone(&seen);
    let mut body = client
        .get(&server.url("/f"))
        .send()
        .unwrap()
        .on_progress(move |p| sink.lock().unwrap().push(p));
    assert_eq!(body.total(), Some(1 << 20));
    let mut out = Vec::new();
    body.read_to_end(&mut out).unwrap();
    assert_eq!(body.received(), 1 << 20);
    let seen = seen.lock().unwrap();
    assert!(seen.len() >= 2, "{seen:?}");
    let last = seen.last().unwrap();
    assert!(last.done);
    assert_eq!(last.received, 1 << 20);
    assert_eq!(last.total, Some(1 << 20));
    assert!(seen[..seen.len() - 1].iter().all(|p| !p.done));
    assert!(seen.windows(2).all(|w| w[0].received <= w[1].received));
}

#[test]
fn errors_survive_the_reader() {
    let server = Server::start(|_, _| Reply::ok(&[0u8; 1000]).header("ETag", "\"a\"").cut(10));
    let client = Client::new(Config {
        attempts: 1,
        ..config()
    })
    .unwrap();
    let mut body = client.get(&server.url("/f")).send().unwrap();
    let mut out = Vec::new();
    let e = body.read_to_end(&mut out).unwrap_err();
    let e = Error::from_io(e).unwrap();
    assert!(
        matches!(e.kind(), ErrorKind::Truncated | ErrorKind::Transport),
        "{:?}",
        e.kind()
    );
    assert!(body.read(&mut [0u8; 10]).is_err());
}

#[test]
fn bad_cert_file_is_a_setting_error() {
    let e = Client::new(Config {
        cert_file: Some("/this/file/does/not/exist.pem".into()),
        ..config()
    })
    .unwrap_err();
    assert_eq!(e.code(), Code::SettingInvalid);
    assert!(e.to_string().contains("SSL_CERT_FILE"), "{e}");
    let dir = std::env::temp_dir().join(format!("zan-http-empty-{}.pem", std::process::id()));
    std::fs::write(&dir, b"not a certificate\n").unwrap();
    let e = Client::new(Config {
        cert_file: Some(dir.clone()),
        ..config()
    })
    .unwrap_err();
    std::fs::remove_file(&dir).unwrap();
    assert_eq!(e.code(), Code::SettingInvalid);
}

#[test]
fn post_sends_the_body_and_headers() {
    let server = Server::start(|_, req| {
        if req.method == "POST" && req.body == b"[\"a\"]" {
            Reply::ok(b"yes")
        } else {
            Reply::status(400)
        }
    });
    let body = client()
        .post(&server.url("/p"), b"[\"a\"]".to_vec())
        .header(
            zan_http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )
        .bytes()
        .unwrap();
    assert_eq!(body, b"yes");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].header("content-type"), Some("application/json"));
    assert_eq!(requests[0].header("content-length"), Some("5"));
}

#[test]
fn post_retries_a_transient_status_with_the_same_body() {
    let server = Server::start(|i, _| {
        if i == 0 {
            Reply::status(503)
        } else {
            Reply::ok(b"done")
        }
    });
    let body = client()
        .post(&server.url("/p"), b"abc".to_vec())
        .bytes()
        .unwrap();
    assert_eq!(body, b"done");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|r| r.method == "POST" && r.body == b"abc")
    );
}

#[test]
fn etag_and_not_modified() {
    let server = Server::start(|_, req| {
        if req.header("if-none-match") == Some("W/\"v2\"") {
            Reply::status(304)
        } else {
            Reply::ok(b"data").header("ETag", "W/\"v2\"")
        }
    });
    let client = client();
    let mut body = client.get(&server.url("/i")).send().unwrap();
    assert_eq!(body.etag(), Some("W/\"v2\""));
    let mut out = Vec::new();
    body.read_to_end(&mut out).unwrap();
    assert_eq!(out, b"data");
    let e = client
        .get(&server.url("/i"))
        .header(
            zan_http::header::IF_NONE_MATCH,
            HeaderValue::from_static("W/\"v2\""),
        )
        .send()
        .unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::NotModified);
    // A 304 is an answer, so zan does not send the request again.
    assert_eq!(server.requests().len(), 2);
}
