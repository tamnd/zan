//! Requests to this computer do not go through the proxy of the
//! environment. This test is in its own file because it sets environment
//! variables, which the other tests must not see.

mod common;

use std::time::Duration;

use common::server::{Reply, Server};
use zan_http::{Client, Config, Credentials, ErrorKind, Method};

#[test]
#[allow(unsafe_code)]
fn this_computer_goes_around_the_proxy() {
    let proxy = Server::start(|_, _| Reply::ok(b"from the proxy"));
    let server = Server::start(|_, request| match request.path.as_str() {
        "/away" => Reply::redirect("http://mirror.example.invalid/f"),
        _ => Reply::ok(b"direct"),
    });
    let proxy_url = proxy.url("");
    // SAFETY: this is the only test in this process, and it sets the
    // variables before it starts a client.
    unsafe {
        for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
            std::env::set_var(name, &proxy_url);
            std::env::set_var(name.to_lowercase(), &proxy_url);
        }
        std::env::remove_var("NO_PROXY");
        std::env::remove_var("no_proxy");
        std::env::remove_var("REQUEST_METHOD");
    }
    let client = Client::new(Config {
        backoff_base: Duration::from_millis(1),
        backoff_max: Duration::from_millis(5),
        ..Config::default()
    })
    .unwrap();

    // This computer: a direct connection, with `http://`.
    let body = client.get(&server.url("/f")).bytes().unwrap();
    assert_eq!(body, b"direct");
    let localhost = server.url("/g").replace("127.0.0.1", "localhost");
    assert_eq!(client.get(&localhost).bytes().unwrap(), b"direct");
    assert!(proxy.requests().is_empty());

    // A redirect from this computer to another one is refused, because
    // the connection would not go through the proxy.
    let e = client.get(&server.url("/away")).bytes().unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::Redirect);
    assert!(proxy.requests().is_empty());

    // A signed request over plain HTTP to this computer is direct too, so
    // the session token does not go to the proxy.
    let credentials = Credentials::from_user("AKIDX:s3cr3tX", Some("t0kX")).unwrap();
    let reply = client
        .exchange(Method::PUT, &server.url("/signed"))
        .body(b"x".to_vec())
        .sign(&credentials)
        .send()
        .unwrap();
    assert_eq!(reply.status, 200);
    assert!(proxy.requests().is_empty());
    let signed = server.requests().pop().unwrap();
    assert_eq!(signed.path, "/signed");
    assert_eq!(signed.header("x-amz-security-token"), Some("t0kX"));

    // Another computer: through the proxy. This shows that the proxy is
    // set for this process.
    let client = Client::new(Config {
        allow_http: true,
        ..Config::default()
    })
    .unwrap();
    let body = client
        .get("http://mirror.example.invalid/f")
        .bytes()
        .unwrap();
    assert_eq!(body, b"from the proxy");
    let requests = proxy.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "http://mirror.example.invalid/f");
}
