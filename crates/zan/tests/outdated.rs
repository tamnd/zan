//! `zan outdated` on local Git repositories. The toolchains are names
//! only: a workspace with `lakefile.toml` needs no Lean. No test uses the
//! network.

use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const BIN: &str = env!("CARGO_BIN_EXE_zan");

struct Home {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Home {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let root = PathBuf::from(
            root.to_str()
                .unwrap()
                .strip_prefix(r"\\?\")
                .unwrap_or(root.to_str().unwrap()),
        );
        let home = Self { _tmp: tmp, root };
        fs::create_dir_all(home.root.join("home")).unwrap();
        fs::write(
            home.root.join("home").join(".gitconfig"),
            "[user]\n\tname = zan test\n\temail = test@example.invalid\n\
             [init]\n\tdefaultBranch = main\n\
             [protocol \"file\"]\n\tallow = always\n\
             [core]\n\tautocrlf = false\n",
        )
        .unwrap();
        home
    }

    fn env(&self, command: &mut Command) {
        command
            .env("HOME", self.root.join("home"))
            .env("USERPROFILE", self.root.join("home"))
            .env(
                "GIT_CONFIG_GLOBAL",
                self.root.join("home").join(".gitconfig"),
            )
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("LC_ALL", "C");
    }

    fn zan(&self, cwd: &Path, args: &[&str], vars: &[(&str, &str)]) -> Output {
        let mut command = Command::new(BIN);
        command
            .args(args)
            .current_dir(cwd)
            .env_remove("ZAN_JSON")
            .env_remove("ZAN_COLOR")
            .env_remove("ZAN_OFFLINE")
            .env_remove("ZAN_TOOLCHAIN")
            .env_remove("ELAN_TOOLCHAIN")
            .env_remove("LAKE_PKG_URL_MAP")
            .env_remove("COLUMNS")
            .env("NO_COLOR", "1")
            .env("ZAN_CACHE_DIR", self.root.join("cache"))
            .env("ZAN_CONFIG_DIR", self.root.join("config"))
            .env("ELAN_HOME", self.root.join("elan"))
            // No test may reach Reservoir.
            .env("RESERVOIR_API_URL", "http://127.0.0.1:9/api/v1");
        self.env(&mut command);
        command.envs(vars.iter().copied());
        command.output().unwrap()
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let mut command = Command::new("git");
        command.arg("-C").arg(dir).args(args);
        self.env(&mut command);
        let out = command.output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", text(&out.stderr));
        text(&out.stdout).trim().to_owned()
    }

    /// A Git repository `name` with one commit for each toolchain, and
    /// the tag after it if there is one. Gives the `file://` URL and the
    /// commits.
    fn repo(&self, name: &str, commits: &[(&str, Option<&str>)]) -> (String, Vec<String>) {
        let dir = self.root.join("up").join(name);
        fs::create_dir_all(&dir).unwrap();
        self.git(&dir, &["init", "-q"]);
        fs::write(dir.join("lakefile.toml"), format!("name = \"{name}\"\n")).unwrap();
        let mut made = Vec::new();
        for (toolchain, tag) in commits {
            fs::write(dir.join("lean-toolchain"), format!("{toolchain}\n")).unwrap();
            self.git(&dir, &["add", "-A"]);
            self.git(&dir, &["commit", "-q", "-m", toolchain]);
            if let Some(tag) = tag {
                self.git(&dir, &["tag", "-a", "-m", tag, tag]);
            }
            made.push(self.git(&dir, &["rev-parse", "HEAD"]));
        }
        (file_url(&dir), made)
    }
}

fn file_url(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    if text.starts_with('/') {
        format!("file://{text}")
    } else {
        format!("file:///{text}")
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn git_works() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

/// A Git entry of a manifest.
fn entry(name: &str, url: &str, rev: &str, input_rev: &str, inherited: bool) -> String {
    format!(
        r#"{{"url": "{url}",
   "type": "git",
   "subDir": null,
   "scope": "",
   "rev": "{rev}",
   "name": "{name}",
   "manifestFile": "lake-manifest.json",
   "inputRev": "{input_rev}",
   "inherited": {inherited},
   "configFile": "lakefile"}}"#
    )
}

/// The packages of the tests:
///
/// - `dep`, at the tag `v1.0.0`. The tag `v1.1.0` has the toolchain of
///   the project, and `v2.0.0` is newer.
/// - `old`, inherited, with no tags and an older toolchain.
/// - `gone`, whose remote is not there.
struct Fixture {
    home: Home,
    ws: PathBuf,
    dep: Vec<String>,
    old: Vec<String>,
    old_url: String,
}

fn fixture() -> Fixture {
    let home = Home::new();
    let (dep_url, dep) = home.repo(
        "dep",
        &[
            ("leanprover/lean4:v4.37.0", Some("v1.0.0")),
            ("leanprover/lean4:v4.38.0", Some("v1.1.0")),
            ("leanprover/lean4:v4.39.0", Some("v2.0.0")),
            ("leanprover/lean4:v4.40.0-rc1", None),
        ],
    );
    let (old_url, old) = home.repo("old", &[("leanprover/lean4:v4.37.0", None)]);
    let gone_url = file_url(&home.root.join("up").join("gone"));
    let ws = home.root.join("ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("lean-toolchain"), "leanprover/lean4:v4.38.0\n").unwrap();
    fs::write(
        ws.join("lakefile.toml"),
        format!(
            "name = \"app\"\n\n\
             [[require]]\nname = \"dep\"\ngit = \"{dep_url}\"\nrev = \"v1.0.0\"\n\n\
             [[require]]\nname = \"gone\"\ngit = \"{gone_url}\"\nrev = \"main\"\n"
        ),
    )
    .unwrap();
    let entries = [
        entry("dep", &dep_url, &dep[0], "v1.0.0", false),
        entry("old", "https://example.invalid/old", &old[0], "main", true),
        entry("gone", &gone_url, &"4".repeat(40), "main", false),
    ];
    fs::write(
        ws.join("lake-manifest.json"),
        format!(
            "{{\"version\": \"1.1.0\",\n \"packagesDir\": \".lake/packages\",\n \
             \"packages\":\n [{}],\n \"name\": \"app\",\n \"lakeDir\": \".lake\"}}\n",
            entries.join(",\n  ")
        ),
    )
    .unwrap();
    Fixture {
        home,
        ws,
        dep,
        old,
        old_url,
    }
}

impl Fixture {
    fn outdated(&self, args: &[&str]) -> Output {
        // `old` is a dependency of a dependency, so its URL can be a path
        // only through `LAKE_PKG_URL_MAP`.
        let map = format!("{{\"old\": \"{}\"}}", self.old_url);
        self.home
            .zan(&self.ws, args, &[("LAKE_PKG_URL_MAP", map.as_str())])
    }
}

/// The line with runs of spaces made one space.
fn squeeze(line: &str) -> String {
    line.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[test]
fn outdated_shows_the_compatible_and_the_newest_revisions() {
    if !git_works() {
        return;
    }
    let fx = fixture();
    let out = fx.outdated(&["outdated"]);
    let stdout = text(&out.stdout);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stdout}\n{stderr}");
    let lines: Vec<&str> = stdout.lines().collect();
    let dep = &fx.dep[0][..7];
    let old = &fx.old[0][..7];
    assert_eq!(
        lines.iter().map(|l| squeeze(l)).collect::<Vec<_>>(),
        [
            "Package Current Compatible (v4.38.0) Latest Latest needs".to_owned(),
            format!("dep v1.0.0 ({dep}) v1.1.0 v2.0.0 leanprover/lean4:v4.39.0"),
            format!("old {old} (inherited) none {old} leanprover/lean4:v4.37.0"),
            "gone 4444444 ? ? ?".to_owned(),
        ],
        "{stdout}"
    );
    // The columns line up.
    let column = lines[0].find("Latest needs").unwrap();
    assert_eq!(lines[1].find("leanprover/"), Some(column), "{stdout}");
    assert_eq!(lines[2].find("leanprover/"), Some(column), "{stdout}");
    // The error of `gone` goes to stderr, and the other rows still count.
    assert!(stderr.contains("gone: "), "{stderr}");
    assert!(stderr.contains("Checked 2 packages in"), "{stderr}");
    // zan wrote nothing in the workspace, and left no peek behind.
    assert!(!fx.ws.join(".lake").exists());
    let tmp = fx.home.root.join("cache");
    let left = walk(&tmp)
        .into_iter()
        .filter(|p| p.to_string_lossy().contains("peek-"))
        .collect::<Vec<_>>();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn outdated_json_gives_each_row_and_its_error() {
    if !git_works() {
        return;
    }
    let fx = fixture();
    let out = fx.outdated(&["--json", "outdated"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    let event: serde_json::Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(event["type"], "result");
    assert_eq!(event["summary"]["checked"], 2);
    assert_eq!(event["summary"]["failed"], 1);
    assert!(
        event["summary"]["pack_bytes"].as_u64().unwrap() > 0,
        "{event}"
    );
    let data = &event["data"];
    assert_eq!(data["toolchain"], "leanprover/lean4:v4.38.0");
    let dep = &data["packages"][0];
    assert_eq!(dep["current"]["rev"], "v1.0.0");
    assert_eq!(dep["compatible"]["rev"], "v1.1.0");
    assert_eq!(dep["compatible"]["commit"], fx.dep[1].as_str());
    assert_eq!(dep["compatible"]["rule"], "other-tag");
    assert_eq!(dep["latest"]["rev"], "v2.0.0");
    assert_eq!(dep["latest"]["toolchain"], "leanprover/lean4:v4.39.0");
    assert!(dep["error"].is_null());
    let old = &data["packages"][1];
    assert!(old["compatible"].is_null());
    assert!(old["error"].is_null());
    assert_eq!(old["latest"]["rev"], "main");
    assert_eq!(old["latest"]["tag"], false);
    let gone = &data["packages"][2];
    assert!(gone["compatible"].is_null());
    assert!(gone["latest"].is_null());
    assert!(gone["error"]["code"].as_str().unwrap().starts_with('Z'));
}

#[test]
fn outdated_fails_when_no_remote_answers() {
    if !git_works() {
        return;
    }
    let fx = fixture();
    fs::remove_dir_all(fx.home.root.join("up")).unwrap();
    let out = fx.outdated(&["outdated"]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("dep: "), "{stderr}");
    assert!(stderr.contains("gone: "), "{stderr}");
}

#[test]
fn a_narrow_terminal_cuts_the_table() {
    if !git_works() {
        return;
    }
    let fx = fixture();
    let map = format!("{{\"old\": \"{}\"}}", fx.old_url);
    let out = fx.home.zan(
        &fx.ws,
        &["outdated"],
        &[("LAKE_PKG_URL_MAP", map.as_str()), ("COLUMNS", "50")],
    );
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    for line in stdout.lines() {
        assert!(line.chars().count() <= 50, "{line}");
    }
    // The mark is `...` with LC_ALL=C.
    assert!(
        stdout.contains("...") || stdout.contains('\u{2026}'),
        "{stdout}"
    );
}

/// A Reservoir on this computer that knows no versions. Gives its URL
/// and the number of requests so far.
fn reservoir() -> (String, Arc<AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/api/v1", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&requests);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
            while lines.next().is_some_and(|l| l.is_ok_and(|l| !l.is_empty())) {}
            count.fetch_add(1, Ordering::SeqCst);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]");
        }
    });
    (url, requests)
}

/// The names of the git commands in the trace file of `GIT_TRACE2_EVENT`,
/// one for each git process.
fn git_commands(trace: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(trace) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|event| event["event"] == "cmd_name")
        .filter_map(|event| event["name"].as_str().map(str::to_owned))
        .collect()
}

/// A second run asks each remote for its refs and Reservoir for each
/// package with a scope, and does nothing more: the store saved each
/// `lean-toolchain` that the first run read. This test fails if a later
/// change makes the second run start more git processes or requests.
#[test]
fn a_second_run_only_asks_for_the_refs() {
    if !git_works() {
        return;
    }
    let fx = fixture();
    let manifest = fx.ws.join("lake-manifest.json");
    let old = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        old.replacen("\"scope\": \"\"", "\"scope\": \"someone\"", 1),
    )
    .unwrap();
    let (api, asked) = reservoir();
    let map = format!("{{\"old\": \"{}\"}}", fx.old_url);
    let run = |name: &str| {
        let trace = fx.home.root.join(name);
        let vars = [
            ("LAKE_PKG_URL_MAP", map.as_str()),
            ("RESERVOIR_API_URL", api.as_str()),
            ("GIT_TRACE2_EVENT", trace.to_str().unwrap()),
        ];
        let out = fx.home.zan(&fx.ws, &["outdated"], &vars);
        let stdout = text(&out.stdout);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{stdout}\n{}",
            text(&out.stderr)
        );
        (stdout, git_commands(&trace))
    };
    let (first, cold) = run("cold.trace");
    // A git with no trace2 (before 2.22) writes no events.
    if cold.is_empty() {
        return;
    }
    assert!(cold.iter().any(|c| c == "fetch"), "{cold:?}");
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    let (second, warm) = run("warm.trace");
    assert_eq!(second, first);
    // dep, old and gone: one `ls-remote` each, and the server side of it.
    let count = |name: &str| warm.iter().filter(|c| *c == name).count();
    assert_eq!(count("ls-remote"), 3, "{warm:?}");
    assert!(count("upload-pack") <= 3, "{warm:?}");
    let other: Vec<&String> = warm
        .iter()
        .filter(|c| !["version", "ls-remote", "upload-pack"].contains(&c.as_str()))
        .collect();
    assert!(other.is_empty(), "{warm:?}");
    // zan asks Reservoir each time, because a new version can be there.
    assert_eq!(asked.load(Ordering::SeqCst), 2);
}

/// The files and directories under `dir`.
fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk(&path));
        }
        out.push(path);
    }
    out
}
