//! `zan cache put` and `zan cache put-staged` against a small S3 service
//! on loopback. No test uses another computer.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::thread;

use zan_hash::Hash;

const BIN: &str = env!("CARGO_BIN_EXE_zan");
const SCHEMA: &str = "2026-03-17";
const OLEAN: &[u8] = b"olean bytes";
const ILEAN: &[u8] = b"ilean bytes";
const TOOLCHAIN: &str = "leanprover/lean4:v4.38.0-rc2";
const PLATFORM: &str = "x86_64-unknown-linux-gnu";
/// A made-up key. No service knows it.
const KEY_ID: &str = "AKIDZANLEAKTEST4";
const SECRET: &str = "zanSecretLeakTest8";
const TOKEN: &str = "zanTokenLeakTest2";

/// One request that the service received.
#[derive(Debug, Clone)]
struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

type Objects = Arc<Mutex<BTreeMap<String, Vec<u8>>>>;

/// A small S3 service on `127.0.0.1`. It keeps the objects in memory, and
/// it knows `If-None-Match: *`. With `refuse`, it answers each request
/// with 403 and this body.
struct S3 {
    addr: SocketAddr,
    objects: Objects,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl S3 {
    fn start(refuse: Option<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let objects = Objects::default();
        let requests = Arc::new(Mutex::new(Vec::new()));
        {
            let objects = Arc::clone(&objects);
            let requests = Arc::clone(&requests);
            thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { continue };
                    let objects = Arc::clone(&objects);
                    let requests = Arc::clone(&requests);
                    let refuse = refuse.clone();
                    thread::spawn(move || serve(stream, &objects, &requests, refuse.as_deref()));
                }
            });
        }
        Self {
            addr,
            objects,
            requests,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    fn object(&self, path: &str) -> Option<Vec<u8>> {
        self.objects.lock().unwrap().get(path).cloned()
    }

    fn put(&self, path: &str, body: &[u8]) {
        self.objects
            .lock()
            .unwrap()
            .insert(path.to_owned(), body.to_vec());
    }

    fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

fn serve(
    stream: TcpStream,
    objects: &Objects,
    requests: &Mutex<Vec<Request>>,
    refuse: Option<&str>,
) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut stream = stream;
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    let length = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let request = Request {
        method,
        path,
        headers,
        body,
    };
    requests.lock().unwrap().push(request.clone());
    let (status, body) = answer(&request, objects, refuse);
    let head = format!(
        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    if request.method != "HEAD" {
        let _ = stream.write_all(&body);
    }
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

fn answer(request: &Request, objects: &Objects, refuse: Option<&str>) -> (u16, Vec<u8>) {
    if let Some(body) = refuse {
        return (403, body.as_bytes().to_vec());
    }
    let mut objects = objects.lock().unwrap();
    let there = objects.get(&request.path).cloned();
    match request.method.as_str() {
        "PUT" if request.header("if-none-match") == Some("*") && there.is_some() => {
            (412, Vec::new())
        }
        "PUT" => {
            objects.insert(request.path.clone(), request.body.clone());
            (200, Vec::new())
        }
        "GET" | "HEAD" => there.map_or((404, Vec::new()), |body| (200, body)),
        _ => (405, Vec::new()),
    }
}

/// A Git project `demo` with a commit, a Lake cache with two artifacts,
/// and the mappings that name them.
struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let project = root.join("project");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(root.join("home")).unwrap();
        fs::write(project.join("lean-toolchain"), format!("{TOOLCHAIN}\n")).unwrap();
        fs::write(project.join("lakefile.toml"), "name = \"demo\"\n").unwrap();
        fs::write(project.join(".gitignore"), "mappings.jsonl\nstaging/\n").unwrap();
        let artifacts = root.join("lake/artifacts");
        fs::create_dir_all(&artifacts).unwrap();
        fs::write(artifacts.join(format!("{}.olean", hash(OLEAN))), OLEAN).unwrap();
        fs::write(artifacts.join(format!("{}.ilean", hash(ILEAN))), ILEAN).unwrap();
        fs::write(project.join("mappings.jsonl"), mappings()).unwrap();
        let f = Self { _tmp: tmp, root };
        f.git(&["init", "-q"]);
        f.git(&["add", "."]);
        f.git(&["commit", "-q", "-m", "first"]);
        f
    }

    fn project(&self) -> PathBuf {
        self.root.join("project")
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .current_dir(self.project())
            .env("GIT_CONFIG_GLOBAL", self.root.join("home/.gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", stderr(&out));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn rev(&self) -> String {
        self.git(&["rev-parse", "HEAD"])
    }

    /// A zan command in the project, with the made-up key.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        for name in [
            "ZAN_JSON",
            "ZAN_COLOR",
            "ZAN_OFFLINE",
            "ZAN_TOOLCHAIN",
            "LAKE_CONFIG",
            "LAKE_CACHE_SERVICE",
            "LAKE_CACHE_ARTIFACT_ENDPOINT",
            "LAKE_CACHE_REVISION_ENDPOINT",
            "XDG_CACHE_HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
        ] {
            command.env_remove(name);
        }
        for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
            command.env_remove(name).env_remove(name.to_lowercase());
        }
        command
            .args(args)
            .current_dir(self.project())
            .env("NO_COLOR", "1")
            .env("HOME", self.root.join("home"))
            .env("USERPROFILE", self.root.join("home"))
            .env("ZAN_HOME", self.root.join("data"))
            .env("ZAN_CACHE_DIR", self.root.join("cache"))
            .env("ZAN_CONFIG_DIR", self.root.join("config"))
            .env("ELAN_HOME", self.root.join("elan"))
            .env("ELAN_TOOLCHAIN", TOOLCHAIN)
            .env("TMPDIR", self.root.join("home"))
            .env("LAKE_CACHE_DIR", self.root.join("lake"))
            .env("GIT_CONFIG_GLOBAL", self.root.join("home/.gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("LAKE_CACHE_KEY", format!(" {KEY_ID}:{SECRET} "))
            .env("LAKE_CACHE_SESSION_TOKEN", TOKEN);
        command
    }

    /// Run zan with the endpoints of `s3` in the environment.
    fn run(&self, s3: &S3, args: &[&str]) -> Output {
        self.command(args)
            .env("LAKE_CACHE_ARTIFACT_ENDPOINT", s3.url("/a/"))
            .env("LAKE_CACHE_REVISION_ENDPOINT", s3.url("/r"))
            .output()
            .unwrap()
    }

    /// Write a Lake system configuration with the service `up` of `s3`.
    fn lake_config(&self, s3: &S3) -> PathBuf {
        let path = self.root.join("home/lake-config.toml");
        fs::write(
            &path,
            format!(
                "[[cache.service]]\nname = \"up\"\nkind = \"s3\"\n\
                 artifactEndpoint = \"{}\"\nrevisionEndpoint = \"{}\"\n\
                 hasPackageScopes = false\n",
                s3.url("/a"),
                s3.url("/r")
            ),
        )
        .unwrap();
        path
    }
}

fn mappings() -> String {
    format!(
        "\"{SCHEMA}\"\n[\"0000000000000001\",{{\"o\":[\"{}.olean\"],\"i\":\"{}.ilean\"}}]\n",
        hash(OLEAN),
        hash(ILEAN)
    )
}

fn hash(bytes: &[u8]) -> Hash {
    Hash::of_bytes(bytes)
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn both(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn put_uploads_the_artifacts_and_the_mappings() {
    let f = Fixture::new();
    let s3 = S3::start(None);
    let args = [
        "cache",
        "put",
        "mappings.jsonl",
        "--repo",
        "owner/demo",
        "--platform",
        PLATFORM,
    ];
    let out = f.run(&s3, &args);
    assert!(out.status.success(), "{}", stderr(&out));
    let rev = f.rev();
    for (bytes, ext) in [(OLEAN, "olean"), (ILEAN, "ilean")] {
        let path = format!("/a/owner/demo/{}.art", hash(bytes));
        assert_eq!(s3.object(&path).unwrap(), bytes, "{ext}");
    }
    let mappings_path =
        format!("/r/owner/demo/pt/{PLATFORM}/tc/leanprover--lean4---v4.38.0-rc2/{rev}.jsonl");
    assert_eq!(s3.object(&mappings_path).unwrap(), mappings().as_bytes());
    assert!(
        !stderr(&out).contains("package has changes"),
        "{}",
        stderr(&out)
    );

    // The second time, everything is there and the same.
    let out = f.run(&s3, &args);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("already there, and they are the same"),
        "{}",
        stderr(&out)
    );

    // A change in the package gives Lake's warning.
    fs::write(f.project().join("lakefile.toml"), "name = \"demo\"\n# x\n").unwrap();
    let out = f.run(&s3, &args);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("package has changes"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn a_lakefile_lean_wins_over_a_lakefile_toml() {
    let f = Fixture::new();
    // The `lakefile.toml` says platform independent, but Lake uses the
    // `lakefile.lean`, which keeps the default.
    fs::write(
        f.project().join("lakefile.toml"),
        "name = \"demo\"\nplatformIndependent = true\n",
    )
    .unwrap();
    fs::write(
        f.project().join("lakefile.lean"),
        "import Lake\nopen Lake DSL\n\npackage demo\n",
    )
    .unwrap();
    f.git(&["add", "."]);
    f.git(&["commit", "-q", "-m", "both"]);
    let s3 = S3::start(None);
    let args = [
        "cache",
        "put",
        "mappings.jsonl",
        "--repo",
        "owner/demo",
        "--platform",
        PLATFORM,
    ];
    let out = f.run(&s3, &args);
    assert!(out.status.success(), "{}", stderr(&out));
    let rev = f.rev();
    let tc = "leanprover--lean4---v4.38.0-rc2";
    assert!(
        s3.object(&format!("/r/owner/demo/pt/{PLATFORM}/tc/{tc}/{rev}.jsonl"))
            .is_some()
    );
    assert!(
        s3.object(&format!("/r/owner/demo/tc/{tc}/{rev}.jsonl"))
            .is_none()
    );
}

#[test]
fn different_mappings_stay_without_force_overwrite() {
    let f = Fixture::new();
    let s3 = S3::start(None);
    let path = format!("/r/demo/{}.jsonl", f.rev());
    s3.put(&path, b"other");
    let args = ["cache", "put", "mappings.jsonl", "--scope", "demo"];
    let out = f.run(&s3, &args);
    // Lake replaces the file and exits with 0. zan keeps it, warns, and
    // also exits with 0.
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("--force-overwrite"),
        "{}",
        stderr(&out)
    );
    assert_eq!(s3.object(&path).unwrap(), b"other");

    let mut forced = args.to_vec();
    forced.push("--force-overwrite");
    let out = f.run(&s3, &forced);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(s3.object(&path).unwrap(), mappings().as_bytes());
}

#[test]
fn put_staged_uses_a_service_of_the_system_configuration() {
    let f = Fixture::new();
    let s3 = S3::start(None);
    let out = f
        .command(&["--offline", "cache", "stage", "mappings.jsonl", "staging"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let config = f.lake_config(&s3);
    let out = f
        .command(&[
            "cache",
            "put-staged",
            "staging",
            "--rev",
            "0123abcd",
            "--service",
            "up",
        ])
        .env("LAKE_CONFIG", &config)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        s3.object(&format!("/a/{}.art", hash(OLEAN))).unwrap(),
        OLEAN
    );
    assert_eq!(
        s3.object("/r/0123abcd.jsonl").unwrap(),
        mappings().as_bytes()
    );
    let out = f
        .command(&["cache", "put-staged", "staging", "--service", "up"])
        .env("LAKE_CONFIG", &config)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("the `--rev` option must be set"),
        "{}",
        stderr(&out)
    );
}

/// `--service` does not see the services of the packages. An upload must
/// stop with an error that names this limit.
#[test]
fn a_service_of_a_lakefile_is_not_used_for_uploads() {
    let f = Fixture::new();
    let s3 = S3::start(None);
    fs::write(
        f.project().join("lakefile.toml"),
        format!(
            "name = \"demo\"\n[[cache_service]]\nname = \"pkg\"\nkind = \"s3\"\n\
             artifactEndpoint = \"{}\"\nrevisionEndpoint = \"{}\"\n",
            s3.url("/a"),
            s3.url("/r")
        ),
    )
    .unwrap();
    let config = f.lake_config(&s3);
    let out = f
        .command(&["cache", "put", "mappings.jsonl", "--service", "pkg"])
        .env("LAKE_CONFIG", &config)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(
        err.contains("service not found `pkg`; available services:"),
        "{err}"
    );
    assert!(err.contains("lakefile.lean"), "{err}");
    assert!(s3.requests().is_empty());
}

#[test]
fn rev_is_refused_for_put() {
    let f = Fixture::new();
    let s3 = S3::start(None);
    let out = f.run(
        &s3,
        &[
            "cache",
            "put",
            "mappings.jsonl",
            "--rev",
            "abc",
            "--scope",
            "x",
        ],
    );
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("zan cache put-staged"),
        "{}",
        stderr(&out)
    );
    assert!(s3.requests().is_empty());
}

/// Each file under `dir` that has `needle`.
fn files_with(dir: &Path, needle: &[u8], found: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            files_with(&path, needle, found);
        } else if kind.is_file()
            && fs::read(&path).is_ok_and(|bytes| bytes.windows(needle.len()).any(|w| w == needle))
        {
            found.push(path);
        }
    }
}

/// The made-up key, its secret and the token must not show anywhere:
/// not on stdout or stderr, also with `-v` and `--json`, and not in a file.
/// The service puts the key ID in its error body.
#[test]
fn the_key_does_not_leak() {
    let f = Fixture::new();
    let body = format!(
        "<?xml version=\"1.0\"?><Error><Code>InvalidAccessKeyId</Code>\
         <Message>The key {KEY_ID} ({SECRET}, {TOKEN}) is not known</Message>\
         <AWSAccessKeyId>{KEY_ID}</AWSAccessKeyId><RequestId>1</RequestId></Error>"
    );
    let s3 = S3::start(Some(body));
    let base = ["cache", "put", "mappings.jsonl", "--scope", "demo"];
    let mut outputs = Vec::new();
    for extra in [&[][..], &["-v"], &["-vv"], &["--json"]] {
        let mut args: Vec<&str> = extra.to_vec();
        args.extend(base);
        let out = f.run(&s3, &args);
        assert!(!out.status.success(), "{args:?}");
        outputs.push((args.join(" "), both(&out)));
    }
    // Plain HTTP to another computer: zan sends nothing.
    let out = f
        .command(&base)
        .env("LAKE_CACHE_ARTIFACT_ENDPOINT", "http://cache.invalid/a")
        .env("LAKE_CACHE_REVISION_ENDPOINT", "http://cache.invalid/r")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("not an HTTPS URL"),
        "{}",
        stderr(&out)
    );
    outputs.push(("plain http".to_owned(), both(&out)));

    assert!(outputs[0].1.contains("403"), "{}", outputs[0].1);
    assert!(
        outputs[0].1.contains("InvalidAccessKeyId"),
        "{}",
        outputs[0].1
    );
    for secret in [KEY_ID, SECRET, TOKEN] {
        for (args, text) in &outputs {
            assert!(
                !text.contains(secret),
                "{secret} in the output of {args}: {text}"
            );
        }
        let mut found = Vec::new();
        files_with(&f.root, secret.as_bytes(), &mut found);
        assert!(found.is_empty(), "{secret} in {found:?}");
    }
    // The key went to the service only as the ID in the signature.
    let requests = s3.requests();
    assert!(!requests.is_empty());
    for request in &requests {
        let auth = request.header("authorization").unwrap();
        assert!(auth.contains(KEY_ID) && !auth.contains(SECRET), "{auth}");
        let text = format!("{request:?}");
        assert!(!text.contains(SECRET), "{text}");
    }
}
