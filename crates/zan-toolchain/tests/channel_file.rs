//! The download of `<origin>:lean-toolchain` with a local server.

#[path = "../../zan-http/tests/common/server.rs"]
mod server;

use std::time::Duration;

use server::{Reply, Request, Server};
use zan_errors::Code;
use zan_http::{Client, Config, Mirrors};
use zan_toolchain::{ChannelFileError, Error, GitHub, channel_file};

const RAW: &str = "/raw/me/a/HEAD/lean-toolchain";
const API: &str = "/api/repos/me/a/contents/lean-toolchain";

fn client(mirrors: Mirrors, offline: bool) -> Client {
    Client::new(Config {
        allow_http: true,
        offline,
        mirrors,
        backoff_base: Duration::from_millis(1),
        backoff_max: Duration::from_millis(5),
        ..Config::default()
    })
    .unwrap()
}

/// A server that gives the replies `raw` and `api`.
fn serve(raw: Reply, api: Reply) -> Server {
    Server::start(move |_, request| match request.path.as_str() {
        RAW => raw.clone(),
        API => api.clone(),
        path => panic!("a request for {path}"),
    })
}

fn github(server: &Server, token: Option<&str>) -> GitHub {
    GitHub {
        raw: server.url("/raw"),
        api: server.url("/api"),
        token: token.map(str::to_owned),
    }
}

fn paths(server: &Server) -> Vec<String> {
    let requests: Vec<Request> = server.requests();
    requests.into_iter().map(|r| r.path).collect()
}

fn get(server: &Server, token: Option<&str>) -> Result<String, Error> {
    channel_file(
        &client(Mirrors::default(), false),
        "me/a",
        &github(server, token),
    )
}

#[test]
fn the_first_server_sends_the_file() {
    let server = serve(Reply::ok(b"v4.37.1\n"), Reply::status(500));
    assert_eq!(get(&server, Some("secret")).unwrap(), "v4.37.1\n");
    assert_eq!(paths(&server), [RAW]);
    // Only the API gets the token.
    assert_eq!(server.requests()[0].header("authorization"), None);
}

#[test]
fn the_api_is_next() {
    for status in [404, 403] {
        let server = serve(Reply::status(status), Reply::ok(b"v4.37.1\n"));
        assert_eq!(get(&server, Some("secret")).unwrap(), "v4.37.1\n");
        assert_eq!(paths(&server), [RAW, API]);
        let request = &server.requests()[1];
        assert_eq!(
            request.header("accept"),
            Some("application/vnd.github.raw+json")
        );
        assert_eq!(request.header("authorization"), Some("Bearer secret"));

        get(&server, None).unwrap();
        assert_eq!(server.requests()[3].header("authorization"), None);
    }
}

#[test]
fn no_file_is_an_error_with_the_repository() {
    // The API can also refuse the request because of its rate limit.
    for api in [404, 403] {
        let server = serve(Reply::status(404), Reply::status(api));
        let e = get(&server, None).unwrap_err();
        assert_eq!(e.code(), Code::UnknownToolchain);
        assert_eq!(
            e.to_string(),
            "GitHub has no `lean-toolchain` file on the default branch of `me/a`"
        );
        assert!(e.to_diagnostic().hints()[0].contains("GITHUB_TOKEN"));
    }
}

#[test]
fn a_bad_token_is_an_error() {
    let server = serve(Reply::status(404), Reply::status(401));
    let e = get(&server, Some("old")).unwrap_err();
    assert_eq!(e.code(), Code::AuthRequired);
    assert!(
        matches!(&e, Error::ChannelFile(ChannelFileError::Fetch { origin, .. }) if origin == "me/a")
    );
}

#[test]
fn a_server_that_fails_is_an_error_with_the_cause() {
    let server = serve(Reply::status(400), Reply::status(400));
    let e = get(&server, None).unwrap_err();
    assert_eq!(e.code(), Code::RequestFailed);
    assert_eq!(
        e.to_string(),
        "zan cannot read the `lean-toolchain` file of `me/a`"
    );
    let causes = e.to_diagnostic().causes().join("\n");
    assert!(causes.contains(&server.url(RAW)), "{causes}");
}

#[test]
fn a_large_answer_is_an_error() {
    let page = vec![b'x'; 100_000];
    let server = serve(Reply::ok(&page), Reply::ok(&page));
    assert_eq!(get(&server, None).unwrap_err().code(), Code::VerifyFailed);
}

#[test]
fn offline_sends_nothing() {
    let server = serve(Reply::status(500), Reply::status(500));
    let client = client(Mirrors::default(), true);
    let e = channel_file(&client, "me/a", &github(&server, None)).unwrap_err();
    assert_eq!(e.code(), Code::OfflineMissing);
    assert_eq!(paths(&server), [] as [String; 0]);
}

/// zan never goes from a mirror to an upstream server, and the API is one.
#[test]
fn a_mirror_has_no_fallback() {
    let server = serve(Reply::status(404), Reply::ok(b"v4.37.1\n"));
    let mut mirrors = Mirrors::default();
    mirrors
        .add("https://raw.githubusercontent.com", &server.url("/raw"))
        .unwrap();
    let github = GitHub {
        api: server.url("/api"),
        ..GitHub::from_lookup(|_| None)
    };
    let e = channel_file(&client(mirrors, false), "me/a", &github).unwrap_err();
    assert!(e.to_diagnostic().hints()[0].contains("Add the file to the mirror"));
    assert_eq!(paths(&server), [RAW]);
}

#[test]
fn the_token_comes_from_the_environment() {
    let token = |vars: &[(&str, &str)]| {
        GitHub::from_lookup(|name| {
            let (_, value) = vars.iter().find(|(var, _)| *var == name)?;
            Some((*value).into())
        })
        .token
    };
    assert_eq!(token(&[]), None);
    assert_eq!(token(&[("GITHUB_TOKEN", "")]), None);
    let both = [("ZAN_GITHUB_TOKEN", "z"), ("GITHUB_TOKEN", "g")];
    assert_eq!(token(&both).as_deref(), Some("z"));
    assert_eq!(token(&both[1..]).as_deref(), Some("g"));
}
