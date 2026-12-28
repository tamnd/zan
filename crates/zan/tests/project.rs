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

mod common;

#[cfg(unix)]
use common::CacheServer;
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
            .env("ZAN_LEANTAR", "toolchain")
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
        common::mathlib_toolchain(
            &self.installed("v4.36.0"),
            &self.root.join(MATHLIB_TOML),
            leantar,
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

/// Such a project cannot build, because two packages have the module
/// `Mathlib`.
#[test]
fn a_project_with_mathlib_cannot_have_the_name_of_a_library() {
    let home = Home::new();
    home.installed("v4.36.0");
    // The root has the folder `cache` of zan itself.
    let work = home.root.join("work");
    fs::create_dir_all(&work).unwrap();
    for args in [
        ["new", "mathlib", "--mathlib"],
        ["new", "Aesop", "--template=math"],
        ["new", "cache", "--mathlib"],
        ["new", "import-graph", "--template=math-lax"],
        ["init", "mathlib", "--mathlib"],
    ] {
        let out = home.run(&work, &[&["+v4.36.0", "--offline"], &args[..]].concat());
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        let stderr = text(&out.stderr);
        assert!(stderr.contains("Z0315"), "{stderr}");
        assert!(stderr.contains("a project with Mathlib"), "{stderr}");
        assert!(!work.join(args[1]).exists(), "{args:?}");
    }
    // With no Mathlib there is no other package.
    ok(&home.run(&work, &["+v4.36.0", "--offline", "new", "mathlib"]));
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
    zan_cache_mathlib::key::sample::write(&dir, 5).unwrap();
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
    // The update is a part of the command, so the result is the project.
    let last: serde_json::Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(last["type"], "result", "{stdout}");
    assert_eq!(last["data"]["name"], "third", "{stdout}");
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

/// The build files of Mathlib only fit its own toolchain, and Lake never
/// goes back to an older one. So the newest stable release is wrong here.
#[test]
fn a_mathlib_commit_selects_the_toolchain_of_mathlib() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    home.installed("v4.36.0");
    let mathlib = fake_mathlib(&home);
    let url_map = mathlib.url_map();
    let vars = [("LAKE_PKG_URL_MAP", url_map.as_str())];
    let rev = format!("--mathlib={}", mathlib.tag);
    let stderr = ok(&home.run_with(
        &home.root,
        &["new", "pinned", &rev, "--no-artifacts"],
        &vars,
    ));
    assert!(
        stderr.contains(&format!("Toolchain {V36} (installed)")),
        "{stderr}"
    );
    let dir = home.root.join("pinned");
    assert_eq!(
        fs::read_to_string(dir.join("lean-toolchain")).unwrap(),
        format!("{V36}\n")
    );
    assert_eq!(entry(&manifest(&dir), "mathlib")["rev"], mathlib.tag);

    // The first digits of a commit are not a revision for git. zan says so
    // before it makes the project.
    let short = format!("--mathlib={}", &mathlib.tag[..10]);
    let out = home.run_with(&home.root, &["new", "short", &short], &vars);
    assert_eq!(out.status.code(), Some(1));
    let stderr = text(&out.stderr);
    assert!(stderr.contains("Z0109"), "{stderr}");
    assert!(stderr.contains("the full hash of a commit"), "{stderr}");
    assert!(!home.root.join("short").exists());
}

/// The last line of `zan new` when the project has no build files of
/// Mathlib.
fn no_build_line(dir: &Path) -> String {
    format!(
        "Before `lake build` in {}, run `zan cache get` for all of Mathlib, or `zan cache get --needed` for only the modules that you import",
        dir.display()
    )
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
    assert!(!stderr.contains("Ready"), "{stderr}");
    assert_eq!(
        stderr.trim_end().lines().last(),
        Some(get_failed_line(&dir, "zan cache get").as_str())
    );
}

/// The last line of `zan new` when its get failed and `command` gets the
/// build files.
#[cfg(unix)]
fn get_failed_line(dir: &Path, command: &str) -> String {
    format!(
        "The project has no build files of Mathlib. Before `lake build`, run `{command}` in {}",
        dir.display()
    )
}

/// The build files of the one module of Mathlib in [`old_mathlib`]. The
/// trace has the hash of the header of the file that [`CacheServer`]
/// sends.
#[cfg(unix)]
const OLD_LIB: &str = ".lake/packages/mathlib/.lake/build/lib/lean";

/// The line that the fake `lake` of [`old_mathlib`] logs for the `lake update`
/// of `zan new`. The `1` is the value of `MATHLIB_NO_CACHE_ON_UPDATE`.
#[cfg(unix)]
const UPDATED: &str = "lake update --keep-toolchain 1\n";

/// Install v4.30.0, a release whose `lake update` zan does not know, so
/// zan runs it. That `lake update` copies the files of a Mathlib project
/// that has one module and needs no other package. `lake init` writes
/// a lakefile and `lean-toolchain`, then does the same, and writes the value
/// of `MATHLIB_NO_CACHE_ON_UPDATE` to `env.log`. The `leantar` writes the
/// value too. `lake translate-config` answers as in
/// [`Home::lean_mathlib_toolchain`].
///
/// With `hook`, the `lake update` then writes the build files of the
/// module, as the hook of a Mathlib that does not know the variable does:
/// with mode 644 and no journal of zan. `lake exe` writes them too, and
/// exits with `FAKE_CACHE_EXIT`, or 0.
#[cfg(unix)]
fn old_mathlib(home: &Home, hook: bool) -> PathBuf {
    let v30 = "leanprover/lean4:v4.30.0";
    let rev = "3".repeat(40);
    let files = home.dir("old-mathlib");
    fs::write(
        files.join("lake-manifest.json"),
        format!(
            r#"{{"version": "1.1.0", "packagesDir": ".lake/packages", "packages": [{{"url": "https://github.com/leanprover-community/mathlib4", "type": "git", "subDir": null, "scope": "leanprover-community", "rev": "{rev}", "name": "mathlib", "manifestFile": "lake-manifest.json", "inputRev": "v4.30.0", "inherited": false, "configFile": "lakefile.lean"}}], "name": "old", "lakeDir": ".lake"}}"#
        ),
    )
    .unwrap();
    let mathlib = home.dir("old-mathlib/.lake/packages/mathlib");
    fs::write(
        mathlib.join("lakefile.lean"),
        "import Lake\nopen Lake DSL\n\npackage mathlib\n",
    )
    .unwrap();
    let toml = home.root.join(MATHLIB_TOML);
    fs::write(&toml, "name = \"mathlib\"\n").unwrap();
    fs::write(mathlib.join("lean-toolchain"), format!("{v30}\n")).unwrap();
    fs::write(
        mathlib.join("lake-manifest.json"),
        r#"{"version": "1.1.0", "packagesDir": ".lake/packages", "packages": [], "name": "mathlib", "lakeDir": ".lake"}"#,
    )
    .unwrap();
    fs::write(mathlib.join("Mathlib.lean"), "").unwrap();
    zan_cache_mathlib::key::sample::write(&mathlib, 5).unwrap();

    let log = home.root.join("env.log");
    let toolchain = home.installed("v4.30.0");
    common::mathlib_toolchain(
        &toolchain,
        &toml,
        &format!(
            "#!/bin/sh\ncat > /dev/null\necho \"leantar $* ${{MATHLIB_NO_CACHE_ON_UPDATE-unset}}\" >> '{}'\n",
            log.display()
        ),
    );
    let build = format!(
        "mkdir -p {OLD_LIB}\nprintf '{{\"depHash\": \"0000000000000007\"}}' > {OLD_LIB}/Mathlib.trace\nprintf olean > {OLD_LIB}/Mathlib.olean\nchmod 644 {OLD_LIB}/Mathlib.trace {OLD_LIB}/Mathlib.olean\n"
    );
    let hook = if hook { build.as_str() } else { "" };
    common::write_program(
        &toolchain.join("bin/lake"),
        &format!(
            "#!/bin/sh\nif [ \"$1\" = translate-config ]; then\n  for out; do :; done\n  cp '{toml}' \"$out\"\n  exit\nfi\necho \"lake $* ${{MATHLIB_NO_CACHE_ON_UPDATE-unset}}\" >> '{log}'\ncase \"$1\" in\n  update) ;;\n  init) printf 'name = \"old\"\\n\\n[[require]]\\nname = \"mathlib\"\\nscope = \"leanprover-community\"\\n' > lakefile.toml\n    echo {v30} > lean-toolchain ;;\n  exe) {build}    exit ${{FAKE_CACHE_EXIT-0}} ;;\n  *) exit 1 ;;\nesac\ncp -R '{files}/.' .\n{hook}",
            toml = toml.display(),
            log = log.display(),
            files = files.display(),
        ),
    );
    log
}

/// The variables for a `zan new` that gets the build files of Mathlib
/// from `cache_url`, as [`cache_vars`] gives them, with no URL map.
#[cfg(unix)]
fn old_vars(cache_url: &str) -> Vec<(&'static str, &str)> {
    cache_vars("{}", cache_url)
        .into_iter()
        .filter(|(name, _)| *name != "LAKE_PKG_URL_MAP")
        .collect()
}

// zan runs the `lake update` of a toolchain that it does not know with
// MATHLIB_NO_CACHE_ON_UPDATE=1, and gets the build files itself. Before,
// with the variable in the shell of the user, `zan new` said "Ready" and
// the project had no build files.
#[cfg(unix)]
#[test]
fn zan_gets_the_build_files_after_the_lake_update_of_the_toolchain() {
    for shell in [None, Some("1")] {
        let home = Home::new();
        let log = old_mathlib(&home, false);
        let server = CacheServer::start();
        let mut vars = old_vars(&server.url);
        vars.extend(shell.map(|value| ("MATHLIB_NO_CACHE_ON_UPDATE", value)));
        let stderr = ok(&home.run_with(&home.root, &["new", "old", "--mathlib=v4.30.0"], &vars));
        assert!(
            stderr.contains("so it runs the `lake update` of the toolchain"),
            "{stderr}"
        );
        // Only the `lake update` gets the variable from zan.
        let leantar = shell.unwrap_or("unset");
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            format!("{UPDATED}leantar -x --delete-corrupted -j - {leantar}\n"),
            "{shell:?} {stderr}"
        );
        assert_eq!(server.requests(), 1, "{shell:?} {stderr}");
        assert_eq!(
            stderr.trim_end().lines().last(),
            Some("Ready: cd ./old && lake build"),
            "{shell:?}"
        );
    }
}

// The hook of an old Mathlib does not know the variable, so it writes the
// build files. The get of zan then finds them in place.
#[cfg(unix)]
#[test]
fn the_get_takes_the_files_of_an_old_hook() {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new();
    let log = old_mathlib(&home, true);
    let server = CacheServer::start();
    let stderr = ok(&home.run_with(
        &home.root,
        &["new", "old", "--mathlib=v4.30.0"],
        &old_vars(&server.url),
    ));
    // zan downloads the file to read its header, and unpacks nothing.
    assert_eq!(server.requests(), 1, "{stderr}");
    assert_eq!(fs::read_to_string(&log).unwrap(), UPDATED);
    let lib = home.root.join("old").join(OLD_LIB);
    assert_eq!(fs::read(lib.join("Mathlib.olean")).unwrap(), b"olean");
    let mode = fs::metadata(lib.join("Mathlib.olean"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o644);
    assert_eq!(
        stderr.trim_end().lines().last(),
        Some("Ready: cd ./old && lake build")
    );
}

// The get of zan fails, so `zan new` says that the build files are
// missing, and gives the `get` of Mathlib itself.
#[cfg(unix)]
#[test]
fn a_failed_get_after_the_lake_update_of_the_toolchain_names_the_get_of_mathlib() {
    let home = Home::new();
    old_mathlib(&home, false);
    // Nothing listens on port 9, so each download fails.
    let out = home.run_with(
        &home.root,
        &["new", "old", "--mathlib=v4.30.0"],
        &old_vars("http://127.0.0.1:9"),
    );
    let stderr = text(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(!stderr.contains("Ready"), "{stderr}");
    let dir = home.root.join("old");
    assert_eq!(
        stderr.trim_end().lines().last(),
        Some(get_failed_line(&dir, "lake exe cache get").as_str())
    );
}

// zan's get does not know the hash code of this Mathlib, so it runs the
// get of Mathlib itself, as the hook did before. zan says "Ready" only if
// that get ends with 0.
#[cfg(unix)]
#[test]
fn an_unknown_hash_code_runs_the_get_of_mathlib() {
    for code in ["0", "1"] {
        let home = Home::new();
        let log = old_mathlib(&home, false);
        let mathlib = home.root.join("old-mathlib/.lake/packages/mathlib");
        fs::write(mathlib.join("Cache/Hashing.lean"), "def other := 1\n").unwrap();
        let server = CacheServer::start();
        let mut vars = old_vars(&server.url);
        vars.push(("FAKE_CACHE_EXIT", code));
        let out = home.run_with(&home.root, &["new", "old", "--mathlib=v4.30.0"], &vars);
        let stderr = text(&out.stderr);
        assert!(
            stderr.contains("zan runs Mathlib's own `lake exe cache get`"),
            "{stderr}"
        );
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            format!("{UPDATED}lake exe cache get unset\n"),
            "{stderr}"
        );
        assert_eq!(server.requests(), 0, "{stderr}");
        let dir = home.root.join("old");
        let last = stderr.trim_end().lines().last();
        if code == "0" {
            assert!(out.status.success(), "{stderr}");
            assert_eq!(last, Some("Ready: cd ./old && lake build"));
            assert!(dir.join(OLD_LIB).join("Mathlib.olean").is_file());
        } else {
            assert!(!out.status.success(), "{stderr}");
            assert!(!stderr.contains("Ready"), "{stderr}");
            let failed = get_failed_line(&dir, "lake exe cache get");
            assert_eq!(last, Some(failed.as_str()));
        }
    }
}

// zan runs the `lake init` of an older release with
// MATHLIB_NO_CACHE_ON_UPDATE=1, and gets the build files after it. Before,
// with the variable in the shell of the user, `zan new` said "Ready" and
// the project had no build files.
#[cfg(unix)]
#[test]
fn zan_gets_the_build_files_after_the_lake_init_of_an_old_release() {
    for shell in [None, Some("1")] {
        let home = Home::new();
        let log = old_mathlib(&home, false);
        let server = CacheServer::start();
        let mut vars = old_vars(&server.url);
        vars.extend(shell.map(|value| ("MATHLIB_NO_CACHE_ON_UPDATE", value)));
        let args = ["+v4.30.0", "new", "old", "--template", "math"];
        let stderr = ok(&home.run_with(&home.root, &args, &vars));
        let leantar = shell.unwrap_or("unset");
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            format!("lake init old math.toml 1\nleantar -x --delete-corrupted -j - {leantar}\n"),
            "{shell:?} {stderr}"
        );
        assert_eq!(server.requests(), 1, "{shell:?} {stderr}");
        assert_eq!(
            stderr.trim_end().lines().last(),
            Some("Ready: cd ./old && lake build"),
            "{shell:?}"
        );
    }
}

// The get after `lake init` fails, so `zan new` says that the build files
// are missing, and gives the `get` of Mathlib itself.
#[cfg(unix)]
#[test]
fn a_failed_get_after_the_lake_init_of_an_old_release_names_the_get_of_mathlib() {
    let home = Home::new();
    old_mathlib(&home, false);
    let out = home.run_with(
        &home.root,
        &["+v4.30.0", "new", "old", "--template", "math"],
        &old_vars("http://127.0.0.1:9"),
    );
    let stderr = text(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(!stderr.contains("Ready"), "{stderr}");
    let dir = home.root.join("old");
    assert_eq!(
        stderr.trim_end().lines().last(),
        Some(get_failed_line(&dir, "lake exe cache get").as_str())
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
