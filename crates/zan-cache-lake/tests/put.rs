//! `Putter` against a local server that acts as a small S3 service.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Reply, Request, Server};
use zan_cache_lake::{
    ARTIFACT_CONTENT_TYPE, ArtifactDescr, Artifacts, Error, LakeCache, MAPPINGS_CONTENT_TYPE,
    MappingsOutcome, Putter, Scope, Service, StagingDir,
};
use zan_hash::Hash;
use zan_http::{Client, Config, Credentials};

const REV: &str = "c10f854c9b9a25b59f38fb7c358cfac0b3ef2d39";
const PLATFORM: &str = "x86_64-unknown-linux-gnu";
const TOOLCHAIN: &str = "leanprover/lean4:v4.38.0-rc2";
const KEY_ID: &str = "AKIDPUTTEST7";
const SECRET: &str = "s3cr3tPUTTEST9";
const TOKEN: &str = "t0kenPUTTEST5";
const MAPPINGS: &[u8] = b"\"2026-03-17\"\n{\"i\":\"1\",\"o\":\"x\"}\n";

fn client() -> Client {
    Client::new(Config {
        allow_http: true,
        backoff_base: Duration::from_millis(1),
        backoff_max: Duration::from_millis(5),
        ..Config::default()
    })
    .unwrap()
}

fn credentials() -> Credentials {
    Credentials::from_user(&format!("{KEY_ID}:{SECRET}"), Some(TOKEN)).unwrap()
}

/// What the small S3 service does with a request. `None` means the usual
/// answer.
type Rule = dyn Fn(usize, &Request) -> Option<Reply> + Send + Sync;

/// A small S3 service: it keeps the objects in memory, and it knows
/// `If-None-Match: *`. A rule can answer first.
struct S3 {
    server: Server,
    objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
}

impl S3 {
    fn start() -> Self {
        Self::with_rule(|_, _| None)
    }

    fn with_rule(rule: impl Fn(usize, &Request) -> Option<Reply> + Send + Sync + 'static) -> Self {
        let objects = Arc::new(Mutex::new(BTreeMap::<String, Vec<u8>>::new()));
        let count = AtomicUsize::new(0);
        let rule: Box<Rule> = Box::new(rule);
        let server = {
            let objects = Arc::clone(&objects);
            Server::start(move |request| {
                let n = count.fetch_add(1, Ordering::SeqCst);
                if let Some(reply) = rule(n, request) {
                    return reply;
                }
                let mut objects = objects.lock().unwrap();
                let there = objects.get(&request.path).cloned();
                match request.method.as_str() {
                    "PUT" => {
                        if request.header("if-none-match") == Some("*") && there.is_some() {
                            return Reply::status(412);
                        }
                        objects.insert(request.path.clone(), request.body.clone());
                        Reply::status(200)
                    }
                    "GET" => there.map_or_else(|| Reply::status(404), |body| Reply::ok(&body)),
                    "HEAD" => Reply::status(if there.is_some() { 200 } else { 404 }),
                    _ => Reply::status(405),
                }
            })
        };
        Self { server, objects }
    }

    fn service(&self) -> Service {
        Service::s3(
            Some("test".into()),
            self.server.url("/art"),
            self.server.url("/rev"),
            false,
        )
    }

    fn revision_url(&self) -> String {
        self.service()
            .revision_url(REV, &Scope::None, PLATFORM, TOOLCHAIN)
    }

    fn revision_path(&self) -> String {
        let url = self.revision_url();
        url[url.find("/rev/").unwrap()..].to_owned()
    }

    fn put(&self, path: &str, body: &[u8]) {
        self.objects
            .lock()
            .unwrap()
            .insert(path.to_owned(), body.to_vec());
    }

    fn object(&self, path: &str) -> Option<Vec<u8>> {
        self.objects.lock().unwrap().get(path).cloned()
    }

    fn requests(&self) -> Vec<Request> {
        self.server.requests()
    }
}

/// Artifacts in a Lake cache in a temporary directory.
struct Cache {
    _tmp: tempfile::TempDir,
    lake: LakeCache,
    descrs: Vec<ArtifactDescr>,
    files: Vec<Vec<u8>>,
}

impl Cache {
    fn new(count: usize) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let cache = LakeCache::new(tmp.path().join("lake"));
        let mut descrs = Vec::new();
        let mut files = Vec::new();
        for i in 0..count {
            let bytes = format!("artifact {i}\n").repeat(i + 1).into_bytes();
            let descr = ArtifactDescr::parse(&format!("{}.olean", Hash::of_bytes(&bytes))).unwrap();
            write(&cache.artifact_path(&descr), &bytes);
            descrs.push(descr);
            files.push(bytes);
        }
        Self {
            _tmp: tmp,
            lake: cache,
            descrs,
            files,
        }
    }

    fn artifacts(&self) -> Artifacts<'_> {
        Artifacts::Cache(&self.lake)
    }
}

fn write(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn art_path(descr: &ArtifactDescr) -> String {
    format!("/art/{}.art", descr.hash)
}

fn put(s3: &S3, cache: &Cache, putter: &Putter<'_>) -> Result<zan_cache_lake::Put, Error> {
    putter.put(
        &s3.service(),
        &Scope::None,
        cache.artifacts(),
        &cache.descrs,
        MAPPINGS,
        &s3.revision_url(),
    )
}

#[test]
fn artifacts_first_then_the_mappings() {
    let s3 = S3::start();
    let cache = Cache::new(3);
    let client = client();
    let done = put(&s3, &cache, &Putter::new(&client, credentials())).unwrap();
    assert_eq!((done.artifacts, done.uploaded, done.present), (3, 3, 0));
    assert_eq!(done.bytes, cache.files.iter().map(|f| f.len() as u64).sum());
    assert_eq!(done.mappings, MappingsOutcome::Uploaded);
    for (descr, bytes) in cache.descrs.iter().zip(&cache.files) {
        assert_eq!(s3.object(&art_path(descr)).as_ref(), Some(bytes));
    }
    assert_eq!(s3.object(&s3.revision_path()).unwrap(), MAPPINGS);
    let requests = s3.requests();
    assert_eq!(requests.len(), 4);
    let last = requests.last().unwrap();
    assert_eq!(last.path, s3.revision_path());
    assert_eq!(last.header("content-type"), Some(MAPPINGS_CONTENT_TYPE));
    for request in &requests {
        assert_eq!(request.method, "PUT");
        assert_eq!(request.header("if-none-match"), Some("*"));
        assert_eq!(request.header("x-amz-security-token"), Some(TOKEN));
        let auth = request.header("authorization").unwrap();
        assert!(auth.contains(&format!("Credential={KEY_ID}/")), "{auth}");
    }
    for request in &requests[..3] {
        assert_eq!(request.header("content-type"), Some(ARTIFACT_CONTENT_TYPE));
    }
}

#[test]
fn an_artifact_that_is_there_counts_as_present() {
    let s3 = S3::start();
    let cache = Cache::new(2);
    s3.put(&art_path(&cache.descrs[0]), &cache.files[0]);
    let client = client();
    let done = put(&s3, &cache, &Putter::new(&client, credentials())).unwrap();
    assert_eq!((done.uploaded, done.present), (1, 1));
    assert_eq!(done.bytes, cache.files[1].len() as u64);
}

#[test]
fn mappings_that_are_there_stay() {
    let client = client();
    let cache = Cache::new(1);

    let s3 = S3::start();
    s3.put(&s3.revision_path(), MAPPINGS);
    let done = put(&s3, &cache, &Putter::new(&client, credentials())).unwrap();
    assert_eq!(done.mappings, MappingsOutcome::Same);

    let s3 = S3::start();
    s3.put(&s3.revision_path(), b"other");
    let done = put(&s3, &cache, &Putter::new(&client, credentials())).unwrap();
    assert_eq!(done.mappings, MappingsOutcome::Different);
    assert_eq!(s3.object(&s3.revision_path()).unwrap(), b"other");

    // The file is there, but zan may not read it.
    let s3 = S3::with_rule(|_, r| (r.method == "GET").then(|| Reply::status(403)));
    s3.put(&s3.revision_path(), b"other");
    let done = put(&s3, &cache, &Putter::new(&client, credentials())).unwrap();
    assert_eq!(done.mappings, MappingsOutcome::NotCompared { status: 403 });

    let s3 = S3::start();
    s3.put(&s3.revision_path(), b"other");
    s3.put(&art_path(&cache.descrs[0]), b"old bytes");
    let putter = Putter::new(&client, credentials()).overwrite(true);
    let done = put(&s3, &cache, &putter).unwrap();
    assert_eq!(done.mappings, MappingsOutcome::Replaced);
    assert_eq!(done.uploaded, 1);
    assert_eq!(s3.object(&s3.revision_path()).unwrap(), MAPPINGS);
    assert!(
        s3.requests()
            .iter()
            .all(|r| r.header("if-none-match").is_none())
    );
}

/// 409 means that another upload of the object is in progress.
#[test]
fn a_conflict_is_not_present() {
    let client = client();
    let cache = Cache::new(1);
    let wait = Duration::from_millis(1);
    let path = art_path(&cache.descrs[0]);

    // The other upload ends, and zan's next attempt finds the object.
    let s3 = S3::with_rule(|n, _| (n == 0).then(|| Reply::status(409)));
    let putter = Putter::new(&client, credentials()).conflict_wait(wait);
    let done = put(&s3, &cache, &putter).unwrap();
    assert_eq!(done.uploaded, 1);

    // Each attempt gets 409; then the object is there.
    let wanted = path.clone();
    let s3 = S3::with_rule(move |_, r| {
        (r.method == "PUT" && r.path == wanted).then(|| Reply::status(409))
    });
    s3.put(&path, &cache.files[0]);
    let done = put(&s3, &cache, &putter).unwrap();
    assert_eq!((done.uploaded, done.present), (0, 1));
    let methods: Vec<String> = s3.requests().iter().map(|r| r.method.clone()).collect();
    assert_eq!(methods, ["PUT", "PUT", "PUT", "HEAD", "PUT"]);

    // Each attempt gets 409, and the other upload failed.
    let wanted = path.clone();
    let s3 = S3::with_rule(move |_, r| {
        (r.method == "PUT" && r.path == wanted).then(|| Reply::status(409))
    });
    let e = put(&s3, &cache, &putter).unwrap_err();
    let Error::Uploads { failed, .. } = &e else {
        panic!("{e:?}");
    };
    assert!(matches!(failed[0].1, Error::Conflict { .. }), "{e:?}");
    assert!(s3.object(&s3.revision_path()).is_none());
}

#[test]
fn a_conflict_on_the_mappings_ends_with_a_compare() {
    let client = client();
    let cache = Cache::new(1);
    let putter = Putter::new(&client, credentials()).conflict_wait(Duration::from_millis(1));
    let s3 = S3::with_rule(|_, r| {
        (r.method == "PUT" && r.path.starts_with("/rev/")).then(|| Reply::status(409))
    });
    let e = put(&s3, &cache, &putter).unwrap_err();
    assert!(matches!(e, Error::Conflict { .. }), "{e:?}");

    let s3 = S3::with_rule(|_, r| {
        (r.method == "PUT" && r.path.starts_with("/rev/")).then(|| Reply::status(409))
    });
    s3.put(&s3.revision_path(), MAPPINGS);
    let done = put(&s3, &cache, &putter).unwrap();
    assert_eq!(done.mappings, MappingsOutcome::Same);
}

/// Some S3-like services do not know `If-None-Match`.
#[test]
fn a_service_without_conditional_requests() {
    let client = client();
    let not_implemented = [
        Reply::status(501),
        Reply {
            body: b"<Error><Code>NotImplemented</Code></Error>".to_vec(),
            ..Reply::status(400)
        },
    ];
    for refusal in not_implemented {
        let cache = Cache::new(2);
        let rule = move |_: usize, r: &Request| {
            r.header("if-none-match").is_some().then(|| refusal.clone())
        };
        let s3 = S3::with_rule(rule.clone());
        let done = put(&s3, &cache, &Putter::new(&client, credentials())).unwrap();
        assert_eq!(done.uploaded, 2);
        assert_eq!(done.mappings, MappingsOutcome::Uploaded);
        let requests = s3.requests();
        let last: Vec<&str> = requests[requests.len() - 2..]
            .iter()
            .map(|r| r.method.as_str())
            .collect();
        assert_eq!(last, ["HEAD", "PUT"]);
        assert_eq!(s3.object(&s3.revision_path()).unwrap(), MAPPINGS);

        // A mappings file that is there stays.
        let s3 = S3::with_rule(rule);
        s3.put(&s3.revision_path(), b"other");
        let done = put(&s3, &cache, &Putter::new(&client, credentials())).unwrap();
        assert_eq!(done.mappings, MappingsOutcome::Different);
        assert_eq!(s3.object(&s3.revision_path()).unwrap(), b"other");
    }
}

#[test]
fn a_redirect_is_an_error() {
    let client = client();
    let cache = Cache::new(1);
    let s3 = S3::with_rule(|_, _| Some(Reply::see_other("/elsewhere")));
    let e = put(&s3, &cache, &Putter::new(&client, credentials())).unwrap_err();
    let Error::Uploads { failed, .. } = &e else {
        panic!("{e:?}");
    };
    assert!(
        matches!(failed[0].1, Error::Redirect { status: 303, .. }),
        "{e:?}"
    );
    assert_eq!(s3.requests().len(), 1);
}

#[test]
fn nothing_goes_up_if_an_artifact_is_missing() {
    let client = client();
    let cache = Cache::new(3);
    zan_fs::remove_file(cache.lake.artifact_path(&cache.descrs[1])).unwrap();
    let s3 = S3::start();
    let e = put(&s3, &cache, &Putter::new(&client, credentials())).unwrap_err();
    assert!(
        matches!(&e, Error::Unreadable { total: 3, failed } if failed.len() == 1),
        "{e:?}"
    );
    assert!(s3.requests().is_empty());
}

#[test]
fn a_damaged_artifact_stops_the_mappings() {
    let client = client();
    let cache = Cache::new(2);
    fs::write(cache.lake.artifact_path(&cache.descrs[0]), b"damaged").unwrap();
    let s3 = S3::start();
    let e = put(&s3, &cache, &Putter::new(&client, credentials())).unwrap_err();
    let Error::Uploads { total: 2, failed } = &e else {
        panic!("{e:?}");
    };
    assert_eq!(failed.len(), 1);
    assert!(s3.object(&art_path(&cache.descrs[0])).is_none());
    assert!(s3.object(&s3.revision_path()).is_none());
}

#[test]
fn no_key_over_plain_http_and_no_upload_to_reservoir() {
    let client = client();
    let cache = Cache::new(1);
    let putter = Putter::new(&client, credentials());
    let plain = Service::s3(
        None,
        "http://cache.invalid/a",
        "http://cache.invalid/r",
        false,
    );
    let url = plain.revision_url(REV, &Scope::None, "", "");
    let e = putter
        .put(
            &plain,
            &Scope::None,
            cache.artifacts(),
            &cache.descrs,
            MAPPINGS,
            &url,
        )
        .unwrap_err();
    assert!(matches!(e, Error::PlainHttp { .. }), "{e:?}");
    let reservoir = Service::reservoir("https://reservoir.invalid/api/v1");
    let e = putter
        .put(
            &reservoir,
            &Scope::None,
            cache.artifacts(),
            &cache.descrs,
            MAPPINGS,
            &url,
        )
        .unwrap_err();
    assert!(e.to_string().contains("Reservoir"), "{e}");
}

#[test]
fn a_staging_directory() {
    let client = client();
    let cache = Cache::new(2);
    let tmp = tempfile::tempdir().unwrap();
    for (descr, bytes) in cache.descrs.iter().zip(&cache.files) {
        write(&tmp.path().join(descr.file_name()), bytes);
    }
    let staging = StagingDir::open(tmp.path()).unwrap();
    let s3 = S3::start();
    let done = Putter::new(&client, credentials())
        .put(
            &s3.service(),
            &Scope::None,
            Artifacts::Staging(&staging),
            &cache.descrs,
            MAPPINGS,
            &s3.revision_url(),
        )
        .unwrap();
    assert_eq!(done.uploaded, 2);
}

/// The server puts the key ID in its error body. The error has only the
/// code and the message, and neither has the key.
#[test]
fn errors_do_not_show_the_key() {
    let client = client();
    let cache = Cache::new(1);
    let s3 = S3::with_rule(|_, _| {
        Some(Reply {
            body: format!(
                "<Error><Code>InvalidAccessKeyId {KEY_ID}</Code>\
                 <Message>The key {KEY_ID} with {SECRET} and {TOKEN} is not known</Message>\
                 <AWSAccessKeyId>{KEY_ID}</AWSAccessKeyId></Error>"
            )
            .into_bytes(),
            ..Reply::status(403)
        })
    });
    let e = put(&s3, &cache, &Putter::new(&client, credentials())).unwrap_err();
    let diagnostic = e.to_diagnostic();
    let mut text = format!("{e}\n{e:?}\n{}", diagnostic.message());
    for line in diagnostic.causes().iter().chain(diagnostic.hints()) {
        text.push('\n');
        text.push_str(line);
    }
    assert!(text.contains("403"), "{text}");
    for secret in [KEY_ID, SECRET, TOKEN] {
        assert!(!text.contains(secret), "{secret} in {text}");
    }
}
