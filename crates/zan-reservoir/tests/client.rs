//! Lookups against a local fake of the Reservoir API.

mod common;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use common::{Reply, Request, Server};
use zan_errors::Code;
use zan_http::{Client, Config};
use zan_reservoir::{Error, Reservoir, api_url};
use zan_store::Store;

/// The package answer of Reservoir for Batteries, with fewer fields.
const PACKAGE: &str = r#"{
  "name": "batteries",
  "owner": "leanprover-community",
  "fullName": "leanprover-community/batteries",
  "stars": 449,
  "sources": [
    {
      "type": "git",
      "host": "github",
      "repoUrl": "https://github.com/leanprover-community/batteries",
      "gitUrl": "https://github.com/leanprover-community/batteries",
      "defaultBranch": "main"
    }
  ],
  "schemaVersion": "1.3.0"
}"#;

/// The first two versions of Batteries in a Reservoir answer.
const VERSIONS: &str = r#"{
  "schemaVersion": "1.3.0",
  "data": [
    {
      "version": "0.0.0",
      "revision": "d733b2eca872d90737392186b2180126595e9420",
      "date": "2026-12-20T01:00:28Z",
      "tag": null,
      "toolchain": "leanprover/lean4:v4.38.0-rc2",
      "platformIndependent": null,
      "dependencies": []
    },
    {
      "version": "0.0.0",
      "revision": "208461cbfb241b1a1c2bcb0b3f8e5d8f26a0d5a4",
      "date": "2026-12-19T12:04:02Z",
      "tag": "v4.38.0-rc2",
      "toolchain": "leanprover/lean4:v4.38.0-rc2",
      "platformIndependent": true,
      "dependencies": []
    }
  ]
}"#;

const NOT_FOUND: &str = r#"{"error":{"status":404,"message":"Package not found in index"}}"#;

const PACKAGE_PATH: &str = "/api/v1/packages/leanprover-community/batteries";
const VERSIONS_PATH: &str = "/api/v1/packages/leanprover-community/batteries/versions";

fn client(offline: bool) -> Client {
    Client::new(Config {
        offline,
        allow_http: true,
        attempts: 2,
        backoff_base: Duration::from_millis(1),
        backoff_max: Duration::from_millis(5),
        ..Config::default()
    })
    .unwrap()
}

/// The real answers, for the Batteries paths. Other paths give 404.
fn reservoir_like(request: &Request) -> Reply {
    match request.path.as_str() {
        PACKAGE_PATH => Reply::ok(PACKAGE.as_bytes()),
        VERSIONS_PATH => Reply::ok(VERSIONS.as_bytes()),
        _ => Reply {
            body: NOT_FOUND.as_bytes().to_vec(),
            ..Reply::status(404)
        },
    }
}

struct Setup {
    server: Server,
    store: Store,
    _dir: tempfile::TempDir,
}

impl Setup {
    fn new(handler: impl Fn(&Request) -> Reply + Send + Sync + 'static) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("store")).unwrap();
        Self {
            server: Server::start(handler),
            store,
            _dir: dir,
        }
    }

    fn api(&self) -> String {
        self.server.url("/api/v1")
    }

    fn cache_files(&self) -> Vec<PathBuf> {
        let dir = self.store.root().join("index-v1").join("reservoir");
        let Ok(entries) = fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut files: Vec<_> = entries.map(|e| e.unwrap().path()).collect();
        files.sort();
        files
    }
}

#[test]
fn package_and_versions() {
    let setup = Setup::new(reservoir_like);
    let http = client(false);
    let reservoir = Reservoir::new(&http, setup.api(), &setup.store);

    let package = reservoir
        .package("leanprover-community", "batteries")
        .unwrap()
        .unwrap();
    assert_eq!(package.name, "batteries");
    assert_eq!(package.full_name, "leanprover-community/batteries");
    let git = package.git.unwrap();
    assert_eq!(git.url, "https://github.com/leanprover-community/batteries");
    assert_eq!(git.default_branch.as_deref(), Some("main"));
    assert_eq!(git.sub_dir, None);

    let versions = reservoir
        .versions("leanprover-community", "batteries")
        .unwrap();
    assert_eq!(versions.len(), 2);
    assert_eq!(
        versions[0].revision,
        "d733b2eca872d90737392186b2180126595e9420"
    );
    assert_eq!(versions[0].tag, None);
    assert_eq!(versions[1].tag.as_deref(), Some("v4.38.0-rc2"));
    assert_eq!(
        versions[1].toolchain.as_deref(),
        Some("leanprover/lean4:v4.38.0-rc2")
    );

    // Lake's headers go with each request.
    let requests = setup.server.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(request.method, "GET");
        assert_eq!(request.header("x-reservoir-api-version"), Some("1.0.0"));
        assert_eq!(request.header("x-lake-registry-api-version"), Some("0.1.0"));
        assert_eq!(request.header("if-none-match"), None);
    }
    assert_eq!(setup.cache_files().len(), 2);
}

#[test]
fn names_are_encoded() {
    let setup = Setup::new(|_| Reply::status(404));
    let http = client(false);
    let reservoir = Reservoir::new(&http, setup.api(), &setup.store);
    assert_eq!(reservoir.package("a b", "c/d").unwrap(), None);
    assert_eq!(
        setup.server.requests()[0].path,
        "/api/v1/packages/a%20b/c%2Fd"
    );
}

#[test]
fn a_young_answer_needs_no_request() {
    let setup = Setup::new(reservoir_like);
    let http = client(false);
    let reservoir = Reservoir::new(&http, setup.api(), &setup.store);
    let first = reservoir.versions("leanprover-community", "batteries");
    let second = reservoir.versions("leanprover-community", "batteries");
    assert_eq!(first.unwrap(), second.unwrap());
    assert_eq!(setup.server.requests().len(), 1);

    // `refresh` and an old answer both ask again.
    let refresh = Reservoir::new(&http, setup.api(), &setup.store).refresh(true);
    refresh
        .versions("leanprover-community", "batteries")
        .unwrap();
    assert_eq!(setup.server.requests().len(), 2);
    let old = Reservoir::new(&http, setup.api(), &setup.store).max_age(Duration::ZERO);
    old.versions("leanprover-community", "batteries").unwrap();
    assert_eq!(setup.server.requests().len(), 3);
    assert_eq!(setup.cache_files().len(), 1);
}

#[test]
fn offline_uses_saved_answers_of_any_age() {
    let setup = Setup::new(reservoir_like);
    let online = client(false);
    Reservoir::new(&online, setup.api(), &setup.store)
        .package("leanprover-community", "batteries")
        .unwrap();
    setup.server.clear();

    let offline = client(true);
    let reservoir = Reservoir::new(&offline, setup.api(), &setup.store)
        .max_age(Duration::ZERO)
        .refresh(true);
    let package = reservoir
        .package("leanprover-community", "batteries")
        .unwrap()
        .unwrap();
    assert_eq!(package.name, "batteries");

    let e = reservoir
        .versions("leanprover-community", "batteries")
        .unwrap_err();
    assert!(matches!(e, Error::Offline { .. }), "{e:?}");
    assert_eq!(e.code(), Code::OfflineMissing);
    assert_eq!(
        e.to_string(),
        format!(
            "leanprover-community/batteries: offline mode is on, and zan has no saved Reservoir answer of {}/packages/leanprover-community/batteries/versions",
            setup.api()
        )
    );
    assert!(setup.server.requests().is_empty());
}

#[test]
fn an_unknown_package() {
    let setup = Setup::new(reservoir_like);
    let http = client(false);
    let reservoir = Reservoir::new(&http, setup.api(), &setup.store);
    assert_eq!(reservoir.package("someone", "nothing").unwrap(), None);
    // Lake gives an error for the versions of an unknown package.
    let e = reservoir.versions("someone", "nothing").unwrap_err();
    assert!(matches!(e, Error::Http { .. }), "{e:?}");
    assert_eq!(e.code(), Code::RequestFailed);
    // zan saves no answer for an unknown package.
    assert_eq!(setup.cache_files(), Vec::<PathBuf>::new());

    // A 200 with a 404 error object is an unknown package too.
    let setup = Setup::new(|_| Reply::ok(NOT_FOUND.as_bytes()));
    let reservoir = Reservoir::new(&http, setup.api(), &setup.store);
    assert_eq!(reservoir.package("someone", "nothing").unwrap(), None);
    let e = reservoir.versions("someone", "nothing").unwrap_err();
    assert!(matches!(e, Error::Api { .. }), "{e:?}");
}

#[test]
fn an_error_object() {
    let setup =
        Setup::new(|_| Reply::ok(br#"{"error": {"status": 503, "message": "index rebuild"}}"#));
    let http = client(false);
    let reservoir = Reservoir::new(&http, setup.api(), &setup.store);
    let e = reservoir.package("o", "p").unwrap_err();
    assert_eq!(e.code(), Code::RequestFailed);
    assert_eq!(
        e.to_string(),
        "o/p: Reservoir lookup failed: Reservoir error (status code: 503): index rebuild"
    );
    assert_eq!(setup.cache_files(), Vec::<PathBuf>::new());
}

#[test]
fn bad_answers_are_errors_and_are_not_saved() {
    let cases: [(&str, &str); 6] = [
        ("[1", "the answer is not JSON"),
        (r#"{"name": "../x", "fullName": "o/x"}"#, "name: "),
        (
            r#"{"name": "x", "fullName": "o/x", "sources": [{"gitUrl": "ext::sh -c id"}]}"#,
            "sources[0].gitUrl: ",
        ),
        (
            r#"{"name": "x", "fullName": "o/x", "sources": [{"gitUrl": "https://u:p@h/r"}]}"#,
            "sources[0].gitUrl: ",
        ),
        (
            r#"{"name": "x", "fullName": "o/x", "sources": [{"gitUrl": "https://h/r", "defaultBranch": "-x"}]}"#,
            "sources[0].defaultBranch: ",
        ),
        (
            r#"{"name": "x", "fullName": "o/x", "sources": [{"gitUrl": "https://h/r", "subDir": "../.."}]}"#,
            "sources[0].subDir: ",
        ),
    ];
    let http = client(false);
    for (answer, reason) in cases {
        let setup = Setup::new(move |_| Reply::ok(answer.as_bytes()));
        let reservoir = Reservoir::new(&http, setup.api(), &setup.store);
        let e = reservoir.package("o", "x").unwrap_err();
        let Error::BadData { message, .. } = &e else {
            panic!("{answer}: {e:?}");
        };
        assert!(message.starts_with(reason), "{answer}: {message}");
        assert_eq!(e.code(), Code::VerifyFailed);
        assert_eq!(setup.cache_files(), Vec::<PathBuf>::new());
    }

    let setup = Setup::new(|_| Reply::ok(br#"[{"version": "0.0.0", "revision": "HEAD"}]"#));
    let reservoir = Reservoir::new(&http, setup.api(), &setup.store);
    let e = reservoir.versions("o", "x").unwrap_err();
    assert!(matches!(e, Error::BadData { .. }), "{e:?}");
}

#[test]
fn large_answers_stop_at_the_limit() {
    let setup = Setup::new(|_| {
        let mut body = br#"{"name": "x", "fullName": "o/x", "pad": ""#.to_vec();
        body.resize(body.len() + 2 * 1024 * 1024, b'a');
        body.extend_from_slice(b"\"}");
        Reply::ok(&body)
    });
    let http = client(false);
    let reservoir = Reservoir::new(&http, setup.api(), &setup.store);
    let e = reservoir.package("o", "x").unwrap_err();
    let Error::Http { source, .. } = &e else {
        panic!("{e:?}");
    };
    assert!(
        matches!(source.kind(), zan_http::ErrorKind::TooLarge(_)),
        "{source:?}"
    );
    assert_eq!(setup.cache_files(), Vec::<PathBuf>::new());
}

#[test]
fn a_bad_saved_answer_is_asked_again() {
    let setup = Setup::new(reservoir_like);
    let http = client(false);
    let reservoir = Reservoir::new(&http, setup.api(), &setup.store);
    reservoir
        .package("leanprover-community", "batteries")
        .unwrap();
    let file = setup.cache_files().remove(0);
    let text = fs::read_to_string(&file).unwrap();
    let (header, _) = text.split_once('\n').unwrap();
    // A saved answer that no longer passes the checks.
    fs::write(&file, format!("{header}\n{{\"name\": \"..\"}}")).unwrap();
    reservoir
        .package("leanprover-community", "batteries")
        .unwrap()
        .unwrap();
    assert_eq!(setup.server.requests().len(), 2);
    // Offline mode does not use it.
    fs::write(&file, format!("{header}\n{{\"name\": \"..\"}}")).unwrap();
    let offline = client(true);
    let e = Reservoir::new(&offline, setup.api(), &setup.store)
        .package("leanprover-community", "batteries")
        .unwrap_err();
    assert!(matches!(e, Error::Offline { .. }), "{e:?}");
}

#[test]
fn etag_and_not_modified() {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let setup = Setup::new(move |request| {
        if request.header("if-none-match") == Some("W/\"v1\"") {
            return Reply::status(304);
        }
        counter.fetch_add(1, Ordering::SeqCst);
        let mut reply = Reply::ok(PACKAGE.as_bytes());
        reply
            .headers
            .push(("ETag".to_owned(), "W/\"v1\"".to_owned()));
        reply
    });
    let http = client(false);
    let reservoir = Reservoir::new(&http, setup.api(), &setup.store);
    let first = reservoir.package("leanprover-community", "batteries");
    let file = setup.cache_files().remove(0);
    let saved = fs::read_to_string(&file).unwrap();
    assert!(saved.contains(r#""etag": "W/\"v1\"""#), "{saved}");

    // Make the saved answer old.
    let url = format!("{}/packages/leanprover-community/batteries", setup.api());
    let old = format!("{{\"url\": \"{url}\", \"time\": 1, \"etag\": \"W/\\\"v1\\\"\"}}");
    fs::write(&file, format!("{old}\n{PACKAGE}")).unwrap();

    let second = reservoir.package("leanprover-community", "batteries");
    assert_eq!(first.unwrap(), second.unwrap());
    let requests = setup.server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].header("if-none-match"), Some("W/\"v1\""));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    // The 304 gives the saved answer a new time and keeps the body.
    let text = fs::read_to_string(&file).unwrap();
    let (header, body) = text.split_once('\n').unwrap();
    assert_ne!(header, old);
    assert_eq!(body, PACKAGE);
}

#[test]
fn the_api_url_comes_from_the_environment() {
    let setup = Setup::new(reservoir_like);
    let base = setup.server.url("/api/");
    let api = api_url(|name| (name == "RESERVOIR_API_BASE_URL").then(|| base.clone()));
    assert_eq!(api, setup.api());
    let http = client(false);
    let reservoir = Reservoir::new(&http, api, &setup.store);
    assert!(
        reservoir
            .package("leanprover-community", "batteries")
            .unwrap()
            .is_some()
    );
    assert_eq!(setup.server.requests()[0].path, PACKAGE_PATH);

    let other = setup.server.url("/other/v1/");
    let api = api_url(|name| (name == "RESERVOIR_API_URL").then(|| other.clone()));
    assert_eq!(api, setup.server.url("/other/v1"));
}

#[test]
fn a_mirror_answers_in_place_of_the_api() {
    let setup = Setup::new(reservoir_like);
    let api = "https://up.invalid/api/v1";
    let with_mirror = |offline: bool| {
        let mut config = client(offline).config().clone();
        let url = setup.server.url("").replace("//", "//me:secret@");
        config.mirrors.add("https://up.invalid", &url).unwrap();
        Client::new(config).unwrap()
    };
    let http = with_mirror(false);
    let reservoir = Reservoir::new(&http, api, &setup.store);
    let package = reservoir.package("leanprover-community", "batteries");
    assert_eq!(package.unwrap().unwrap().name, "batteries");
    let paths: Vec<_> = setup
        .server
        .requests()
        .into_iter()
        .map(|r| r.path)
        .collect();
    assert_eq!(paths, [PACKAGE_PATH]);

    // The saved answer is an answer of the mirror, with no password.
    let files = setup.cache_files();
    assert_eq!(files.len(), 1);
    let saved = fs::read_to_string(&files[0]).unwrap();
    assert!(saved.contains(&setup.server.url(PACKAGE_PATH)), "{saved}");
    assert!(!saved.contains("secret"), "{saved}");
    let offline = with_mirror(true);
    let again = Reservoir::new(&offline, api, &setup.store);
    assert!(again.package("leanprover-community", "batteries").is_ok());
    let direct = client(true);
    let e = Reservoir::new(&direct, api, &setup.store)
        .package("leanprover-community", "batteries")
        .unwrap_err();
    assert!(matches!(e, Error::Offline { .. }), "{e:?}");

    // A package that the mirror does not have is an error, because the API
    // can have it.
    let e = reservoir.package("someone", "nothing").unwrap_err();
    assert!(matches!(e, Error::Http { .. }), "{e:?}");
    let text = format!("{:?}", e.to_diagnostic());
    assert!(text.contains("a mirror of https://up.invalid"), "{text}");
    assert!(!text.contains("secret"), "{text}");
}
