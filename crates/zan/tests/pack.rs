//! `zan pack` with a Git package, with archives from a server on this
//! computer, and with the build files of a small Mathlib.
//!
//! `ZAN_TEST_PACK` turns the command on, and `ZAN_TEST_CATALOGUE` has the
//! SHA-256 of the test archives. A release build has neither, so these
//! tests need a build with debug assertions.
#![cfg(debug_assertions)]

use std::fs::{self, File};
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use zan_catalogue::{Asset, Catalogue, Origin, Platform, Release};
use zan_fetch::Sha256;
use zan_pack::{Kind, Reader, platform_name, zan_target};
use zan_version::Channel;

mod common;

const BIN: &str = env!("CARGO_BIN_EXE_zan");
const VERSION: &str = env!("CARGO_PKG_VERSION");
const TOOLCHAIN: &str = "leanprover/lean4:v4.37.1";
/// The upstream Git host. Each name in `.invalid` has no address.
const GIT: &str = "https://git.invalid";
const PLATFORMS: [Platform; 2] = [Platform::Linux, Platform::DarwinAarch64];
const LIST: &str = "linux-x86_64,macos-aarch64";

/// A server for the files of a directory. It runs until the test ends.
struct Server {
    url: String,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn start(root: PathBuf) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                answer(stream, &root, &log);
            }
        });
        Self { url, seen }
    }

    fn requests(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

/// Read one request and send the file for its path.
fn answer(mut stream: TcpStream, root: &Path, log: &Mutex<Vec<String>>) {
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
    let (status, body) = match fs::read(root.join(path.trim_start_matches('/'))) {
        Ok(body) => ("200 OK", body),
        Err(_) => ("404 Not Found", Vec::new()),
    };
    log.lock().unwrap().push(path);
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&body);
}

/// A `.tar.gz` file with one file in it.
fn tar_gz(path: &str, data: &[u8]) -> Vec<u8> {
    let mut header = [0u8; 512];
    header[..path.len()].copy_from_slice(path.as_bytes());
    header[100..107].copy_from_slice(b"0000755");
    header[124..135].copy_from_slice(format!("{:011o}", data.len()).as_bytes());
    header[136..147].copy_from_slice(b"00000000000");
    header[148..156].copy_from_slice(b"        ");
    header[156] = b'0';
    header[257..265].copy_from_slice(b"ustar\x0000");
    let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&header).unwrap();
    gz.write_all(data).unwrap();
    let rest = data.len().next_multiple_of(512) - data.len();
    gz.write_all(&vec![0; rest + 1024]).unwrap();
    gz.finish().unwrap()
}

/// The test toolchain archive for `platform`. zan looks at its first four
/// bytes, but does not unpack it.
fn archive(platform: Platform) -> Vec<u8> {
    let text = format!("the archive for {}\n", platform_name(platform)).repeat(9000);
    [b"\x28\xb5\x2f\xfd", text.as_bytes()].concat()
}

fn binary(platform: Platform) -> Vec<u8> {
    format!("the zan for {}\n", platform_name(platform)).into_bytes()
}

struct World {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    server: Server,
    vars: Vec<(&'static str, String)>,
}

impl World {
    /// The project `app` that requires `dep` from [`GIT`], after an update.
    fn new() -> Self {
        let world = Self::empty();
        world.repo("dep", &[("lakefile.toml", "name = \"dep\"\n")]);
        world.project(&format!("{GIT}/dep"));
        world.ok(&["update", "--lake-compat"]);
        world
    }

    /// The servers, the catalogue and the installed toolchain.
    fn empty() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        // Git on Windows does not read a `\\?\` path.
        let text = root.to_str().unwrap();
        let root = PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(text));
        let mut world = Self {
            _tmp: tmp,
            server: Server::start(root.join("files")),
            root,
            vars: Vec::new(),
        };
        world.file(
            "home/.gitconfig",
            "[user]\n\tname = zan test\n\temail = test@example.invalid\n\
             [init]\n\tdefaultBranch = main\n\
             [core]\n\tautocrlf = false\n",
        );
        let bin = world.toolchain().join("bin");
        fs::create_dir_all(&bin).unwrap();
        for name in ["lean", "lake"] {
            #[cfg(unix)]
            common::write_program(&bin.join(name), "#!/bin/sh\nexit 3\n");
            #[cfg(not(unix))]
            fs::write(bin.join(name).with_extension("exe"), "").unwrap();
        }

        let mut sums = Vec::new();
        for platform in PLATFORMS {
            let target = zan_target(platform);
            let bytes = tar_gz(&format!("zan-{target}/zan"), &binary(platform));
            let name = format!("zan-{target}.tar.gz");
            sums.push(format!("{}  {name}\n", Sha256::of(&bytes)));
            world.file(&format!("files/zan/v{VERSION}/{name}"), bytes);
            world.file(&archive_file(platform), archive(platform));
        }
        world.file(&format!("files/zan/v{VERSION}/sha256.sum"), sums.concat());
        world.catalogue(true);
        for (name, value) in [
            ("ZAN_TEST_PACK", "1".to_owned()),
            (
                "ZAN_TEST_CATALOGUE",
                world.root.join("catalogue").to_str().unwrap().to_owned(),
            ),
            (
                "ZAN_INSTALLER_DOWNLOAD_URL",
                format!("{}/zan", world.server.url),
            ),
            ("ZAN_MIRROR", format!("{GIT}={}", world.file_url("git"))),
        ] {
            world.vars.push((name, value));
        }
        world
    }

    /// The catalogue, with or without the test toolchain.
    fn catalogue(&self, with_toolchain: bool) {
        let release = Release {
            tag: "v4.37.1".into(),
            version: "4.37.1".into(),
            channel: Channel::Stable,
            created_at: 0,
            assets: PLATFORMS
                .map(|platform| Asset {
                    platform,
                    size: archive(platform).len() as u64,
                    sha256: Some(Sha256::of(&archive(platform)).0),
                    computed: false,
                    unpacked: None,
                })
                .into(),
        };
        let catalogue = Catalogue {
            generated_at: 0,
            index_etag: None,
            origins: vec![Origin {
                name: "leanprover/lean4".into(),
                url_template: format!("{}/lean-{{version}}-{{platform}}.tar.zst", self.server.url),
                releases: if with_toolchain {
                    vec![release]
                } else {
                    Vec::new()
                },
            }],
        };
        let bytes = zan_catalogue::encode(&catalogue);
        self.file("catalogue", bytes);
    }

    fn toolchain(&self) -> PathBuf {
        self.root
            .join("cache/toolchains-v1/leanprover--lean4---v4.37.1")
    }

    fn app(&self) -> PathBuf {
        self.root.join("app")
    }

    fn file(&self, rel: &str, data: impl AsRef<[u8]>) {
        let path = self.root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    fn file_url(&self, rel: &str) -> String {
        let path = self.root.join(rel).to_str().unwrap().replace('\\', "/");
        let slash = if path.starts_with('/') { "" } else { "/" };
        format!("file://{slash}{path}")
    }

    /// The repository `git/<name>` with one commit.
    fn repo(&self, name: &str, files: &[(&str, &str)]) {
        let dir = self.root.join("git").join(name);
        for (file, text) in files {
            self.file(&format!("git/{name}/{file}"), text);
        }
        self.file(
            &format!("git/{name}/lean-toolchain"),
            format!("{TOOLCHAIN}\n"),
        );
        self.git(&dir, &["init", "-q"]);
        self.git(&dir, &["add", "-A"]);
        self.git(&dir, &["commit", "-q", "-m", "first"]);
    }

    /// The project with one `require`, of the last part of `url`.
    fn project(&self, url: &str) {
        let name = url.rsplit('/').next().unwrap();
        self.file(
            "app/lakefile.toml",
            format!(
                "name = \"app\"\n\n[[require]]\nname = \"{name}\"\ngit = \"{url}\"\nrev = \"main\"\n"
            ),
        );
        self.file("app/lean-toolchain", format!("{TOOLCHAIN}\n"));
    }

    fn command(&self, program: &Path) -> Command {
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
            "MATHLIB_CACHE_DIR",
            "MATHLIB_CACHE_BASE_URL",
            "MATHLIB_CACHE_GET_URL",
            "XDG_CACHE_HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
        ] {
            command.env_remove(name);
        }
        // No server has this port, so a request to another computer fails.
        for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
            command
                .env(name, "http://127.0.0.1:9")
                .env(name.to_lowercase(), "http://127.0.0.1:9");
        }
        command
            .env("NO_PROXY", "127.0.0.1")
            .env("no_proxy", "127.0.0.1")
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
            .env("ZAN_LEANTAR", "toolchain")
            .env("GIT_CONFIG_GLOBAL", self.root.join("home/.gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1");
        command
    }

    /// Run zan in the project.
    fn zan(&self, args: &[&str]) -> Output {
        self.command(Path::new(BIN))
            .current_dir(self.app())
            .envs(self.vars.iter().map(|(k, v)| (k, v)))
            .args(args)
            .output()
            .unwrap()
    }

    /// Run zan, which must work, and give its messages.
    fn ok(&self, args: &[&str]) -> String {
        let out = self.zan(args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        stderr(&out)
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let mut command = self.command(Path::new("git"));
        let out = command.current_dir(dir).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", stderr(&out));
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// Run `zan pack`, which must fail with each of `parts` in its text.
    /// It must leave no file, neither in the project nor in the store.
    fn fails(&self, args: &[&str], parts: &[&str]) {
        let before = names(&self.app());
        let mut line = vec!["pack", "a.zanpack", "--platform", LIST];
        line.extend(args);
        let out = self.zan(&line);
        let text = stderr(&out);
        assert!(!out.status.success(), "{text}");
        for part in parts {
            assert!(text.contains(part), "no `{part}` in: {text}");
        }
        assert_eq!(names(&self.app()), before);
        self.no_staging();
    }

    fn no_staging(&self) {
        let left: Vec<PathBuf> = walk(&self.root.join("cache"))
            .into_iter()
            .filter(|path| {
                let name = path.file_name().unwrap().to_string_lossy();
                name.contains("pack-") && path.is_dir()
            })
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }
}

fn archive_file(platform: Platform) -> String {
    format!("files/lean-4.37.1-{}.tar.zst", platform.as_str())
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The names in the directory `dir`, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// The directories below `dir`, without the toolchains.
fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(dir) = todo.pop() {
        for entry in fs::read_dir(&dir).into_iter().flatten() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                todo.push(path.clone());
                found.push(path);
            }
        }
    }
    found
}

/// Read a bundle to its end, with all checks. Gives the id and the parts.
fn read(path: &Path) -> (String, Vec<(Kind, String, Vec<u8>)>) {
    let mut reader = Reader::open(File::open(path).unwrap()).unwrap();
    let id = reader.id().to_string();
    let mut parts = Vec::new();
    while let Some(i) = reader.next() {
        let mut data = Vec::new();
        reader.copy_to(&mut data).unwrap();
        let index = reader.index();
        parts.push((index.kind(i), index.parts()[i].path.clone(), data));
    }
    reader.finish().unwrap();
    (id, parts)
}

/// The `pack` event of a run with `--json`.
fn event(out: &Output) -> serde_json::Value {
    assert!(out.status.success(), "{}", stderr(out));
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|event| event["type"] == "pack")
        .unwrap()
}

#[test]
fn a_bundle_with_a_git_package() {
    let world = World::new();
    let text = world.ok(&["pack", "a.zanpack", "--platform", LIST]);
    let file = world.app().join("a.zanpack");
    let (id, parts) = read(&file);
    assert!(
        text.contains(&format!(
            "Packed {TOOLCHAIN} for linux-x86_64 and macos-aarch64 into "
        )),
        "{text}"
    );
    assert!(text.contains(&format!("Bundle id: {id}\n")), "{text}");
    assert!(text.contains("only as trustworthy as"), "{text}");
    assert!(
        text.contains("the bundle has no build files of app and dep"),
        "{text}"
    );

    let [linux, macos] = PLATFORMS;
    let mut rest = Vec::new();
    let mut packs = Vec::new();
    for (kind, path, data) in parts {
        if let Kind::Git(_) = kind {
            packs.push((path, data));
        } else {
            rest.push((path, data));
        }
    }
    let expected = [
        ("zan/linux-x86_64/zan".to_owned(), binary(linux)),
        ("zan/macos-aarch64/zan".to_owned(), binary(macos)),
        (
            "toolchains/lean-4.37.1-darwin_aarch64.tar.zst".to_owned(),
            archive(macos),
        ),
        (
            "toolchains/lean-4.37.1-linux.tar.zst".to_owned(),
            archive(linux),
        ),
    ];
    assert!(rest == expected, "{:?}", rest.iter().map(|p| &p.0));

    // git accepts the pack in a new repository, and it has the commit.
    let [(path, pack)] = &packs[..] else {
        panic!("{} packs", packs.len());
    };
    let head = world.git(&world.root.join("git/dep"), &["rev-parse", "HEAD"]);
    assert!(path.ends_with(&format!("/{head}.pack")), "{path}");
    let repo = world.root.join("received");
    world.file("received/dep.pack", pack);
    world.git(&repo, &["init", "-q"]);
    world.git(&repo, &["index-pack", "dep.pack"]);
    for end in ["pack", "idx"] {
        fs::rename(
            repo.join(format!("dep.{end}")),
            repo.join(format!(".git/objects/pack/pack-dep.{end}")),
        )
        .unwrap();
    }
    assert_eq!(
        world.git(&repo, &["show", &format!("{head}:lakefile.toml")]),
        "name = \"dep\""
    );
    world.no_staging();

    // The bundle keeps the id, although the store now has no pack.
    fs::remove_dir_all(world.root.join("cache/git-v1")).unwrap();
    let out = world.zan(&["pack", "b.zanpack", "--platform", LIST, "--json"]);
    let event = event(&out);
    assert_eq!(event["id"], id.as_str());
    assert_eq!(
        event["bytes"],
        fs::metadata(world.app().join("b.zanpack")).unwrap().len()
    );
    assert_eq!(event["toolchain"], TOOLCHAIN);
    assert_eq!(
        event["platforms"],
        serde_json::json!(["linux-x86_64", "macos-aarch64"])
    );
    assert_eq!(event["not_in_bundle"], serde_json::json!(["app", "dep"]));

    // A second run does not replace the file.
    let requests = world.server.requests();
    let before = fs::read(&file).unwrap();
    world.fails(&[], &["a.zanpack` exists already"]);
    assert!(fs::read(&file).unwrap() == before);
    assert_eq!(world.server.requests(), requests);
}

#[test]
fn the_command_is_not_available() {
    let mut world = World::empty();
    world.project(&format!("{GIT}/dep"));
    world.vars.retain(|(name, _)| *name != "ZAN_TEST_PACK");
    for args in [&["pack", "a.zanpack"][..], &["pack", "import", "a.zanpack"]] {
        let out = world.zan(args);
        assert!(!out.status.success());
        assert!(stderr(&out).contains("not available"), "{}", stderr(&out));
    }
    // There is no import at all.
    world.vars.push(("ZAN_TEST_PACK", "1".to_owned()));
    let out = world.zan(&["pack", "import", "a.zanpack"]);
    assert!(stderr(&out).contains("not available"), "{}", stderr(&out));
}

#[test]
fn an_archive_that_is_not_the_one_of_the_catalogue() {
    let world = World::new();
    // The second archive in the bundle: the first one is there already.
    let file = world.root.join(archive_file(Platform::Linux));
    let good = fs::read(&file).unwrap();
    let mut bad = good.clone();
    bad[4000] ^= 1;
    fs::write(&file, bad).unwrap();
    world.fails(&[], &["SHA-256"]);
    fs::write(&file, &good[..good.len() - 1]).unwrap();
    world.fails(&[], &[]);
    let mut long = good.clone();
    long.push(b'x');
    fs::write(&file, long).unwrap();
    world.fails(&[], &[]);
    fs::write(&file, good).unwrap();
    world.ok(&["pack", "a.zanpack", "--platform", LIST]);
}

#[test]
fn a_zan_that_is_not_the_one_of_the_release() {
    let world = World::new();
    let name = format!("zan-{}.tar.gz", zan_target(Platform::Linux));
    let path = format!("files/zan/v{VERSION}/{name}");
    world.file(&path, tar_gz("zan-x/zan", b"another zan"));
    world.fails(&[], &[&name]);
}

#[test]
fn projects_that_are_not_complete() {
    let world = World::new();
    world.fails(&["--offline"], &["--offline does not allow it"]);
    assert_eq!(world.server.requests(), 0);

    // A changed file, and a clone at another commit.
    let clone = world.app().join(".lake/packages/dep");
    fs::write(clone.join("lakefile.toml"), "name = \"deq\"\n").unwrap();
    world.fails(
        &[],
        &["dep has 1 changed file", ".lake/packages/dep/lakefile.toml"],
    );
    world.git(&clone, &["commit", "-q", "-a", "-m", "mine"]);
    world.fails(&[], &["dep is not at its pin", "`zan sync`"]);
    world.git(&clone, &["reset", "-q", "--hard", "HEAD~1"]);

    // A platform without an archive, and a toolchain that zan does not know.
    world.fails(
        &["--platform", "windows-x86_64"],
        &["in the catalogue of zan"],
    );
    world.catalogue(false);
    world.fails(&[], &["in the catalogue of zan"]);
    world.catalogue(true);

    // A `require` that is not in the manifest.
    let lakefile = world.app().join("lakefile.toml");
    let text = fs::read_to_string(&lakefile).unwrap();
    let more = format!("{text}\n[[require]]\nname = \"more\"\ngit = \"{GIT}/more\"\n");
    fs::write(&lakefile, more).unwrap();
    world.fails(&[], &["does not match the lakefiles", "`zan sync`"]);
    fs::write(&lakefile, text).unwrap();

    // Nothing of this asked the server for an archive.
    assert_eq!(world.server.requests(), 0);
    world.ok(&["pack", "a.zanpack", "--platform", LIST]);
}

#[test]
fn a_package_that_cannot_be_in_a_bundle() {
    let world = World::empty();
    world.repo("local", &[("lakefile.toml", "name = \"local\"\n")]);
    world.project(&world.file_url("git/local"));
    world.ok(&["update", "--lake-compat"]);
    world.fails(&[], &["local comes from a repository on this computer"]);

    let world = World::empty();
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 12\n",
        "0a".repeat(32)
    );
    world.repo(
        "large",
        &[
            ("lakefile.toml", "name = \"large\"\n"),
            ("data/model.bin", &pointer),
        ],
    );
    world.project(&format!("{GIT}/large"));
    world.ok(&["update", "--lake-compat"]);
    world.fails(
        &[],
        &[
            "large has files in Git LFS",
            "one of them is `data/model.bin`",
        ],
    );
}

#[test]
fn a_project_with_no_packages() {
    let world = World::empty();
    world.file("app/lakefile.toml", "name = \"app\"\n");
    world.file("app/lean-toolchain", format!("{TOOLCHAIN}\n"));
    world.ok(&["update", "--lake-compat"]);
    let text = world.ok(&["pack", "a.zanpack", "--platform", "macos-aarch64"]);
    assert!(text.contains("has no build files of app, so"), "{text}");
    let (_, parts) = read(&world.app().join("a.zanpack"));
    let paths: Vec<&str> = parts.iter().map(|p| p.1.as_str()).collect();
    assert_eq!(
        paths,
        [
            "zan/macos-aarch64/zan",
            "toolchains/lean-4.37.1-darwin_aarch64.tar.zst"
        ]
    );
}

#[cfg(unix)]
#[test]
fn a_bundle_with_the_build_files_of_mathlib() {
    let mut world = World::empty();
    // `Mathlib` imports `Mathlib.A` and `Mathlib.C`, and `Mathlib.A`
    // imports `Mathlib.B`. The project needs only two of the four.
    world.file(
        "git/mathlib/lakefile.lean",
        "import Lake\nopen Lake DSL\n\npackage mathlib\n",
    );
    zan_cache_mathlib::key::sample::write(&world.root.join("git/mathlib"), 5).unwrap();
    world.repo(
        "mathlib",
        &[
            (".gitignore", "/.lake\n"),
            ("Mathlib.lean", "import Mathlib.A\nimport Mathlib.C\n"),
            ("Mathlib/A.lean", "import Mathlib.B\n"),
            ("Mathlib/B.lean", ""),
            ("Mathlib/C.lean", ""),
            (
                "lake-manifest.json",
                "{\"version\": \"1.1.0\",\n \"packagesDir\": \".lake/packages\",\n \"packages\": [],\n \"name\": \"mathlib\",\n \"lakeDir\": \".lake\"}\n",
            ),
        ],
    );
    world.file("mathlib.toml", "name = \"mathlib\"\n");
    common::mathlib_toolchain(
        &world.toolchain(),
        &world.root.join("mathlib.toml"),
        "#!/bin/sh\ncat > /dev/null\n",
    );
    world.project(&format!("{GIT}/mathlib"));
    world.file("app/App.lean", "import Mathlib.A\n");
    let server = common::CacheServer::start();
    world
        .vars
        .push(("MATHLIB_CACHE_GET_URL", server.url.clone()));
    world.ok(&["sync", "--no-artifacts"]);
    let hint = "`zan cache get --force`";
    world.fails(&[], &["does not have 4 of the 4 build files", hint]);

    world.ok(&["cache", "get"]);
    let requests = server.requests();
    let text = world.ok(&["pack", "good.zanpack", "--platform", LIST]);
    assert_eq!(server.requests(), requests);
    assert!(!text.contains("has no build files of mathlib"), "{text}");
    let store = world.root.join("cache/mathlib-v1");
    let ltars: Vec<String> = names(&store)
        .into_iter()
        .filter(|name| Path::new(name).extension() == Some("ltar".as_ref()))
        .collect();
    assert_eq!(ltars.len(), 4, "{ltars:?}");
    let (_, parts) = read(&world.app().join("good.zanpack"));
    let found: Vec<String> = parts
        .iter()
        .filter(|(kind, _, _)| matches!(kind, Kind::Mathlib(_)))
        .map(|(_, path, data)| {
            let name = path.strip_prefix("mathlib/").unwrap();
            assert!(fs::read(store.join(name)).unwrap() == *data);
            name.to_owned()
        })
        .collect();
    assert_eq!(found, ltars);

    // One file is gone, and one is not an archive.
    fs::remove_file(store.join(&ltars[0])).unwrap();
    fs::write(store.join(&ltars[1]), "<html>").unwrap();
    world.fails(&[], &["does not have 2 of the 4 build files", hint]);

    // A toolchain of an old Lean has no `leantar`.
    fs::remove_file(world.toolchain().join("bin/leantar")).unwrap();
    world.fails(&[], &["has no `leantar`"]);
}
