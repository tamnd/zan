//! `Getter` against a local HTTP server.

mod common;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Reply, Request, Server};
use zan_cache_lake::{
    ArtifactDescr, Error, Getter, LakeCache, RevisionQuery, Scope, Service, toolchain_dir,
};
use zan_hash::Hash;
use zan_http::{Client, Config};
use zan_store::Store;

const REV: &str = "c10f854c9b9a25b59f38fb7c358cfac0b3ef2d39";
const PLATFORM: &str = "x86_64-unknown-linux-gnu";
const TOOLCHAIN: &str = "leanprover/lean4:v4.38.0-rc2";

fn client() -> Client {
    Client::new(Config {
        allow_http: true,
        backoff_base: Duration::from_millis(1),
        backoff_max: Duration::from_millis(5),
        ..Config::default()
    })
    .unwrap()
}

/// Artifacts with their Lake hashes.
struct Artifacts {
    files: BTreeMap<Hash, Vec<u8>>,
}

impl Artifacts {
    fn new(count: usize) -> Self {
        let files = (0..count)
            .map(|i| {
                let bytes = format!("artifact {i}\n").repeat(i + 1).into_bytes();
                (Hash::of_bytes(&bytes), bytes)
            })
            .collect();
        Self { files }
    }

    fn hashes(&self) -> Vec<Hash> {
        self.files.keys().copied().collect()
    }

    /// A mappings file. Each artifact is the output of one input hash.
    fn mappings(&self, exts: &[&str]) -> String {
        let mut text = "\"2026-03-17\"\n".to_owned();
        for (i, hash) in self.files.keys().enumerate() {
            let ext = exts[i % exts.len()];
            let name = if ext.is_empty() {
                hash.to_string()
            } else {
                format!("{hash}.{ext}")
            };
            let _ = writeln!(text, "[\"{:016x}\",\"{name}\"]", i + 1);
        }
        text
    }

    /// The bytes of `/<prefix>/<hash>.art`.
    fn serve(&self, path: &str) -> Option<Vec<u8>> {
        let name = path.rsplit('/').next()?;
        let hash = Hash::parse_hex(name.strip_suffix(".art")?)?;
        self.files.get(&hash).cloned()
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: std::path::PathBuf,
    store: Store,
    client: Client,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_owned();
        let store = Store::open(root.join("store")).unwrap();
        Self {
            _dir: dir,
            root,
            store,
            client: client(),
        }
    }

    fn cache(&self) -> LakeCache {
        LakeCache::new(self.root.join("lake"))
    }

    fn getter(&self) -> Getter<'_> {
        Getter::new(&self.client, &self.store, self.cache())
    }
}

fn query(scope: Scope) -> RevisionQuery {
    RevisionQuery {
        rev: REV.to_owned(),
        scope,
        package: "mathlib".to_owned(),
        platform: PLATFORM.to_owned(),
        toolchain: TOOLCHAIN.to_owned(),
    }
}

fn s3(server: &Server) -> Service {
    Service::s3(
        Some("mathlib".into()),
        server.url("/artifacts"),
        server.url("/revisions"),
        true,
    )
}

fn count(server: &Server, f: impl Fn(&Request) -> bool) -> usize {
    server.requests().iter().filter(|r| f(r)).count()
}

#[test]
fn s3_get_end_to_end() {
    let artifacts = Arc::new(Artifacts::new(5));
    let mappings = artifacts.mappings(&["ltar", "olean"]);
    let tc = toolchain_dir(TOOLCHAIN);
    let rev_path = format!("/revisions/mathlib4/mathlib/{tc}/{REV}.jsonl");
    let server = {
        let artifacts = Arc::clone(&artifacts);
        let body = format!("\n{mappings}\n\n");
        Server::start(move |r| {
            if r.path == rev_path {
                Reply::ok(body.as_bytes())
            } else if let Some(bytes) = r
                .path
                .strip_prefix("/artifacts/")
                .and_then(|p| artifacts.serve(p))
            {
                Reply::ok(&bytes)
            } else {
                Reply::status(404)
            }
        })
    };
    let fx = Fixture::new();
    let getter = fx.getter();
    let service = s3(&server);
    let scope = Scope::Str(format!("mathlib4/mathlib/{tc}"));

    let fetched = getter
        .fetch_revision(&service, &query(scope.clone()))
        .unwrap()
        .unwrap();
    assert!(fetched.downloaded);
    assert!(
        fetched.loaded.warnings.is_empty(),
        "{:?}",
        fetched.loaded.warnings
    );
    assert_eq!(fetched.loaded.map.len(), 5);
    assert_eq!(
        fetched.path,
        fx.root.join(format!("lake/revisions/mathlib/{REV}.jsonl"))
    );
    // The file is the body without the blank lines around it.
    let written = fs::read_to_string(&fetched.path).unwrap();
    assert_eq!(written, mappings.trim_ascii());
    let object = fetched.object.unwrap();
    assert_eq!(
        fs::read_to_string(fx.store.object_path(&object, false)).unwrap(),
        written
    );

    let files = getter
        .write_outputs(&service, "mathlib", &scope, &fetched.loaded.map)
        .unwrap();
    assert_eq!(files, 5);
    let (input, data) = fetched.loaded.map.iter().next().unwrap();
    let outputs = fx.cache().outputs_path("mathlib", input).unwrap();
    assert_eq!(
        fs::read_to_string(outputs).unwrap(),
        LakeCache::outputs_json(data, Some("mathlib"), &scope, "2026-02-25")
    );

    let descrs = fetched.loaded.map.descriptors().unwrap();
    let done = getter.download(&service, &scope, &descrs).unwrap();
    assert_eq!(done.wanted, 5);
    assert_eq!(done.present, 0);
    assert_eq!(done.placed, 5);
    let total: usize = artifacts.files.values().map(Vec::len).sum();
    assert_eq!(done.bytes, total as u64);
    for descr in &descrs {
        let path = fx.cache().artifact_path(descr);
        assert_eq!(&fs::read(&path).unwrap(), &artifacts.files[&descr.hash]);
    }
    let art = |r: &Request| r.path.starts_with("/artifacts/mathlib4/mathlib/");
    assert_eq!(count(&server, art), 5);

    // A second run uses the local files and sends no request.
    server.clear();
    let again = getter
        .fetch_revision(&service, &query(scope.clone()))
        .unwrap()
        .unwrap();
    assert!(!again.downloaded);
    assert_eq!(again.loaded.map, fetched.loaded.map);
    let done = getter.download(&service, &scope, &descrs).unwrap();
    assert_eq!((done.present, done.placed, done.bytes), (5, 0, 0));
    assert!(server.requests().is_empty());

    // With force, zan downloads everything again.
    let forced = fx.getter().force(true);
    assert!(
        forced
            .fetch_revision(&service, &query(scope.clone()))
            .unwrap()
            .unwrap()
            .downloaded
    );
    let done = forced.download(&service, &scope, &descrs).unwrap();
    assert_eq!((done.present, done.placed), (0, 5));
    assert_eq!(count(&server, art), 5);
}

#[test]
fn reservoir_get_uses_one_post_for_the_urls() {
    let artifacts = Arc::new(Artifacts::new(3));
    let mappings = artifacts.mappings(&["olean"]);
    let server = {
        let artifacts = Arc::clone(&artifacts);
        let addr = Arc::new(Mutex::new(String::new()));
        let server_addr = Arc::clone(&addr);
        let server = Server::start(move |r| {
            let base = server_addr.lock().unwrap().clone();
            let path = r.path.as_str();
            if path.starts_with("/api/v1/packages/leanprover-community/batteries/build-outputs?") {
                Reply::see_other(&format!("{base}/cdn/revision.jsonl"))
            } else if path == "/cdn/revision.jsonl" {
                Reply::ok(mappings.as_bytes())
            } else if path == "/api/v1/packages/leanprover-community/batteries/artifacts" {
                let hashes: Vec<String> = String::from_utf8(r.body.clone())
                    .unwrap()
                    .trim_matches(['[', ']'])
                    .split(',')
                    .map(|h| h.trim_matches('"').to_owned())
                    .collect();
                let urls: Vec<String> = hashes
                    .iter()
                    .map(|h| format!("\"{base}/cdn/{h}.art?sig=1\""))
                    .collect();
                Reply::ok(format!("{{\"data\": [{}]}}", urls.join(",")).as_bytes())
            } else if let Some(bytes) = path
                .strip_prefix("/cdn/")
                .and_then(|p| p.split_once('?'))
                .and_then(|(p, _)| artifacts.serve(p))
            {
                Reply::ok(&bytes)
            } else {
                Reply::status(404)
            }
        });
        *addr.lock().unwrap() = server.url("");
        server
    };
    let fx = Fixture::new();
    let getter = fx.getter();
    let service = Service::reservoir(server.url("/api/v1"));
    let scope = Scope::Str("leanprover-community/batteries".into());
    let mut q = query(scope.clone());
    q.package = "batteries".into();

    let fetched = getter.fetch_revision(&service, &q).unwrap().unwrap();
    assert_eq!(fetched.loaded.map.len(), 3);
    let descrs = fetched.loaded.map.descriptors().unwrap();
    let done = getter.download(&service, &scope, &descrs).unwrap();
    assert_eq!(done.placed, 3);

    let requests = server.requests();
    let lookup = &requests[0];
    assert_eq!(lookup.method, "GET");
    assert_eq!(
        lookup.path,
        format!(
            "/api/v1/packages/leanprover-community/batteries/build-outputs?rev={REV}\
             &platform={PLATFORM}&toolchain=leanprover%2Flean4%3Av4.38.0-rc2"
        )
    );
    assert_eq!(lookup.header("x-reservoir-api-version"), Some("1.0.0"));
    assert_eq!(lookup.header("x-lake-registry-api-version"), Some("0.1.0"));
    let posts: Vec<&Request> = requests.iter().filter(|r| r.method == "POST").collect();
    assert_eq!(posts.len(), 1);
    let post = posts[0];
    assert_eq!(post.header("content-type"), Some("application/json"));
    assert_eq!(post.header("x-reservoir-api-version"), Some("1.0.0"));
    let want: Vec<String> = artifacts
        .hashes()
        .iter()
        .map(|h| format!("\"{h}\""))
        .collect();
    assert_eq!(
        String::from_utf8(post.body.clone()).unwrap(),
        format!("[{}]", want.join(","))
    );
    assert_eq!(
        count(&server, |r| r.path.starts_with("/cdn/")
            && r.path.contains(".art")),
        3
    );
}

#[test]
fn reservoir_splits_the_url_request_on_413() {
    let artifacts = Arc::new(Artifacts::new(5));
    let server = {
        let artifacts = Arc::clone(&artifacts);
        let addr = Arc::new(Mutex::new(String::new()));
        let server_addr = Arc::clone(&addr);
        let server = Server::start(move |r| {
            let base = server_addr.lock().unwrap().clone();
            if r.method == "POST" {
                let body = String::from_utf8(r.body.clone()).unwrap();
                let hashes: Vec<&str> = body
                    .trim_matches(['[', ']'])
                    .split(',')
                    .map(|h| h.trim_matches('"'))
                    .collect();
                if hashes.len() > 2 {
                    return Reply::status(413);
                }
                let urls: Vec<String> = hashes
                    .iter()
                    .map(|h| format!("\"{base}/cdn/{h}.art\""))
                    .collect();
                Reply::ok(format!("[{}]", urls.join(",")).as_bytes())
            } else if let Some(bytes) = r
                .path
                .strip_prefix("/cdn/")
                .and_then(|p| artifacts.serve(p))
            {
                Reply::ok(&bytes)
            } else {
                Reply::status(404)
            }
        });
        *addr.lock().unwrap() = server.url("");
        server
    };
    let fx = Fixture::new();
    let service = Service::reservoir(server.url("/api/v1"));
    let scope = Scope::Repo("o/r".into());
    let descrs: Vec<ArtifactDescr> = artifacts
        .hashes()
        .into_iter()
        .map(ArtifactDescr::art)
        .collect();
    let done = fx.getter().download(&service, &scope, &descrs).unwrap();
    assert_eq!(done.placed, 5);
    let posts: Vec<usize> = server
        .requests()
        .iter()
        .filter(|r| r.method == "POST")
        .map(|r| r.body.split(|&b| b == b',').count())
        .collect();
    assert_eq!(posts, [5, 2, 2, 1]);
    assert!(
        server
            .requests()
            .iter()
            .filter(|r| r.method == "POST")
            .all(|r| r.path == "/api/v1/repositories/o/r/artifacts")
    );
}

#[test]
fn reservoir_url_count_must_match() {
    let server = Server::start(|r| {
        if r.method == "POST" {
            Reply::ok(b"{\"data\": [\"http://x/a\"]}")
        } else {
            Reply::status(404)
        }
    });
    let fx = Fixture::new();
    let service = Service::reservoir(server.url("/api/v1"));
    let descrs = [ArtifactDescr::art(Hash(1)), ArtifactDescr::art(Hash(2))];
    let err = fx
        .getter()
        .download(&service, &Scope::Str("o/p".into()), &descrs)
        .unwrap_err();
    assert!(matches!(err, Error::BadData { .. }), "{err:?}");
    assert!(err.to_string().ends_with("expected 2 URLs, got 1"), "{err}");
}

#[test]
fn a_missing_revision_is_none_and_other_errors_fail() {
    let server = Server::start(|r| {
        if r.path.contains("broken") {
            Reply::status(400)
        } else {
            Reply::status(404)
        }
    });
    let fx = Fixture::new();
    let service = s3(&server);
    assert!(
        fx.getter()
            .fetch_revision(&service, &query(Scope::Str("a".into())))
            .unwrap()
            .is_none()
    );
    let err = fx
        .getter()
        .fetch_revision(&service, &query(Scope::Str("broken".into())))
        .unwrap_err();
    assert!(matches!(err, Error::Http(_)), "{err:?}");
    assert!(!fx.root.join("lake/revisions").exists());
}

#[test]
fn fetch_first_takes_the_first_revision_in_order() {
    let server = Server::start(|r| {
        // Revisions 3 and 9 have outputs. Revision 3 must win.
        if r.path.ends_with("/r3.jsonl") || r.path.ends_with("/r9.jsonl") {
            Reply::ok(b"\"2026-03-17\"\n[\"0000000000000001\",\"0000000000000002.olean\"]")
        } else {
            Reply::status(404)
        }
    });
    let fx = Fixture::new();
    let service = s3(&server);
    let queries: Vec<RevisionQuery> = (0..12)
        .map(|i| RevisionQuery {
            rev: format!("r{i}"),
            ..query(Scope::Str("s".into()))
        })
        .collect();
    let (index, fetched) = fx
        .getter()
        .fetch_first(&service, &queries)
        .unwrap()
        .unwrap();
    assert_eq!(index, 3);
    assert!(fetched.path.ends_with("r3.jsonl"));
    // Only the first window of 8 was asked for.
    assert_eq!(server.requests().len(), 8);
    assert!(
        fx.getter()
            .fetch_first(&service, &queries[4..8])
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_wrong_hash_is_downloaded_again_then_refused() {
    let good = b"good bytes".to_vec();
    let hash = Hash::of_bytes(&good);
    let calls = Arc::new(AtomicUsize::new(0));
    let server = {
        let calls = Arc::clone(&calls);
        Server::start(move |r| {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            if r.path.contains("/flaky/") && n > 0 {
                Reply::ok(&good)
            } else {
                Reply::ok(b"bad bytes")
            }
        })
    };
    let fx = Fixture::new();
    let service = s3(&server);
    let descrs = [ArtifactDescr::art(hash)];

    // The first answer is bad and the second is good.
    let done = fx
        .getter()
        .download(&service, &Scope::Str("flaky".into()), &descrs)
        .unwrap();
    assert_eq!(done.placed, 1);
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // Each answer is bad: 3 tries, then an error, and no file.
    calls.store(0, Ordering::SeqCst);
    let fx = Fixture::new();
    let err = fx
        .getter()
        .download(&service, &Scope::Str("bad".into()), &descrs)
        .unwrap_err();
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    let Error::Downloads { total, failed } = &err else {
        panic!("{err:?}");
    };
    assert_eq!(*total, 1);
    assert!(matches!(failed[0].1, Error::Mismatch { expected, .. } if expected == hash));
    assert_eq!(err.code(), zan_errors::Code::VerifyFailed);
    assert!(!fx.cache().artifact_path(&descrs[0]).exists());
}

#[test]
fn a_failed_artifact_does_not_stop_the_others() {
    let artifacts = Arc::new(Artifacts::new(3));
    let server = {
        let artifacts = Arc::clone(&artifacts);
        Server::start(move |r| match artifacts.serve(&r.path) {
            Some(bytes) => Reply::ok(&bytes),
            None => Reply::status(404),
        })
    };
    let fx = Fixture::new();
    let mut descrs: Vec<ArtifactDescr> = artifacts
        .hashes()
        .into_iter()
        .map(ArtifactDescr::art)
        .collect();
    descrs.push(ArtifactDescr::art(Hash(7)));
    let err = fx
        .getter()
        .download(&s3(&server), &Scope::None, &descrs)
        .unwrap_err();
    let Error::Downloads { total, failed } = &err else {
        panic!("{err:?}");
    };
    assert_eq!((*total, failed.len()), (4, 1));
    assert_eq!(failed[0].0, ArtifactDescr::art(Hash(7)));
    assert_eq!(err.to_string(), "failed to download 1 of 4 artifacts");
    for descr in &descrs[..3] {
        assert!(fx.cache().artifact_path(descr).exists());
    }
}

#[test]
fn a_second_name_for_a_hash_is_made_from_the_first() {
    let bytes = b"same bytes".to_vec();
    let hash = Hash::of_bytes(&bytes);
    let server = Server::start(|_| Reply::status(500));
    let fx = Fixture::new();
    let first = ArtifactDescr::parse(&format!("{hash}.olean")).unwrap();
    let second = ArtifactDescr::parse(&format!("{hash}.olean.server")).unwrap();
    let path = fx.cache().artifact_path(&first);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, &bytes).unwrap();
    let done = fx
        .getter()
        .download(&s3(&server), &Scope::None, &[first, second.clone()])
        .unwrap();
    assert_eq!((done.present, done.placed, done.bytes), (1, 1, 0));
    assert_eq!(fs::read(fx.cache().artifact_path(&second)).unwrap(), bytes);
    assert!(server.requests().is_empty());
}

#[cfg(unix)]
#[test]
fn executables_are_executable_store_objects() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

    let artifacts = Arc::new(Artifacts::new(2));
    let server = {
        let artifacts = Arc::clone(&artifacts);
        Server::start(move |r| match artifacts.serve(&r.path) {
            Some(bytes) => Reply::ok(&bytes),
            None => Reply::status(404),
        })
    };
    let fx = Fixture::new();
    let hashes = artifacts.hashes();
    let exe = ArtifactDescr::parse(&hashes[0].to_string()).unwrap();
    let lib = ArtifactDescr::parse(&format!("{}.so", hashes[1])).unwrap();
    assert!(exe.is_exec());
    fx.getter()
        .download(&s3(&server), &Scope::None, &[exe.clone(), lib.clone()])
        .unwrap();
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&fx.cache().artifact_path(&exe)), 0o555);
    assert_eq!(mode(&fx.cache().artifact_path(&lib)), 0o444);
}

#[cfg(unix)]
#[test]
fn macos_programs_and_libraries_are_not_hard_links() {
    use std::os::unix::fs::MetadataExt as _;

    let artifacts = Arc::new(Artifacts::new(4));
    let server = {
        let artifacts = Arc::clone(&artifacts);
        Server::start(move |r| match artifacts.serve(&r.path) {
            Some(bytes) => Reply::ok(&bytes),
            None => Reply::status(404),
        })
    };
    let fx = Fixture::new();
    let hashes = artifacts.hashes();
    let exe = ArtifactDescr::parse(&hashes[0].to_string()).unwrap();
    let so = ArtifactDescr::parse(&format!("{}.so", hashes[1])).unwrap();
    let dylib = ArtifactDescr::parse(&format!("{}.dylib", hashes[2])).unwrap();
    let olean = ArtifactDescr::parse(&format!("{}.olean", hashes[3])).unwrap();
    let all = [exe.clone(), so.clone(), dylib.clone(), olean.clone()];
    fx.getter()
        .download(&s3(&server), &Scope::None, &all)
        .unwrap();
    let links = |d: &ArtifactDescr| fs::metadata(fx.cache().artifact_path(d)).unwrap().nlink();
    let loaded = if cfg!(target_os = "macos") { 1 } else { 2 };
    assert_eq!(links(&exe), loaded);
    assert_eq!(links(&so), loaded);
    assert_eq!(links(&dylib), loaded);
    assert_eq!(links(&olean), 2);
    for (descr, hash) in all.iter().zip(&hashes) {
        let bytes = &artifacts.files[hash];
        assert_eq!(&fs::read(fx.cache().artifact_path(descr)).unwrap(), bytes);
    }
}

#[test]
fn an_empty_list_sends_nothing() {
    let server = Server::start(|_| Reply::status(500));
    let fx = Fixture::new();
    let done = fx
        .getter()
        .download(&s3(&server), &Scope::None, &[])
        .unwrap();
    assert_eq!(done, zan_cache_lake::Downloaded::default());
    assert!(server.requests().is_empty());
}

#[test]
fn unsafe_names_are_refused() {
    let server = Server::start(|_| Reply::status(500));
    let fx = Fixture::new();
    let mut q = query(Scope::None);
    q.rev = "../x".into();
    let err = fx.getter().fetch_revision(&s3(&server), &q).unwrap_err();
    assert_eq!(
        err.to_string(),
        "the revision `../x` cannot be used as a file name"
    );
    assert_eq!(err.code(), zan_errors::Code::SettingInvalid);
    assert!(server.requests().is_empty());
}

/// A mirror has the artifacts at their own URLs, so zan does not ask for
/// the signed URLs of the upstream storage.
#[test]
fn a_mirror_of_reservoir_serves_the_files() {
    let artifacts = Arc::new(Artifacts::new(3));
    let mappings = artifacts.mappings(&["olean"]);
    let wrong = artifacts.hashes()[1];
    let server_with = |bad: bool| {
        let artifacts = Arc::clone(&artifacts);
        let mappings = mappings.clone();
        Server::start(move |r| {
            let base = "/m/api/v1/packages/leanprover-community/batteries";
            let Some(path) = r.path.strip_prefix(base) else {
                return Reply::status(404);
            };
            if path.starts_with("/build-outputs?") {
                return Reply::ok(mappings.as_bytes());
            }
            match path
                .strip_prefix("/artifacts/")
                .and_then(|p| artifacts.serve(p))
            {
                Some(mut bytes) => {
                    if bad && path.contains(&wrong.to_string()) {
                        bytes[0] ^= 1;
                    }
                    Reply::ok(&bytes)
                }
                None => Reply::status(404),
            }
        })
    };
    for bad in [false, true] {
        let server = server_with(bad);
        let mut fx = Fixture::new();
        let mut config = fx.client.config().clone();
        config
            .mirrors
            .add("https://reservoir.invalid", &server.url("/m"))
            .unwrap();
        fx.client = Client::new(config).unwrap();
        let getter = fx.getter();
        let service = Service::reservoir("https://reservoir.invalid/api/v1");
        let scope = Scope::Str("leanprover-community/batteries".into());
        let mut q = query(scope.clone());
        q.package = "batteries".into();
        let fetched = getter.fetch_revision(&service, &q).unwrap().unwrap();
        let descrs = fetched.loaded.map.descriptors().unwrap();
        let result = getter.download(&service, &scope, &descrs);
        assert_eq!(count(&server, |r| r.method != "GET"), 0);
        if !bad {
            assert_eq!(result.unwrap().placed, 3);
            assert_eq!(server.requests().len(), 4);
            continue;
        }
        let Err(Error::Downloads { failed, .. }) = result else {
            panic!("{result:?}");
        };
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].0.hash, wrong);
        assert!(matches!(failed[0].1, Error::Mismatch { .. }), "{failed:?}");
        assert!(!fx.cache().artifact_path(&failed[0].0).exists());
    }
}
