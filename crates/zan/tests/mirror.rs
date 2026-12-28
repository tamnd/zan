//! `--mirror` and `ZAN_MIRROR` with the commands of zan: only the mirror
//! gets requests.
//!
//! A listener on this machine is the proxy for HTTP and HTTPS, so it sees
//! each try to ask an upstream server. The mirror is a second server. zan
//! uses no proxy for a server of this computer.

use std::fs;
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

mod common;

const BIN: &str = env!("CARGO_BIN_EXE_zan");

/// The toolchain that is installed in each test.
const INSTALLED: &str = "leanprover/lean4:v4.37.1";
/// A release that zan knows and that is not installed.
const MISSING: &str = "leanprover/lean4:v4.36.0";
/// The upstream Git host. Each name in `.invalid` has no address.
const GIT: &str = "https://git.invalid";

/// A server for the files of a directory. It runs until the test ends.
struct Server {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Server {
    /// With no directory, each answer is 502.
    fn start(root: Option<PathBuf>) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (root, log) = (root.clone(), Arc::clone(&log));
                std::thread::spawn(move || answer(stream, root.as_deref(), &log));
            }
        });
        Self { addr, seen }
    }

    /// The text of each request so far.
    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }
}

/// Read one request and send the file for its path.
fn answer(mut stream: TcpStream, root: Option<&Path>, log: &Mutex<Vec<String>>) {
    let mut request = Vec::new();
    let mut buffer = [0u8; 1024];
    while !request.windows(4).any(|end| end == b"\r\n\r\n") {
        match stream.read(&mut buffer) {
            Ok(len) if len > 0 => request.extend_from_slice(&buffer[..len]),
            _ => break,
        }
    }
    let request = String::from_utf8_lossy(&request).into_owned();
    let path = request.split(' ').nth(1).unwrap_or("/").to_owned();
    log.lock().unwrap().push(request);
    let body = root.map(|root| fs::read(root.join(path.trim_start_matches('/'))));
    let (status, body) = match body {
        None => ("502 Bad Gateway", Vec::new()),
        Some(Err(_)) => ("404 Not Found", Vec::new()),
        Some(Ok(body)) => ("200 OK", body),
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&body);
}

struct World {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    mirror: Server,
    upstream: Server,
}

impl World {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let text = root.to_str().unwrap();
        let root = PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(text));
        let world = Self {
            _tmp: tmp,
            mirror: Server::start(Some(root.join("mirror"))),
            upstream: Server::start(None),
            root,
        };
        world.file(
            "home/.gitconfig",
            "[user]\n\tname = zan test\n\temail = test@example.invalid\n\
             [init]\n\tdefaultBranch = main\n\
             [core]\n\tautocrlf = false\n",
        );
        let bin = world
            .root
            .join("cache/toolchains-v1/leanprover--lean4---v4.37.1/bin");
        fs::create_dir_all(&bin).unwrap();
        for name in ["lean", "lake"] {
            #[cfg(unix)]
            common::write_program(&bin.join(name), "#!/bin/sh\nexit 3\n");
            #[cfg(not(unix))]
            fs::write(bin.join(name).with_extension("exe"), "").unwrap();
        }
        // The Git mirror is a directory of repositories.
        world.file("mirror/git/dep/lakefile.toml", "name = \"dep\"\n");
        world.file("mirror/git/dep/lean-toolchain", &format!("{INSTALLED}\n"));
        let dep = world.root.join("mirror/git/dep");
        world.git(&dep, &["init", "-q"]);
        world.git(&dep, &["add", "-A"]);
        world.git(&dep, &["commit", "-q", "-m", "first"]);
        world
    }

    fn file(&self, rel: &str, text: &str) {
        let path = self.root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// A project with one `require`.
    fn project(&self, require: &str) {
        self.file(
            "app/lakefile.toml",
            &format!("name = \"app\"\n\n[[require]]\nname = \"dep\"\n{require}\nrev = \"main\"\n"),
        );
        self.file("app/lean-toolchain", &format!("{INSTALLED}\n"));
    }

    fn command(&self, program: &Path, cwd: &str) -> Command {
        let mut command = Command::new(program);
        for name in [
            "ZAN_JSON",
            "ZAN_COLOR",
            "ZAN_OFFLINE",
            "ZAN_MIRROR",
            "ZAN_TOOLCHAIN",
            "ELAN_TOOLCHAIN",
            "ZAN_NATIVE_TLS",
            "ZAN_CA_BUNDLE",
            "SSL_CERT_FILE",
            "LAKE_PKG_URL_MAP",
            "RESERVOIR_API_URL",
            "RESERVOIR_API_BASE_URL",
            "XDG_CACHE_HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
        ] {
            command.env_remove(name);
        }
        let proxy = self.upstream.url("");
        for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
            command.env(name, &proxy).env(name.to_lowercase(), &proxy);
        }
        // git also uses the proxy for this computer, where the mirror is.
        command
            .env("NO_PROXY", "127.0.0.1")
            .env("no_proxy", "127.0.0.1")
            .current_dir(self.root.join(cwd))
            .env("NO_COLOR", "1")
            .env("HOME", self.root.join("home"))
            .env("USERPROFILE", self.root.join("home"))
            .env("APPDATA", self.root.join("home/AppData"))
            .env("LOCALAPPDATA", self.root.join("home/LocalAppData"))
            .env("ZAN_HOME", self.root.join("data"))
            .env("ZAN_CACHE_DIR", self.root.join("cache"))
            .env("ZAN_CONFIG_DIR", self.root.join("config"))
            .env("ELAN_HOME", self.root.join("elan"))
            .env("ZAN_HTTP_TIMEOUT", "5")
            .env("GIT_CONFIG_GLOBAL", self.root.join("home/.gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1");
        command
    }

    /// Run zan in the project with `ZAN_MIRROR`.
    fn zan(&self, mirrors: &str, args: &[&str]) -> Output {
        let mut command = self.command(Path::new(BIN), "app");
        command
            .env("ZAN_MIRROR", mirrors)
            .args(args)
            .output()
            .unwrap()
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let mut command = self.command(Path::new("git"), ".");
        let out = command.current_dir(dir).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", stderr(&out));
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// The mirror of [`GIT`]: a directory.
    fn git_mirror(&self) -> String {
        let path = self
            .root
            .join("mirror/git")
            .to_string_lossy()
            .replace('\\', "/");
        let slash = if path.starts_with('/') { "" } else { "/" };
        format!("{GIT}=file://{slash}{path}")
    }

    /// Check that the clone and the manifest have the upstream URL.
    fn check_upstream_urls(&self) {
        let url = format!("{GIT}/dep");
        let manifest = fs::read_to_string(self.root.join("app/lake-manifest.json")).unwrap();
        assert!(manifest.contains(&format!("\"{url}\"")), "{manifest}");
        assert!(!manifest.contains("file:"), "{manifest}");
        let clone = self.root.join("app/.lake/packages/dep");
        assert_eq!(self.git(&clone, &["config", "remote.origin.url"]), url);
        let head = self.git(&self.root.join("mirror/git/dep"), &["rev-parse", "HEAD"]);
        assert_eq!(self.git(&clone, &["rev-parse", "HEAD"]), head);
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Check that `out` failed and that its text has each of `parts`.
fn check_failed(out: &Output, parts: &[&str]) {
    let text = stderr(out);
    assert!(!out.status.success(), "{text}");
    for part in parts {
        assert!(text.contains(part), "no `{part}` in: {text}");
    }
}

/// The control for the other tests: the listener sees a try to ask an
/// upstream server.
#[test]
fn with_no_mirror_the_upstream_gets_the_requests() {
    let world = World::new();
    world.project(&format!("git = \"{GIT}/dep\""));
    let out = world.zan("", &["update", "--lake-compat"]);
    assert!(!out.status.success());
    let seen = world.upstream.seen();
    assert!(seen.iter().any(|r| r.contains("git.invalid")), "{seen:?}");
    assert_eq!(world.mirror.seen(), Vec::<String>::new());
}

#[test]
fn a_git_mirror_and_the_upstream_url_in_the_manifest() {
    let world = World::new();
    world.project(&format!("git = \"{GIT}/dep\""));
    let out = world.zan(&world.git_mirror(), &["update", "--lake-compat"]);
    assert!(out.status.success(), "{}", stderr(&out));
    world.check_upstream_urls();
    assert_eq!(world.upstream.seen(), Vec::<String>::new());

    // The option replaces the variable.
    let out = world.zan(
        &world.git_mirror(),
        &[
            "update",
            "--lake-compat",
            "--mirror",
            &format!("{GIT}={}", world.mirror.url("/none")),
        ],
    );
    check_failed(&out, &[&world.mirror.url("/none/dep")]);
    assert_eq!(world.upstream.seen(), Vec::<String>::new());
}

/// git accepts a URL that zan cannot compare with the mirrors. zan stops,
/// because a mirror can be for that server.
#[test]
fn a_git_url_that_the_mirrors_cannot_read() {
    let world = World::new();
    world.project(&format!("git = \"{GIT}:99999/dep\""));
    let out = world.zan(&world.git_mirror(), &["update", "--lake-compat"]);
    check_failed(
        &out,
        &[
            &format!("{GIT}:99999/dep"),
            "zan cannot tell if a mirror covers it",
        ],
    );
    assert_eq!(world.upstream.seen(), Vec::<String>::new());
}

/// `zan sync` clones from the mirror into an empty store.
#[test]
fn sync_uses_a_git_mirror() {
    let world = World::new();
    world.project(&format!("git = \"{GIT}/dep\""));
    let out = world.zan(&world.git_mirror(), &["update", "--lake-compat"]);
    assert!(out.status.success(), "{}", stderr(&out));
    fs::remove_dir_all(world.root.join("cache/git-v1")).unwrap();
    fs::remove_dir_all(world.root.join("app/.lake")).unwrap();
    let out = world.zan(&world.git_mirror(), &["sync"]);
    assert!(out.status.success(), "{}", stderr(&out));
    world.check_upstream_urls();
    assert_eq!(world.upstream.seen(), Vec::<String>::new());
}

#[test]
fn a_reservoir_mirror() {
    let world = World::new();
    world.project("scope = \"someone\"");
    let api = "mirror/r/api/v1/packages/someone";
    let url = format!("{GIT}/dep");
    world.file(
        &format!("{api}/dep"),
        &format!(
            r#"{{"name": "dep", "owner": "someone", "fullName": "someone/dep", "sources": [{{"type": "git", "gitUrl": "{url}", "defaultBranch": "main"}}]}}"#
        ),
    );
    let mirrors = format!(
        "reservoir={}; {}",
        world.mirror.url("/r/"),
        world.git_mirror()
    );
    let out = world.zan(&mirrors, &["update", "--lake-compat"]);
    assert!(out.status.success(), "{}", stderr(&out));
    world.check_upstream_urls();
    assert_ne!(world.mirror.seen(), Vec::<String>::new());
    assert_eq!(world.upstream.seen(), Vec::<String>::new());

    // The mirror does not have the package.
    fs::remove_dir_all(world.root.join(api)).unwrap();
    let out = world.zan(&mirrors, &["update", "--lake-compat"]);
    check_failed(
        &out,
        &[
            &world.mirror.url("/r/api/v1/packages/someone/dep"),
            "a mirror of https://reservoir.lean-lang.org",
            "Add the file to the mirror",
        ],
    );
    assert_eq!(world.upstream.seen(), Vec::<String>::new());
}

/// The commands and the proxies get a toolchain from the mirror only. The
/// tests cannot make an archive with the SHA-256 of a real release, so
/// `zan-toolchain` has the test of an install that works.
#[test]
fn a_toolchain_mirror() {
    let world = World::new();
    world.project("path = \"dep\"");
    world.file("app/lean-toolchain", &format!("{MISSING}\n"));
    let mirrors = format!("toolchains={}", world.mirror.url("/lean"));
    let base = "/lean/leanprover/lean4/v4.36.0/lean-4.36.0-";
    let miss = [
        &*world.mirror.url(base),
        "a mirror of https://releases.lean-lang.org/lean4",
        "Add the file to the mirror",
    ];
    let out = world.zan(&mirrors, &["toolchain", "install", MISSING]);
    check_failed(&out, &miss);

    let lean = world
        .root
        .join(format!("bin/lean{}", std::env::consts::EXE_SUFFIX));
    fs::create_dir_all(lean.parent().unwrap()).unwrap();
    common::place(Path::new(BIN), &lean);
    let out = world
        .command(&lean, "app")
        .env("ZAN_MIRROR", &mirrors)
        .arg("--version")
        .output()
        .unwrap();
    check_failed(&out, &miss);

    // The call of vscode-lean4 that installs a toolchain.
    let elan = lean.with_file_name(format!("elan{}", std::env::consts::EXE_SUFFIX));
    common::place(Path::new(BIN), &elan);
    let out = world
        .command(&elan, "app")
        .env("ZAN_MIRROR", &mirrors)
        .args(["toolchain", "install", MISSING])
        .output()
        .unwrap();
    check_failed(&out, &miss);
    assert_eq!(world.mirror.seen().len(), 3);

    // A wrong file at the right URL.
    let request = world.mirror.seen()[0].clone();
    let path = request.split(' ').nth(1).unwrap().to_owned();
    assert!(path.starts_with(base), "{path}");
    world.file(&format!("mirror{path}"), "not the release");
    let out = world.zan(&mirrors, &["toolchain", "install", MISSING]);
    check_failed(&out, &["error[Z0106]: "]);
    let dir = "cache/toolchains-v1/leanprover--lean4---v4.36.0";
    assert!(!world.root.join(dir).exists());
    assert_eq!(world.upstream.seen(), Vec::<String>::new());
}

/// `<origin>:lean-toolchain`, the name that VS Code uses to make a Mathlib
/// project, is the toolchain in the file on the mirror. `zan-toolchain` has
/// the tests of the download from GitHub.
#[test]
fn the_toolchain_file_of_another_repository() {
    let world = World::new();
    world.project("path = \"dep\"");
    let mirrors = format!(
        "https://raw.githubusercontent.com={}",
        world.mirror.url("/raw")
    );
    for (repo, text) in [
        ("good", &*format!("{INSTALLED}\n")),
        ("next", "me/good:lean-toolchain\n"),
        ("html", "<!DOCTYPE html>\n<p>\n"),
        ("empty", "\n"),
    ] {
        world.file(&format!("mirror/raw/me/{repo}/HEAD/lean-toolchain"), text);
    }

    for name in ["me/good:lean-toolchain", "me/next:lean-toolchain"] {
        let out = world.zan(&mirrors, &[&format!("+{name}"), "toolchain", "show"]);
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "{}", stderr(&out));
        assert!(text.contains(INSTALLED), "{text}");
        assert!(text.contains("from channel lean-toolchain"), "{text}");
        let out = world.zan(&mirrors, &["toolchain", "install", name]);
        assert!(out.status.success(), "{}", stderr(&out));
        let text = stderr(&out);
        assert!(
            text.contains(&format!("{INSTALLED} is already installed")),
            "{text}"
        );
    }
    // `pin` writes the release, not the channel.
    world.file("app/lean-toolchain", "v4.36.0\n");
    let out = world.zan(&mirrors, &["toolchain", "pin", "me/good:lean-toolchain"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let pinned = fs::read_to_string(world.root.join("app/lean-toolchain")).unwrap();
    assert_eq!(pinned.trim(), INSTALLED);

    let elan = world
        .root
        .join(format!("bin/elan{}", std::env::consts::EXE_SUFFIX));
    fs::create_dir_all(elan.parent().unwrap()).unwrap();
    common::place(Path::new(BIN), &elan);
    let run = |name: &str, args: &[&str]| {
        world
            .command(&elan, "app")
            .env("ZAN_MIRROR", &mirrors)
            .env("ELAN_TOOLCHAIN", name)
            .args(args)
            .output()
            .unwrap()
    };
    let resolved = |name: &str| {
        let out = run(name, &["dump-state"]);
        assert!(out.status.success(), "{}", stderr(&out));
        let state: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        state["toolchains"]["resolved_active"].clone()
    };
    let state = resolved("me/good:lean-toolchain");
    assert_eq!(state["live"]["Ok"], INSTALLED);
    assert_eq!(state["cached"], INSTALLED);
    let state = resolved("me/html:lean-toolchain");
    let error = state["live"]["Err"].as_str().unwrap();
    assert!(error.contains("`me/html`"), "{error}");
    let out = run(
        "stable",
        &["toolchain", "install", "me/good:lean-toolchain"],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stderr(&out).contains("is already installed"));

    for (repo, parts) in [
        ("html", ["error[Z0310]: ", "`<!DOCTYPE html>`"]),
        ("empty", ["error[Z0310]: ", "names no toolchain"]),
        ("none", ["error[Z0102]: ", "Add the file to the mirror"]),
    ] {
        let name = format!("me/{repo}:lean-toolchain");
        let out = world.zan(&mirrors, &["toolchain", "install", &name]);
        check_failed(&out, &parts);
        assert!(stderr(&out).contains(&format!("me/{repo}")));
    }
    assert_eq!(world.upstream.seen(), Vec::<String>::new());

    // With no mirror the network fails, and `--offline` asks nobody.
    let args = ["toolchain", "install", "me/good:lean-toolchain"];
    let out = world.zan("", &args);
    check_failed(
        &out,
        &["cannot read the `lean-toolchain` file of `me/good`"],
    );
    let seen = world.upstream.seen().len();
    assert!(seen > 0);
    let out = world.zan("", &[&args[..], &["--offline"]].concat());
    check_failed(&out, &["error[Z0101]: ", "me/good:lean-toolchain"]);
    assert_eq!(world.upstream.seen().len(), seen);
}

/// A release without a signature does not come from a mirror. For the other
/// releases, zan asks only the mirror.
#[test]
fn self_update_with_a_mirror() {
    let world = World::new();
    world.project("path = \"dep\"");
    let bin = Path::new(BIN);
    let receipt = serde_json::json!({
        "schema": 1,
        "installer": "install.sh",
        "version": "0.5.0",
        "target": "x86_64-unknown-linux-gnu",
        "install_dir": bin.parent().unwrap(),
        "binary": bin.file_name().unwrap().to_str().unwrap(),
        "proxies": [],
        "download_url": null,
        "path_edits": [],
    });
    world.file("data/receipt.json", &receipt.to_string());
    let mirrors = format!("https://github.com={}", world.mirror.url("/gh"));
    let update = |version: &str| world.zan(&mirrors, &["self", "update", "--version", version]);
    check_failed(
        &update("0.4.0"),
        &[
            "error[Z0309]: zan 0.4.0 has no signature",
            "https://github.com",
            "ZAN_INSTALLER_DOWNLOAD_URL",
        ],
    );
    assert_eq!(world.mirror.seen(), Vec::<String>::new());
    check_failed(&update("999.0.0"), &["zan 999.0.0 does not exist"]);
    let seen = world.mirror.seen();
    assert_eq!(seen.len(), 1, "{seen:?}");
    let file = "GET /gh/tamnd/zan/releases/download/v999.0.0/sha256.sum ";
    assert!(seen[0].starts_with(file), "{seen:?}");
    assert_eq!(world.upstream.seen(), Vec::<String>::new());
}

/// Run `zan doctor --network` with `mirrors` and with no variable that
/// changes the hosts or the releases of zan.
fn doctor(world: &World, mirrors: &str, json: bool) -> String {
    let mut command = world.command(Path::new(BIN), "app");
    for name in [
        "MATHLIB_CACHE_BASE_URL",
        "MATHLIB_CACHE_GET_URL",
        "ZAN_RELEASES_URL",
        "ZAN_INSTALLER_DOWNLOAD_URL",
    ] {
        command.env_remove(name);
    }
    if json {
        command.arg("--json");
    }
    let out = command
        .env("ZAN_MIRROR", mirrors)
        .args(["doctor", "--network"])
        .output()
        .unwrap();
    assert_eq!(stderr(&out), "");
    String::from_utf8(out.stdout).unwrap()
}

/// With a mirror for each host, `zan doctor` asks only the mirror. It says
/// that it does not check an ssh or a file mirror, and that the mirror does
/// not give the newest release of zan.
#[test]
fn doctor_asks_the_mirrors_and_no_upstream_host() {
    let world = World::new();
    world.project("path = \"dep\"");
    let mirror = world.mirror.url("");
    let mirrors = format!(
        "toolchains={mirror}/lean; https://github.com={mirror}/gh; reservoir={mirror}/r; \
         mathlib-cache={mirror}/c; https://ssh.invalid=ssh://git@s.invalid/r; {}",
        world.git_mirror()
    );
    let stdout = doctor(&world, &mirrors, false);
    assert_eq!(world.upstream.seen(), Vec::<String>::new(), "{stdout}");
    let seen = world.mirror.seen();
    assert_eq!(seen.len(), 2, "{seen:?}\n{stdout}");
    let host = mirror.trim_start_matches("http://");
    let line = |start: &str| stdout.lines().find(|l| l.starts_with(start)).unwrap_or("");
    let answers = line(&format!("  ✓ network: {host} answers ("));
    for what in [
        "mirror of releases.lean-lang.org/lean4 for toolchains",
        "mirror of github.com/leanprover/lean4-nightly/releases/download for nightlies",
        "mirror of reservoir.lean-lang.org for Reservoir",
        "mirror of cache.mathlib.org for Mathlib cache",
    ] {
        assert!(answers.contains(what), "no {what:?} in\n{stdout}");
    }
    for url in ["ssh://s.invalid/r", "file://"] {
        let found = line(&format!("  ! network: {url}"));
        assert!(found.contains(" is not checked (mirror of "), "{stdout}");
    }
    assert!(!stdout.contains("  ✗ network"), "{stdout}");
    assert!(
        line("  ! install: your mirror does not give the newest release of zan: ")
            .contains("/gh/tamnd/zan/releases/latest"),
        "{stdout}"
    );

    let stdout = doctor(&world, &mirrors, true);
    let result: serde_json::Value = stdout
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .find(|v: &serde_json::Value| v["type"] == "result")
        .unwrap();
    let latest = result["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["check"] == "latest")
        .unwrap();
    assert_eq!(latest["status"], "warn", "{latest}");
    assert_eq!(world.upstream.seen(), Vec::<String>::new());
}

/// No command of zan asks the release list of `release.lean-lang.org`, so
/// `zan doctor` does not ask it either. A host with no mirror is checked.
#[test]
fn doctor_checks_only_the_hosts_that_zan_asks() {
    let world = World::new();
    world.project("path = \"dep\"");
    let mirrors = format!("toolchains={}", world.mirror.url("/lean"));
    let stdout = doctor(&world, &mirrors, false);
    let seen = world.upstream.seen().join("\n");
    assert!(seen.contains("reservoir.lean-lang.org"), "{seen}\n{stdout}");
    for host in [
        "release.lean-lang.org",
        "releases.lean-lang.org",
        "lean4-nightly",
    ] {
        assert!(!seen.contains(host), "{host} in\n{seen}\n{stdout}");
    }
    assert!(!stdout.contains("release list"), "{stdout}");
}

#[test]
fn a_mirror_that_is_not_valid() {
    let world = World::new();
    world.project("path = \"dep\"");
    for mirrors in ["toolchain=https://m.invalid", "toolchains=http://m.invalid"] {
        let out = world.zan(mirrors, &["toolchain", "install", MISSING]);
        check_failed(&out, &["mirror", "hint: "]);
    }
    assert_eq!(world.upstream.seen(), Vec::<String>::new());
}
