//! `--offline` with each command of zan: no command makes a connection.
//!
//! A listener on this machine counts the connections. It is the proxy for
//! HTTP and HTTPS, the Reservoir server, the cache server and the host of
//! each Git URL. The `ssh` program and the credential helper of the tests
//! only write a mark. So each try to use the network shows, and the tests
//! need no network. [`the_same_commands_connect_with_no_offline`] checks
//! that the listener sees these tries.
//!
//! With `ZAN_TEST_NO_NETWORK` set, the tests also run on a system that has
//! no network interface, for example with `unshare -n`. Such a system has no
//! loopback address, so no listener counts there.

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use zan_git::{Git, GitStore, Origin, RemoteUrl, Rev};
use zan_store::Store;

mod common;

const BIN: &str = env!("CARGO_BIN_EXE_zan");

/// The toolchain that is installed in each test.
const INSTALLED: &str = "leanprover/lean4:v4.37.1";
/// A release that zan knows and that is not installed.
const MISSING: &str = "leanprover/lean4:v4.36.0";
/// The hint of each error about missing data.
const HINT: &str = "hint: Run the same command once without --offline";

/// Counts the connections, and answers each request with a refusal.
struct Listener {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    fn start() -> Self {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        // `bind` works in `unshare -n`, but nothing can connect, also not
        // the `drop` that stops the thread.
        if std::env::var_os("ZAN_TEST_NO_NETWORK").is_some() {
            return Self {
                addr: ([127, 0, 0, 1], 9).into(),
                seen,
                stop,
                thread: None,
            };
        }
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let (log, end) = (Arc::clone(&seen), Arc::clone(&stop));
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if end.load(Ordering::SeqCst) {
                    return;
                }
                if let Ok(stream) = stream {
                    refuse(stream, &log);
                }
            }
        });
        Self {
            addr,
            seen,
            stop,
            thread: Some(thread),
        }
    }

    /// The first line of each request so far.
    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Read the start of a request, write its first line in the log, and ask
/// for a password. The log comes first: when zan has the answer, it can
/// exit, and the test then reads the log.
fn refuse(mut stream: TcpStream, log: &Mutex<Vec<String>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buffer = [0u8; 4096];
    let len = stream.read(&mut buffer).unwrap_or(0);
    let text = String::from_utf8_lossy(&buffer[..len]);
    let line = text.lines().next().unwrap_or("").to_owned();
    log.lock().unwrap().push(line);
    let _ = stream.write_all(
        b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"test\"\r\n\
          Content-Length: 0\r\nConnection: close\r\n\r\n",
    );
}

/// The directories, the projects and the listener of a test.
struct World {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    net: Listener,
}

impl World {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let text = root.to_str().unwrap();
        let root = PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(text));
        let world = Self {
            _tmp: tmp,
            root,
            net: Listener::start(),
        };
        // The user allows each protocol, and has a credential helper.
        world.file(
            "home/.gitconfig",
            &format!(
                "[user]\n\tname = zan test\n\temail = test@example.invalid\n\
                 [init]\n\tdefaultBranch = main\n\
                 [advice]\n\tdetachedHead = false\n\
                 [protocol]\n\tallow = always\n\
                 [protocol \"https\"]\n\tallow = always\n\
                 [core]\n\tautocrlf = false\n\
                 [credential]\n\thelper = \"!echo x >> '{}'; false\"\n",
                world.slashed("helper-ran")
            ),
        );
        world.upstream();
        world.projects();
        let bin = "cache/toolchains-v1/leanprover--lean4---v4.37.1/bin";
        world.program(&format!("{bin}/lean"), "exit 0");
        let mark = format!("echo \"$@\" >> '{}'\nexit 3", world.slashed("lake-ran"));
        world.program(&format!("{bin}/lake"), &mark);
        // A toolchain whose `lake update` zan does not know.
        let bin = "cache/toolchains-v1/leanprover--lean4-pr-releases---pr-release-1234/bin";
        world.program(&format!("{bin}/lean"), "exit 0");
        world.program(&format!("{bin}/lake"), &mark);
        world
    }

    fn file(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    /// Write a shell script. On Windows it is only a file.
    fn program(&self, rel: &str, body: &str) {
        let path = self.root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        #[cfg(unix)]
        common::write_program(&path, &format!("#!/bin/sh\n{body}\n"));
        #[cfg(not(unix))]
        fs::write(path.with_extension("exe"), body).unwrap();
    }

    /// The path of `rel` with `/`, for a shell and a URL.
    fn slashed(&self, rel: &str) -> String {
        self.root.join(rel).to_string_lossy().replace('\\', "/")
    }

    /// The URL of the package `name` on the listener.
    fn url(&self, scheme: &str, name: &str) -> String {
        format!("{scheme}://{}/{name}", self.net.addr)
    }

    /// The Git repository `up/dep`, with the commit of `main`.
    fn upstream(&self) {
        self.file("up/dep/lakefile.toml", "name = \"dep\"\n");
        self.file("up/dep/lean-toolchain", &format!("{INSTALLED}\n"));
        let dep = self.root.join("up/dep");
        self.git(&dep, &["init", "-q"]);
        self.git(&dep, &["add", "-A"]);
        self.git(&dep, &["commit", "-q", "-m", "first"]);
        self.git(&dep, &["tag", "v1"]);
    }

    fn projects(&self) {
        let require = |name: &str, git: &str| {
            format!("[[require]]\nname = \"{name}\"\ngit = \"{git}\"\nrev = \"main\"\n")
        };
        let project = |name: &str, toolchain: &str, requires: &str| {
            self.file(
                &format!("{name}/lakefile.toml"),
                &format!("name = \"app\"\n\n{requires}"),
            );
            self.file(&format!("{name}/lean-toolchain"), &format!("{toolchain}\n"));
        };
        let https = require("dep", &self.url("https", "dep"));
        project("empty", INSTALLED, "");
        project("missing", MISSING, "");
        project("https", INSTALLED, &https);
        project("http", INSTALLED, &require("dep", &self.url("http", "dep")));
        project("git", INSTALLED, &require("dep", &self.url("git", "dep")));
        project("ssh", INSTALLED, &require("dep", &self.url("ssh", "dep")));
        project(
            "reservoir",
            INSTALLED,
            "[[require]]\nname = \"dep\"\nscope = \"someone\"\nrev = \"main\"\n",
        );
        let pr = "leanprover/lean4-pr-releases:pr-release-1234";
        project("unknown", pr, &https);
        let two = format!("{https}\n{}", require("other", &self.url("https", "other")));
        project("two", INSTALLED, &two);
        let mathlib = self.url("https", "mathlib");
        let text = manifest(&[("mathlib", &mathlib)]);
        for (name, toolchain) in [
            ("mathlib", INSTALLED),
            ("fresh", MISSING),
            ("old", INSTALLED),
        ] {
            project(name, toolchain, &require("mathlib", &mathlib));
            self.file(&format!("{name}/lake-manifest.json"), &text);
        }
        self.file(
            "old/lake-manifest.json",
            &text.replace("\"1.1.0\"", "\"1.0.0\""),
        );
        project("inherited", INSTALLED, &require("mathlib", &mathlib));
        let text = manifest(&[("dep", &self.url("https", "dep")), ("mathlib", &mathlib)]);
        let own = "\"inherited\": false";
        self.file(
            "inherited/lake-manifest.json",
            &text.replacen(own, "\"inherited\": true", 1),
        );
        project("staged", INSTALLED, "");
        self.file("staged/lake-manifest.json", &manifest(&[]));
        self.file("staged/mappings.jsonl", "\"2026-03-17\"\n");
        self.file("staged/staging/outputs.jsonl", "\"2026-03-17\"\n");
        project("pinned", INSTALLED, &two);
        let (dep, other) = (self.url("https", "dep"), self.url("https", "other"));
        self.file(
            "pinned/lake-manifest.json",
            &manifest(&[("dep", &dep), ("other", &other)]),
        );
    }

    fn command(&self, program: &Path, cwd: &Path) -> Command {
        let mut command = Command::new(program);
        let proxy = format!("http://{}", self.net.addr);
        for name in [
            "ZAN_JSON",
            "ZAN_COLOR",
            "ZAN_OFFLINE",
            "ZAN_TOOLCHAIN",
            "ELAN_TOOLCHAIN",
            "ZAN_NATIVE_TLS",
            "ZAN_CA_BUNDLE",
            "SSL_CERT_FILE",
            "LAKE_PKG_URL_MAP",
            "LAKE_CACHE_DIR",
            "LAKE_CACHE_KEY",
            "LAKE_CACHE_SESSION_TOKEN",
            "LAKE_CACHE_ARTIFACT_ENDPOINT",
            "LAKE_CACHE_REVISION_ENDPOINT",
            "LAKE_CACHE_SERVICE",
            "LAKE_CONFIG",
            "LAKE",
            "ELAN",
            "LEAN_RECURSION_COUNT",
            "MATHLIB_CACHE_DIR",
            "NO_PROXY",
            "no_proxy",
            "XDG_CACHE_HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
        ] {
            command.env_remove(name);
        }
        for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
            command.env(name, &proxy).env(name.to_lowercase(), &proxy);
        }
        let ssh = format!("echo x >> '{}'; false", self.slashed("ssh-ran"));
        command
            .current_dir(cwd)
            .env("NO_COLOR", "1")
            .env("HOME", self.root.join("home"))
            .env("USERPROFILE", self.root.join("home"))
            .env("APPDATA", self.root.join("home/AppData"))
            .env("LOCALAPPDATA", self.root.join("home/LocalAppData"))
            .env("SHELL", "/bin/bash")
            .env("ZAN_HOME", self.root.join("data"))
            .env("ZAN_CACHE_DIR", self.root.join("cache"))
            .env("ZAN_CONFIG_DIR", self.root.join("config"))
            .env("ELAN_HOME", self.root.join("elan"))
            .env("ZAN_HTTP_TIMEOUT", "2")
            .env("RESERVOIR_API_URL", format!("{proxy}/api/v1"))
            .env("MATHLIB_CACHE_GET_URL", format!("{proxy}/mathlib"))
            .env("GIT_SSH_COMMAND", ssh)
            .env("GIT_CONFIG_GLOBAL", self.root.join("home/.gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1");
        command
    }

    /// Run zan in the project `dir`.
    fn zan(&self, dir: &str, args: &[&str]) -> Output {
        let cwd = self.root.join(dir);
        let mut command = self.command(Path::new(BIN), &cwd);
        command.args(args).output().unwrap()
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let mut command = self.command(Path::new("git"), dir);
        let out = command.args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", text(&out.stderr));
        text(&out.stdout).trim().to_owned()
    }

    /// What used the network: the requests to the listener, and the marks
    /// of `ssh`, of the credential helper and of the real Lake.
    fn network(&self) -> Vec<String> {
        let mut seen = self.net.seen();
        for mark in ["ssh-ran", "helper-ran", "lake-ran"] {
            if self.root.join(mark).exists() {
                seen.push(mark.to_owned());
            }
        }
        seen
    }

    /// The Git store of zan. Its git has the config of this test.
    fn repos(&self) -> GitStore {
        let store = Store::open(self.root.join("cache")).unwrap();
        let env = [
            ("GIT_CONFIG_GLOBAL", self.root.join("home/.gitconfig")),
            ("GIT_CONFIG_NOSYSTEM", "1".into()),
        ];
        let env = env.map(|(k, v)| (k.into(), v.into())).to_vec();
        GitStore::new(&store, Git::find_with_env("git", env).unwrap())
    }

    /// Put the refs of `up/dep` in the store, as an online run does for the
    /// URL `url`. Gives the commit of `main`.
    fn save_refs(&self, url: &str) -> Rev {
        let remote = RemoteUrl::parse(url, Origin::User).unwrap();
        let repos = self.repos();
        let refs = repos
            .open(&remote)
            .unwrap()
            .ls_remote(&self.local())
            .unwrap();
        let main = refs.refs.iter().find(|r| r.name == "refs/heads/main");
        main.unwrap().oid.parse().unwrap()
    }

    /// Put the refs of `up/dep` and the files of `main` in the store.
    fn save_all(&self, url: &str) -> Rev {
        let rev = self.save_refs(url);
        let remote = RemoteUrl::parse(url, Origin::User).unwrap();
        let repos = self.repos();
        let dir = self.root.join("first");
        let repo = repos.open(&remote).unwrap();
        repo.checkout(&rev, &dir, url, &self.local()).unwrap();
        rev
    }

    /// The URL of `up/dep` on the disk.
    fn local(&self) -> RemoteUrl {
        let path = self.slashed("up/dep");
        let slash = if path.starts_with('/') { "" } else { "/" };
        RemoteUrl::parse(&format!("file://{slash}{path}"), Origin::User).unwrap()
    }
}

/// A manifest with the Git packages `(name, URL)`, at a commit that does not
/// exist.
fn manifest(packages: &[(&str, &str)]) -> String {
    let rev = "1".repeat(40);
    let entries: Vec<String> = packages
        .iter()
        .map(|(name, url)| {
            format!(
                r#"{{"url": "{url}", "type": "git", "subDir": null, "scope": "someone", "rev": "{rev}", "name": "{name}", "manifestFile": "lake-manifest.json", "inputRev": "main", "inherited": false, "configFile": "lakefile.toml"}}"#
            )
        })
        .collect();
    format!(
        r#"{{"version": "1.1.0", "packagesDir": ".lake/packages", "packages": [{}], "name": "app", "lakeDir": ".lake"}}"#,
        entries.join(", ")
    )
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// What a command must do with `--offline`.
enum Want {
    /// It needs no network, so it does its work.
    Works,
    /// It needs no network, and it fails with this text for another cause.
    Fails(&'static str),
    /// It needs data that is not there. The one error is Z0101. Its text
    /// has each of these parts.
    Missing(&'static [&'static str]),
}
use Want::{Fails, Missing, Works};

/// One command line. `dir` is a project of [`World::projects`].
struct Case {
    /// The command, as `zan_cli::AVAILABLE` names it.
    command: &'static str,
    dir: &'static str,
    args: &'static [&'static str],
    want: Want,
}

const fn case(
    command: &'static str,
    dir: &'static str,
    args: &'static [&'static str],
    want: Want,
) -> Case {
    Case {
        command,
        dir,
        args,
        want,
    }
}

const NOT_INSTALLED: Want = Missing(&[
    "toolchain leanprover/lean4:v4.36.0 is not installed and --offline is set",
    "https://",
    "leanprover/lean4:v4.37.1",
]);
const NO_REFS: Want = Missing(&["zan has no saved refs of", "/dep", "offline"]);
/// `two` has two remotes, and zan asks both at the same time.
const NO_REFS_OF_TWO: Want = Missing(&["zan has no saved refs of", "offline"]);
const NO_MATHLIB: Want = Missing(&["zan has no saved refs of", "/mathlib", "offline"]);
/// The commit of the manifests of the projects.
const NO_COMMIT: Want = Missing(&[
    "the commit 1111111111111111111111111111111111111111 of",
    "is not in the store",
    "/mathlib",
    "https://127.0.0.1",
]);
/// The two commits of the project `inherited`.
const NO_COMMITS: Want = Missing(&[
    "is not in the store",
    "the package in .lake/packages/dep needs it",
    "the package in .lake/packages/mathlib needs it",
]);
const LAKE: &str = "--lake-compat";

/// Each command that zan has, in a store that has one toolchain and no
/// other data.
const CASES: &[Case] = &[
    case("new", "empty", &["new", "p1"], Works),
    case("new", "empty", &["new", "p2", "--template", "math"], Works),
    // zan makes the project, and a note says how to get Mathlib later.
    case("new", "empty", &["new", "p4", "--mathlib"], Works),
    case("init", "missing", &["init", "p3"], Works),
    case(
        "toolchain install",
        "empty",
        &["toolchain", "install", "v4.36.0"],
        NOT_INSTALLED,
    ),
    case(
        "toolchain install",
        "empty",
        &["toolchain", "install", "v4.37.1"],
        Works,
    ),
    // The channel is the newest release that is installed.
    case(
        "toolchain install",
        "empty",
        &["toolchain", "install", "stable"],
        Works,
    ),
    case(
        "toolchain install",
        "empty",
        &["toolchain", "install", "nightly"],
        Missing(&["leanprover/lean4-nightly", "is not installed"]),
    ),
    case("toolchain list", "empty", &["toolchain", "list"], Works),
    case(
        "toolchain uninstall",
        "empty",
        &["toolchain", "uninstall", "v4.30.0"],
        Fails("Z0501"),
    ),
    case(
        "toolchain pin",
        "empty",
        &["toolchain", "pin", "v4.37.1"],
        Works,
    ),
    case(
        "toolchain default",
        "empty",
        &["toolchain", "default", "v4.37.1"],
        Works,
    ),
    case(
        "toolchain which",
        "empty",
        &["toolchain", "which", "lean"],
        Works,
    ),
    case(
        "toolchain which",
        "missing",
        &["toolchain", "which", "lean"],
        Fails("v4.36.0"),
    ),
    case("toolchain show", "missing", &["toolchain", "show"], Works),
    // zan clones the package from its Git store.
    case("cache get", "mathlib", &["cache", "get"], NO_COMMIT),
    case(
        "cache get",
        "mathlib",
        &["cache", "get", "--needed"],
        NO_COMMIT,
    ),
    // zan also installs the toolchain at the same time.
    case("cache get", "fresh", &["cache", "get"], NO_COMMIT),
    // zan checks out the two packages at the same time.
    case("cache get", "inherited", &["cache", "get"], NO_COMMITS),
    // Lake clones the package, because the manifest is old.
    case(
        "cache get",
        "old",
        &["cache", "get"],
        Missing(&["mathlib", "https://127.0.0.1"]),
    ),
    case(
        "cache get",
        "mathlib",
        &["cache", "get", "--lake"],
        Missing(&["mathlib", "http://127.0.0.1"]),
    ),
    case("cache dir", "empty", &["cache", "dir"], Works),
    case("cache size", "empty", &["cache", "size"], Works),
    case("cache prune", "empty", &["cache", "prune"], Works),
    case("cache verify", "empty", &["cache", "verify"], Works),
    case(
        "cache stage",
        "staged",
        &["cache", "stage", "mappings.jsonl", "out"],
        Works,
    ),
    case(
        "cache unstage",
        "staged",
        &["cache", "unstage", "staging"],
        Works,
    ),
    // Without a service, an upload stops before it uses the network.
    case(
        "cache put",
        "staged",
        &["cache", "put", "mappings.jsonl"],
        Fails("no default upload service configured"),
    ),
    case(
        "cache put-staged",
        "staged",
        &["cache", "put-staged", "staging", "--rev", "0123abcd"],
        Fails("no default upload service configured"),
    ),
    case("update", "empty", &["update"], Works),
    case("update", "empty", &["update", LAKE], Works),
    case("update", "https", &["update"], NO_REFS),
    // zan asks the two remotes at the same time.
    case("update", "two", &["update"], NO_REFS_OF_TWO),
    case("update", "https", &["update", LAKE], NO_REFS),
    case(
        "update",
        "https",
        &["update", "--resolver", "pubgrub"],
        NO_REFS,
    ),
    case("update", "http", &["update", LAKE], NO_REFS),
    case("update", "git", &["update", LAKE], NO_REFS),
    case("update", "ssh", &["update", LAKE], NO_REFS),
    case(
        "update",
        "reservoir",
        &["update", LAKE],
        Missing(&["Reservoir", "someone/dep"]),
    ),
    case(
        "update",
        "unknown",
        &["update", LAKE],
        Missing(&["lake update", "pr-release-1234"]),
    ),
    case(
        "add",
        "empty",
        &["add", "dep", "--git", "https://127.0.0.1:9/dep"],
        NO_REFS,
    ),
    case(
        "add",
        "empty",
        &["add", "dep", "--scope", "someone"],
        Missing(&["Reservoir", "someone/dep"]),
    ),
    // Mathlib already has `dep`, so zan looks for its revision there first.
    case(
        "add",
        "inherited",
        &["add", "dep", "--scope", "someone"],
        Missing(&["Reservoir", "someone/dep"]),
    ),
    case("upgrade", "https", &["upgrade", "dep"], NO_REFS),
    case("upgrade", "mathlib", &["upgrade"], NO_MATHLIB),
    case(
        "upgrade",
        "mathlib",
        &["upgrade", "--to", "v4.38.0-rc1", "--no-build"],
        NO_MATHLIB,
    ),
    // With no manifest, zan only changes the lakefile.
    case("lock", "empty", &["lock"], Works),
    case("lock", "https", &["lock"], NO_REFS),
    case("lock", "mathlib", &["lock", "--check"], Works),
    case("sync", "empty", &["sync"], Works),
    case("sync", "missing", &["sync"], NOT_INSTALLED),
    case(
        "sync",
        "https",
        &["sync"],
        Missing(&["lake-manifest.json", "zan needs the network"]),
    ),
    case(
        "sync",
        "mathlib",
        &["sync"],
        Missing(&[
            "mathlib needs the commit 1111111111111111111111111111111111111111 of",
            "/mathlib",
            "https://127.0.0.1",
        ]),
    ),
    case(
        "sync",
        "mathlib",
        &["sync", "--check"],
        Fails("2 parts are missing"),
    ),
    case(
        "sync",
        "mathlib",
        &["sync", "--check", "--hashes"],
        Fails("missing"),
    ),
    case("remove", "two", &["remove", "other"], Works),
    case(
        "remove",
        "pinned",
        &["remove", "other"],
        Missing(&["is not in the store", "/dep"]),
    ),
    case(
        "outdated",
        "mathlib",
        &["outdated"],
        Missing(&["mathlib: ", "no saved refs", "https://127.0.0.1"]),
    ),
    case("tree", "mathlib", &["tree"], Works),
    case("plan", "missing", &["plan"], Fails("is not installed")),
    case("build", "missing", &["build", "Main"], NOT_INSTALLED),
    case("test", "missing", &["test"], NOT_INSTALLED),
    case("run", "missing", &["run", "tool"], NOT_INSTALLED),
    case("lint", "missing", &["lint"], NOT_INSTALLED),
    case("check", "missing", &["check"], NOT_INSTALLED),
    case("watch", "missing", &["watch", "Main"], NOT_INSTALLED),
    case(
        "why-rebuild",
        "missing",
        &["why-rebuild", "Main"],
        Fails("is not installed"),
    ),
    case("why", "mathlib", &["why", "mathlib"], Works),
    case(
        "self update",
        "empty",
        &["self", "update"],
        Fails("receipt.json"),
    ),
    case(
        "doctor",
        "mathlib",
        &["doctor"],
        Fails("Network checks skipped"),
    ),
    case(
        "doctor",
        "mathlib",
        &["doctor", "--network"],
        Fails("--offline is set, so zan made no network checks"),
    ),
    case(
        "generate-shell-completion",
        "empty",
        &["generate-shell-completion", "bash"],
        Works,
    ),
    case("elan restore", "empty", &["elan", "restore"], Works),
    case("help", "empty", &["help"], Works),
    case(
        "tool run",
        "empty",
        &["tool", "run", "repl"],
        Missing(&["repl v4.37.1 for leanprover/lean4:v4.37.1 is not built yet"]),
    ),
    case(
        "pool",
        "empty",
        &["pool"],
        Missing(&["repl v4.37.1 for leanprover/lean4:v4.37.1 is not built yet"]),
    ),
    case(
        "publish",
        "empty",
        &["publish", "--yes"],
        Fails("--offline does not allow it"),
    ),
    case(
        "pack",
        "empty",
        &["pack", "../bundle.zanpack"],
        Fails("--offline does not allow it"),
    ),
    // Copies of packages have their tests in `vendor.rs`.
    case("vendor", "empty", &["vendor"], Works),
    #[cfg(not(windows))]
    case(
        "export nix",
        "empty",
        &["export", "nix"],
        Fails("offline mode is on"),
    ),
    #[cfg(windows)]
    case(
        "export nix",
        "empty",
        &["export", "nix"],
        Fails("does not work on Windows"),
    ),
    // An import of a good bundle has its test in `pack.rs`.
    case(
        "pack import",
        "empty",
        &["pack", "import", "no.zanpack"],
        Fails("cannot open"),
    ),
    case("gc", "empty", &["gc"], Works),
    case("cache clean", "empty", &["cache", "clean"], Works),
];

/// The commands with a test of their own in this file, because they need
/// a copy of zan.
const OWN_TEST: &[&str] = &["self install", "self uninstall"];

/// Check an error about missing data: one error, one hint, and no line
/// that says that zan downloads.
fn check_missing(what: &str, out: &Output, parts: &[&str]) -> Vec<String> {
    let err = text(&out.stderr);
    let mut wrong = Vec::new();
    let mut check = |ok: bool, name: &str| {
        if !ok {
            wrong.push(format!("{what}: {name}\n{err}"));
        }
    };
    check(!out.status.success(), "it did not fail");
    check(err.matches("error[").count() == 1, "not one error");
    check(err.contains("error[Z0101]"), "not Z0101");
    check(err.matches("hint: ").count() == 1, "not one hint");
    check(err.contains(HINT), "not the hint about --offline");
    check(!err.contains("ownloading"), "it says that it downloads");
    check(!err.contains("installing"), "it says that it installs");
    for part in parts {
        check(err.contains(part), &format!("no `{part}`"));
    }
    wrong
}

fn check_case(world: &World, case: &Case) -> Vec<String> {
    let mut args = vec!["--offline"];
    args.extend(case.args);
    let before = world.network().len();
    let out = world.zan(case.dir, &args);
    let what = format!("{} in {}", case.args.join(" "), case.dir);
    let err = text(&out.stderr);
    let mut wrong = match case.want {
        Works if out.status.success() => Vec::new(),
        Works => vec![format!("{what}: it failed\n{}{err}", text(&out.stdout))],
        Fails(part) => {
            let all = text(&out.stdout) + &err;
            if !out.status.success() && all.contains(part) {
                Vec::new()
            } else {
                vec![format!("{what}: no `{part}`\n{all}")]
            }
        }
        Missing(parts) => check_missing(&what, &out, parts),
    };
    let after = world.network();
    if after.len() > before {
        wrong.push(format!("{what}: it used the network: {after:?}"));
    }
    wrong
}

#[test]
fn no_command_uses_the_network_offline() {
    let world = World::new();
    let wrong: Vec<String> = CASES
        .iter()
        .flat_map(|case| check_case(&world, case))
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}

/// These have stdout for a program or for a text, also with `--json`.
const OWN_STDOUT: &[&str] = &[
    "check",
    "generate-shell-completion",
    "help",
    "pool",
    "tool run",
];

/// The faults of the `result` line of `case` with `--json`.
fn check_result(world: &World, case: &Case) -> Vec<String> {
    let mut args = vec!["--offline", "--json"];
    args.extend(case.args);
    let out = world.zan(case.dir, &args);
    let what = format!("{} in {}", case.args.join(" "), case.dir);
    let stdout = text(&out.stdout);
    let mut events = Vec::new();
    for line in stdout.lines() {
        match serde_json::from_str::<serde_json::Value>(line) {
            Ok(event) => events.push(event),
            Err(_) => return vec![format!("{what}: a line is not JSON: {line}")],
        }
    }
    let results = events.iter().filter(|event| event["type"] == "result");
    let last = match events.last() {
        Some(last) if last["type"] == "result" && results.count() == 1 => last,
        _ => return vec![format!("{what}: not one result at the end\n{stdout}")],
    };
    let ok = out.status.success();
    if last["ok"] != ok
        || last["exit_code"].as_i64() != out.status.code().map(i64::from)
        || !last["elapsed_ms"].is_u64()
        || (ok && last["data"].is_null())
    {
        return vec![format!("{what}: {last}")];
    }
    Vec::new()
}

/// With `--json`, each command ends with one `result` line. It has the exit
/// code, and the data if the command did its work.
#[test]
fn each_command_ends_with_a_result_in_json() {
    let world = World::new();
    let wrong: Vec<String> = CASES
        .iter()
        .filter(|case| !OWN_STDOUT.contains(&case.command))
        .flat_map(|case| check_result(&world, case))
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}

/// A new command must get a line in [`CASES`].
#[test]
fn the_table_has_each_available_command() {
    let available: BTreeSet<&str> = zan_cli::AVAILABLE.iter().copied().collect();
    let tested: BTreeSet<&str> = CASES
        .iter()
        .map(|case| case.command)
        .chain(OWN_TEST.iter().copied())
        .collect();
    assert_eq!(available, tested);
}

/// The control for the other tests: with no `--offline`, the same commands
/// use the network, and the listener or a mark shows it.
#[test]
fn the_same_commands_connect_with_no_offline() {
    if std::env::var_os("ZAN_TEST_NO_NETWORK").is_some() {
        return;
    }
    let needs_network = |case: &&Case| {
        let shown = matches!(case.want, Missing(_)) || case.args.contains(&"--network");
        // These two start the real Lake, which is a shell script here.
        let lake = matches!(case.dir, "old" | "unknown");
        // This URL is not on the listener.
        let elsewhere = case.args.contains(&"--git");
        shown && !elsewhere && (cfg!(unix) || !lake)
    };
    let cases: Vec<&Case> = CASES.iter().filter(needs_network).collect();
    assert!(cases.len() >= 9);
    std::thread::scope(|scope| {
        for case in cases {
            scope.spawn(move || {
                let world = World::new();
                let out = world.zan(case.dir, case.args);
                assert!(
                    !world.network().is_empty(),
                    "{:?} in {}: {}",
                    case.args,
                    case.dir,
                    text(&out.stderr)
                );
            });
        }
    });
}

/// With the refs and the files in the store, an update works offline.
#[test]
fn update_works_with_saved_refs_and_files() {
    for scheme in ["https", "http", "ssh", "git"] {
        let world = World::new();
        let url = world.url(scheme, "dep");
        let rev = world.save_all(&url);
        let out = world.zan(scheme, &["--offline", "update", LAKE]);
        let err = text(&out.stderr);
        assert!(out.status.success(), "{scheme}: {err}");
        assert_eq!(world.network(), Vec::<String>::new(), "{scheme}");
        assert_eq!(
            err.matches("refs for 1 repository are ").count(),
            1,
            "{err}"
        );
        let manifest = fs::read_to_string(world.root.join(scheme).join("lake-manifest.json"));
        assert!(manifest.unwrap().contains(rev.as_str()));
        let clone = world.root.join(scheme).join(".lake/packages/dep");
        assert_eq!(world.git(&clone, &["rev-parse", "HEAD"]), rev.as_str());
    }
}

/// The refs are known, and the commit is not in the store.
#[test]
fn update_names_a_commit_that_is_missing() {
    let world = World::new();
    let rev = world.save_refs(&world.url("https", "dep"));
    let out = world.zan("https", &["--offline", "update", LAKE]);
    let wrong = check_missing(
        "update",
        &out,
        &[
            "dep",
            rev.as_str(),
            "is not in the store",
            "https://127.0.0.1",
        ],
    );
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
    assert_eq!(world.network(), Vec::<String>::new());
}

/// `zan outdated` uses the saved refs and the commits of the store, and
/// says what it does not know.
#[test]
fn outdated_works_with_saved_refs() {
    let world = World::new();
    let url = world.url("https", "dep");
    let rev = world.save_refs(&url);
    let manifest = manifest(&[("dep", &url)])
        .replace("\"scope\": \"someone\"", "\"scope\": \"\"")
        .replace(&"1".repeat(40), rev.as_str());
    world.file("https/lake-manifest.json", &manifest);
    let row = |cells: &str| {
        let out = world.zan("https", &["--offline", "outdated"]);
        let (stdout, err) = (text(&out.stdout), text(&out.stderr));
        assert!(out.status.success(), "{err}");
        let line = stdout.lines().nth(1).unwrap_or_default();
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        let short = &rev.as_str()[..7];
        assert_eq!(line, format!("dep {short} {cells}"), "{stdout}\n{err}");
        assert_eq!(world.network(), Vec::<String>::new());
        let age = "refs for 1 repository are ";
        assert_eq!(err.matches(age).count(), 1, "{err}");
        err
    };
    let err = row(&format!("? v1 ({}) ?", &rev.as_str()[..7]));
    let warning = "the store does not have all data of dep";
    assert_eq!(err.matches(warning).count(), 1, "{err}");

    world.save_all(&url);
    let err = row(&format!("v1 v1 ({}) {INSTALLED}", &rev.as_str()[..7]));
    assert!(!err.contains("Z0101"), "{err}");
}

/// The saved refs can be old, so zan does not say that a tag is not there.
#[test]
fn update_does_not_say_that_a_new_tag_is_missing() {
    let world = World::new();
    let url = world.url("https", "dep");
    world.save_all(&url);
    let lakefile = world.root.join("https/lakefile.toml");
    let old = fs::read_to_string(&lakefile).unwrap();
    fs::write(&lakefile, old.replace("\"main\"", "\"v2\"")).unwrap();
    let out = world.zan("https", &["--offline", "update", LAKE]);
    let wrong = check_missing("update", &out, &["`v2`", "saved refs", "https://127.0.0.1"]);
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
    assert_eq!(world.network(), Vec::<String>::new());
}

/// A channel is its newest installed release, and a note says so.
#[test]
fn a_channel_is_the_newest_installed_release() {
    let world = World::new();
    let args = ["--offline", "toolchain", "install", "stable"];
    let out = world.zan("empty", &args);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    let note = format!("zan is offline, so it uses '{INSTALLED}', the newest installed toolchain");
    assert_eq!(err.matches(&note).count(), 1, "{err}");
    assert_eq!(world.network(), Vec::<String>::new());
}

/// With no network zan makes the project, and says how to get Mathlib.
#[test]
fn a_new_mathlib_project_says_what_is_missing() {
    let world = World::new();
    let out = world.zan("empty", &["--offline", "new", "app", "--mathlib"]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    let note = "zan is offline, so it did not get Mathlib";
    assert_eq!(err.matches(note).count(), 1, "{err}");
    assert!(err.contains("lake update"), "{err}");
    assert_eq!(world.network(), Vec::<String>::new());
}

/// On Windows, `zan cache get` says that it does not link the Mathlib build
/// files, one time, and unpacks them. The other systems do not say it.
#[test]
fn cache_get_says_that_it_does_not_link_on_windows() {
    let world = World::new();
    let package = "mathlib/.lake/packages/mathlib";
    world.file(
        &format!("{package}/.git/HEAD"),
        &format!("{}\n", "1".repeat(40)),
    );
    world.file(
        &format!("{package}/lean-toolchain"),
        &format!("{INSTALLED}\n"),
    );
    world.file(&format!("{package}/lakefile.lean"), "-- Mathlib\n");
    world.file(&format!("{package}/lake-manifest.json"), &manifest(&[]));
    world.file(&format!("{package}/Mathlib.lean"), "");
    let note = "note: zan does not link the Mathlib build files on Windows, so it unpacks them";
    for (mode, says) in [("hardlink", true), ("clone", true), ("copy", false)] {
        let args = ["--offline", "--link-mode", mode, "cache", "get"];
        let err = text(&world.zan("mathlib", &args).stderr);
        let count = usize::from(cfg!(windows) && says);
        assert_eq!(err.matches(note).count(), count, "{mode}: {err}");
        // Without links zan makes no tree in the store.
        assert!(!err.contains("os error"), "{mode}: {err}");
    }
    assert_eq!(world.network(), Vec::<String>::new());
}

/// Put zan in the directory `bin` with the name `name`.
fn place(world: &World, name: &str) -> PathBuf {
    fs::create_dir_all(world.root.join("bin")).unwrap();
    let path = world
        .root
        .join("bin")
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    if !path.exists() {
        common::place_copy(Path::new(BIN), &path);
    }
    path
}

/// With `drivers` in `zan.toml`, `zan test` reads the lakefile before it
/// starts Lake. The error is the same as with no `drivers`.
#[test]
fn the_test_drivers_need_the_toolchain() {
    let world = World::new();
    world.file("missing/zan.toml", "[test]\ndrivers = [\"smoke\"]\n");
    let Missing(parts) = NOT_INSTALLED else {
        unreachable!()
    };
    for args in [&["--offline", "test"][..], &["--offline", "test", "smoke"]] {
        let wrong = check_missing("test", &world.zan("missing", args), parts);
        assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
    }
    assert_eq!(world.network(), Vec::<String>::new());
}

/// The proxies read `ZAN_OFFLINE`.
#[test]
fn the_proxies_do_not_install_a_toolchain_offline() {
    let world = World::new();
    for (name, args) in [
        ("lean", &["--version"][..]),
        ("lake", &["build"]),
        ("lake", &["exe", "cache", "get"]),
        ("leanc", &["x.c"]),
    ] {
        let program = place(&world, name);
        let out = world
            .command(&program, &world.root.join("missing"))
            .env("ZAN_OFFLINE", "1")
            .args(args)
            .output()
            .unwrap();
        let wrong = check_missing(
            name,
            &out,
            &["toolchain leanprover/lean4:v4.36.0 is not installed"],
        );
        assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
    }
    assert_eq!(world.network(), Vec::<String>::new());
}

/// `lake exe cache get` through the proxy: zan does not start Lake to
/// clone the packages.
#[test]
fn the_cache_proxy_names_a_missing_package() {
    let world = World::new();
    let out = world
        .command(&place(&world, "lake"), &world.root.join("mathlib"))
        .env("ZAN_OFFLINE", "1")
        .args(["exe", "cache", "get"])
        .output()
        .unwrap();
    if cfg!(unix) {
        let wrong = check_missing(
            "lake exe cache get",
            &out,
            &["mathlib", "https://127.0.0.1"],
        );
        assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
    }
    assert_eq!(world.network(), Vec::<String>::new());
}

/// `zan self install`, `update` and `uninstall` of a zan that the installer
/// put there.
#[test]
fn self_commands_do_not_use_the_network_offline() {
    let world = World::new();
    let zan = place(&world, "zan");
    let run = |args: &[&str]| {
        world
            .command(&zan, &world.root)
            .arg("--offline")
            .args(args)
            .output()
            .unwrap()
    };
    let out = run(&["self", "install"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let receipt = zan_self::Receipt {
        installer: "install.sh".into(),
        version: "0.0.1".into(),
        target: "test".into(),
        install_dir: world.root.join("bin"),
        binary: format!("zan{}", std::env::consts::EXE_SUFFIX),
        proxies: Vec::new(),
        download_url: None,
        path_edits: Vec::new(),
    };
    receipt
        .save(&world.root.join("data").join(zan_self::RECEIPT))
        .unwrap();
    let out = run(&["self", "update"]);
    let wrong = check_missing("self update", &out, &["https://"]);
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
    let out = run(&["self", "uninstall"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(world.network(), Vec::<String>::new());
}
