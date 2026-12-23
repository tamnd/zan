//! Exit criterion 1.5 of v0.1.0: 200 runs of `get` in a row, against a
//! local server that fails 1% of the requests and is slow for 5% of them.
//! Each run must get every file.

#![cfg(unix)]

mod common;

use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::Duration;

use common::server::{Reply, Server, noise};
use zan_cache_mathlib::location::{CANONICAL_REPO, Settings};
use zan_cache_mathlib::{Context, Leantar, Options, Project, get};
use zan_http::{Client, Config};

const TOOLCHAIN: &str = "leanprover/lean4:v4.36.0\n";
const MODULES: usize = 50;
const RUNS: usize = 200;
const PREFIX: &str = "/mathlib4-master/f/";

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// The `.ltar` file that the server gives for `name`: a header and 4 KiB
/// of bytes that depend on the name.
fn ltar(name: &str) -> Vec<u8> {
    let seed = name
        .bytes()
        .fold(7_u64, |h, b| h.wrapping_mul(31).wrapping_add(u64::from(b)));
    let mut bytes = b"LTR3".to_vec();
    bytes.extend_from_slice(&seed.to_le_bytes());
    bytes.extend(noise(4096, seed));
    bytes
}

/// A number from 0 to 9,999 for the request with index `n`.
fn draw(n: usize) -> u64 {
    let mut x = (n as u64).wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    (x ^ (x >> 31)) % 10_000
}

/// The reply to request `n` for `body`. 1% of the replies fail: a 500, a
/// 503, a 429 with `Retry-After`, a connection that closes before the
/// body, or a body that stops half way. 5% of the replies wait 20 ms
/// before the body.
fn reply(n: usize, body: &[u8]) -> Reply {
    let r = draw(n);
    match r {
        0..20 => Reply::status(500),
        20..40 => Reply::status(503),
        40..60 => Reply::status(429).header("Retry-After", "0"),
        60..80 => Reply::ok(body).cut(0),
        80..100 => Reply::ok(body).cut(body.len() / 2),
        100..600 => Reply::ok(body).pause(0, Duration::from_millis(20)),
        _ => Reply::ok(body),
    }
}

#[test]
fn two_hundred_runs_with_faults_get_every_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("proj");
    let entry = r#"{"url": "https://github.com/x/mathlib", "type": "git", "subDir": null, "scope": "x", "rev": "1111111111111111111111111111111111111111", "name": "mathlib", "manifestFile": "lake-manifest.json", "inputRev": "main", "inherited": false, "configFile": "lakefile.lean"}"#;
    write(&root.join("lakefile.lean"), "require mathlib\n");
    write(&root.join("lean-toolchain"), TOOLCHAIN);
    write(
        &root.join("lake-manifest.json"),
        &format!(
            r#"{{"version": "1.1.0", "packagesDir": ".lake/packages", "packages": [{entry}], "name": "proj", "lakeDir": ".lake"}}"#
        ),
    );
    let mathlib = root.join(".lake/packages/mathlib");
    write(&mathlib.join("lakefile.lean"), "-- Mathlib\n");
    write(&mathlib.join("lean-toolchain"), TOOLCHAIN);
    write(
        &mathlib.join("lake-manifest.json"),
        r#"{"version": "1.1.0", "packagesDir": ".lake/packages", "packages": [], "name": "mathlib", "lakeDir": ".lake"}"#,
    );
    let mut top = String::new();
    for i in 0..MODULES {
        writeln!(top, "import Mathlib.M{i}").unwrap();
        write(
            &mathlib.join(format!("Mathlib/M{i}.lean")),
            &format!("def m{i} := {i}\n"),
        );
    }
    write(&mathlib.join("Mathlib.lean"), &top);
    zan_cache_mathlib::key::sample::write(&mathlib, 5).unwrap();
    let leantar = dir.path().join("leantar");
    write(&leantar, "#!/bin/sh\ncat > /dev/null\n");
    fs::set_permissions(&leantar, fs::Permissions::from_mode(0o755)).unwrap();
    let cache = dir.path().join("cache");

    let server = Server::start(|n, request| match request.path.strip_prefix(PREFIX) {
        Some(name) => reply(n, &ltar(name)),
        None => Reply::status(404),
    });
    let base = server.url("");
    let (settings, _) =
        Settings::from_lookup(|name| (name == "MATHLIB_CACHE_BASE_URL").then(|| base.clone()))
            .unwrap();
    let client = Client::new(Config {
        allow_http: true,
        backoff_base: Duration::from_millis(1),
        backoff_max: Duration::from_millis(5),
        ..Config::default()
    })
    .unwrap();
    let cx = Context {
        client: &client,
        cache_dir: cache.clone(),
        staging: None,
        leantar: Leantar::at(leantar),
        settings,
        hash_dir: None,
        shared: None,
    };
    let project = Project::open(&root).unwrap();
    let options = Options {
        force_download: true,
        unpack: true,
        repo: Some(CANONICAL_REPO.to_owned()),
        ..Options::default()
    };

    for run in 0..RUNS {
        let summary =
            get(&project, &options, &cx, &|_| {}).unwrap_or_else(|e| panic!("run {run}: {e}"));
        assert_eq!(summary.modules, MODULES + 1, "run {run}");
        assert_eq!(summary.downloaded, MODULES + 1, "run {run}");
        assert_eq!(summary.missing, 0, "run {run}");
        assert_eq!(summary.unpacked, MODULES + 1, "run {run}");
        // Each file in the cache is whole, and no partial file stays.
        let mut names = HashSet::new();
        for file in fs::read_dir(&cache).unwrap() {
            let file = file.unwrap();
            let name = file.file_name().into_string().unwrap();
            assert_eq!(fs::read(file.path()).unwrap(), ltar(&name), "run {run}");
            names.insert(name);
        }
        assert_eq!(names.len(), MODULES + 1, "run {run}");
    }

    // The faults happened: about 1% of the requests failed.
    let requests = server.requests().len();
    let failed = (0..requests).filter(|n| draw(*n) < 100).count();
    assert!(requests > RUNS * (MODULES + 1), "{requests}");
    assert!(failed > 50, "{failed} of {requests}");
}
