//! How `zan self update` finds the newest release: first the redirect of
//! the page of the newest release, then the release list of the API.

mod common;
#[path = "../../zan-http/tests/common/server.rs"]
mod server;

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use server::{Reply, Request, Server};
use zan_errors::Code;
use zan_fetch::Sha256;
use zan_http::{Client, Config, Mirrors};
use zan_self::{Error, Source, Version};

const TARGET: &str = match zan_self::TARGET {
    Some(target) => target,
    None => "x86_64-unknown-linux-gnu",
};

const PAGE: &str = "/gh/tamnd/zan/releases/latest";
const API: &str = "/api/releases";

fn config() -> Config {
    Config {
        allow_http: true,
        attempts: 1,
        backoff_base: Duration::from_millis(1),
        backoff_max: Duration::from_millis(5),
        ..Config::default()
    }
}

fn client() -> Client {
    Client::new(config()).unwrap()
}

fn v(text: &str) -> Version {
    text.parse().unwrap()
}

/// What the fake GitHub answers.
#[derive(Clone)]
struct Fake {
    /// The answer of the page of the newest release.
    page: Reply,
    /// The answer of the release list.
    api: Reply,
    /// The releases that have the archive for this platform in their
    /// `sha256.sum`. Each other `sha256.sum` names only another archive.
    with_archive: Vec<&'static str>,
}

impl Fake {
    fn new(page: Reply, api: Reply) -> Self {
        Self {
            page,
            api,
            with_archive: vec!["0.1.0", "0.2.0", "0.3.0-rc.1"],
        }
    }

    fn serve(self) -> Server {
        let fake = Arc::new(self);
        let asset = zan_self::archive_name(TARGET);
        Server::start(move |_, request| {
            let path = request.path.split('?').next().unwrap_or_default();
            if path == PAGE {
                // `{}` in a `Location` is the URL of this server.
                let here = format!("http://{}", request.header("host").unwrap_or_default());
                let mut reply = fake.page.clone();
                for (_, value) in &mut reply.headers {
                    *value = value.replace("{}", &here);
                }
                return reply;
            }
            if path == API {
                return fake.api.clone();
            }
            let Some(version) = path
                .strip_prefix("/download/v")
                .and_then(|rest| rest.strip_suffix("/sha256.sum"))
            else {
                return Reply::status(404);
            };
            let name = if fake.with_archive.contains(&version) {
                asset.as_str()
            } else {
                "zan-other.zip"
            };
            Reply::ok(format!("{}  {name}\n", Sha256::of(version.as_bytes())).as_bytes())
        })
    }
}

/// A release list with the archive for this platform in each release.
fn list(versions: &[&str]) -> Reply {
    let asset = zan_self::archive_name(TARGET);
    let items: Vec<_> = versions
        .iter()
        .map(|version| {
            serde_json::json!({
                "tag_name": format!("v{version}"),
                "draft": false,
                "assets": [{ "name": asset }, { "name": "sha256.sum" }],
            })
        })
        .collect();
    Reply::ok(&serde_json::to_vec(&items).unwrap())
}

/// The answer of the GitHub API after 60 requests in an hour without a
/// token. The limit ends `minutes` from now.
fn rate_limited(minutes: u64) -> Reply {
    let reset = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + minutes * 60;
    Reply::status(403)
        .header("X-RateLimit-Limit", "60")
        .header("X-RateLimit-Remaining", "0")
        .header("X-RateLimit-Reset", &reset.to_string())
}

fn source(server: &Server) -> Source {
    Source {
        api: server.url(API),
        download: server.url("/download"),
        token: Some("secret-token".into()),
        latest: Some(server.url(PAGE)),
        mirror: None,
        key: String::new(),
    }
}

/// A redirect to the page of a tag on the fake server.
fn to_tag(tag: &str) -> Reply {
    Reply::redirect(&format!("{{}}/gh/tamnd/zan/releases/tag/{tag}"))
}

fn asked(server: &Server, path: &str) -> Vec<Request> {
    server
        .requests()
        .into_iter()
        .filter(|r| r.path.split('?').next() == Some(path))
        .collect()
}

#[test]
fn the_redirect_works_when_the_api_is_rate_limited() {
    let server = Fake::new(to_tag("v0.2.0"), rate_limited(20)).serve();
    let found = source(&server)
        .latest(&client(), TARGET, &v("0.1.0"))
        .unwrap();
    assert_eq!(found, v("0.2.0"));
    assert!(asked(&server, API).is_empty());
    let page = asked(&server, PAGE);
    assert_eq!(page.len(), 1);
    // The token is only for the API.
    assert!(page[0].header("authorization").is_none());
    assert_eq!(asked(&server, "/download/v0.2.0/sha256.sum").len(), 1);
    // Nothing follows the redirect.
    assert!(asked(&server, "/gh/tamnd/zan/releases/tag/v0.2.0").is_empty());
}

#[test]
fn a_redirect_with_a_path_works() {
    let page = Reply::redirect("/gh/tamnd/zan/releases/tag/v0.2.0");
    let server = Fake::new(page, rate_limited(20)).serve();
    let found = source(&server)
        .latest(&client(), TARGET, &v("0.1.0"))
        .unwrap();
    assert_eq!(found, v("0.2.0"));
    assert!(asked(&server, API).is_empty());
}

#[test]
fn a_redirect_to_another_host_uses_the_list() {
    for location in [
        "https://evil.example/gh/tamnd/zan/releases/tag/v0.2.0",
        "http://localhost:1/gh/tamnd/zan/releases/tag/v0.2.0",
        "//evil.example/gh/tamnd/zan/releases/tag/v0.2.0",
    ] {
        let server = Fake::new(Reply::redirect(location), list(&["0.1.0", "0.1.5"])).serve();
        let found = source(&server)
            .latest(&client(), TARGET, &v("0.1.0"))
            .unwrap();
        assert_eq!(found, v("0.1.5"), "{location}");
        assert_eq!(asked(&server, API).len(), 1, "{location}");
        assert_eq!(asked(&server, "/download/v0.2.0/sha256.sum").len(), 0);
    }
}

#[test]
fn a_tag_that_is_not_a_version_uses_the_list() {
    for tag in ["nightly", "0.2.0", "v0.2", "v0.2.0/x", "v0.2.0%2F"] {
        let server = Fake::new(to_tag(tag), list(&["0.1.5"])).serve();
        let found = source(&server)
            .latest(&client(), TARGET, &v("0.1.0"))
            .unwrap();
        assert_eq!(found, v("0.1.5"), "{tag}");
        assert_eq!(asked(&server, API).len(), 1, "{tag}");
    }
}

#[test]
fn no_redirect_uses_the_list() {
    let server = Fake::new(Reply::ok(b"<html></html>"), list(&["0.1.5"])).serve();
    let found = source(&server)
        .latest(&client(), TARGET, &v("0.1.0"))
        .unwrap();
    assert_eq!(found, v("0.1.5"));
    assert_eq!(asked(&server, API).len(), 1);
}

#[test]
fn a_release_without_the_archive_uses_the_list() {
    let mut fake = Fake::new(to_tag("v0.2.0"), list(&["0.1.5", "0.2.0"]));
    fake.with_archive = vec!["0.1.5"];
    let server = fake.serve();
    // The list says that 0.2.0 has the archive, so it wins. This shows that
    // zan asked the list after the checksum file of 0.2.0.
    let found = source(&server)
        .latest(&client(), TARGET, &v("0.1.0"))
        .unwrap();
    assert_eq!(found, v("0.2.0"));
    assert_eq!(asked(&server, "/download/v0.2.0/sha256.sum").len(), 1);
    assert_eq!(asked(&server, API).len(), 1);

    // A release with no checksum file at all.
    let server = Fake::new(to_tag("v0.4.0"), list(&["0.1.5"])).serve();
    let found = source(&server)
        .latest(&client(), TARGET, &v("0.1.0"))
        .unwrap();
    assert_eq!(found, v("0.1.5"));
    assert_eq!(asked(&server, API).len(), 1);
}

#[test]
fn a_pre_release_asks_only_the_list() {
    let server = Fake::new(to_tag("v0.2.0"), list(&["0.2.0", "0.3.0-rc.1"])).serve();
    let found = source(&server)
        .latest(&client(), TARGET, &v("0.3.0-rc.0"))
        .unwrap();
    assert_eq!(found, v("0.3.0-rc.1"));
    assert!(asked(&server, PAGE).is_empty());
    assert_eq!(asked(&server, API).len(), 1);
}

#[test]
fn never_an_older_version() {
    // The page names an older release: no checksum file, no list.
    let server = Fake::new(to_tag("v0.1.0"), rate_limited(20)).serve();
    let found = source(&server)
        .latest(&client(), TARGET, &v("0.2.5"))
        .unwrap();
    assert_eq!(found, v("0.2.5"));
    assert_eq!(server.requests().len(), 1);

    // The list has only older releases.
    let server = Fake::new(Reply::status(404), list(&["0.1.0", "0.2.0"])).serve();
    let found = source(&server)
        .latest(&client(), TARGET, &v("0.3.0-rc.1"))
        .unwrap();
    assert_eq!(found, v("0.3.0-rc.1"));
}

#[test]
fn both_fail() {
    let server = Fake::new(Reply::status(500), rate_limited(20)).serve();
    let err = source(&server)
        .latest(&client(), TARGET, &v("0.1.0"))
        .unwrap_err();
    assert!(
        matches!(
            err,
            Error::Latest {
                redirect: Some(_),
                ..
            }
        ),
        "{err}"
    );
    assert!(err.is_rate_limited());
    assert_eq!(err.code(), Code::RateLimited);
    let text = err.to_string();
    assert!(text.contains(PAGE) && text.contains("HTTP 500"), "{text}");
    assert!(
        text.contains("rate limited the request (HTTP 403)"),
        "{text}"
    );
    let d = err.to_diagnostic();
    assert_eq!(d.message(), "cannot find the newest release of zan");
    assert!(d.causes()[0].contains("HTTP 500"), "{:?}", d.causes());
    assert!(d.causes()[1].contains("HTTP 403"), "{:?}", d.causes());
    assert_eq!(d.hints().len(), 1);
    let hint = &d.hints()[0];
    for part in [
        "for each network address",
        "It ends in about 20 minutes",
        "`zan self update --version <version>`, which needs no release list",
        "`ZAN_GITHUB_TOKEN`",
    ] {
        assert!(hint.contains(part), "{part}: {hint}");
    }
    assert!(!format!("{err:?}{text}{hint}").contains("secret-token"));

    // A rate limit with no reset time, and a page that was not asked.
    let server = Fake::new(Reply::status(500), Reply::status(429)).serve();
    let err = source(&server)
        .latest(&client(), TARGET, &v("0.3.0-rc.0"))
        .unwrap_err();
    assert!(matches!(err, Error::Latest { redirect: None, .. }), "{err}");
    let hint = err.to_diagnostic().hints()[0].clone();
    assert!(
        hint.contains("for each network address") && !hint.contains("It ends"),
        "{hint}"
    );

    // Another failure of the list keeps its own error when the page was
    // not asked.
    let server = Fake::new(Reply::status(500), Reply::ok(b"{}")).serve();
    let err = source(&server)
        .latest(&client(), TARGET, &v("0.3.0-rc.0"))
        .unwrap_err();
    assert!(matches!(err, Error::ReleaseList { .. }), "{err}");
}

#[test]
fn no_page_asks_only_the_list() {
    // `ZAN_RELEASES_URL` gives a source with no page.
    let server = Fake::new(to_tag("v0.2.0"), list(&["0.1.5"])).serve();
    let source = Source {
        latest: None,
        ..source(&server)
    };
    let found = source.latest(&client(), TARGET, &v("0.1.0")).unwrap();
    assert_eq!(found, v("0.1.5"));
    assert!(asked(&server, PAGE).is_empty());
}

#[test]
fn offline_asks_nothing() {
    let server = Fake::new(to_tag("v0.2.0"), list(&["0.1.5"])).serve();
    let client = Client::new(Config {
        offline: true,
        ..config()
    })
    .unwrap();
    let err = source(&server)
        .latest(&client, TARGET, &v("0.1.0"))
        .unwrap_err();
    assert!(
        matches!(&err, Error::Http(e) if e.code() == Code::OfflineMissing),
        "{err}"
    );
    assert!(server.requests().is_empty());
}

/// With a mirror of github.com, zan asks for the page of the newest release
/// on the mirror. It does not ask the API, which has no mirror.
#[test]
fn a_mirror_of_the_page_gives_the_newest_release() {
    let github = Fake::new(Reply::status(500), list(&["0.1.5"])).serve();
    let find = |page: Reply| {
        let mirror = Fake::new(page, Reply::status(500)).serve();
        let mut mirrors = Mirrors::default();
        for part in ["/gh", "/download"] {
            mirrors.add(&github.url(part), &mirror.url(part)).unwrap();
        }
        let client = Client::new(Config {
            mirrors,
            ..config()
        })
        .unwrap();
        source(&github).latest(&client, TARGET, &v("0.1.0"))
    };
    // The redirect of GitHub, one to the mirror, and one without a host.
    for location in [github.url(""), "{}".to_owned(), String::new()] {
        let to = format!("{location}/gh/tamnd/zan/releases/tag/v0.2.0");
        assert_eq!(find(Reply::redirect(&to)).unwrap(), v("0.2.0"), "{to}");
    }
    let err = find(Reply::status(404)).unwrap_err();
    assert!(matches!(err, Error::LatestOnMirror(_)), "{err}");
    let d = err.to_diagnostic();
    assert_eq!(d.message(), "cannot find the newest release of zan");
    assert!(d.causes()[0].contains("HTTP 404"), "{:?}", d.causes());
    assert_eq!(github.requests().len(), 0);
}

#[cfg(unix)]
#[test]
fn a_pinned_version_asks_no_list() {
    use common::{Install, fake_zan, tar_gz};

    let install = Install::new("0.1.0");
    let asset = zan_self::archive_name(TARGET);
    let archive = tar_gz(&[
        (&format!("zan-{TARGET}/"), b""),
        (&zan_self::binary_member(TARGET), &fake_zan("0.2.0")),
    ]);
    let sums = format!("{}  {asset}\n", Sha256::of(&archive));
    let server = Server::start(move |_, request| match request.path.as_str() {
        "/download/v0.2.0/sha256.sum" => Reply::ok(sums.as_bytes()),
        path if path == format!("/download/v0.2.0/{asset}") => Reply::ok(&archive),
        PAGE => Reply::redirect("/gh/tamnd/zan/releases/tag/v0.2.0"),
        _ => rate_limited(20),
    });
    let options = zan_self::UpdateOptions {
        version: Some(v("0.2.0")),
        dry_run: false,
    };
    let result = zan_self::update(
        &client(),
        &source(&server),
        &install.home,
        &install.exe(),
        &v("0.1.0"),
        &options,
    )
    .unwrap();
    assert_eq!(result.to, v("0.2.0"));
    assert!(asked(&server, API).is_empty());
    assert!(asked(&server, PAGE).is_empty());
    assert_eq!(server.requests().len(), 2);
}
