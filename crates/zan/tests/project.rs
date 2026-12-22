//! `zan new` and `zan init`. The toolchains are directories with an empty
//! `bin/lean`, and on Unix a `bin/lake` script that records its arguments.
//! No test uses the network: Mathlib is a local Git repository,
//! Reservoir is a saved answer, and the cache server of Mathlib runs in
//! the test.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::sync::atomic::{AtomicUsize, Ordering};

mod common;

use common::recorded;

const BIN: &str = env!("CARGO_BIN_EXE_zan");

/// A Reservoir that no test reaches: nothing listens on port 9.
const RESERVOIR: &str = "http://127.0.0.1:9/api/v1";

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
            home.gitconfig(),
            "[user]\n\tname = zan test\n\temail = test@example.invalid\n\
             [init]\n\tdefaultBranch = main\n\
             [advice]\n\tdetachedHead = false\n\
             [protocol \"file\"]\n\tallow = always\n\
             [core]\n\tautocrlf = false\n",
        )
        .unwrap();
        home
    }

    fn gitconfig(&self) -> PathBuf {
        self.root.join("home").join(".gitconfig")
    }

    /// The environment of each program of the test: its own home and git
    /// configuration.
    fn env(&self, command: &mut Command) {
        command
            .env("HOME", self.root.join("home"))
            .env("USERPROFILE", self.root.join("home"))
            .env("GIT_CONFIG_GLOBAL", self.gitconfig())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("LC_ALL", "C");
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        self.run_with(cwd, args, &[])
    }

    fn run_with(&self, cwd: &Path, args: &[&str], vars: &[(&str, &str)]) -> Output {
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
            .env_remove("RESERVOIR_API_BASE_URL")
            .env_remove("MATHLIB_CACHE_DIR")
            .env_remove("MATHLIB_CACHE_BASE_URL")
            .env_remove("MATHLIB_CACHE_GET_URL")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .env("NO_COLOR", "1")
            .env("ZAN_HOME", self.root.join("data"))
            .env("ZAN_CACHE_DIR", self.root.join("cache"))
            .env("ZAN_CONFIG_DIR", self.root.join("config"))
            .env("ELAN_HOME", self.root.join("elan"))
            // No test may reach Reservoir.
            .env("RESERVOIR_API_URL", RESERVOIR);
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

    fn commit(&self, dir: &Path, message: &str) -> String {
        self.git(dir, &["add", "-A"]);
        self.git(dir, &["commit", "-q", "-m", message]);
        self.git(dir, &["rev-parse", "HEAD"])
    }

    fn dir(&self, rel: &str) -> PathBuf {
        let dir = rel
            .split('/')
            .fold(self.root.clone(), |path, part| path.join(part));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Make an installed toolchain of zan, with an empty `bin/lean`.
    fn installed(&self, release: &str) -> PathBuf {
        let bin = self.dir(&format!(
            "cache/toolchains-v1/leanprover--lean4---{release}/bin"
        ));
        fs::write(
            bin.join(format!("lean{}", std::env::consts::EXE_SUFFIX)),
            "",
        )
        .unwrap();
        bin.parent().unwrap().to_path_buf()
    }

    /// Give the toolchain a `bin/lake` that writes its arguments and its
    /// toolchain to `lake-args.txt` in the current directory.
    #[cfg(unix)]
    fn fake_lake(&self, release: &str) {
        common::write_program(
            &self.installed(release).join("bin/lake"),
            "#!/bin/sh\necho \"$@\" >> lake-args.txt\necho \"$ELAN_TOOLCHAIN\" >> lake-args.txt\n",
        );
    }

    /// Install v4.36.0 for a Mathlib with a `lakefile.lean`, as the real
    /// one has. zan reads that lakefile with `lake translate-config toml`,
    /// and the `bin/lake` of the toolchain answers with the TOML that
    /// [`fake_mathlib`] saved. `leantar` is the script `leantar`. The
    /// header of `lib/lean/Init.olean` gives Lean 4.0.0, which the probe
    /// does not know, so zan asks Lake.
    #[cfg(unix)]
    fn lean_mathlib_toolchain(&self, leantar: &str) {
        let toolchain = self.installed("v4.36.0");
        let lib = toolchain.join("lib/lean");
        fs::create_dir_all(&lib).unwrap();
        let mut header = [0u8; 88];
        header[..5].copy_from_slice(b"olean");
        header[5] = 2;
        header[7..12].copy_from_slice(b"4.0.0");
        header[40..80].copy_from_slice("1".repeat(40).as_bytes());
        fs::write(lib.join("Init.olean"), header).unwrap();
        common::write_program(&toolchain.join("bin/leantar"), leantar);
        common::write_program(
            &toolchain.join("bin/lake"),
            &format!(
                "#!/bin/sh\nfor out; do :; done\ncp '{}' \"$out\"\n",
                self.root.join(MATHLIB_TOML).display()
            ),
        );
    }
}

/// The file in which [`fake_mathlib`] saves the configuration of Mathlib
/// as TOML.
const MATHLIB_TOML: &str = "mathlib-config.toml";

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn ok(out: &Output) -> String {
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        text(&out.stdout),
        text(&out.stderr)
    );
    text(&out.stderr)
}

/// The files under `dir`, without `.git`, by relative path with `/`.
fn tree(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, files: &mut BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.file_name().is_some_and(|name| name == ".git") {
                continue;
            }
            if path.is_dir() {
                walk(root, &path, files);
            } else {
                let rel = path.strip_prefix(root).unwrap();
                let rel: Vec<String> = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect();
                files.insert(rel.join("/"), fs::read(&path).unwrap());
            }
        }
    }
    let mut files = BTreeMap::new();
    walk(dir, dir, &mut files);
    files
}

fn golden(case: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../zan-lakefile/tests/golden/new")
        .join(case)
}

fn git_works() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

#[test]
fn new_writes_the_files_of_lake() {
    let home = Home::new();
    home.installed("v4.36.0");
    for template in ["std", "exe", "lib", "math-lax", "math"] {
        for lang in ["toml", "lean"] {
            let case = format!("{template}-{lang}");
            let cwd = home.dir(&format!("work/{case}"));
            let mut args = vec![
                "+v4.36.0",
                "--offline",
                "new",
                "hello",
                "--template",
                template,
            ];
            if lang == "lean" {
                args.push("--lean");
            }
            let stderr = ok(&home.run(&cwd, &args));
            assert!(stderr.contains("Created project `hello`"), "{stderr}");
            assert!(
                stderr.contains("Toolchain leanprover/lean4:v4.36.0 (installed)"),
                "{stderr}"
            );
            let made = cwd.join("hello");
            assert_eq!(tree(&made), tree(&golden(&case)), "{case}");
            if git_works() {
                assert!(made.join(".git").is_dir(), "{case}");
            }
        }
    }
}

#[test]
fn init_refuses_a_lakefile() {
    let home = Home::new();
    home.installed("v4.36.0");
    let dir = home.dir("pkg");
    let stderr = ok(&home.run(&dir, &["+v4.36.0", "init", "--template", "lib"]));
    assert!(stderr.contains("Created project `pkg` at ."), "{stderr}");
    assert!(stderr.contains("Ready: lake build"), "{stderr}");
    assert!(dir.join("Pkg/Basic.lean").is_file());

    let out = home.run(&dir, &["+v4.36.0", "init"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains("Z0301"), "{}", text(&out.stderr));
}

#[test]
fn a_reserved_name_is_refused() {
    let home = Home::new();
    home.installed("v4.36.0");
    let out = home.run(&home.root, &["+v4.36.0", "new", "Lean"]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = text(&out.stderr);
    assert!(stderr.contains("Z0315"), "{stderr}");
    assert!(!home.root.join("Lean").exists());
}

#[test]
fn mathlib_needs_a_mathlib_template() {
    let home = Home::new();
    let out = home.run(&home.root, &["new", "x", "--mathlib", "--template", "std"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stderr).contains("--template math"));
    assert!(!home.root.join("x").exists());
}

#[test]
fn json_writes_one_event() {
    let home = Home::new();
    home.installed("v4.36.0");
    let out = home.run(&home.root, &["+v4.36.0", "--json", "new", "hello"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    let events: Vec<serde_json::Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let created: Vec<&serde_json::Value> = events
        .iter()
        .filter(|e| e["type"] == "project.created")
        .collect();
    assert_eq!(created.len(), 1, "{stdout}");
    let event = created[0];
    assert_eq!(event["name"], "hello");
    assert_eq!(event["template"], "std");
    assert_eq!(event["config"], "lakefile.toml");
    assert_eq!(event["toolchain"], "leanprover/lean4:v4.36.0");
    assert_eq!(event["installed"], true);
    assert!(
        event["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f == "lakefile.toml")
    );
}

#[test]
fn the_toolchain_of_the_directory_is_used() {
    let home = Home::new();
    let parent = home.dir("parent");
    fs::write(parent.join("lean-toolchain"), "leanprover/lean4:v4.37.1\n").unwrap();
    let stderr = ok(&home.run(&parent, &["--offline", "new", "child"]));
    assert!(
        stderr.contains("Toolchain leanprover/lean4:v4.37.1 (not installed)"),
        "{stderr}"
    );
    assert_eq!(
        fs::read_to_string(parent.join("child/lean-toolchain")).unwrap(),
        "leanprover/lean4:v4.37.1\n"
    );
}

#[test]
fn stable_is_the_default() {
    let home = Home::new();
    let list = home.run(&home.root, &["toolchain", "list"]);
    let stdout = text(&list.stdout);
    let stable = stdout
        .split("Available: stable ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap()
        .to_owned();
    let stderr = ok(&home.run(&home.root, &["--offline", "new", "fresh"]));
    assert!(stderr.contains("(not installed)"), "{stderr}");
    assert_eq!(
        fs::read_to_string(home.root.join("fresh/lean-toolchain")).unwrap(),
        format!("leanprover/lean4:{stable}\n")
    );
}

#[test]
fn a_mathlib_tag_selects_the_release() {
    let home = Home::new();
    let stderr = ok(&home.run(
        &home.root,
        &["--offline", "new", "fermat", "--mathlib=v4.36.0"],
    ));
    assert!(stderr.contains("did not get Mathlib"), "{stderr}");
    let dir = home.root.join("fermat");
    assert_eq!(
        fs::read_to_string(dir.join("lean-toolchain")).unwrap(),
        "leanprover/lean4:v4.36.0\n"
    );
    let lakefile = fs::read_to_string(dir.join("lakefile.toml")).unwrap();
    assert!(lakefile.contains("rev = \"v4.36.0\""), "{lakefile}");
    assert!(dir.join(".github/workflows/update.yml").is_file());
}

const V36: &str = "leanprover/lean4:v4.36.0";

fn file_url(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    if text.starts_with('/') {
        format!("file://{text}")
    } else {
        format!("file:///{text}")
    }
}

fn manifest(dir: &Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(dir.join("lake-manifest.json")).unwrap()).unwrap()
}

/// The entry of the package `name` in a manifest.
fn entry<'m>(manifest: &'m serde_json::Value, name: &str) -> &'m serde_json::Value {
    manifest["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == name)
        .unwrap_or_else(|| panic!("no {name} in {manifest}"))
}

/// A Mathlib in `up/mathlib` for the tests.
struct Mathlib {
    /// Its `file://` URL.
    url: String,
    /// The commit of the tag `v4.36.0`.
    tag: String,
    /// The commit of `main`, after the tag. It has the toolchain v4.37.0.
    main: String,
    /// The commits of its dependencies `batterie` and `aesop`.
    deps: BTreeMap<&'static str, String>,
    /// The URLs of the dependencies.
    dep_urls: BTreeMap<&'static str, String>,
}

impl Mathlib {
    /// `LAKE_PKG_URL_MAP` with each package. Mathlib has no Git URL in
    /// the lakefile of the project, and zan takes a local URL only from
    /// the user.
    fn url_map(&self) -> String {
        let mut map = serde_json::Map::new();
        map.insert("mathlib".to_owned(), self.url.clone().into());
        for (name, url) in &self.dep_urls {
            map.insert((*name).to_owned(), url.clone().into());
        }
        serde_json::Value::Object(map).to_string()
    }
}

/// Make a Mathlib that needs two packages and pins them in its manifest,
/// as the real one does, and save the answer of Reservoir for it. The
/// answer is old: `zan new` takes a saved answer of any age.
fn fake_mathlib(home: &Home) -> Mathlib {
    make_mathlib(home, false)
}

/// [`fake_mathlib`]. With `lean`, Mathlib has a `lakefile.lean`, as the
/// real one has, and the TOML of its configuration is in [`MATHLIB_TOML`].
/// The build files of Mathlib depend on its `lakefile.lean`.
fn make_mathlib(home: &Home, lean: bool) -> Mathlib {
    let mut deps = BTreeMap::new();
    let mut dep_urls = BTreeMap::new();
    let mut lakefile = String::from("name = \"mathlib\"\n");
    for name in ["batterie", "aesop"] {
        let dir = home.dir(&format!("up/{name}"));
        home.git(&dir, &["init", "-q"]);
        fs::write(dir.join("lakefile.toml"), format!("name = \"{name}\"\n")).unwrap();
        fs::write(dir.join("lean-toolchain"), format!("{V36}\n")).unwrap();
        deps.insert(name, home.commit(&dir, "first"));
        let url = file_url(&dir);
        writeln!(
            lakefile,
            "\n[[require]]\nname = \"{name}\"\ngit = \"{url}\"\nrev = \"main\""
        )
        .unwrap();
        dep_urls.insert(name, url);
    }
    let dir = home.dir("up/mathlib");
    home.git(&dir, &["init", "-q"]);
    fs::write(dir.join("lakefile.toml"), &lakefile).unwrap();
    fs::write(dir.join("lean-toolchain"), format!("{V36}\n")).unwrap();
    fs::write(dir.join(".gitignore"), "/.lake\n").unwrap();
    fs::write(dir.join("Mathlib.lean"), "").unwrap();
    // The manifest of Mathlib, made with a store of its own.
    let fixture_cache = home.root.join("fixture-cache");
    ok(&home.run_with(
        &dir,
        &["update", "--lake-compat"],
        &[("ZAN_CACHE_DIR", fixture_cache.to_str().unwrap())],
    ));
    // The manifest does not name the lakefile of the root, so it stays
    // right when the lakefile changes to Lean.
    if lean {
        fs::write(home.root.join(MATHLIB_TOML), lakefile).unwrap();
        fs::remove_file(dir.join("lakefile.toml")).unwrap();
        fs::write(
            dir.join("lakefile.lean"),
            "import Lake\nopen Lake DSL\n\npackage mathlib\n",
        )
        .unwrap();
    }
    let tag = home.commit(&dir, "release");
    home.git(&dir, &["tag", "-a", "-m", "release", "v4.36.0"]);
    fs::write(dir.join("lean-toolchain"), "leanprover/lean4:v4.37.0\n").unwrap();
    let main = home.commit(&dir, "next");

    let api = format!("{RESERVOIR}/packages/leanprover-community/mathlib");
    let saved = home.dir("cache/index-v1/reservoir");
    let header = format!("{{\"url\": \"{api}\", \"time\": 1700000000, \"etag\": null}}");
    let body = r#"{"data": {"name": "mathlib", "fullName": "leanprover-community/mathlib",
        "sources": [{"type": "git", "host": "github",
          "repoUrl": "https://github.com/leanprover-community/mathlib4",
          "gitUrl": "https://github.com/leanprover-community/mathlib4",
          "defaultBranch": "master"}]}}"#;
    fs::write(
        saved.join(format!("{}.json", blake3::hash(api.as_bytes()).to_hex())),
        format!("{header}\n{body}"),
    )
    .unwrap();
    Mathlib {
        url: file_url(&dir),
        tag,
        main,
        deps,
        dep_urls,
    }
}

#[test]
fn mathlib_comes_from_the_store_the_second_time() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    home.installed("v4.36.0");
    let mathlib = fake_mathlib(&home);
    let url_map = mathlib.url_map();
    let vars = [("LAKE_PKG_URL_MAP", url_map.as_str())];
    let new = |name: &str| {
        ok(&home.run_with(
            &home.root,
            &["+v4.36.0", "new", name, "--mathlib", "--no-artifacts"],
            &vars,
        ))
    };

    // The store does not have the tag, so zan asks the remote.
    let stderr = new("first");
    assert!(!stderr.contains("from the store"), "{stderr}");
    let first = home.root.join("first");
    // With `--no-artifacts`, the last line says to get the build files.
    assert!(!stderr.contains("Ready:"), "{stderr}");
    assert!(!stderr.contains("post_update"), "{stderr}");
    assert_eq!(
        stderr.trim_end().lines().last(),
        Some(no_build_line(&first).as_str())
    );
    let m = manifest(&first);
    let entry_of_mathlib = entry(&m, "mathlib");
    assert_eq!(entry_of_mathlib["rev"], mathlib.tag.as_str());
    assert_eq!(entry_of_mathlib["inputRev"], "v4.36.0");
    assert_eq!(entry_of_mathlib["url"], mathlib.url.as_str());
    assert_eq!(entry_of_mathlib["scope"], "leanprover-community");
    assert_eq!(entry_of_mathlib["inherited"], false);
    for (name, commit) in &mathlib.deps {
        let dep = entry(&m, name);
        assert_eq!(dep["rev"], commit.as_str(), "{name}");
        assert_eq!(dep["inherited"], true, "{name}");
    }
    // A release tag keeps the toolchain.
    assert_eq!(
        fs::read_to_string(first.join("lean-toolchain")).unwrap(),
        format!("{V36}\n")
    );
    for name in ["mathlib", "batterie", "aesop"] {
        let dir = first.join(".lake").join("packages").join(name);
        assert_eq!(home.git(&dir, &["status", "--porcelain"]), "", "{name}");
    }

    // With no remote, the tag and the packages come from the store.
    fs::rename(home.root.join("up"), home.root.join("gone")).unwrap();
    let stderr = new("second");
    assert!(
        stderr.contains(&format!(
            "zan took the tag v4.36.0 of mathlib from the store: commit {}",
            &mathlib.tag[..12]
        )),
        "{stderr}"
    );
    let second = home.root.join("second");
    let mut again = manifest(&second);
    again["name"] = m["name"].clone();
    assert_eq!(again, m);
    for name in ["mathlib", "batterie", "aesop"] {
        let dir = second.join(".lake").join("packages").join(name);
        assert_eq!(home.git(&dir, &["status", "--porcelain"]), "", "{name}");
    }

    let out = home.run_with(
        &home.root,
        &[
            "+v4.36.0",
            "--json",
            "new",
            "third",
            "--mathlib",
            "--no-artifacts",
        ],
        &vars,
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    let stored: Vec<serde_json::Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .filter(|e: &serde_json::Value| e["type"] == "update.stored_tag")
        .collect();
    assert_eq!(stored.len(), 1, "{stdout}");
    assert_eq!(stored[0]["package"], "mathlib");
    assert_eq!(stored[0]["tag"], "v4.36.0");
    assert_eq!(stored[0]["commit"], mathlib.tag.as_str());
}

#[test]
fn a_mathlib_branch_takes_the_toolchain_of_mathlib() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    home.installed("v4.36.0");
    let mathlib = fake_mathlib(&home);
    let url_map = mathlib.url_map();
    let stderr = ok(&home.run_with(
        &home.root,
        &[
            "+v4.36.0",
            "new",
            "head",
            "--mathlib=main",
            "--no-artifacts",
        ],
        &[("LAKE_PKG_URL_MAP", url_map.as_str())],
    ));
    assert!(!stderr.contains("from the store"), "{stderr}");
    let dir = home.root.join("head");
    let lakefile = fs::read_to_string(dir.join("lakefile.toml")).unwrap();
    assert!(lakefile.contains("rev = \"main\""), "{lakefile}");
    let m = manifest(&dir);
    assert_eq!(entry(&m, "mathlib")["rev"], mathlib.main.as_str());
    assert_eq!(entry(&m, "mathlib")["inputRev"], "main");
    // Lake writes the toolchain of Mathlib with no line feed.
    assert_eq!(
        fs::read_to_string(dir.join("lean-toolchain")).unwrap(),
        "leanprover/lean4:v4.37.0"
    );
}

/// The last line of `zan new` when the project has no build files of
/// Mathlib.
fn no_build_line(dir: &Path) -> String {
    format!(
        "Run `zan cache get` in {} before `lake build`. Without the build files of Mathlib, Lake builds Mathlib from source, and that takes hours",
        dir.display()
    )
}

/// A cache server of Mathlib on this computer. It sends the same `.ltar`
/// file for each request.
#[cfg(unix)]
struct CacheServer {
    url: String,
    requests: Arc<AtomicUsize>,
}

#[cfg(unix)]
impl CacheServer {
    fn start() -> Self {
        use std::io::{BufRead as _, BufReader, Write as _};
        // The magic of a `.ltar` file, a trace hash and a little more.
        let mut body = b"LTR3".to_vec();
        body.extend_from_slice(&7u64.to_le_bytes());
        body.extend_from_slice(b"./.lake/build/lib/lean/Mathlib.trace\0");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                }
                count.fetch_add(1, Ordering::SeqCst);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        Self { url, requests }
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

/// The variables for a `zan new` that gets the build files of Mathlib
/// from `cache_url`. Each request to another computer goes to a proxy on
/// port 9, where nothing listens, so no test reaches the network.
#[cfg(unix)]
fn cache_vars<'a>(url_map: &'a str, cache_url: &'a str) -> [(&'static str, &'a str); 6] {
    [
        ("LAKE_PKG_URL_MAP", url_map),
        ("MATHLIB_CACHE_GET_URL", cache_url),
        ("HTTPS_PROXY", "http://127.0.0.1:9"),
        ("HTTP_PROXY", "http://127.0.0.1:9"),
        ("ALL_PROXY", "http://127.0.0.1:9"),
        ("ZAN_HTTP_TIMEOUT", "5"),
    ]
}

#[cfg(unix)]
#[test]
fn a_mathlib_project_gets_the_build_files() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let unpacks = home.root.join("leantar.log");
    home.lean_mathlib_toolchain(&format!(
        "#!/bin/sh\ncat > /dev/null\necho \"$*\" >> '{}'\n",
        unpacks.display()
    ));
    let mathlib = make_mathlib(&home, true);
    let url_map = mathlib.url_map();
    let server = CacheServer::start();
    let stderr = ok(&home.run_with(
        &home.root,
        &["+v4.36.0", "new", "built", "--mathlib"],
        &cache_vars(&url_map, &server.url),
    ));
    let dir = home.root.join("built");
    assert_eq!(
        entry(&manifest(&dir), "mathlib")["rev"],
        mathlib.tag.as_str()
    );
    // zan got the file of the one module of Mathlib and unpacked it.
    assert_eq!(server.requests(), 1, "{stderr}");
    let unpacked = fs::read_to_string(&unpacks).unwrap_or_default();
    assert_eq!(unpacked.lines().count(), 1, "{stderr}");
    assert!(!stderr.contains("post_update"), "{stderr}");
    assert!(!stderr.contains("zan cache get"), "{stderr}");
    assert_eq!(
        stderr.trim_end().lines().last(),
        Some("Ready: cd ./built && lake build")
    );
}

#[cfg(unix)]
#[test]
fn a_failed_get_keeps_the_project() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let unpacks = home.root.join("leantar.log");
    home.lean_mathlib_toolchain(&format!(
        "#!/bin/sh\ncat > /dev/null\necho \"$*\" >> '{}'\n",
        unpacks.display()
    ));
    let mathlib = make_mathlib(&home, true);
    let url_map = mathlib.url_map();
    // Nothing listens on port 9, so each download fails.
    let out = home.run_with(
        &home.root,
        &["+v4.36.0", "new", "nofiles", "--mathlib"],
        &cache_vars(&url_map, "http://127.0.0.1:9"),
    );
    let stderr = text(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(stderr.contains("error"), "{stderr}");
    assert!(!unpacks.exists(), "{stderr}");
    let dir = home.root.join("nofiles");
    assert_eq!(
        entry(&manifest(&dir), "mathlib")["rev"],
        mathlib.tag.as_str()
    );
    for name in ["mathlib", "batterie", "aesop"] {
        let package = dir.join(".lake").join("packages").join(name);
        assert_eq!(home.git(&package, &["status", "--porcelain"]), "", "{name}");
    }
    assert_eq!(
        stderr.trim_end().lines().last(),
        Some(no_build_line(&dir).as_str())
    );
}

#[cfg(unix)]
#[test]
fn an_old_release_runs_lake_init() {
    let home = Home::new();
    home.fake_lake("v4.30.0");
    let stderr = ok(&home.run(
        &home.root,
        &["+v4.30.0", "--offline", "new", "old", "--template", "math"],
    ));
    assert!(stderr.contains("Created project `old`"), "{stderr}");
    let dir = home.root.join("old");
    assert_eq!(
        fs::read_to_string(dir.join("lake-args.txt")).unwrap(),
        "init old math.toml --offline\nleanprover/lean4:v4.30.0\n"
    );
    // Lake wrote the files, so zan wrote none.
    assert!(!dir.join("lakefile.toml").exists());
}

// `zan gc` keeps the toolchain of a recorded project. Before the first
// `lake` in it, only `zan new` and `zan init` can record the project. The
// toolchain need not be installed.
#[test]
fn new_and_init_record_the_project() {
    let home = Home::new();
    let v36 = "leanprover/lean4:v4.36.0";
    ok(&home.run(&home.root, &["+v4.36.0", "--offline", "new", "made"]));
    let made = home.root.join("made");
    assert_eq!(
        recorded(&home.root.join("data")),
        [(made.clone(), v36.to_owned())]
    );

    let dir = home.dir("pkg");
    ok(&home.run(&dir, &["+v4.36.0", "--offline", "init"]));
    let both = [(made, v36.to_owned()), (dir.clone(), v36.to_owned())];
    assert_eq!(recorded(&home.root.join("data")), both);

    // A failed command records nothing.
    let out = home.run(&dir, &["+v4.36.0", "--offline", "init"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(recorded(&home.root.join("data")), both);
}

// A record that zan cannot write does not stop the command.
#[test]
fn new_works_when_the_record_cannot_be_written() {
    let home = Home::new();
    fs::write(home.root.join("data"), "a file, not a directory").unwrap();
    ok(&home.run(&home.root, &["+v4.36.0", "--offline", "new", "made"]));
    assert!(home.root.join("made/lakefile.toml").is_file());
}
