//! `zan pack` with a Git package, with archives from a server on this
//! computer, and with the build files of a small Mathlib. Then
//! `zan pack import` on a computer that has nothing: a new home and a new
//! store, with good bundles and with bundles of a hostile person.
//!
//! `ZAN_TEST_CATALOGUE` has the SHA-256 of the test archives. A release
//! build does not read it, so these tests need a build with debug
//! assertions.
#![cfg(debug_assertions)]

use std::fs::{self, File};
use std::io::{Cursor, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use zan_catalogue::{Asset, Catalogue, Origin, Platform, Release};
use zan_fetch::Sha256;
use zan_pack::{
    Archive, Commit, Index, Kind, Reader, Writer, git_path, platform_name, toolchain_path,
    zan_path, zan_target,
};
use zan_version::Channel;

mod common;
#[path = "../../zan-self/tests/common/sign.rs"]
mod sign;
#[path = "../../zan-fetch/tests/common/mod.rs"]
mod tar_writer;

use sign::Signer;
use tar_writer::Tar;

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

/// The toolchain archive for `platform`, with programs that only fail.
fn archive(platform: Platform) -> Vec<u8> {
    let top = format!("lean-4.37.1-{}", platform.as_str());
    let end = if platform == Platform::Windows {
        ".exe"
    } else {
        ""
    };
    // Data that zstd cannot make smaller, so that the archive is not tiny.
    let mut noise = vec![0; 100_000];
    blake3::Hasher::new()
        .update(top.as_bytes())
        .finalize_xof()
        .fill(&mut noise);
    let tar = Tar::new()
        .dir(&format!("{top}/"))
        .dir(&format!("{top}/bin/"))
        .exe(&format!("{top}/bin/lean{end}"), b"#!/bin/sh\nexit 3\n")
        .exe(&format!("{top}/bin/lake{end}"), b"#!/bin/sh\nexit 3\n")
        .dir(&format!("{top}/lib/"))
        .file(&format!("{top}/lib/noise"), &noise)
        .finish();
    tar_writer::zstd(&tar)
}

/// The platforms in the test catalogue: [`PLATFORMS`] and this computer.
fn known() -> Vec<Platform> {
    let mut known = PLATFORMS.to_vec();
    if !known.contains(&host()) {
        known.push(host());
    }
    // A catalogue has its platforms in this order.
    known.sort_unstable();
    known
}

fn host() -> Platform {
    Platform::host().unwrap()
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

    /// A computer with git and nothing of zan.
    fn computer() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        // Git on Windows does not read a `\\?\` path.
        let text = root.to_str().unwrap();
        let root = PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(text));
        let world = Self {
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
        world
    }

    /// The computer of another person, with a copy of the project and no
    /// network. It knows the same releases.
    fn receiver(&self) -> Self {
        let mut other = Self::computer();
        for name in ["lakefile.toml", "lean-toolchain", "lake-manifest.json"] {
            other.file(
                &format!("app/{name}"),
                fs::read(self.app().join(name)).unwrap(),
            );
        }
        let catalogue = self.root.join("catalogue").to_str().unwrap().to_owned();
        other.vars.push(("ZAN_TEST_CATALOGUE", catalogue));
        other
    }

    /// The servers, the catalogue and the installed toolchain.
    fn empty() -> Self {
        let mut world = Self::computer();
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
        let sums = sums.concat();
        let signer = Signer::new();
        world.file(
            &format!("files/zan/v{VERSION}/sha256.sum.minisig"),
            signer.sign(VERSION, sums.as_bytes()),
        );
        world.file(&format!("files/zan/v{VERSION}/sha256.sum"), sums);
        world.vars.push(("ZAN_RELEASE_KEY", signer.key));
        world.catalogue(true);
        for (name, value) in [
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
            assets: known()
                .into_iter()
                .map(|platform| Asset {
                    platform,
                    size: archive(platform).len() as u64,
                    sha256: Some(Sha256::of(&archive(platform)).0),
                    computed: false,
                    unpacked: None,
                })
                .collect(),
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
        // zan uses its own catalogue if it cannot read this one.
        zan_catalogue::decode(&bytes).unwrap();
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

    /// Import `bundle`, which must fail with each of `parts` in its text.
    /// The text also has the id, and the store has no new toolchain.
    fn refuses(&self, bundle: &Bundle, parts: &[&str]) {
        let file = self.root.join("hostile.zanpack");
        let id = bundle.write(&file);
        let out = self.zan(&["pack", "import", file.to_str().unwrap()]);
        let text = stderr(&out);
        assert!(!out.status.success(), "{text}");
        assert!(text.contains(&format!("Bundle id: {id}\n")), "{text}");
        for part in parts {
            assert!(text.contains(part), "no `{part}` in: {text}");
        }
        assert!(!self.toolchain().exists(), "{text}");
        self.no_staging();
    }

    /// The project opens with no network.
    fn opens(&self) {
        self.ok(&["sync", "--offline"]);
        let dep = self.app().join(".lake/packages/dep/lakefile.toml");
        assert_eq!(fs::read_to_string(dep).unwrap(), "name = \"dep\"\n");
        assert_eq!(self.server.requests(), 0);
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

/// The parts of a bundle, for a test that changes them.
#[derive(Clone)]
struct Bundle {
    toolchain: String,
    archives: Vec<Archive>,
    commits: Vec<Commit>,
    parts: Vec<(String, Vec<u8>)>,
}

impl Bundle {
    /// The bundle of `zan pack` for the project in `world`. It is also for
    /// this computer.
    fn new(world: &World) -> Self {
        let file = world.root.join("good.zanpack");
        world.ok(&["pack", file.to_str().unwrap(), "--platform", LIST]);
        let reader = Reader::open(File::open(&file).unwrap()).unwrap();
        let index = reader.index();
        let mut bundle = Self {
            toolchain: index.toolchain().to_owned(),
            archives: index.archives().to_vec(),
            commits: index.commits().to_vec(),
            parts: Vec::new(),
        };
        drop(reader);
        let parts = read(&file).1;
        bundle.parts = parts.into_iter().map(|(_, p, data)| (p, data)).collect();
        if !PLATFORMS.contains(&host()) {
            let asset = format!("lean-4.37.1-{}.tar.zst", host().as_str());
            let bytes = archive(host());
            bundle.archives.push(Archive {
                platform: host(),
                asset: asset.clone(),
                sha256: Sha256::of(&bytes),
            });
            bundle.parts.push((toolchain_path(&asset), bytes));
            bundle.parts.push((zan_path(host()), binary(host())));
        }
        bundle
    }

    /// Write the bundle to the file `path`, and give its id.
    fn write(&self, path: &Path) -> String {
        let sizes = self
            .parts
            .iter()
            .map(|(path, data)| (path.clone(), data.len() as u64))
            .collect();
        let index = Index::plan(
            VERSION.to_owned(),
            self.toolchain.clone(),
            self.archives.clone(),
            self.commits.clone(),
            sizes,
        )
        .unwrap();
        let mut writer = Writer::new(Cursor::new(Vec::new()), index).unwrap();
        while let Some(i) = writer.next() {
            let path = &writer.index().parts()[i].path;
            let (_, data) = self.parts.iter().find(|(p, _)| p == path).unwrap();
            writer.add(data.as_slice()).unwrap();
        }
        let (bytes, index) = writer.finish().unwrap();
        fs::write(path, bytes.into_inner()).unwrap();
        index.id().to_string()
    }

    fn part(&mut self, path: &str) -> &mut Vec<u8> {
        &mut self.parts.iter_mut().find(|(p, _)| p == path).unwrap().1
    }

    /// The entry of the archive for this computer.
    fn host_archive(&mut self) -> &mut Archive {
        let mut all = self.archives.iter_mut();
        all.find(|a| a.platform == host()).unwrap()
    }

    /// Give the part `from` the name `to`.
    fn rename(&mut self, from: &str, to: String) {
        self.parts.iter_mut().find(|(p, _)| p == from).unwrap().0 = to;
    }
}

/// The event `name` of a run with `--json`.
fn event(out: &Output, name: &str) -> serde_json::Value {
    assert!(out.status.success(), "{}", stderr(out));
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|event| event["type"] == name)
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
    assert!(
        text.contains("`tar -xf a.zanpack zan/linux-x86_64/zan`"),
        "{text}"
    );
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
    let event = event(&out, "pack");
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
    let mut all = Platform::ALL.into_iter();
    let unknown = all.find(|p| !known().contains(p)).unwrap();
    world.fails(
        &["--platform", platform_name(unknown)],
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

/// A `leantar` that writes only traces, and only in the check of
/// `zan pack`, which makes a directory `mathlib`. Each file of
/// [`common::CacheServer`] has the hash 7.
#[cfg(unix)]
const LEANTAR: &str = r#"#!/bin/sh
cat > /dev/null
[ -d mathlib ] || exit 0
lib=mathlib/.lake/build/lib/lean
mkdir -p $lib/Mathlib
for module in Mathlib Mathlib/A Mathlib/B Mathlib/C; do
  echo '{"depHash": "0000000000000007"}' > $lib/$module.trace
done
"#;

/// A project that needs two of the four modules of a small Mathlib, and the
/// server with its build files.
#[cfg(unix)]
fn mathlib_project() -> (World, common::CacheServer) {
    let mut world = World::empty();
    // `Mathlib` imports `Mathlib.A` and `Mathlib.C`, and `Mathlib.A`
    // imports `Mathlib.B`.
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
        LEANTAR,
    );
    world.project(&format!("{GIT}/mathlib"));
    world.file("app/App.lean", "import Mathlib.A\n");
    let server = common::CacheServer::start();
    world
        .vars
        .push(("MATHLIB_CACHE_GET_URL", server.url.clone()));
    world.ok(&["sync", "--no-artifacts"]);
    (world, server)
}

#[cfg(unix)]
#[test]
fn a_bundle_with_the_build_files_of_mathlib() {
    let (world, server) = mathlib_project();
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
    world.no_staging();

    // The other computer gets the same files.
    let other = world.receiver();
    let good = world.app().join("good.zanpack");
    if PLATFORMS.contains(&host()) {
        other.ok(&["pack", "import", good.to_str().unwrap()]);
        let received = other.root.join("cache/mathlib-v1");
        for name in &ltars {
            let same =
                fs::read(received.join(name)).unwrap() == fs::read(store.join(name)).unwrap();
            assert!(same, "{name}");
        }
    }

    // The size and the start of a file are right, but not its content.
    let whole = fs::read(store.join(&ltars[2])).unwrap();
    let mut changed = whole.clone();
    changed[4] = 8;
    fs::remove_file(store.join(&ltars[2])).unwrap();
    fs::write(store.join(&ltars[2]), changed).unwrap();
    world.fails(&[], &["is damaged", "its header has the hash", hint]);
    fs::remove_file(store.join(&ltars[2])).unwrap();
    fs::write(store.join(&ltars[2]), whole).unwrap();

    // One file is gone, and one is not an archive.
    fs::remove_file(store.join(&ltars[0])).unwrap();
    fs::write(store.join(&ltars[1]), "<html>").unwrap();
    world.fails(&[], &["does not have 2 of the 4 build files", hint]);

    // The toolchain has no `leantar`.
    fs::remove_file(world.toolchain().join("bin/leantar")).unwrap();
    world.fails(&[], &["has no `leantar`"]);
}

#[test]
fn an_import_opens_the_project_with_no_network() {
    let world = World::new();
    let bundle = Bundle::new(&world);
    let other = world.receiver();
    let file = other.root.join("course.zanpack");
    let id = bundle.write(&file);
    let file = file.to_str().unwrap();

    let out = other.zan(&["sync", "--offline"]);
    assert!(!out.status.success(), "{}", stderr(&out));
    let text = other.ok(&["--offline", "pack", "import", file]);
    // The id and what it means come before zan unpacks anything.
    let at = |part: &str| {
        text.find(part)
            .unwrap_or_else(|| panic!("no `{part}` in: {text}"))
    };
    assert!(
        at(&format!("Bundle id: {id}\n")) < at("Installed"),
        "{text}"
    );
    assert!(
        at("only as trustworthy as the person") < at("Installed"),
        "{text}"
    );
    assert!(text.contains("Added 1 Git package to the store"), "{text}");
    other.no_staging();
    other.opens();

    // The second import changes nothing.
    let text = other.ok(&["pack", "import", file]);
    assert!(text.contains("The store has all of the bundle"), "{text}");
    let out = other.zan(&["pack", "import", file, "--json"]);
    let event = event(&out, "pack.imported");
    assert_eq!(event["id"], id.as_str());
    assert_eq!(event["git_new"], 0);
    assert_eq!(event["git_present"], 1);
    other.opens();
}

/// The file ends in the toolchain archive, so the import stops there. What
/// is in the store is good, and the next import goes on from it.
#[test]
fn an_import_that_stops_leaves_nothing_that_is_not_complete() {
    let world = World::new();
    let bundle = Bundle::new(&world);
    let other = world.receiver();
    let file = other.root.join("course.zanpack");
    bundle.write(&file);
    let good = fs::read(&file).unwrap();
    let archive = archive(host());
    let start = good
        .windows(archive.len())
        .position(|w| w == archive)
        .unwrap();
    fs::write(&file, &good[..start + 1000]).unwrap();
    // A killed import leaves its directory in the store.
    other.file("cache/tmp/pack-1-1/toolchain", &archive[..1000]);
    let args = ["pack", "import", file.to_str().unwrap()];
    let out = other.zan(&args);
    assert!(!out.status.success(), "{}", stderr(&out));
    assert!(!other.toolchain().exists());

    fs::write(&file, good).unwrap();
    let out = other.zan(&[&args[..], &["--json"]].concat());
    let event = event(&out, "pack.imported");
    assert_eq!(event["git_present"], 1);
    other.opens();
}

#[test]
fn a_toolchain_that_is_not_the_one_of_the_release() {
    let world = World::new();
    let other = world.receiver();
    let good = Bundle::new(&world);
    let bundle = || good.clone();

    // Another archive, first with its own SHA-256 and then with the right
    // one.
    let mut wrong = bundle();
    let asset = wrong.host_archive().asset.clone();
    let data = wrong.part(&toolchain_path(&asset));
    data[5000] ^= 1;
    let sum = Sha256::of(data);
    other.refuses(&wrong, &["SHA-256"]);
    wrong.host_archive().sha256 = sum;
    other.refuses(&wrong, &["is not the one of the release"]);

    // Names that are one file on Windows and macOS, and that Windows keeps
    // for itself. zan never makes a file with such a name.
    let mut names = bundle();
    for (n, name) in ["con.tar.zst", "CON.tar.zst"].into_iter().enumerate() {
        let old = std::mem::replace(&mut names.archives[n].asset, name.to_owned());
        names.rename(&toolchain_path(&old), toolchain_path(name));
    }
    other.refuses(&names, &["is not the one of the release"]);

    let mut unknown = bundle();
    unknown.toolchain = "leanprover/lean4:v4.99.0".to_owned();
    other.refuses(
        &unknown,
        &["only installs a toolchain that is in its catalogue"],
    );
    let mut short = bundle();
    short.toolchain = "v4.37.1".to_owned();
    other.refuses(&short, &["does not name its toolchain in full"]);

    // The bundle is for other computers.
    let mut away = bundle();
    let asset = away.host_archive().asset.clone();
    away.archives.retain(|a| a.platform != host());
    away.parts
        .retain(|(p, _)| *p != toolchain_path(&asset) && *p != zan_path(host()));
    other.refuses(
        &away,
        &[
            &format!("and not for {}", platform_name(host())),
            &format!("`--platform {}`", platform_name(host())),
        ],
    );
}

#[test]
fn a_git_pack_that_is_not_the_commit() {
    let world = World::new();
    let other = world.receiver();
    let url = format!("the package is {GIT}/dep");

    let good = Bundle::new(&world);
    let mut damaged = good.clone();
    let path = git_path(&damaged.commits[0]);
    let data = damaged.part(&path);
    let middle = data.len() / 2;
    data[middle] ^= 1;
    other.refuses(&damaged, &[&url]);

    // A good pack, but of another commit.
    let mut wrong = good;
    wrong.commits[0].rev = "1".repeat(40);
    wrong.rename(&path, git_path(&wrong.commits[0]));
    other.refuses(&wrong, &[&url]);

    // Nothing of the two is in the store.
    let out = other.zan(&["sync", "--offline"]);
    assert!(!out.status.success(), "{}", stderr(&out));
}

#[test]
fn the_import_keeps_the_build_files_of_the_store() {
    let world = World::new();
    let other = world.receiver();
    let mut bundle = Bundle::new(&world);
    let name = |hash: u64| format!("{hash:016x}.ltar");
    for (hash, data) in [
        (7, "LTR4 of the bundle"),
        (8, "LTR4 the same"),
        (9, "LTR4 new"),
    ] {
        let path = format!("mathlib/{}", name(hash));
        bundle.parts.push((path, data.as_bytes().to_vec()));
    }
    let store = "cache/mathlib-v1";
    for (hash, data) in [
        (7, "LTR4 of the store"),
        (8, "LTR4 the same"),
        (9, "<html>"),
    ] {
        other.file(&format!("{store}/{}", name(hash)), data);
    }
    let file = other.root.join("course.zanpack");
    bundle.write(&file);
    let out = other.zan(&["pack", "import", file.to_str().unwrap(), "--json"]);
    let event = event(&out, "pack.imported");
    assert_eq!(event["mathlib_kept"], 1);
    assert_eq!(event["mathlib_present"], 1);
    assert_eq!(event["mathlib_new"], 1);
    for (hash, data) in [
        (7, "LTR4 of the store"),
        (8, "LTR4 the same"),
        (9, "LTR4 new"),
    ] {
        let file = other.root.join(store).join(name(hash));
        assert_eq!(fs::read_to_string(file).unwrap(), data);
    }

    // A part that is no archive.
    let other = world.receiver();
    bundle.parts.last_mut().unwrap().1 = b"<html>".to_vec();
    let file = other.root.join("course.zanpack");
    bundle.write(&file);
    let out = other.zan(&["pack", "import", file.to_str().unwrap()]);
    let text = stderr(&out);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("is no archive of build files"), "{text}");
    assert!(!other.root.join(store).join(name(9)).exists());
    other.no_staging();
}

#[test]
fn a_file_that_is_not_a_bundle() {
    let other = World::computer();
    other.file("app/other.zip", "PK");
    for name in ["other.zip", "missing.zanpack"] {
        let out = other.zan(&["pack", "import", name]);
        let text = stderr(&out);
        assert!(!out.status.success(), "{text}");
        assert!(text.contains(name) || text.contains("bundle"), "{text}");
        assert!(!text.contains("Bundle id"), "{text}");
    }
}
