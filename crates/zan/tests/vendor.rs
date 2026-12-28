//! `zan vendor` and `ZAN_SHARED_PACKAGES` on a workspace whose root `app` requires `a` and `b` from
//! Git repositories on the disk. `LAKE_PKG_URL_MAP` has their `file://`
//! URLs. No test uses Lean or the network.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

#[cfg(unix)]
#[path = "../../zan-self/tests/common/sign.rs"]
mod sign;

const BIN: &str = env!("CARGO_BIN_EXE_zan");
const LEAN: &str = "leanprover/lean4:v4.37.1\n";
const OVERRIDES: &str = ".lake/package-overrides.json";

/// The workspace `ws` and the repositories `up/a` and `up/b`.
struct App {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    urls: BTreeMap<&'static str, String>,
    /// More variables for zan.
    vars: Vec<(&'static str, String)>,
    /// The value of `ZAN_SHARED_PACKAGES`.
    shared: Option<PathBuf>,
}

impl App {
    /// The workspace after `zan update`, or `None` if there is no git.
    fn new() -> Option<Self> {
        let git = Command::new("git").arg("--version").output();
        if !git.is_ok_and(|out| out.status.success()) {
            return None;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        // Git on Windows does not read a `\\?\` path.
        let root = root.to_str().unwrap();
        let root = PathBuf::from(root.strip_prefix(r"\\?\").unwrap_or(root));
        let mut app = App {
            _tmp: tmp,
            root,
            urls: BTreeMap::new(),
            vars: Vec::new(),
            shared: None,
        };
        app.write(
            "home/.gitconfig",
            "[user]\n\tname = zan test\n\temail = test@example.invalid\n\
             [init]\n\tdefaultBranch = main\n\
             [protocol \"file\"]\n\tallow = always\n\
             [core]\n\tautocrlf = false\n",
        );
        for name in ["a", "b"] {
            app.repo(name);
        }
        app.require(&["a", "b"]);
        app.write("ws/lean-toolchain", LEAN);
        app.ok(&["update"]);
        Some(app)
    }

    fn write(&self, file: &str, text: &str) {
        let file = self.root.join(file);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }

    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.root.join(file)).unwrap()
    }

    fn exists(&self, file: &str) -> bool {
        self.root.join(file).exists()
    }

    fn json(&self, file: &str) -> Value {
        serde_json::from_str(&self.read(file)).unwrap()
    }

    fn remove(&self, dir: &str) {
        fs::remove_dir_all(self.root.join(dir)).unwrap();
    }

    fn env(&self, command: &mut Command) {
        command
            .env("HOME", self.root.join("home"))
            .env("USERPROFILE", self.root.join("home"))
            .env("GIT_CONFIG_GLOBAL", self.root.join("home/.gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("LC_ALL", "C");
    }

    fn git(&self, dir: &str, args: &[&str]) -> String {
        let mut command = Command::new("git");
        command.arg("-C").arg(self.root.join(dir)).args(args);
        self.env(&mut command);
        let out = command.output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "git {args:?}: {stderr}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn repo(&mut self, name: &'static str) {
        let dir = format!("up/{name}");
        self.write(
            &format!("{dir}/lakefile.toml"),
            &format!("name = \"{name}\"\n"),
        );
        self.write(&format!("{dir}/lean-toolchain"), LEAN);
        self.write(&format!("{dir}/src/README"), "first\n");
        self.git(&dir, &["init", "-q"]);
        self.git(&dir, &["add", "-A"]);
        self.git(&dir, &["commit", "-q", "-m", "first"]);
        let path = self.root.join(&dir);
        let path = path.to_str().unwrap().replace('\\', "/");
        let url = format!("file:///{}", path.trim_start_matches('/'));
        self.urls.insert(name, url);
    }

    /// The root requires these packages.
    fn require(&self, names: &[&str]) {
        let requires: Vec<String> = names
            .iter()
            .map(|name| {
                let url = &self.urls[name];
                format!("\n[[require]]\nname = \"{name}\"\ngit = \"{url}\"\nrev = \"main\"\n")
            })
            .collect();
        let text = format!("name = \"app\"\n{}", requires.concat());
        self.write("ws/lakefile.toml", &text);
    }

    /// A new commit in the repository `name`, and the pin of it in the
    /// manifest, as after a `git pull` of the workspace.
    fn advance(&self, name: &str, text: &str) {
        let dir = format!("up/{name}");
        let old = self.git(&dir, &["rev-parse", "HEAD"]);
        self.write(&format!("{dir}/src/README"), text);
        self.git(&dir, &["commit", "-q", "-a", "-m", "next"]);
        let new = self.git(&dir, &["rev-parse", "HEAD"]);
        let file = "ws/lake-manifest.json";
        self.write(file, &self.read(file).replace(&old, &new));
    }

    fn zan(&self, args: &[&str]) -> Output {
        let mut command = Command::new(BIN);
        command.args(args).current_dir(self.root.join("ws"));
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy();
            if ["ZAN_", "LAKE_", "ELAN_", "MATHLIB_"]
                .iter()
                .any(|start| name.starts_with(start))
            {
                command.env_remove(&key);
            }
        }
        self.env(&mut command);
        if let Some(dir) = &self.shared {
            command.env("ZAN_SHARED_PACKAGES", dir);
        }
        command
            .env("NO_COLOR", "1")
            .env("ZAN_CACHE_DIR", self.root.join("cache"))
            .env("ZAN_CONFIG_DIR", self.root.join("config"))
            .env("ZAN_HOME", self.root.join("zan-home"))
            .env("ELAN_HOME", self.root.join("elan"))
            .env("RESERVOIR_API_URL", "http://127.0.0.1:9/api/v1")
            .env(
                "LAKE_PKG_URL_MAP",
                serde_json::to_string(&self.urls).unwrap(),
            )
            .envs(self.vars.iter().map(|(name, value)| (name, value)))
            .output()
            .unwrap()
    }

    /// Run zan, which must end with `code`, and give its stderr.
    fn run(&self, code: i32, args: &[&str]) -> String {
        let out = self.zan(args);
        let text = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(code), "zan {args:?}: {text}");
        text
    }

    fn ok(&self, args: &[&str]) -> String {
        self.run(0, args)
    }
}

impl App {
    /// The directory `opt` has the packages of the workspace, and the
    /// workspace has none.
    fn share() -> Option<Self> {
        let mut app = App::new()?;
        app.move_packages();
        Some(app)
    }

    fn move_packages(&mut self) {
        for file in ["lakefile.toml", "lake-manifest.json", "lean-toolchain"] {
            self.write(&format!("opt/{file}"), &self.read(&format!("ws/{file}")));
        }
        fs::rename(self.root.join("ws/.lake"), self.root.join("opt/.lake")).unwrap();
        self.shared = Some(self.root.join("opt"));
    }

    fn sync(&self) -> String {
        self.ok(&["sync", "--no-toolchain"])
    }

    /// The packages that the overrides take from `opt`.
    fn taken(&self) -> Vec<String> {
        let file = format!("ws/{OVERRIDES}");
        if !self.exists(&file) {
            return Vec::new();
        }
        let overrides = self.json(&file);
        let opt = self.root.join("opt/.lake/packages");
        let mut taken: Vec<String> = dirs(&overrides)
            .into_iter()
            .filter(|(name, dir)| Path::new(dir) == opt.join(name))
            .map(|(name, _)| name.to_owned())
            .collect();
        taken.sort_unstable();
        taken
    }
}

/// The names and the directories of the entries of a file.
fn dirs(file: &Value) -> Vec<(&str, &str)> {
    let packages = file["packages"].as_array().unwrap();
    let text = |entry: &'_ Value, key: &str| entry[key].as_str().unwrap_or_default().to_owned();
    packages
        .iter()
        .map(|e| {
            assert_eq!(text(e, "type"), "path");
            (e["name"].as_str().unwrap(), e["dir"].as_str().unwrap())
        })
        .collect()
}

#[test]
fn the_build_needs_no_git_and_no_network_after_a_vendor() {
    let Some(app) = App::new() else { return };
    let manifest = app.read("ws/lake-manifest.json");
    let text = app.ok(&["vendor"]);
    assert!(
        text.contains("The build uses 2 packages in vendor: copied 2\n"),
        "{text}"
    );
    assert!(text.contains("in each new clone of the project"), "{text}");
    assert_eq!(app.read("ws/vendor/a/src/README"), "first\n");
    assert!(!app.exists("ws/vendor/a/.git"));
    assert!(!app.exists("ws/.lake/zan/vendor"));
    assert_eq!(app.read("ws/lake-manifest.json"), manifest);
    let overrides = app.json(&format!("ws/{OVERRIDES}"));
    let mut found = dirs(&overrides);
    found.sort_unstable();
    assert_eq!(found, [("a", "vendor/a"), ("b", "vendor/b")]);

    let text = app.ok(&["vendor"]);
    assert!(text.contains("in vendor: nothing changed\n"), "{text}");
    let text = app.ok(&["vendor", "--check"]);
    assert!(
        text.contains("2 copies in vendor match the manifest"),
        "{text}"
    );

    for dir in ["up", "cache", "ws/.lake/packages"] {
        app.remove(dir);
    }
    app.ok(&["sync", "--offline", "--no-toolchain"]);
    assert!(!app.exists("ws/.lake/packages/a"));
    app.ok(&["sync", "--check", "--offline", "--no-toolchain"]);
    let text = app.ok(&["lock", "--check"]);
    assert!(!text.contains("did not check"), "{text}");
}

#[test]
fn a_new_clone_gets_its_overrides_back_with_no_network() {
    let Some(app) = App::new() else { return };
    app.ok(&["vendor"]);
    for dir in ["up", "cache", "ws/.lake"] {
        app.remove(dir);
    }
    let text = app.ok(&["--offline", "vendor"]);
    assert!(text.contains("in vendor: nothing changed\n"), "{text}");
    assert!(app.exists(&format!("ws/{OVERRIDES}")));
}

#[test]
fn sync_names_the_copies_that_no_build_uses() {
    let Some(app) = App::new() else { return };
    app.ok(&["vendor"]);
    fs::remove_file(app.root.join("ws").join(OVERRIDES)).unwrap();
    let text = app.ok(&["sync", "--no-toolchain"]);
    assert!(
        text.contains("Run `zan vendor` to build from them"),
        "{text}"
    );
}

#[test]
fn only_the_package_with_a_new_commit_is_copied() {
    let Some(app) = App::new() else { return };
    app.ok(&["vendor"]);
    app.write("ws/vendor/a/.lake/build/x", "built");
    app.write("ws/vendor/b/.lake/build/x", "built");
    app.advance("a", "second\n");

    let text = app.run(1, &["vendor", "--check"]);
    assert!(
        text.contains("vendor/a is not at the commit of the manifest"),
        "{text}"
    );
    assert!(!text.contains("vendor/b"), "{text}");
    let text = app.ok(&["sync", "--no-toolchain"]);
    assert!(
        text.contains("the copy of a is not at the commit of the manifest"),
        "{text}"
    );

    let text = app.ok(&["vendor"]);
    assert!(
        text.contains("The build uses 2 packages in vendor: copied 1\n"),
        "{text}"
    );
    assert!(!text.contains("new clone"), "{text}");
    assert_eq!(app.read("ws/vendor/a/src/README"), "second\n");
    for name in ["a", "b"] {
        assert_eq!(
            app.read(&format!("ws/vendor/{name}/.lake/build/x")),
            "built"
        );
    }
    app.ok(&["vendor", "--check"]);
}

#[test]
fn an_edited_copy_stays() {
    let Some(app) = App::new() else { return };
    app.ok(&["vendor"]);
    let file = "ws/vendor/a/src/README";
    app.write(file, "mine\n");
    let text = app.ok(&["vendor"]);
    assert!(text.contains("vendor has changes in a"), "{text}");
    let text = app.run(1, &["vendor", "--check"]);
    assert!(
        text.contains("vendor/a does not have the files of its commit"),
        "{text}"
    );

    // A new commit would replace the changes.
    app.advance("a", "second\n");
    let record = app.read("ws/vendor/zan-vendor.json");
    let text = app.run(1, &["vendor"]);
    assert!(text.contains("`zan vendor` would remove them"), "{text}");
    assert_eq!(app.read(file), "mine\n");
    assert_eq!(app.read("ws/vendor/zan-vendor.json"), record);
    app.remove("ws/vendor/a");
    app.ok(&["vendor"]);
    assert_eq!(app.read(file), "second\n");
}

/// A kill between the copies and the record: the record has the old
/// commit, and the copy is the new one.
#[test]
fn a_run_after_a_kill_takes_the_copies_that_are_in_place() {
    let Some(app) = App::new() else { return };
    app.ok(&["vendor"]);
    let record = app.read("ws/vendor/zan-vendor.json");
    app.advance("a", "second\n");
    app.ok(&["vendor"]);
    app.write("ws/vendor/zan-vendor.json", &record);
    app.write("ws/.lake/zan/vendor/new/a/x", "half");
    app.ok(&["vendor"]);
    app.ok(&["vendor", "--check"]);
    assert_ne!(app.read("ws/vendor/zan-vendor.json"), record);
}

#[test]
fn the_copy_of_a_removed_package_goes() {
    let Some(app) = App::new() else { return };
    app.ok(&["vendor"]);
    app.require(&["a"]);
    let text = app.run(1, &["vendor"]);
    assert!(text.contains("Z0308"), "{text}");
    app.ok(&["lock"]);
    let text = app.run(1, &["vendor", "--check"]);
    assert!(
        text.contains("the project does not need vendor/b"),
        "{text}"
    );
    let text = app.ok(&["vendor"]);
    assert!(text.contains("1 package in vendor: removed 1\n"), "{text}");
    assert!(!app.exists("ws/vendor/b"));
    let overrides = app.json(&format!("ws/{OVERRIDES}"));
    assert_eq!(dirs(&overrides), [("a", "vendor/a")]);
}

#[test]
fn an_override_of_the_user_stays() {
    let Some(app) = App::new() else { return };
    let own = r#"{"schemaVersion": "1.1.0", "packages": [{"type": "path", "name": "b", "dir": "../up/b", "inherited": false, "mine": 1}]}"#;
    app.write(&format!("ws/{OVERRIDES}"), own);
    let text = app.ok(&["vendor"]);
    assert!(text.contains("has another source for b"), "{text}");
    let overrides = app.json(&format!("ws/{OVERRIDES}"));
    assert_eq!(dirs(&overrides), [("b", "../up/b"), ("a", "vendor/a")]);
    assert_eq!(overrides["packages"][0]["mine"], 1);
}

#[test]
fn another_directory() {
    let Some(app) = App::new() else { return };
    app.ok(&["vendor"]);
    let text = app.ok(&["vendor", "third/party"]);
    assert!(text.contains("no longer uses `vendor`"), "{text}");
    let overrides = app.json(&format!("ws/{OVERRIDES}"));
    assert_eq!(
        dirs(&overrides),
        [("b", "third/party/b"), ("a", "third/party/a")]
    );
    // The directory in use is the default.
    app.ok(&["vendor"]);
    app.ok(&["vendor", "--check"]);
    assert_eq!(app.json(&format!("ws/{OVERRIDES}")), overrides);

    app.write("ws/mine/x", "x");
    for dir in ["mine", ".", "..", ".lake/packages", "../other"] {
        let text = app.run(1, &["vendor", dir]);
        assert!(text.contains("zan cannot put the copies"), "{dir}: {text}");
    }
    assert_eq!(app.read("ws/mine/x"), "x");
}

/// The record can come from other people, and zan removes the copies that
/// the project does not need.
#[test]
fn a_record_cannot_name_a_directory_outside() {
    let Some(app) = App::new() else { return };
    app.ok(&["vendor"]);
    let record = app.read("ws/vendor/zan-vendor.json");
    for name in ["..", "../../home", "«a/b»"] {
        let text = record.replace("\"name\": \"b\"", &format!("\"name\": \"{name}\""));
        assert_ne!(text, record);
        app.write("ws/vendor/zan-vendor.json", &text);
        app.run(1, &["vendor"]);
        assert!(app.exists("home/.gitconfig"), "{name}");
        assert!(app.exists("ws/lakefile.toml"), "{name}");
    }
}

/// `zan export nix`. The workflow `nix` runs Nix with such a file.
#[cfg(unix)]
mod nix {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::TcpListener;

    use super::App;
    use super::sign::Signer;

    const TARGETS: [&str; 4] = [
        "x86_64-unknown-linux-musl",
        "aarch64-unknown-linux-musl",
        "x86_64-apple-darwin",
        "aarch64-apple-darwin",
    ];

    /// A server with the checksum file of a release of zan and its
    /// signature, and the public key.
    fn releases() -> (String, String) {
        let sums: Vec<String> = TARGETS
            .iter()
            .zip(["1", "2", "3", "4"])
            .map(|(target, digit)| format!("{}  zan-{target}.tar.gz\n", digit.repeat(64)))
            .collect();
        let sums = sums.concat();
        let signer = Signer::new();
        let signature = signer.sign(env!("CARGO_PKG_VERSION"), sums.as_bytes());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let lines = BufReader::new(stream.try_clone().unwrap()).lines();
                let request: Vec<String> = lines
                    .map_while(Result::ok)
                    .take_while(|l| !l.is_empty())
                    .collect();
                let for_signature = request.first().is_some_and(|l| l.contains(".minisig "));
                let body = if for_signature { &signature } else { &sums };
                let head = "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length:";
                let _ = write!(stream, "{head} {}\r\n\r\n{body}", body.len());
            }
        });
        (url, signer.key)
    }

    fn app() -> Option<App> {
        let mut app = App::new()?;
        let (url, key) = releases();
        app.vars.push(("ZAN_INSTALLER_DOWNLOAD_URL", url));
        app.vars.push(("ZAN_RELEASE_KEY", key));
        Some(app)
    }

    #[test]
    fn the_file_has_a_pin_for_each_download() {
        let Some(app) = app() else { return };
        let text = app.run(1, &["export", "nix", "--check"]);
        assert!(text.contains("zan.nix does not exist"), "{text}");
        let text = app.ok(&["export", "nix"]);
        assert!(text.contains("Wrote zan.nix for"), "{text}");
        assert!(text.contains("with 2 packages\n"), "{text}");
        assert!(!app.exists("ws/.lake/zan/vendor"));

        let file = app.read("ws/zan.nix");
        for part in [
            "name = \"app\";",
            "name = \"leanprover/lean4:v4.37.1\";",
            "directory = \"leanprover--lean4---v4.37.1\";",
            "mathlib = false;",
            "src ? ./.,",
            &format!("version = \"{}\";", env!("CARGO_PKG_VERSION")),
            &format!("sha256 = \"{}\";", "1".repeat(64)),
        ] {
            assert!(file.contains(part), "{part}: {file}");
        }
        assert!(!file.contains("deps = null"), "{file}");
        assert!(!file.contains('@'), "{file}");
        for system in [
            "x86_64-linux",
            "aarch64-linux",
            "x86_64-darwin",
            "aarch64-darwin",
        ] {
            assert_eq!(
                file.matches(&format!("{system} = {{")).count(),
                2,
                "{system}"
            );
        }

        // With the same release of zan, a second run needs no network.
        app.ok(&["--offline", "export", "nix", "--check"]);
        app.ok(&["--offline", "export", "nix"]);
        assert_eq!(app.read("ws/zan.nix"), file);
    }

    #[test]
    fn a_new_commit_makes_the_file_old() {
        let Some(app) = app() else { return };
        app.ok(&["export", "nix"]);
        let first = app.read("ws/zan.nix");
        app.advance("a", "second\n");
        let text = app.run(1, &["export", "nix", "--check"]);
        assert!(text.contains("zan.nix is old"), "{text}");
        assert_eq!(app.read("ws/zan.nix"), first);
        app.ok(&["export", "nix"]);
        app.ok(&["export", "nix", "--check"]);
        assert_ne!(app.read("ws/zan.nix"), first);
    }

    #[test]
    fn nix_gets_copies_that_need_no_git() {
        let Some(app) = app() else { return };
        app.ok(&["export", "nix", "--deps", "deps"]);
        assert_eq!(app.read("ws/deps/packages/a/src/README"), "first\n");
        assert!(!app.exists("ws/deps/packages/a/.git"));
        assert!(!app.exists("ws/deps/mathlib"));
        let overrides = app.json("ws/deps/package-overrides.json");
        assert_eq!(
            super::dirs(&overrides),
            [("b", ".lake/nix/b"), ("a", ".lake/nix/a")]
        );

        // The build puts them into the project, and has no network.
        app.remove("ws/.lake");
        std::fs::create_dir(app.root.join("ws/.lake")).unwrap();
        for (from, to) in [
            ("packages", "nix"),
            ("package-overrides.json", super::OVERRIDES),
        ] {
            let to = to.trim_start_matches(".lake/");
            let from = app.root.join("ws/deps").join(from);
            std::fs::rename(from, app.root.join("ws/.lake").join(to)).unwrap();
        }
        app.remove("up");
        app.remove("cache");
        app.ok(&["sync", "--offline", "--no-toolchain"]);
        assert!(!app.exists("ws/.lake/packages"));
    }

    #[test]
    fn a_file_of_the_user_stays() {
        let Some(app) = app() else { return };
        app.write("ws/default.nix", "{ }\n");
        let text = app.run(1, &["export", "nix", "--out", "default.nix"]);
        assert!(text.contains("is not a file of `zan export nix`"), "{text}");
        assert_eq!(app.read("ws/default.nix"), "{ }\n");
        app.run(1, &["export", "nix", "--out", "../zan.nix"]);

        app.write("ws/nix/x", "");
        app.ok(&["export", "nix", "--out", "nix/lean.nix"]);
        let file = app.read("ws/nix/lean.nix");
        assert!(file.contains("src ? ././..,"), "{file}");
    }

    #[test]
    fn a_package_outside_the_project_stops_the_export() {
        let Some(app) = app() else { return };
        app.write("near/lakefile.toml", "name = \"near\"\n");
        app.write("near/lean-toolchain", super::LEAN);
        let text = app.read("ws/lakefile.toml");
        app.write(
            "ws/lakefile.toml",
            &format!("{text}\n[[require]]\nname = \"near\"\npath = \"../near\"\n"),
        );
        app.ok(&["update"]);
        let text = app.run(1, &["export", "nix"]);
        assert!(text.contains("the package near is in `../near`"), "{text}");
    }
}

#[test]
fn a_project_uses_the_packages_of_another_directory() {
    let Some(mut app) = App::share() else { return };
    let manifest = app.read("ws/lake-manifest.json");
    // zan needs no Git repository and no store for these packages.
    app.remove("up");
    app.remove("cache");
    let text = app.ok(&["sync", "--no-toolchain", "--offline"]);
    assert!(text.contains("the build uses 2 packages in "), "{text}");
    assert_eq!(app.taken(), ["a", "b"]);
    assert!(!app.exists("ws/.lake/packages"));
    assert_eq!(app.read("ws/lake-manifest.json"), manifest);

    let overrides = app.read(&format!("ws/{OVERRIDES}"));
    let text = app.ok(&["sync", "--no-toolchain", "--offline"]);
    assert!(!text.contains("the build uses"), "{text}");
    app.ok(&["sync", "--check", "--offline", "--no-toolchain"]);
    let text = app.ok(&["lock", "--check"]);
    assert!(!text.contains("did not check"), "{text}");
    // The project keeps them also with no variable.
    app.shared = None;
    app.ok(&["sync", "--no-toolchain", "--offline"]);
    assert_eq!(app.read(&format!("ws/{OVERRIDES}")), overrides);

    let packages = |app: &App| -> Vec<String> {
        let out = app.zan(&["doctor"]).stdout;
        let lines = String::from_utf8_lossy(&out).into_owned();
        let wrong = |line: &&str| line.contains("not cloned") || line.contains("is missing: ");
        lines.lines().filter(wrong).map(str::to_owned).collect()
    };
    assert_eq!(packages(&app), Vec::<String>::new());
    app.remove("opt/.lake/packages/b");
    let missing = packages(&app);
    assert_eq!(missing.len(), 1, "{missing:?}");
    assert!(missing[0].contains("the directory is missing: b"));
}

/// The files of Mathlib belong to the shared directory. zan does not get
/// them for each project, because it possibly cannot write there.
#[test]
fn the_build_files_of_a_shared_mathlib_come_from_its_project() {
    let Some(mut app) = App::new() else { return };
    app.repo("mathlib");
    app.require(&["a", "b", "mathlib"]);
    app.ok(&["update"]);
    app.move_packages();
    let sync = ["sync", "--no-toolchain", "--offline"];
    let check = ["sync", "--check", "--no-toolchain", "--offline"];
    let text = app.ok(&sync);
    assert!(text.contains("has no build files"), "{text}");
    assert_eq!(app.taken(), ["a", "b", "mathlib"]);
    let text = app.run(1, &check);
    assert!(text.contains("has no build files"), "{text}");
    app.run(1, &["cache", "get", "--offline"]);

    app.write(
        "opt/.lake/packages/mathlib/.lake/build/lib/lean/Mathlib.olean",
        "",
    );
    let text = app.ok(&sync);
    assert!(!text.contains("build files"), "{text}");
    assert!(!text.contains("Mathlib cache"), "{text}");
    app.ok(&check);
    let text = app.ok(&["cache", "get", "--offline"]);
    assert!(text.contains("uses the built Mathlib in"), "{text}");
    assert!(!app.exists("cache/mathlib-v1"));
}

#[test]
fn an_empty_value_gives_the_project_its_own_clones() {
    let Some(mut app) = App::share() else { return };
    app.sync();
    assert_eq!(app.taken(), ["a", "b"]);
    app.shared = Some(PathBuf::new());
    app.sync();
    assert!(!app.exists(&format!("ws/{OVERRIDES}")));
    assert!(app.exists("ws/.lake/packages/a/lakefile.toml"));
    assert!(app.exists("ws/.lake/packages/b/lakefile.toml"));
}

/// Mathlib that is built for one commit of a dependency does not fit
/// another commit.
#[test]
fn a_project_uses_all_shared_packages_or_none() {
    let Some(app) = App::share() else { return };
    app.sync();
    app.advance("a", "second\n");
    let text = app.run(1, &["sync", "--check", "--offline", "--no-toolchain"]);
    assert!(text.contains("are not at the commits"), "{text}");
    let text = app.sync();
    assert!(
        text.contains("the project has another commit of a"),
        "{text}"
    );
    assert!(!app.exists(&format!("ws/{OVERRIDES}")));
    assert_eq!(app.read("ws/.lake/packages/a/src/README"), "second\n");
    assert!(app.exists("ws/.lake/packages/b/lakefile.toml"));
    // The project has all its clones now, so zan says no more about it.
    let text = app.sync();
    assert!(!text.contains("does not use the packages"), "{text}");
}

#[test]
fn the_toolchain_of_the_shared_packages_must_be_the_same() {
    let Some(app) = App::share() else { return };
    app.write("ws/lean-toolchain", "v4.37.1\n");
    app.sync();
    assert_eq!(app.taken(), ["a", "b"]);
    app.write("ws/lean-toolchain", "leanprover/lean4:v4.36.0\n");
    let text = app.sync();
    assert!(
        text.contains(
            "built with leanprover/lean4:v4.37.1, and the project has leanprover/lean4:v4.36.0"
        ),
        "{text}"
    );
    assert_eq!(app.taken(), [""; 0]);
}

#[test]
fn an_update_does_not_clone_a_shared_package() {
    let Some(app) = App::share() else { return };
    app.ok(&["update"]);
    assert_eq!(app.taken(), ["a", "b"]);
    assert!(!app.exists("ws/.lake/packages/a"));
    app.advance("a", "second\n");
    app.ok(&["update"]);
    assert_eq!(app.taken(), [""; 0]);
    assert_eq!(app.read("ws/.lake/packages/a/src/README"), "second\n");
}

#[test]
fn an_entry_of_the_user_counts_more_than_the_shared_packages() {
    let Some(app) = App::share() else { return };
    let own = r#"{"schemaVersion": "1.1.0", "packages": [{"type": "path", "name": "b", "dir": "../up/b", "inherited": false}]}"#;
    app.write(&format!("ws/{OVERRIDES}"), own);
    let text = app.sync();
    assert!(text.contains("has another source for b"), "{text}");
    assert_eq!(app.read(&format!("ws/{OVERRIDES}")), own);
    assert!(app.exists("ws/.lake/packages/a/lakefile.toml"));
}

#[test]
fn vendor_replaces_the_shared_packages() {
    let Some(app) = App::share() else { return };
    app.sync();
    let text = app.run(1, &["pack", "ws.zpack"]);
    assert!(text.contains("a bundle needs its own clones"), "{text}");
    app.ok(&["vendor"]);
    let overrides = app.json(&format!("ws/{OVERRIDES}"));
    let mut found = dirs(&overrides);
    found.sort_unstable();
    assert_eq!(found, [("a", "vendor/a"), ("b", "vendor/b")]);
    let text = app.sync();
    assert!(!text.contains("does not use the packages"), "{text}");
    assert_eq!(app.json(&format!("ws/{OVERRIDES}")), overrides);
}

#[test]
fn a_shared_directory_must_have_packages() {
    let Some(mut app) = App::share() else { return };
    for (dir, why) in [
        (PathBuf::from("opt"), "is not an absolute path"),
        (app.root.join("up"), "has no lake-manifest.json"),
    ] {
        app.shared = Some(dir);
        let text = app.run(1, &["sync", "--no-toolchain"]);
        assert!(text.contains(why), "{text}");
    }
}
