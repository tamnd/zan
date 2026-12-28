//! `get` against a local HTTP server, a project on disk and a fake
//! `leantar` that writes down what it gets.

#![cfg(unix)]

mod common;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::server::{Reply, Server};
use zan_cache_mathlib::hash::{content_hash, file_hash, ltar_name, path_hash, root_hash};
use zan_cache_mathlib::location::{CANONICAL_REPO, Settings};
use zan_cache_mathlib::{
    Context, Error, Event, Leantar, Options, Project, Shared, Summary, archives, fresh, get, hash,
    roots, tree, trial,
};
use zan_errors::Code;
use zan_http::{Client, Config};
use zan_imports::Name;
use zan_store::Store;

const TOOLCHAIN: &str = "leanprover/lean4:v4.36.0\n";
const MATHLIB_REV: &str = "1111111111111111111111111111111111111111";
const BATTERIES_REV: &str = "2222222222222222222222222222222222222222";

fn git_entry(name: &str, rev: &str, inherited: bool) -> String {
    format!(
        r#"{{"url": "https://github.com/x/{name}", "type": "git", "subDir": null, "scope": "x", "rev": "{rev}", "name": "{name}", "manifestFile": "lake-manifest.json", "inputRev": "main", "inherited": {inherited}, "configFile": "lakefile.lean"}}"#
    )
}

fn manifest(name: &str, packages: &[String]) -> String {
    format!(
        r#"{{"version": "1.1.0", "packagesDir": ".lake/packages", "packages": [{}], "name": "{name}", "lakeDir": ".lake"}}"#,
        packages.join(", ")
    )
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// Write the program `text` at `path` with mode 0755, in a child process.
///
/// The tests run on threads of one process, and `get` in another test can
/// fork at any time. A child of that fork keeps a copy of each open file
/// descriptor until it runs its own program. If the test process wrote the
/// program itself, the child could hold it open for writing, and Linux
/// then does not run it: the run of `leantar` fails with "Text file busy".
fn write_program(path: &Path, text: &str) {
    let status = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "printf '%s' \"$2\" > \"$1\" && chmod 755 \"$1\"",
            "sh",
        ])
        .arg(path)
        .arg(text)
        .status()
        .unwrap();
    assert!(status.success(), "could not write {}", path.display());
}

/// Write a file to a new name and rename it, as Lean, `leantar` and `git`
/// do.
fn replace(path: &Path, text: &str) {
    let new = path.with_extension("new");
    fs::write(&new, text).unwrap();
    fs::rename(&new, path).unwrap();
}

/// A project that requires Mathlib. Mathlib has `Mathlib.lean` and
/// `Mathlib/A.lean`. `Mathlib.A` imports `Batteries.B`.
struct Fixture {
    /// The temporary directory, which goes away with the fixture. `None`
    /// in a child process, which uses the directory of its parent.
    _tmp: Option<tempfile::TempDir>,
    /// The directory of the fixture.
    dir: PathBuf,
    root: PathBuf,
    cache: PathBuf,
    leantar: PathBuf,
    log: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proj");
        write(&root.join("lakefile.lean"), "require mathlib\n");
        write(&root.join("lean-toolchain"), TOOLCHAIN);
        write(
            &root.join("lake-manifest.json"),
            &manifest(
                "proj",
                &[
                    git_entry("mathlib", MATHLIB_REV, false),
                    git_entry("batteries", BATTERIES_REV, true),
                ],
            ),
        );
        let mathlib = root.join(".lake/packages/mathlib");
        write(&mathlib.join("lakefile.lean"), "-- Mathlib\n");
        write(&mathlib.join("lean-toolchain"), TOOLCHAIN);
        write(
            &mathlib.join("lake-manifest.json"),
            &manifest("mathlib", &[git_entry("batteries", BATTERIES_REV, false)]),
        );
        write(&mathlib.join("Mathlib.lean"), "import Mathlib.A\r\n");
        zan_cache_mathlib::key::sample::write(&mathlib, 5).unwrap();
        write(
            &mathlib.join("Mathlib/A.lean"),
            "module\n\npublic import Batteries.B\nimport Lean.Elab\n\ndef a := 1\n",
        );
        let batteries = root.join(".lake/packages/batteries");
        write(&batteries.join("Batteries.lean"), "import Batteries.B\n");
        write(&batteries.join("Batteries/B.lean"), "def b := 2\n");

        let log = dir.path().join("leantar.log");
        let leantar = dir.path().join("leantar");
        write_program(
            &leantar,
            &format!(
                "#!/bin/sh\necho \"args: $*\" >> '{log}'\ncat >> '{log}'\necho >> '{log}'\n",
                log = log.display()
            ),
        );
        let paths = Self::open(dir.path());
        Fixture {
            _tmp: Some(dir),
            ..paths
        }
    }

    /// The fixture that [`Fixture::new`] made in `dir`, for a child
    /// process. It writes no file.
    fn open(dir: &Path) -> Self {
        Fixture {
            _tmp: None,
            dir: dir.to_path_buf(),
            root: dir.join("proj"),
            cache: dir.join("cache"),
            leantar: dir.join("leantar"),
            log: dir.join("leantar.log"),
        }
    }

    fn mathlib(&self) -> PathBuf {
        self.root.join(".lake/packages/mathlib")
    }

    /// The directory of the saved module hashes.
    fn hash_dir(&self) -> PathBuf {
        self.dir.join("hashes")
    }

    /// The hashes that `lake exe cache` gives, from the formula.
    fn hashes(&self) -> HashMap<&'static str, u64> {
        self.hashes_of(5)
    }

    /// [`Fixture::hashes`] with another `rootHashGeneration`.
    fn hashes_of(&self, generation: u64) -> HashMap<&'static str, u64> {
        let root = root_hash(&self.mathlib(), generation).unwrap();
        let read = |path: PathBuf| content_hash(&fs::read(path).unwrap());
        let b = file_hash(
            root,
            path_hash(&Name::from_strs(["Batteries", "B"])),
            read(self.root.join(".lake/packages/batteries/Batteries/B.lean")),
            &[],
        );
        let a = file_hash(
            root,
            path_hash(&Name::from_strs(["Mathlib", "A"])),
            read(self.mathlib().join("Mathlib/A.lean")),
            &[b],
        );
        let m = file_hash(
            root,
            path_hash(&Name::from_strs(["Mathlib"])),
            read(self.mathlib().join("Mathlib.lean")),
            &[a],
        );
        HashMap::from([("Batteries.B", b), ("Mathlib.A", a), ("Mathlib", m)])
    }

    /// Write a trace with the dep hash of the `.ltar` header for each
    /// module, as `leantar` does.
    fn write_traces(&self, hashes: &HashMap<&'static str, u64>) {
        for (module, dir, path) in [
            ("Mathlib", self.mathlib(), "Mathlib.trace"),
            ("Mathlib.A", self.mathlib(), "Mathlib/A.trace"),
            (
                "Batteries.B",
                self.root.join(".lake/packages/batteries"),
                "Batteries/B.trace",
            ),
        ] {
            let dep = hashes[module] & 0xff;
            write(
                &dir.join(".lake/build/lib/lean").join(path),
                &format!(r#"{{"depHash": "{dep:016x}"}}"#),
            );
        }
    }

    /// The check of the record, with the paths of [`Fixture::run`].
    fn fresh(&self, options: &Options) -> Option<Summary> {
        let project = Project::open(&self.root).unwrap();
        fresh(&project, options, &self.cache, &self.leantar)
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn run(
        &self,
        server: &Server,
        options: &Options,
        config: Config,
    ) -> (Result<Summary, Error>, Vec<Event>) {
        self.run_with(server, options, config, Leantar::at(self.leantar.clone()))
    }

    fn run_with(
        &self,
        server: &Server,
        options: &Options,
        config: Config,
        leantar: Leantar<'_>,
    ) -> (Result<Summary, Error>, Vec<Event>) {
        self.run_cx(server, options, config, leantar, None)
    }

    /// A full `get` that links the build files from a tree in `store`.
    fn run_shared(
        &self,
        server: &Server,
        store: &Store,
        leantar: &Path,
    ) -> (Result<Summary, Error>, Vec<Event>) {
        let shared = Shared {
            store,
            toolchain: TOOLCHAIN.trim().to_owned(),
            clone: false,
        };
        let leantar = Leantar::at(leantar.to_path_buf());
        self.run_cx(server, &options(), config(), leantar, Some(shared))
    }

    /// A full `get` that clones the build files from a clone tree in
    /// `store`.
    fn run_clone(
        &self,
        server: &Server,
        store: &Store,
        leantar: &Path,
    ) -> (Result<Summary, Error>, Vec<Event>) {
        let shared = Shared {
            store,
            toolchain: TOOLCHAIN.trim().to_owned(),
            clone: true,
        };
        let leantar = Leantar::at(leantar.to_path_buf());
        self.run_cx_in(
            &clone_cache(store),
            server,
            &options(),
            leantar,
            Some(shared),
        )
    }

    fn run_cx(
        &self,
        server: &Server,
        options: &Options,
        config: Config,
        leantar: Leantar<'_>,
        shared: Option<Shared<'_>>,
    ) -> (Result<Summary, Error>, Vec<Event>) {
        self.run_in_cache(&self.cache, server, options, config, leantar, shared)
    }

    /// [`Self::run_cx`] with the `.ltar` files in `cache`, with the
    /// default config.
    fn run_cx_in(
        &self,
        cache: &Path,
        server: &Server,
        options: &Options,
        leantar: Leantar<'_>,
        shared: Option<Shared<'_>>,
    ) -> (Result<Summary, Error>, Vec<Event>) {
        self.run_in_cache(cache, server, options, config(), leantar, shared)
    }

    fn run_in_cache(
        &self,
        cache: &Path,
        server: &Server,
        options: &Options,
        config: Config,
        leantar: Leantar<'_>,
        shared: Option<Shared<'_>>,
    ) -> (Result<Summary, Error>, Vec<Event>) {
        let base = server.url("");
        let (settings, _) =
            Settings::from_lookup(|name| (name == "MATHLIB_CACHE_BASE_URL").then(|| base.clone()))
                .unwrap();
        let client = Client::new(config).unwrap();
        let cx = Context {
            client: &client,
            cache_dir: cache.to_path_buf(),
            staging: None,
            leantar,
            settings,
            hash_dir: Some(self.hash_dir()),
            shared,
        };
        let project = Project::open(&self.root).unwrap();
        let events = Mutex::new(Vec::new());
        let result = get(&project, options, &cx, &|event| {
            events.lock().unwrap().push(event);
        });
        (result, events.into_inner().unwrap())
    }
}

/// The Mathlib cache of the projects that clone from `store`. As for a
/// user, all projects share it.
fn clone_cache(store: &Store) -> PathBuf {
    store.root().with_file_name("mathlib-cache")
}

fn config() -> Config {
    Config {
        allow_http: true,
        backoff_base: Duration::from_millis(1),
        backoff_max: Duration::from_millis(5),
        ..Config::default()
    }
}

fn options() -> Options {
    Options {
        unpack: true,
        repo: Some(CANONICAL_REPO.to_owned()),
        ..Options::default()
    }
}

fn ltar(dep_hash: u64) -> Vec<u8> {
    let mut bytes = b"LTR3".to_vec();
    bytes.extend_from_slice(&dep_hash.to_le_bytes());
    bytes.extend_from_slice(b"payload");
    bytes
}

/// A server with the `.ltar` file of each hash in `files` in the master
/// container. The dep hash in each header is the low byte of the hash.
fn server(files: &[u64]) -> Server {
    let files: Arc<HashMap<String, Vec<u8>>> = Arc::new(
        files
            .iter()
            .map(|h| {
                (
                    format!("/mathlib4-master/f/{}", ltar_name(*h)),
                    ltar(h & 0xff),
                )
            })
            .collect(),
    );
    Server::start(move |_, request| match files.get(&request.path) {
        Some(body) => Reply::ok(body),
        None => Reply::status(404),
    })
}

#[test]
fn downloads_and_unpacks_then_uses_the_cache() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let all: Vec<u64> = hashes.values().copied().collect();
    let server = server(&all);

    let (result, events) = fx.run(&server, &options(), config());
    let summary = result.unwrap();
    assert_eq!(summary.modules, 3);
    assert_eq!(summary.downloaded, 3);
    assert_eq!(summary.cached, 0);
    assert_eq!(summary.unpacked, 3);
    assert_eq!(summary.missing, 0);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Hashed { to_download: 3, .. }))
    );
    for h in &all {
        let file = fx.cache.join(ltar_name(*h));
        assert_eq!(fs::read(&file).unwrap(), ltar(h & 0xff));
    }
    let log = fx.log();
    assert!(log.contains("args: -x --delete-corrupted -j -"), "{log}");
    let a = fx.cache.join(ltar_name(hashes["Mathlib.A"]));
    let b = fx.cache.join(ltar_name(hashes["Batteries.B"]));
    // Mathlib files need the Mathlib directory as the base. Others do not.
    assert!(
        log.contains(&format!(
            r#"{{"file":"{}","base":".lake/packages/mathlib"}}"#,
            a.display()
        )),
        "{log}"
    );
    assert!(log.contains(&format!(r#""{}""#, b.display())), "{log}");
    let requests = server.requests().len();
    assert_eq!(requests, 3);

    // The second time, the files are in the cache. No trace has the hash
    // yet, so leantar unpacks them again.
    fs::remove_file(&fx.log).unwrap();
    let (result, _) = fx.run(&server, &options(), config());
    let summary = result.unwrap();
    assert_eq!((summary.cached, summary.downloaded), (3, 0));
    assert_eq!(summary.unpacked, 3);
    assert_eq!(server.requests().len(), requests);

    // With a trace that has the hash of the header, a file is up to date.
    fx.write_traces(&hashes);
    fs::remove_file(&fx.log).unwrap();
    let (result, _) = fx.run(&server, &options(), config());
    let summary = result.unwrap();
    assert_eq!((summary.up_to_date, summary.unpacked), (3, 0));
    assert_eq!(fx.log(), "");

    // `force_unpack` unpacks them anyway, with `-f`.
    let forced = Options {
        force_unpack: true,
        ..options()
    };
    let (result, _) = fx.run(&server, &forced, config());
    assert_eq!(result.unwrap().unpacked, 3);
    assert!(fx.log().contains("args: -f -x"), "{}", fx.log());
}

#[test]
fn a_leantar_that_comes_later_is_asked_for_once() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let all: Vec<u64> = hashes.values().copied().collect();
    let server = server(&all);
    let asked = AtomicUsize::new(0);
    let later = Leantar::later(
        || {
            asked.fetch_add(1, Ordering::Relaxed);
            Some(fx.leantar.clone())
        },
        || false,
    );
    assert_eq!(later.known(), None);
    // The sources of the fixture are too young for the record without a
    // pause.
    settle();
    let (result, events) = fx.run_with(&server, &options(), config(), later);
    assert_eq!(result.unwrap().unpacked, 3);
    assert_eq!(asked.load(Ordering::Relaxed), 1);
    assert_eq!(waits(&events), 1, "{events:?}");
    assert!(fx.log().contains("args: -x"), "{}", fx.log());
    // The record has the path that came later.
    assert!(fx.fresh(&options()).is_some());
}

// A new clone has no `.lake` directory. `leantar` makes it when it unpacks
// the first file of the package, and the next check must still hold.
#[test]
fn the_record_holds_after_the_first_unpack_into_a_new_clone() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let all: Vec<u64> = hashes.values().copied().collect();
    let server = server(&all);
    let mathlib = fx.mathlib();
    let batteries = fx.root.join(".lake/packages/batteries");
    write_program(
        &fx.leantar,
        &format!(
            "#!/bin/sh\ncat > /dev/null\nmkdir -p '{}/.lake/build' '{}/.lake/build'\n",
            mathlib.display(),
            batteries.display()
        ),
    );
    assert!(!mathlib.join(".lake").exists());
    settle();
    let (result, _) = fx.run(&server, &options(), config());
    assert_eq!(result.unwrap().unpacked, 3);
    assert!(batteries.join(".lake/build").is_dir());
    assert!(fx.fresh(&options()).is_some());
}

// `get` waits only for the rest of the racy time after the newest change,
// and keeps a record with no pause before or after it. A change directly
// after that record must still show: a file at the top of a package
// whose `.lake` the `get` just made, a file in a build directory that
// `leantar` just made, and a source replaced with text of the same size.
#[test]
fn a_change_directly_after_the_record_shows() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let all: Vec<u64> = hashes.values().copied().collect();
    let server = server(&all);
    let mathlib = fx.mathlib();
    let batteries = fx.root.join(".lake/packages/batteries");
    write_program(
        &fx.leantar,
        &format!(
            "#!/bin/sh\ncat > /dev/null\nmkdir -p '{}/.lake/build/lib/lean/Mathlib' '{}/.lake/build/lib/lean'\n",
            mathlib.display(),
            batteries.display()
        ),
    );
    let get = || {
        let (result, _) = fx.run(&server, &options(), config());
        assert_eq!(result.unwrap().unpacked, 3);
        assert!(fx.fresh(&options()).is_some(), "no record");
    };
    settle();
    get();
    write(&batteries.join("Extra.lean"), "");
    assert_eq!(fx.fresh(&options()), None);

    get();
    write(&mathlib.join(".lake/build/lib/lean/Mathlib/B.olean"), "");
    assert_eq!(fx.fresh(&options()), None);

    get();
    let source = batteries.join("Batteries/B.lean");
    let text = fs::read_to_string(&source).unwrap();
    replace(&source, &text.replace('2', "3"));
    assert_eq!(fx.fresh(&options()), None);
}

// When the caller says that each package is a clean clone at its commit,
// a full `get` saves the module hashes and the next one uses them. It does
// not read the sources then. So zan uses them only when each package with
// a root of the cache is clean at the commit of the manifest.
#[test]
fn a_full_get_of_clean_clones_uses_the_saved_hashes() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = server(&hashes.values().copied().collect::<Vec<_>>());
    let clean = |batteries: &str| Options {
        clean: vec![
            (
                PathBuf::from("./.lake/packages/mathlib"),
                MATHLIB_REV.to_owned(),
            ),
            (
                PathBuf::from(".lake/packages/batteries"),
                batteries.to_owned(),
            ),
        ],
        ..options()
    };
    let (result, _) = fx.run(&server, &clean(BATTERIES_REV), config());
    assert_eq!(result.unwrap().downloaded, 3);
    assert_eq!(fs::read_dir(fx.hash_dir()).unwrap().count(), 1);

    // A change that the caller does not tell. The saved hashes are used,
    // and they are the hashes of the files in the cache.
    let source = fx.root.join(".lake/packages/batteries/Batteries/B.lean");
    fs::write(
        &source,
        "def b := 3
",
    )
    .unwrap();
    let (result, _) = fx.run(&server, &clean(BATTERIES_REV), config());
    let summary = result.unwrap();
    assert_eq!((summary.cached, summary.missing), (3, 0));

    // No clean list, or a clone at another commit: zan reads the sources,
    // and the new hashes of `Batteries.B` and its importers are not on the
    // server.
    let other = "3333333333333333333333333333333333333333";
    for options in [options(), clean(other)] {
        let (result, _) = fx.run(&server, &options, config());
        assert_eq!(result.unwrap().missing, 3);
    }
    // A get of some modules also reads the sources.
    let some = Options {
        items: vec!["Mathlib.A".to_owned()],
        ..clean(BATTERIES_REV)
    };
    let (result, _) = fx.run(&server, &some, config());
    assert_eq!(result.unwrap().missing, 2);
}

/// How many times `get` said that it waits for the toolchain. Each wait
/// must also say that it is over.
fn waits(events: &[Event]) -> usize {
    let mut waiting = false;
    let mut count = 0;
    for event in events {
        match event {
            Event::WaitingForToolchain => {
                assert!(!waiting, "{events:?}");
                waiting = true;
                count += 1;
            }
            Event::ToolchainDone => {
                assert!(waiting, "{events:?}");
                waiting = false;
            }
            _ => {}
        }
    }
    assert!(!waiting, "{events:?}");
    count
}

// All files are up to date, so nothing is to unpack, but the record needs
// the path of `leantar`. The wait for it shows in the events.
#[test]
fn the_record_reports_the_wait_for_the_toolchain() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let all: Vec<u64> = hashes.values().copied().collect();
    let server = server(&all);
    let (result, _) = fx.run(&server, &options(), config());
    result.unwrap();
    fx.write_traces(&hashes);
    settle();

    let later = Leantar::later(|| Some(fx.leantar.clone()), || false);
    let (result, events) = fx.run_with(&server, &options(), config(), later);
    let summary = result.unwrap();
    assert_eq!((summary.up_to_date, summary.unpacked), (3, 0));
    assert_eq!(waits(&events), 1, "{events:?}");
    assert!(fx.fresh(&options()).is_some());
}

#[test]
fn a_failed_install_stops_the_downloads_and_keeps_the_files() {
    let fx = Fixture::new();
    // Mathlib gets 300 more modules, and the server answers each file
    // after 100 ms. The install fails when the first file is asked for.
    let count = 300;
    let mut imports = String::from("import Mathlib.A\n");
    for i in 0..count {
        write(
            &fx.mathlib().join(format!("Mathlib/M{i}.lean")),
            &format!("def m{i} := {i}\n"),
        );
        writeln!(imports, "import Mathlib.M{i}").unwrap();
    }
    write(&fx.mathlib().join("Mathlib.lean"), &imports);
    let asked = Arc::new(AtomicUsize::new(0));
    let server = {
        let asked = Arc::clone(&asked);
        Server::start(move |_, _| {
            asked.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(100));
            Reply::ok(&ltar(0))
        })
    };
    let failed = || asked.load(Ordering::SeqCst) > 0;
    let config = Config {
        per_host: 4,
        ..config()
    };
    let (result, _) = fx.run_with(&server, &options(), config, Leantar::later(|| None, failed));
    assert!(matches!(result, Err(Error::NoToolchain)), "{result:?}");
    let requests = server.requests();
    assert!(
        requests.len() < 50,
        "{} of {} files",
        requests.len(),
        count + 3
    );
    // The files that were on the way when the install failed stay for the
    // next `get`.
    for request in &requests {
        let name = request.path.rsplit('/').next().unwrap();
        assert!(fx.cache.join(name).is_file(), "{name}");
    }
    assert_eq!(fx.log(), "");
}

#[test]
fn without_a_toolchain_nothing_downloads() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let all: Vec<u64> = hashes.values().copied().collect();
    let server = server(&all);
    let (result, _) = fx.run_with(
        &server,
        &options(),
        config(),
        Leantar::later(|| None, || true),
    );
    assert!(matches!(result, Err(Error::NoToolchain)), "{result:?}");
    assert!(server.requests().is_empty());
    assert_eq!(fx.log(), "");
}

#[test]
fn without_a_toolchain_a_get_with_nothing_to_unpack_works() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let all: Vec<u64> = hashes.values().copied().collect();
    let server = server(&all);
    let (result, _) = fx.run(&server, &options(), config());
    result.unwrap();
    fx.write_traces(&hashes);
    settle();

    let (result, _) = fx.run_with(
        &server,
        &options(),
        config(),
        Leantar::later(|| None, || true),
    );
    let summary = result.unwrap();
    assert_eq!((summary.up_to_date, summary.unpacked), (3, 0));
    // The key of the record needs the path of `leantar`, so there is none.
    assert!(fx.fresh(&options()).is_none());
}

#[test]
fn a_file_that_no_location_has_is_missing() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = server(&[hashes["Mathlib"], hashes["Batteries.B"]]);
    let (result, _) = fx.run(&server, &options(), config());
    let summary = result.unwrap();
    assert_eq!((summary.downloaded, summary.missing), (2, 1));
    assert_eq!(summary.unpacked, 2);
}

/// `MATHLIB_CACHE_BASE_URL` chooses the URL, and then a mirror stands in for
/// it.
#[test]
fn a_mirror_serves_the_files() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let mirror = server(&[hashes["Mathlib"], hashes["Batteries.B"]]);
    let upstream = server(&hashes.values().copied().collect::<Vec<_>>());
    let mut config = config();
    config
        .mirrors
        .add(&upstream.url(""), &mirror.url(""))
        .unwrap();
    let (result, _) = fx.run(&upstream, &options(), config);
    let summary = result.unwrap();
    assert_eq!((summary.downloaded, summary.missing), (2, 1));
    assert!(upstream.requests().is_empty());
}

#[test]
fn modules_on_the_command_line_limit_the_files() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = server(&hashes.values().copied().collect::<Vec<_>>());
    let only_a = Options {
        items: vec!["Mathlib.A".to_owned()],
        unpack: false,
        ..options()
    };
    let (result, _) = fx.run(&server, &only_a, config());
    let summary = result.unwrap();
    assert_eq!((summary.modules, summary.downloaded), (2, 2));
    assert!(!fx.cache.join(ltar_name(hashes["Mathlib"])).exists());
    assert_eq!(fx.log(), "", "no unpack");

    // `X.+` is the submodules of `X`. `X.*` adds `X`.
    for (item, modules) in [("Mathlib.+", 2), ("Mathlib.*", 3)] {
        let options = Options {
            items: vec![item.to_owned()],
            unpack: false,
            ..options()
        };
        let (result, _) = fx.run(&server, &options, config());
        assert_eq!(result.unwrap().modules, modules, "{item}");
    }

    let bad = Options {
        items: vec!["Nope.X".to_owned()],
        ..options()
    };
    let (result, _) = fx.run(&server, &bad, config());
    assert!(matches!(result, Err(Error::UnknownPrefix { .. })));
}

#[test]
fn a_missing_source_skips_its_importers() {
    let fx = Fixture::new();
    fs::remove_file(fx.root.join(".lake/packages/batteries/Batteries/B.lean")).unwrap();
    let server = server(&[]);
    let (result, events) = fx.run(&server, &options(), config());
    let summary = result.unwrap();
    assert_eq!(summary.modules, 0);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Warning(w) if w.contains("B.lean not found"))),
        "{events:?}"
    );
}

#[test]
fn a_body_that_is_not_an_ltar_file_fails() {
    let fx = Fixture::new();
    let server = Server::start(|_, _| Reply::ok(b"<html>captive portal</html>"));
    let (result, _) = fx.run(&server, &options(), config());
    let Err(Error::Download { failed, first }) = result else {
        panic!("{result:?}");
    };
    assert_eq!(failed, 3);
    assert!(matches!(*first, Error::NotLtar { .. }));
    let names: Vec<_> = fs::read_dir(&fx.cache).unwrap().collect();
    assert!(names.is_empty(), "no file stays behind");
}

/// The download of one file stops half way, and the server answers the
/// request for the rest with a `416` for a different size. zan downloads
/// that file once more from the first byte, and the get works.
#[test]
fn a_file_that_cannot_resume_downloads_again_from_the_start() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let files: HashMap<String, Vec<u8>> = hashes
        .values()
        .map(|h| {
            (
                format!("/mathlib4-master/f/{}", ltar_name(*h)),
                ltar(h & 0xff),
            )
        })
        .collect();
    let odd = format!("/mathlib4-master/f/{}", ltar_name(hashes["Mathlib.A"]));
    let first = Arc::new(AtomicUsize::new(0));
    let server = {
        let odd = odd.clone();
        let first = Arc::clone(&first);
        Server::start(move |_, request| {
            let Some(body) = files.get(&request.path) else {
                return Reply::status(404);
            };
            if request.path != odd {
                return Reply::ok(body);
            }
            if request.header("range").is_some() {
                return Reply::status(416).header("Content-Range", "bytes */99999");
            }
            let reply = Reply::ok(body).header("ETag", "\"a\"");
            if first.fetch_add(1, Ordering::SeqCst) == 0 {
                reply.cut(body.len() / 2)
            } else {
                reply
            }
        })
    };
    let (result, _) = fx.run(&server, &options(), config());
    let summary = result.unwrap();
    assert_eq!((summary.downloaded, summary.unpacked), (3, 3));
    let ranges: Vec<Option<String>> = server
        .requests()
        .iter()
        .filter(|r| r.path == odd)
        .map(|r| r.header("range").map(str::to_owned))
        .collect();
    assert_eq!(ranges, [None, Some("bytes=9-".to_owned()), None]);
}

#[test]
fn offline_unpacks_the_cache_and_fails_for_the_rest() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    fs::create_dir_all(&fx.cache).unwrap();
    fs::write(
        fx.cache.join(ltar_name(hashes["Batteries.B"])),
        ltar(hashes["Batteries.B"] & 0xff),
    )
    .unwrap();
    let server = server(&[]);
    let offline = Config {
        offline: true,
        ..config()
    };
    let (result, _) = fx.run(&server, &options(), offline);
    let Err(error) = result else { panic!() };
    assert_eq!(error.code(), Code::OfflineMissing);
    assert!(fx.log().contains(&ltar_name(hashes["Batteries.B"])));
    assert!(server.requests().is_empty());
}

#[test]
fn the_toolchain_must_match_mathlib() {
    let fx = Fixture::new();
    write(
        &fx.root.join("lean-toolchain"),
        "leanprover/lean4:v4.35.0\n",
    );
    let server = server(&[]);
    let (result, _) = fx.run(&server, &options(), config());
    assert!(matches!(result, Err(Error::ToolchainMismatch { .. })));
    assert!(server.requests().is_empty());
}

/// Wait until the files that a test just wrote are older than the time in
/// which zan does not trust a stamp.
fn settle() {
    std::thread::sleep(Duration::from_millis(120));
}

#[test]
fn the_record_sees_each_change() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let all: Vec<u64> = hashes.values().copied().collect();
    let server = server(&all);
    let olean = fx.mathlib().join(".lake/build/lib/lean/Mathlib/A.olean");
    let full = |fx: &Fixture| {
        settle();
        let (result, _) = fx.run(&server, &options(), config());
        result.unwrap()
    };

    // No record before the first `get`.
    assert_eq!(fx.fresh(&options()), None);
    fx.write_traces(&hashes);
    write(&olean, "olean");
    let (result, _) = fx.run(&server, &options(), config());
    assert_eq!(result.unwrap().unpacked, 0);
    // The files of the first `get` can be too young to trust, so a second
    // `get` after a pause writes the record. `stamp.rs` tests the rule.
    assert_eq!(full(&fx).up_to_date, 3);
    let summary = fx.fresh(&options()).expect("nothing changed");
    assert_eq!(
        (summary.modules, summary.up_to_date, summary.unpacked),
        (3, 3, 0)
    );
    let requests = server.requests().len();

    // Other options have no record.
    let one = Options {
        items: vec!["Mathlib.A".to_owned()],
        ..options()
    };
    assert_eq!(fx.fresh(&one), None);
    let forced = Options {
        force_unpack: true,
        ..options()
    };
    assert_eq!(fx.fresh(&forced), None);

    // A build file that is removed changes its directory.
    fs::remove_file(&olean).unwrap();
    assert_eq!(fx.fresh(&options()), None);
    write(&olean, "olean");
    full(&fx);
    assert!(fx.fresh(&options()).is_some());

    // A trace that is replaced, with the same text.
    let trace = fx.mathlib().join(".lake/build/lib/lean/Mathlib/A.trace");
    let text = fs::read_to_string(&trace).unwrap();
    replace(&trace, &text);
    assert_eq!(fx.fresh(&options()), None);
    full(&fx);
    assert!(fx.fresh(&options()).is_some());

    // The record has no stamp for single files, so a write in place does
    // not show.
    fs::write(&trace, &text).unwrap();
    assert!(fx.fresh(&options()).is_some());

    // A source that changes.
    let source = fx.root.join(".lake/packages/batteries/Batteries/B.lean");
    replace(&source, "def b := 3\n");
    assert_eq!(fx.fresh(&options()), None);
    replace(&source, "def b := 2\n");
    full(&fx);
    assert!(fx.fresh(&options()).is_some());

    // A new file at the top of a package can change where a library is.
    write(&fx.root.join(".lake/packages/batteries/Mathlib.lean"), "");
    assert_eq!(fx.fresh(&options()), None);
    fs::remove_file(fx.root.join(".lake/packages/batteries/Mathlib.lean")).unwrap();
    full(&fx);

    // A file that leaves the `.ltar` cache.
    fs::remove_file(fx.cache.join(ltar_name(hashes["Mathlib"]))).unwrap();
    assert_eq!(fx.fresh(&options()), None);
    // The full `get` downloads it again.
    assert_eq!(full(&fx).downloaded, 1);
    assert_eq!(server.requests().len(), requests + 1);
    settle();
    full(&fx);
    assert!(fx.fresh(&options()).is_some());

    // The manifest of the project.
    let manifest = fx.root.join("lake-manifest.json");
    let text = fs::read_to_string(&manifest).unwrap();
    write(&manifest, &format!("{text} "));
    assert_eq!(fx.fresh(&options()), None);
}

#[test]
fn a_get_with_missing_files_keeps_no_record() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = server(&[hashes["Mathlib"], hashes["Batteries.B"]]);
    fx.write_traces(&hashes);
    settle();
    let (result, _) = fx.run(&server, &options(), config());
    assert_eq!(result.unwrap().missing, 1);
    settle();
    let (result, _) = fx.run(&server, &options(), config());
    assert_eq!(result.unwrap().missing, 1);
    assert_eq!(fx.fresh(&options()), None);
}

// zan 0.0.6 wrote a record but no list of archives. A `get` of one module
// then writes no list, so the next full `get` runs and writes the full
// list.
#[test]
fn a_get_of_one_module_leaves_the_full_list_to_a_full_get() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = server(&hashes.values().copied().collect::<Vec<_>>());
    fx.write_traces(&hashes);
    let full = |fx: &Fixture| {
        settle();
        let (result, _) = fx.run(&server, &options(), config());
        result.unwrap()
    };
    full(&fx);
    full(&fx);
    assert!(fx.fresh(&options()).is_some());
    let list = fx.root.join(archives::FILE);
    fs::remove_file(&list).unwrap();
    assert_eq!(fx.fresh(&options()), None);

    let one = Options {
        items: vec!["Mathlib.A".to_owned()],
        ..options()
    };
    settle();
    let (result, _) = fx.run(&server, &one, config());
    assert_eq!(result.unwrap().modules, 2);
    assert!(!list.exists());
    assert_eq!(fx.fresh(&options()), None);

    full(&fx);
    let mut want: Vec<String> = hashes.values().map(|h| ltar_name(*h)).collect();
    want.sort();
    assert_eq!(archives::read(&fx.root), want);
    assert!(fx.fresh(&options()).is_some());
}

/// The package directory and the path of each module of [`Fixture`],
/// relative to the project.
const MODULES: [(&str, &str, &str); 3] = [
    ("Mathlib", ".lake/packages/mathlib", "Mathlib"),
    ("Mathlib.A", ".lake/packages/mathlib", "Mathlib/A"),
    ("Batteries.B", ".lake/packages/batteries", "Batteries/B"),
];

/// The `.olean` file of `module`, as Lean builds it.
fn olean(module: &str) -> Vec<u8> {
    format!("olean of {module}").into_bytes()
}

/// An `.ltar` file that [`unpacking_leantar`] can unpack: the header, then
/// a line with the path of the trace, a line with the trace, a line with
/// the path of the `.olean` file, and the `.olean` file. The trace has the
/// hash of [`olean`]; `bytes` go into the `.olean` file.
fn module_ltar(module: &str, hash: u64, bytes: &[u8]) -> Vec<u8> {
    let (_, package, path) = MODULES.iter().find(|m| m.0 == module).unwrap();
    let lib = format!("{package}/.lake/build/lib/lean/{path}");
    let want = zan_hash::Hash::of_bytes(&olean(module));
    let trace = format!(
        r#"{{"depHash": "{:016x}", "outputs": {{"o": ["{want}.olean"]}}}}"#,
        hash & 0xff
    );
    let mut ltar = b"LTR3".to_vec();
    ltar.extend_from_slice(&(hash & 0xff).to_le_bytes());
    ltar.extend_from_slice(format!("\n{lib}.trace\n{trace}\n{lib}.olean\n").as_bytes());
    ltar.extend_from_slice(bytes);
    ltar
}

/// A `leantar` that unpacks the files of [`module_ltar`] and writes down
/// what it gets. As the real `leantar`, it writes each file to a new name
/// and renames it.
fn unpacking_leantar(fx: &Fixture) -> PathBuf {
    leantar_program(fx, "unpacking-leantar", "")
}

/// A fake `leantar` with the name `name`. It unpacks each [`module_ltar`],
/// into the base of the file if zan made that directory for it,
/// and then runs the shell line `then` for the module, with `$olean` and
/// `$json` set.
fn leantar_program(fx: &Fixture, name: &str, then: &str) -> PathBuf {
    let leantar = fx.log.with_file_name(name);
    write_program(
        &leantar,
        &format!(
            r#"#!/bin/sh
list=$(cat)
echo "args: $* $list" >> '{log}'
for item in $(printf '%s' "$list" | grep -o '"[^"]*\.ltar"\(,"base":"[^"]*\.tmp"\)*'); do
  f=${{item#\"}}
  f=${{f%%\"*}}
  base=$(printf '%s' "$item" | sed -n 's|.*"base":"\(.*\)"|\1/|p')
  tail -c +14 "$f" | {{
    read -r trace; read -r json; read -r olean
    trace=$base$trace olean=$base$olean
    mkdir -p "$(dirname "$trace")"
    cat > "$olean.new" && mv -f "$olean.new" "$olean"
    printf '%s' "$json" > "$trace.new" && mv -f "$trace.new" "$trace"
    {then}
  }}
done
"#,
            log = fx.log.display()
        ),
    );
    leantar
}

/// A server with the [`module_ltar`] of each module. The first `bad`
/// requests for `Mathlib.A` get a file with one byte of the `.olean` file
/// changed.
fn module_server(hashes: &HashMap<&'static str, u64>, bad: usize) -> Server {
    let files: HashMap<String, Vec<u8>> = hashes
        .iter()
        .map(|(module, hash)| {
            let path = format!("/mathlib4-master/f/{}", ltar_name(*hash));
            (path, module_ltar(module, *hash, &olean(module)))
        })
        .collect();
    let bad_path = format!("/mathlib4-master/f/{}", ltar_name(hashes["Mathlib.A"]));
    let mut bytes = olean("Mathlib.A");
    bytes[3] ^= 0x01;
    let bad_file = module_ltar("Mathlib.A", hashes["Mathlib.A"], &bytes);
    let asked = AtomicUsize::new(0);
    Server::start(move |_, request| {
        if request.path == bad_path && asked.fetch_add(1, Ordering::SeqCst) < bad {
            return Reply::ok(&bad_file);
        }
        match files.get(&request.path) {
            Some(body) => Reply::ok(body),
            None => Reply::status(404),
        }
    })
}

fn olean_path(fx: &Fixture, module: &str) -> PathBuf {
    let (_, package, path) = MODULES.iter().find(|m| m.0 == module).unwrap();
    fx.root
        .join(package)
        .join(".lake/build/lib/lean")
        .join(format!("{path}.olean"))
}

fn requests_for(server: &Server, hash: u64) -> usize {
    let name = ltar_name(hash);
    server
        .requests()
        .iter()
        .filter(|r| r.path.ends_with(&name))
        .count()
}

#[test]
fn a_damaged_file_downloads_again() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = module_server(&hashes, 1);
    let leantar = Leantar::at(unpacking_leantar(&fx));
    let (result, events) = fx.run_with(&server, &options(), config(), leantar);
    let summary = result.unwrap();
    assert_eq!(
        (summary.downloaded, summary.unpacked),
        (4, 3),
        "{summary:?}"
    );
    assert_eq!(requests_for(&server, hashes["Mathlib.A"]), 2);
    let warnings: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::Warning(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("`Mathlib.A`"), "{}", warnings[0]);
    for (module, _, _) in MODULES {
        assert_eq!(fs::read(olean_path(&fx, module)).unwrap(), olean(module));
    }
    let lists = fx.root.join(".lake/zan/mathlib-unchecked-v1");
    assert_eq!(fs::read_dir(lists).unwrap().count(), 0);
}

/// The paths in the `.ltar` files start with `.lake/packages`, but
/// `zan vendor` and other overrides put a package somewhere else.
#[test]
fn a_package_in_another_directory_gets_its_build_files() {
    for tree in [false, true] {
        let fx = Fixture::new();
        let hashes = fx.hashes();
        let vendor = fx.root.join("vendor");
        fs::create_dir(&vendor).unwrap();
        fs::rename(
            fx.root.join(".lake/packages/batteries"),
            vendor.join("batteries"),
        )
        .unwrap();
        write(
            &fx.root.join(".lake/package-overrides.json"),
            r#"{"version": "1.1.0", "packages": [{"type": "path", "name": "batteries", "scope": "x", "dir": "vendor/batteries", "manifestFile": "lake-manifest.json", "inherited": true, "configFile": "lakefile.lean"}]}"#,
        );
        let server = module_server(&hashes, 0);
        let leantar = unpacking_leantar(&fx);
        let (_tmp, store) = tree_store();
        let run = || {
            let (result, _) = if tree {
                fx.run_shared(&server, &store, &leantar)
            } else {
                fx.run_with(&server, &options(), config(), Leantar::at(leantar.clone()))
            };
            result.unwrap()
        };
        assert_eq!(run().missing, 0);
        let lake = vendor.join("batteries/.lake");
        let built = lake.join("build/lib/lean/Batteries/B.olean");
        assert_eq!(fs::read(built).unwrap(), olean("Batteries.B"), "{tree}");
        assert!(!fx.root.join(".lake/packages/batteries").exists(), "{tree}");
        let left: Vec<_> = fs::read_dir(&lake)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["build"], "{tree}");
        assert_eq!(run().up_to_date, 3, "{tree}");
    }
}

#[test]
fn a_file_that_is_damaged_twice_is_an_error() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = module_server(&hashes, usize::MAX);
    let leantar = Leantar::at(unpacking_leantar(&fx));
    let (result, _) = fx.run_with(&server, &options(), config(), leantar);
    let e = result.unwrap_err();
    let Error::Damaged { module, path, .. } = &e else {
        panic!("{e:?}");
    };
    assert_eq!(module, "Mathlib.A");
    assert_eq!(
        *path,
        Path::new(".lake/packages/mathlib/.lake/build/lib/lean/Mathlib/A.olean")
    );
    assert_eq!(e.code(), Code::VerifyFailed);
    assert_eq!(requests_for(&server, hashes["Mathlib.A"]), 2);
    // zan leaves no file that failed the check, and no `.ltar` file that
    // gave it.
    let a = olean_path(&fx, "Mathlib.A");
    assert!(!a.exists());
    assert!(!a.with_extension("trace").exists());
    assert!(!fx.cache.join(ltar_name(hashes["Mathlib.A"])).exists());
    assert_eq!(
        fs::read(olean_path(&fx, "Batteries.B")).unwrap(),
        olean("Batteries.B")
    );
}

#[test]
fn a_run_that_stopped_before_the_check_is_unpacked_again_next_time() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = module_server(&hashes, 0);
    let leantar = unpacking_leantar(&fx);
    let (result, _) = fx.run_with(&server, &options(), config(), Leantar::at(leantar.clone()));
    result.unwrap();
    // A run that was killed after `leantar` wrote a bad file of
    // `Mathlib.A`, and before the check, leaves this.
    let a = olean_path(&fx, "Mathlib.A");
    let mut bytes = fs::read(&a).unwrap();
    bytes[0] ^= 0x01;
    fs::write(&a, &bytes).unwrap();
    let line = serde_json::json!([
        ltar_name(hashes["Mathlib.A"]),
        ".lake/packages/mathlib",
        "Mathlib.A"
    ]);
    write(
        &fx.root.join(".lake/zan/mathlib-unchecked-v1/1-1.0"),
        &format!("{line}\n"),
    );

    let (result, events) = fx.run_with(&server, &options(), config(), Leantar::at(leantar));
    let summary = result.unwrap();
    assert!(
        events.iter().any(|e| matches!(e, Event::Warning(text) if text.contains("An earlier run stopped while it unpacked 1 module."))),
        "{events:?}"
    );
    // The `.ltar` file in the cache is good, so zan unpacks it again.
    assert_eq!(
        (summary.downloaded, summary.unpacked),
        (0, 1),
        "{summary:?}"
    );
    assert_eq!(fs::read(&a).unwrap(), olean("Mathlib.A"));
    let lists = fx.root.join(".lake/zan/mathlib-unchecked-v1");
    assert_eq!(fs::read_dir(lists).unwrap().count(), 0);
}

/// The C file of `module`, as Lean writes it.
fn c_file(module: &str) -> String {
    format!("c of {module}")
}

/// The C file of `module` in the project.
fn c_path(fx: &Fixture, module: &str) -> PathBuf {
    let (_, package, path) = MODULES.iter().find(|m| m.0 == module).unwrap();
    fx.root
        .join(package)
        .join(".lake/build/ir")
        .join(format!("{path}.c"))
}

/// An `.ltar` file that [`renaming_leantar`] can unpack: the header, then
/// for each file a line with its path and a line with its text. The trace
/// comes first, as in the Mathlib cache, and has the hashes of the
/// `.olean` file and the C file.
fn full_ltar(module: &str, hash: u64) -> Vec<u8> {
    let (_, package, path) = MODULES.iter().find(|m| m.0 == module).unwrap();
    let lib = format!("{package}/.lake/build/lib/lean/{path}");
    let ir = format!("{package}/.lake/build/ir/{path}");
    let o = zan_hash::Hash::of_bytes(&olean(module));
    let c = zan_hash::Hash::of_bytes(c_file(module).as_bytes());
    let trace = format!(
        r#"{{"depHash": "{:016x}", "outputs": {{"o": ["{o}.olean"], "c": "{c}.c"}}}}"#,
        hash & 0xff
    );
    let mut ltar = b"LTR3".to_vec();
    ltar.extend_from_slice(&(hash & 0xff).to_le_bytes());
    let olean = String::from_utf8(olean(module)).unwrap();
    let c = c_file(module);
    ltar.extend_from_slice(
        format!("\n{lib}.trace\n{trace}\n{lib}.olean\n{olean}\n{ir}.c\n{c}\n").as_bytes(),
    );
    ltar
}

/// A server with the [`full_ltar`] of each module.
fn full_server(hashes: &HashMap<&'static str, u64>) -> Server {
    server_of(hashes, full_ltar)
}

/// A server with the `.ltar` file that `ltar` makes for each module.
fn server_of(hashes: &HashMap<&'static str, u64>, ltar: fn(&str, u64) -> Vec<u8>) -> Server {
    let files: HashMap<String, Vec<u8>> = hashes
        .iter()
        .map(|(module, hash)| {
            let path = format!("/mathlib4-master/f/{}", ltar_name(*hash));
            (path, ltar(module, *hash))
        })
        .collect();
    Server::start(move |_, request| match files.get(&request.path) {
        Some(body) => Reply::ok(body),
        None => Reply::status(404),
    })
}

/// A `leantar` for [`full_ltar`] that works as the real one: it writes
/// each file of a `.ltar` file to a temporary name `.tmpXXXXXX` and then
/// renames them, the trace first. With no `-f`, it skips a `.ltar` file
/// whose trace is there already. With `stop`, it renames only the trace
/// and fails, as a `leantar` that stops in the middle.
fn renaming_leantar(fx: &Fixture, stop: bool) -> PathBuf {
    let name = if stop {
        "stopping-leantar"
    } else {
        "renaming-leantar"
    };
    let leantar = fx.log.with_file_name(name);
    let (rename, end) = if stop {
        ("mv -f \"$1\" \"$2\"", "exit 1")
    } else {
        (
            "while [ $# -gt 0 ]; do mv -f \"$1\" \"$2\"; shift 2; done",
            "",
        )
    };
    write_program(
        &leantar,
        &format!(
            r#"#!/bin/sh
force=
for arg in "$@"; do [ "$arg" = -f ] && force=1; done
list=$(cat)
for f in $(printf '%s' "$list" | grep -o '[^"]*\.ltar'); do
  tail -c +14 "$f" | {{
    n=0
    moves=
    while read -r path && read -r text; do
      n=$((n + 1))
      if [ $n -eq 1 ] && [ -z "$force" ] && [ -f "$path" ] && [ "$(cat "$path")" = "$text" ]; then
        exit 0
      fi
      dir=$(dirname "$path")
      mkdir -p "$dir"
      printf '%s' "$text" > "$dir/.tmp00000$n"
      moves="$moves $dir/.tmp00000$n $path"
    done
    set -- $moves
    {rename}
  }}
done
{end}
"#
        ),
    );
    leantar
}

/// The `.tmpXXXXXX` files under the build directories of the project.
fn temp_files(fx: &Fixture) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![fx.root.join(".lake/packages")];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                stack.push(path);
            } else if entry.file_name().to_string_lossy().starts_with(".tmp") {
                found.push(path);
            }
        }
    }
    found
}

/// Write the list of a run that was killed while `leantar` unpacked
/// `Mathlib.A`.
fn killed_run_list(fx: &Fixture, hashes: &HashMap<&'static str, u64>) {
    let line = serde_json::json!([
        ltar_name(hashes["Mathlib.A"]),
        ".lake/packages/mathlib",
        "Mathlib.A"
    ]);
    write(
        &fx.root.join(".lake/zan/mathlib-unchecked-v1/1-1-0.0"),
        &format!("{line}\n"),
    );
}

// The state that a kill leaves: `leantar` renamed the new trace, and the
// C file is still under its temporary name. The trace names the C file,
// but the check does not fail for a missing file, so only the list of the
// run shows that the module is not whole.
#[test]
fn a_kill_after_the_rename_of_the_trace_is_repaired() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = full_server(&hashes);
    let leantar = renaming_leantar(&fx, false);
    let run = || fx.run_with(&server, &options(), config(), Leantar::at(leantar.clone()));
    run().0.unwrap();
    let c = c_path(&fx, "Mathlib.A");
    assert_eq!(fs::read_to_string(&c).unwrap(), c_file("Mathlib.A"));
    let temp = c.with_file_name(".tmp000003");
    fs::rename(&c, &temp).unwrap();
    killed_run_list(&fx, &hashes);

    let (result, events) = run();
    let summary = result.unwrap();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Warning(text) if text.contains("1 module"))),
        "{events:?}"
    );
    assert_eq!(
        (summary.downloaded, summary.unpacked),
        (0, 1),
        "{summary:?}"
    );
    assert_eq!(fs::read_to_string(&c).unwrap(), c_file("Mathlib.A"));
    assert_eq!(temp_files(&fx), Vec::<PathBuf>::new());
    // The next run finds all files there.
    let summary = run().0.unwrap();
    assert_eq!(
        (summary.unpacked, summary.up_to_date),
        (0, 3),
        "{summary:?}"
    );
}

// zan 0.0.10 and older, and `lake exe cache get`, kept no list of the
// modules that they unpacked. A kill there can leave a module with its
// trace and with no C file. The next `get` sees that the file is missing
// and unpacks the module again, also with a `leantar` that skips a module
// whose trace is there.
#[test]
fn a_module_with_its_trace_and_no_c_file_is_unpacked_again() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = full_server(&hashes);
    let leantar = renaming_leantar(&fx, false);
    let run = || fx.run_with(&server, &options(), config(), Leantar::at(leantar.clone()));
    run().0.unwrap();
    let c = c_path(&fx, "Mathlib.A");
    fs::remove_file(&c).unwrap();

    let (result, events) = run();
    let summary = result.unwrap();
    assert!(
        events.iter().any(|e| matches!(e, Event::Warning(text)
            if text.contains("`Mathlib.A` had its trace but not its file"))),
        "{events:?}"
    );
    assert_eq!(
        (summary.downloaded, summary.unpacked, summary.up_to_date),
        (0, 1, 2),
        "{summary:?}"
    );
    assert_eq!(fs::read_to_string(&c).unwrap(), c_file("Mathlib.A"));
    let summary = run().0.unwrap();
    assert_eq!(
        (summary.unpacked, summary.up_to_date),
        (0, 3),
        "{summary:?}"
    );
}

// With many such modules, zan gives one warning with the count, and the
// list only as details.
#[test]
fn many_modules_with_a_missing_file_give_one_warning() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = full_server(&hashes);
    let leantar = renaming_leantar(&fx, false);
    let run = || fx.run_with(&server, &options(), config(), Leantar::at(leantar.clone()));
    run().0.unwrap();
    fs::remove_file(c_path(&fx, "Mathlib.A")).unwrap();
    fs::remove_file(c_path(&fx, "Batteries.B")).unwrap();

    let (result, events) = run();
    assert_eq!(result.unwrap().unpacked, 2);
    let warnings: Vec<&String> = events
        .iter()
        .filter_map(|e| match e {
            Event::Warning(text) => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(warnings.len(), 1, "{events:?}");
    assert!(
        warnings[0].starts_with("2 modules had their trace"),
        "{warnings:?}"
    );
    let details = events
        .iter()
        .filter(
            |e| matches!(e, Event::Detail(text) if text.contains("has its trace but not its file")),
        )
        .count();
    assert_eq!(details, 2, "{events:?}");
}

/// A [`full_ltar`] with no C file, though its trace names one.
fn ltar_without_c(module: &str, hash: u64) -> Vec<u8> {
    let mut ltar = full_ltar(module, hash);
    let end = ltar.len() - 1;
    let start = ltar[..end].iter().rposition(|&b| b == b'\n').unwrap();
    let start = ltar[..start].iter().rposition(|&b| b == b'\n').unwrap();
    ltar.truncate(start + 1);
    ltar
}

// A trace can name a file that the `.ltar` file does not have. zan keeps
// a list of these files, so the next `get` does not unpack the module
// again for each run.
#[test]
fn a_file_that_the_ltar_lacks_does_not_unpack_again() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = server_of(&hashes, ltar_without_c);
    let leantar = renaming_leantar(&fx, false);
    let run = || fx.run_with(&server, &options(), config(), Leantar::at(leantar.clone()));
    let summary = run().0.unwrap();
    assert_eq!(summary.unpacked, 3, "{summary:?}");
    assert!(olean_path(&fx, "Mathlib.A").is_file());
    assert!(!c_path(&fx, "Mathlib.A").exists());

    for _ in 0..2 {
        let (result, events) = run();
        let summary = result.unwrap();
        assert_eq!(
            (summary.unpacked, summary.up_to_date),
            (0, 3),
            "{summary:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(e, Event::Warning(_))),
            "{events:?}"
        );
    }
}

/// Remove each `.ltar` file from the cache.
fn empty_cache(fx: &Fixture) {
    fs::remove_dir_all(&fx.cache).unwrap();
}

fn offline() -> Config {
    Config {
        offline: true,
        ..config()
    }
}

// The build files stay in the project when the `.ltar` files go, for
// example in a container image. The record proves that they are right, so
// zan downloads nothing.
#[test]
fn build_files_in_place_need_no_ltar_files() {
    for ltar in [full_ltar, ltar_without_c] {
        let fx = Fixture::new();
        let server = server_of(&fx.hashes(), ltar);
        let leantar = renaming_leantar(&fx, false);
        let run = |config| fx.run_with(&server, &options(), config, Leantar::at(leantar.clone()));
        let nothing_to_do = || {
            let project = Project::open(&fx.root).unwrap();
            fresh(&project, &options(), &fx.cache, &leantar).is_some()
        };
        run(config()).0.unwrap();
        assert_eq!(server.requests().len(), 3);

        for config in [offline(), config()] {
            assert!(nothing_to_do());
            empty_cache(&fx);
            assert!(!nothing_to_do());
            let (result, events) = run(config);
            let summary = result.unwrap();
            assert_eq!(
                (summary.downloaded, summary.unpacked, summary.up_to_date),
                (0, 0, 3),
                "{summary:?}"
            );
            assert!(
                !events.iter().any(|e| matches!(e, Event::Warning(_))),
                "{events:?}"
            );
        }
        assert!(nothing_to_do());
        assert_eq!(server.requests().len(), 3);
    }
}

// The size and the time of the changed file are as before, so only its
// content tells.
#[test]
fn a_changed_or_missing_build_file_is_gotten_again() {
    let change = |path: &Path| {
        let time = fs::metadata(path).unwrap().modified().unwrap();
        let mut bytes = fs::read(path).unwrap();
        bytes[2] ^= 0x01;
        fs::write(path, bytes).unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    };
    let remove = |path: &Path| fs::remove_file(path).unwrap();
    for damage in [&change as &dyn Fn(&Path), &remove] {
        for file in [olean_path, c_path] {
            let fx = Fixture::new();
            let hashes = fx.hashes();
            let server = full_server(&hashes);
            let leantar = renaming_leantar(&fx, false);
            let run =
                |config| fx.run_with(&server, &options(), config, Leantar::at(leantar.clone()));
            run(config()).0.unwrap();
            let file = file(&fx, "Mathlib.A");
            let good = fs::read(&file).unwrap();
            damage(&file);
            empty_cache(&fx);

            let (result, events) = run(offline());
            assert_eq!(result.unwrap_err().code(), Code::OfflineMissing);
            let name = file.file_name().unwrap().to_str().unwrap();
            assert!(
                events.iter().any(|e| matches!(e, Event::Warning(text)
                    if text.contains(name) && text.contains("changed or is missing"))),
                "{events:?}"
            );

            let summary = run(config()).0.unwrap();
            assert_eq!(
                (summary.downloaded, summary.unpacked, summary.up_to_date),
                (1, 1, 2),
                "{summary:?}"
            );
            assert_eq!(requests_for(&server, hashes["Mathlib.A"]), 2);
            assert_eq!(fs::read(&file).unwrap(), good);
            empty_cache(&fx);
            assert_eq!(run(offline()).0.unwrap().up_to_date, 3);
        }
    }
}

// Lake hashes a build file again when it cannot read the `.hash` file, so
// such a `.hash` file does no harm. Some files of Mathlib have 15 digits.
// Lake believes a `.hash` file that it can read, so a wrong one counts.
#[test]
fn a_hash_file_that_lake_cannot_read_changes_nothing() {
    for (text, right) in [
        ("862738888366786", true),
        ("", true),
        ("0862738888366786", false),
    ] {
        let fx = Fixture::new();
        let server = full_server(&fx.hashes());
        let leantar = renaming_leantar(&fx, false);
        let run = |config| {
            fx.run_with(&server, &options(), config, Leantar::at(leantar.clone()))
                .0
        };
        run(config()).unwrap();
        let mut path = olean_path(&fx, "Mathlib.A").into_os_string();
        path.push(".hash");
        let path = PathBuf::from(path);
        // The `.hash` files of an unpack are read-only.
        let _ = fs::remove_file(&path);
        write(&path, text);
        empty_cache(&fx);

        let result = run(offline());
        if right {
            assert_eq!(result.unwrap().up_to_date, 3, "{text:?}");
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        } else {
            assert_eq!(result.unwrap_err().code(), Code::OfflineMissing);
        }
    }
}

// The build files are right for one version of the sources only. A project
// with no record, for example from an older zan, proves nothing.
#[test]
fn build_files_of_other_sources_or_with_no_record_prove_nothing() {
    let fx = Fixture::new();
    let old = fx.hashes();
    let source = fx.mathlib().join("Mathlib/A.lean");
    let text = fs::read_to_string(&source).unwrap();
    let server = full_server(&old);
    let leantar = renaming_leantar(&fx, false);
    let run = |server: &Server, config| {
        fx.run_with(server, &options(), config, Leantar::at(leantar.clone()))
            .0
    };
    run(&server, config()).unwrap();
    empty_cache(&fx);
    write(&source, &format!("{text}def c := 3\n"));
    let new = fx.hashes();
    assert_ne!(old["Mathlib.A"], new["Mathlib.A"]);
    assert!(run(&server, offline()).is_err());
    let summary = run(&full_server(&new), config()).unwrap();
    assert_eq!(
        (summary.downloaded, summary.up_to_date),
        (2, 1),
        "{summary:?}"
    );

    fs::remove_file(fx.root.join(".lake/zan/mathlib-unpacked-v1")).unwrap();
    empty_cache(&fx);
    assert!(run(&server, offline()).is_err());
    let summary = run(&full_server(&new), config()).unwrap();
    assert_eq!(summary.downloaded, 3, "{summary:?}");
}

// A `get` that only downloads, or that must do all again, needs the files.
#[test]
fn a_get_that_wants_the_ltar_files_downloads_them() {
    let fx = Fixture::new();
    let server = full_server(&fx.hashes());
    let leantar = renaming_leantar(&fx, false);
    let run = |options| {
        fx.run_with(&server, &options, config(), Leantar::at(leantar.clone()))
            .0
            .unwrap()
    };
    run(options());
    for wants in [
        Options {
            unpack: false,
            ..options()
        },
        Options {
            force_unpack: true,
            ..options()
        },
    ] {
        empty_cache(&fx);
        assert_eq!(run(wants).downloaded, 3);
    }
}

/// Take the write permission from each file and directory under `root`,
/// or, with `writable`, give it back.
fn set_writable(root: &Path, writable: bool) {
    use std::os::unix::fs::PermissionsExt as _;
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.file_type().is_symlink() {
            continue;
        }
        let mode = meta.permissions().mode();
        let mode = if writable {
            mode | 0o200
        } else {
            mode & !0o222
        };
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        if meta.is_dir() {
            for entry in fs::read_dir(&path).unwrap() {
                stack.push(entry.unwrap().path());
            }
        }
    }
}

// A `get` with nothing to do needs no lock and writes nothing, so it works
// in a project that zan cannot write to.
#[test]
fn a_get_with_nothing_to_do_works_in_a_read_only_project() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = full_server(&hashes);
    let leantar = renaming_leantar(&fx, false);
    let run = || fx.run_with(&server, &options(), config(), Leantar::at(leantar.clone()));
    run().0.unwrap();

    set_writable(&fx.root, false);
    // A root user can write to the project all the same.
    let writable = fs::write(fx.root.join("probe"), "").is_ok();
    let result = run().0;
    set_writable(&fx.root, true);
    if writable {
        return;
    }
    let summary = result.unwrap();
    assert_eq!(
        (summary.unpacked, summary.up_to_date),
        (0, 3),
        "{summary:?}"
    );
}

// After an update of Mathlib, a kill can leave the new trace with the
// build files of the older version. The check finds the old `.olean`
// file, but zan does not wait for the check: it removes the module.
#[test]
fn a_kill_that_left_old_files_is_repaired() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = full_server(&hashes);
    let leantar = renaming_leantar(&fx, false);
    let run = || fx.run_with(&server, &options(), config(), Leantar::at(leantar.clone()));
    run().0.unwrap();
    let old = olean_path(&fx, "Mathlib.A");
    fs::write(&old, "olean of an older Mathlib.A").unwrap();
    fs::write(c_path(&fx, "Mathlib.A"), "c of an older Mathlib.A").unwrap();
    killed_run_list(&fx, &hashes);

    let summary = run().0.unwrap();
    assert_eq!(
        (summary.downloaded, summary.unpacked),
        (0, 1),
        "{summary:?}"
    );
    assert_eq!(fs::read(&old).unwrap(), olean("Mathlib.A"));
    assert_eq!(
        fs::read_to_string(c_path(&fx, "Mathlib.A")).unwrap(),
        c_file("Mathlib.A")
    );
}

// A `leantar` that fails after the rename of a trace leaves a module that
// looks unpacked. zan removes the files of the batch, so the next run
// unpacks them again.
#[test]
fn a_leantar_that_stops_leaves_no_module_that_looks_unpacked() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = full_server(&hashes);
    let stopping = renaming_leantar(&fx, true);
    let (result, _) = fx.run_with(&server, &options(), config(), Leantar::at(stopping));
    let Err(Error::Leantar { .. }) = result else {
        panic!("{result:?}")
    };
    for (module, _, _) in MODULES {
        assert!(!trace_path(&fx, module).exists(), "{module}");
    }
    assert_eq!(temp_files(&fx), Vec::<PathBuf>::new());

    let leantar = renaming_leantar(&fx, false);
    let summary = fx
        .run_with(&server, &options(), config(), Leantar::at(leantar))
        .0
        .unwrap();
    assert_eq!(
        (summary.downloaded, summary.unpacked),
        (0, 3),
        "{summary:?}"
    );
    for (module, _, _) in MODULES {
        assert_eq!(fs::read(olean_path(&fx, module)).unwrap(), olean(module));
        assert_eq!(
            fs::read_to_string(c_path(&fx, module)).unwrap(),
            c_file(module)
        );
    }
}

/// A fake `leantar` that fails on a batch with a `.ltar` file that has the
/// word `DAMAGED` in it, as `leantar` does with damaged data behind a good
/// header. It gives other batches to [`renaming_leantar`].
fn picky_leantar(fx: &Fixture) -> PathBuf {
    let renaming = renaming_leantar(fx, false);
    let leantar = fx.log.with_file_name("picky-leantar");
    write_program(
        &leantar,
        &format!(
            r#"#!/bin/sh
list=$(cat)
for f in $(printf '%s' "$list" | grep -o '[^"]*\.ltar'); do
  if grep -q DAMAGED "$f"; then echo "bad .ltar file" >&2; exit 1; fi
done
printf '%s' "$list" | exec '{}' "$@"
"#,
            renaming.display()
        ),
    );
    leantar
}

/// Put damaged data into the `.ltar` file of `module` in the cache, and
/// remove the trace of the module, so that the next `get` unpacks it
/// alone. Give the path of the file.
fn damage(fx: &Fixture, hashes: &HashMap<&'static str, u64>, module: &str) -> PathBuf {
    let file = fx.cache.join(ltar_name(hashes[module]));
    let mut bytes = fs::read(&file).unwrap();
    bytes.extend_from_slice(b"DAMAGED");
    fs::remove_file(&file).unwrap();
    fs::write(&file, bytes).unwrap();
    fs::remove_file(trace_path(fx, module)).unwrap();
    file
}

// A `.ltar` file with a good header and damaged data, for example after a
// power cut, makes `leantar` fail on a batch of that one file. zan
// downloads the file again and unpacks it in the same `get`.
#[test]
fn a_single_damaged_ltar_file_is_downloaded_again() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = full_server(&hashes);
    let leantar = picky_leantar(&fx);
    let run = || fx.run_with(&server, &options(), config(), Leantar::at(leantar.clone()));
    run().0.unwrap();
    let file = damage(&fx, &hashes, "Mathlib.A");

    let (result, events) = run();
    let summary = result.unwrap();
    assert_eq!(
        (summary.downloaded, summary.unpacked, summary.up_to_date),
        (1, 1, 2),
        "{summary:?}"
    );
    assert!(
        events.iter().any(|e| matches!(e, Event::Warning(text)
            if text.contains("`leantar` cannot unpack the file"))),
        "{events:?}"
    );
    assert_eq!(
        fs::read(&file).unwrap(),
        full_ltar("Mathlib.A", hashes["Mathlib.A"])
    );
    assert_eq!(
        fs::read_to_string(c_path(&fx, "Mathlib.A")).unwrap(),
        c_file("Mathlib.A")
    );
    assert_eq!(temp_files(&fx), Vec::<PathBuf>::new());
}

// A `leantar` that fails on each file does not make zan download for ever.
// It downloads the files of a small batch one more time, then gives the
// error of `leantar`, and keeps the files.
#[test]
fn a_leantar_that_always_fails_gives_its_own_error() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = full_server(&hashes);
    let failing = fx.log.with_file_name("failing-leantar");
    write_program(
        &failing,
        "#!/bin/sh\ncat > /dev/null\necho broken >&2\nexit 1\n",
    );
    let (result, _) = fx.run_with(&server, &options(), config(), Leantar::at(failing));
    let Err(Error::Leantar { .. }) = result else {
        panic!("{result:?}")
    };
    for (module, hash) in &hashes {
        assert!(requests_for(&server, *hash) <= 2, "{module}");
        assert!(fx.cache.join(ltar_name(*hash)).exists(), "{module}");
        assert!(!trace_path(&fx, module).exists(), "{module}");
    }
}

// Offline, zan cannot download a damaged file again. It keeps the file,
// and the error names it. The next `get` online repairs the module.
#[test]
fn a_damaged_ltar_file_offline_is_kept_and_named() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = full_server(&hashes);
    let leantar = picky_leantar(&fx);
    fx.run_with(&server, &options(), config(), Leantar::at(leantar.clone()))
        .0
        .unwrap();
    let file = damage(&fx, &hashes, "Mathlib.A");

    let offline = Config {
        offline: true,
        ..config()
    };
    let (result, _) = fx.run_with(&server, &options(), offline, Leantar::at(leantar.clone()));
    let Err(error) = result else {
        panic!("{result:?}")
    };
    let Error::Unreadable { module, path } = &error else {
        panic!("{error:?}")
    };
    assert_eq!((module.as_str(), path), ("Mathlib.A", &file));
    assert!(
        error.to_string().contains(&file.display().to_string()),
        "{error}"
    );
    assert!(fs::read(&file).unwrap().ends_with(b"DAMAGED"));
    assert!(!trace_path(&fx, "Mathlib.A").exists());

    let summary = fx
        .run_with(&server, &options(), config(), Leantar::at(leantar))
        .0
        .unwrap();
    assert_eq!(
        (summary.downloaded, summary.unpacked),
        (1, 1),
        "{summary:?}"
    );
}

// The repair needs the `.ltar` file. If it is not in the cache and zan is
// offline, `get` fails, and the module does not look unpacked.
#[test]
fn a_repair_with_no_ltar_file_offline_fails() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = full_server(&hashes);
    let leantar = renaming_leantar(&fx, false);
    fx.run_with(&server, &options(), config(), Leantar::at(leantar.clone()))
        .0
        .unwrap();
    let c = c_path(&fx, "Mathlib.A");
    fs::remove_file(&c).unwrap();
    killed_run_list(&fx, &hashes);
    fs::remove_file(fx.cache.join(ltar_name(hashes["Mathlib.A"]))).unwrap();

    let offline = Config {
        offline: true,
        ..config()
    };
    let (result, _) = fx.run_with(&server, &options(), offline, Leantar::at(leantar.clone()));
    let Err(error) = result else {
        panic!("{result:?}")
    };
    assert_eq!(error.code(), Code::OfflineMissing);
    assert!(!trace_path(&fx, "Mathlib.A").exists());
    let summary = fx
        .run_with(&server, &options(), config(), Leantar::at(leantar))
        .0
        .unwrap();
    assert_eq!(
        (summary.downloaded, summary.unpacked),
        (1, 1),
        "{summary:?}"
    );
    assert_eq!(fs::read_to_string(&c).unwrap(), c_file("Mathlib.A"));
}

fn needed() -> Options {
    Options {
        needed: true,
        ..options()
    }
}

#[test]
fn a_needed_get_takes_the_imports_of_the_project_and_leaves_the_rest() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = server(&hashes.values().copied().collect::<Vec<_>>());
    fx.write_traces(&hashes);
    // The forms of a module header, with comments before the imports.
    write(
        &fx.root.join("Proj.lean"),
        "/- A comment\n  /- nested -/ -/\n-- a line\nmodule\n\npublic meta import all Batteries.B\nimport Proj.Util -- of the project\n\ndef p := 1\n",
    );
    write(&fx.root.join("Proj/Util.lean"), "import Lean.Elab\n");
    // zan does not read the sources that the project does not need: this
    // one is not UTF-8, which stops a plain get.
    let unread = fx.root.join(".lake/packages/mathlib/Mathlib/A.lean");
    let text = fs::read(&unread).unwrap();
    fs::write(&unread, b"\xff").unwrap();
    settle();
    let (result, events) = fx.run(&server, &needed(), config());
    fs::write(&unread, text).unwrap();
    let summary = result.unwrap();
    assert_eq!(summary.modules, 1);
    assert_eq!(summary.downloaded, 1);
    assert_eq!(
        summary.closure,
        Some(zan_cache_mathlib::closure_digest([hashes["Batteries.B"]]))
    );
    assert!(fx.cache.join(ltar_name(hashes["Batteries.B"])).is_file());
    assert!(!fx.cache.join(ltar_name(hashes["Mathlib.A"])).exists());
    assert!(
        events.iter().any(|e| matches!(e, Event::Detail(text)
            if text.starts_with("Read the imports of 3 files of the project: 1 module"))),
        "{events:?}"
    );

    // A needed get keeps no record, so a plain get gets the rest.
    assert_eq!(fx.fresh(&options()), None);
    assert_eq!(fx.fresh(&needed()), None);
    settle();
    let (result, _) = fx.run(&server, &options(), config());
    let summary = result.unwrap();
    assert_eq!(
        (summary.modules, summary.downloaded, summary.closure),
        (3, 2, None)
    );
    assert!(fx.fresh(&options()).is_some());

    // A needed get after a full get removes the record of the full get.
    settle();
    let (result, _) = fx.run(&server, &needed(), config());
    assert_eq!(result.unwrap().downloaded, 0);
    assert_eq!(fx.fresh(&options()), None);
}

#[test]
fn a_needed_get_reads_the_packages_that_the_cache_does_not_build() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = server(&hashes.values().copied().collect::<Vec<_>>());
    replace(
        &fx.root.join("lake-manifest.json"),
        &manifest(
            "proj",
            &[
                git_entry("mathlib", MATHLIB_REV, false),
                git_entry("batteries", BATTERIES_REV, true),
                git_entry("extra", "3333333333333333333333333333333333333333", false),
            ],
        ),
    );
    let extra = fx.root.join(".lake/packages/extra");
    write(&extra.join("Extra.lean"), "import Mathlib.A\n");
    // The files of a package that the cache builds are not roots.
    write(
        &fx.root.join(".lake/packages/batteries/Batteries/Test.lean"),
        "import Mathlib\n",
    );
    write(
        &fx.root.join("Proj.lean"),
        "import Extra\nimport Mathlib.Gone\n",
    );
    let (result, events) = fx.run(&server, &needed(), config());
    let summary = result.unwrap();
    assert_eq!(summary.modules, 2);
    assert!(
        events.iter().any(|e| matches!(e, Event::Detail(text)
            if text.contains("of the project and of extra: 1 module"))),
        "{events:?}"
    );
    assert!(
        events.iter().any(|e| matches!(e, Event::Detail(text)
            if text.contains("`Mathlib.Gone`"))),
        "{events:?}"
    );
}

#[test]
fn a_needed_get_of_a_project_without_mathlib_imports_gets_nothing() {
    let fx = Fixture::new();
    let server = server(&[]);
    write(&fx.root.join("Proj.lean"), "import Lean\n");
    let (result, _) = fx.run(&server, &needed(), config());
    assert_eq!(result.unwrap(), Summary::default());
    assert!(!fx.cache.exists() || fs::read_dir(&fx.cache).unwrap().next().is_none());

    let both = Options {
        items: vec!["Mathlib.A".to_owned()],
        ..needed()
    };
    let (result, _) = fx.run(&server, &both, config());
    assert!(matches!(result, Err(Error::BadArgument { .. })));
}

// zan hashes only the needed sources, but with the same cache key as a
// plain get. Without the key it hashes nothing, so that the caller can run
// Mathlib's own `lake exe cache get`.
#[test]
fn a_needed_get_uses_the_cache_key_of_the_checkout() {
    let fx = Fixture::new();
    zan_cache_mathlib::key::sample::write(&fx.mathlib(), 4).unwrap();
    let hashes = fx.hashes_of(4);
    assert_ne!(hashes["Mathlib.A"], fx.hashes()["Mathlib.A"]);
    let server = server(&hashes.values().copied().collect::<Vec<_>>());
    fx.write_traces(&hashes);
    write(&fx.root.join("Proj.lean"), "import Mathlib.A\n");
    let (result, _) = fx.run(&server, &needed(), config());
    let summary = result.unwrap();
    assert_eq!(
        (summary.modules, summary.downloaded, summary.missing),
        (2, 2, 0)
    );
    for module in ["Mathlib.A", "Batteries.B"] {
        assert!(fx.cache.join(ltar_name(hashes[module])).is_file());
    }

    fs::remove_file(fx.mathlib().join("Cache/IO.lean")).unwrap();
    fs::remove_dir_all(&fx.cache).unwrap();
    let requests = server.requests().len();
    let (result, _) = fx.run(&server, &needed(), config());
    assert!(matches!(result, Err(Error::CacheKey { .. })), "{result:?}");
    assert_eq!(server.requests().len(), requests);
    let files = fs::read_dir(&fx.cache).map_or(0, Iterator::count);
    assert_eq!(files, 0);
}

// A killed run can leave a list with modules that the project does not
// need. A needed get removes their build files and does not unpack them,
// and a plain get then sees that they are missing.
#[test]
fn a_needed_get_repairs_the_modules_of_a_killed_run() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = full_server(&hashes);
    let leantar = renaming_leantar(&fx, false);
    let run = |options: &Options| {
        let (result, events) =
            fx.run_with(&server, options, config(), Leantar::at(leantar.clone()));
        let warned = events.iter().any(|e| {
            matches!(e, Event::Warning(text) if text.contains("1 module.")
                && text.contains("only the modules that it gets"))
        });
        (result.unwrap(), warned)
    };
    run(&options());
    let c = c_path(&fx, "Mathlib.A");
    let kill = || {
        fs::rename(&c, c.with_file_name(".tmp000003")).unwrap();
        killed_run_list(&fx, &hashes);
    };

    // The project does not need the module of the list.
    write(&fx.root.join("Proj.lean"), "import Batteries.B\n");
    kill();
    let (summary, warned) = run(&needed());
    assert!(warned);
    assert_eq!(
        (summary.modules, summary.unpacked, summary.up_to_date),
        (1, 0, 1),
        "{summary:?}"
    );
    for path in [
        trace_path(&fx, "Mathlib.A"),
        olean_path(&fx, "Mathlib.A"),
        c.clone(),
    ] {
        assert!(!path.exists(), "{}", path.display());
    }
    assert_eq!(temp_files(&fx), Vec::<PathBuf>::new());
    assert_eq!(fx.fresh(&options()), None);
    let (summary, _) = run(&options());
    assert_eq!(
        (summary.downloaded, summary.unpacked, summary.up_to_date),
        (0, 1, 2),
        "{summary:?}"
    );
    assert_eq!(fs::read_to_string(&c).unwrap(), c_file("Mathlib.A"));

    // The project needs the module of the list.
    write(&fx.root.join("Proj.lean"), "import Mathlib.A\n");
    kill();
    let (summary, warned) = run(&needed());
    assert!(warned);
    assert_eq!(
        (summary.modules, summary.downloaded, summary.unpacked),
        (2, 0, 1),
        "{summary:?}"
    );
    assert_eq!(fs::read_to_string(&c).unwrap(), c_file("Mathlib.A"));
    assert_eq!(temp_files(&fx), Vec::<PathBuf>::new());
    assert!(!run(&needed()).1);
}

/// A store for the build trees, which does not sync, as on a CI runner.
fn tree_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("zan")).unwrap().sync(false);
    (dir, store)
}

/// The one tree in the store, and its marker.
fn the_tree(store: &Store) -> (PathBuf, PathBuf) {
    let dirs = store.shared_dirs(zan_store::MATHLIB_TREES).unwrap();
    assert_eq!(dirs.len(), 1, "{dirs:?}");
    (
        dirs[0].path().to_path_buf(),
        dirs[0].marker_path().to_path_buf(),
    )
}

fn trace_path(fx: &Fixture, module: &str) -> PathBuf {
    olean_path(fx, module).with_extension("trace")
}

fn links(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).unwrap().nlink()
}

fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn notes(events: &[Event]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Note(text) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn two_projects_link_one_tree() {
    let (_store_dir, store) = tree_store();
    let one = Fixture::new();
    let two = Fixture::new();
    let hashes = one.hashes();
    assert_eq!(hashes, two.hashes());
    let server = module_server(&hashes, 0);

    let leantar = unpacking_leantar(&one);
    let (result, events) = one.run_shared(&server, &store, &leantar);
    let summary = result.unwrap();
    assert_eq!(notes(&events), Vec::<&str>::new());
    assert_eq!((summary.unpacked, summary.linked), (3, 3), "{summary:?}");
    let (tree_dir, marker) = the_tree(&store);
    assert!(marker.is_file());
    let id = tree_dir.file_name().unwrap().to_str().unwrap();
    assert_eq!(tree::record(&one.root).as_deref(), Some(id));
    for (module, package, path) in MODULES {
        let file = olean_path(&one, module);
        assert_eq!(fs::read(&file).unwrap(), olean(module));
        let in_tree = tree_dir
            .join(package)
            .join(".lake/build/lib/lean")
            .join(format!("{path}.olean"));
        assert_eq!(links(&in_tree), 2, "{module}");
        assert_eq!(mode(&in_tree), 0o444);
        // Lake writes the trace in place, so each project has its own.
        let trace = trace_path(&one, module);
        assert_eq!((links(&trace), mode(&trace)), (1, 0o644), "{module}");
    }
    // No staging directory stays.
    assert_eq!(fs::read_dir(store.tmp()).unwrap().count(), 0);

    // The second project runs no `leantar` and downloads nothing.
    let leantar = unpacking_leantar(&two);
    let requests = server.requests().len();
    let (result, _) = two.run_shared(&server, &store, &leantar);
    let summary = result.unwrap();
    assert_eq!((summary.unpacked, summary.linked), (0, 3), "{summary:?}");
    assert_eq!(two.log(), "");
    assert_eq!(server.requests().len(), requests);
    assert_eq!(links(&olean_path(&two, "Mathlib.A")), 3);
    assert_eq!(
        fs::read(olean_path(&two, "Mathlib.A")).unwrap(),
        olean("Mathlib.A")
    );
    assert_eq!(tree::record(&two.root).as_deref(), Some(id));

    // A third run finds each link in place.
    let (result, _) = one.run_shared(&server, &store, &leantar);
    let summary = result.unwrap();
    assert_eq!((summary.linked, summary.up_to_date), (0, 3), "{summary:?}");
    assert_eq!(links(&olean_path(&two, "Mathlib.A")), 3);

    // The check of the tree finds nothing wrong.
    let marker = fs::read(&marker).unwrap();
    let reports = tree::verify_tree(&tree_dir, &marker, 2).unwrap();
    assert_eq!(reports.len(), 2);
    assert!(
        reports.iter().all(|r| r.report.bad.is_empty()),
        "{reports:?}"
    );
    assert_eq!(reports.iter().map(|r| r.report.checked).sum::<usize>(), 3);
}

#[test]
fn a_project_that_unpacked_before_gets_links() {
    let (_store_dir, store) = tree_store();
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = module_server(&hashes, 0);
    let leantar = unpacking_leantar(&fx);
    let (result, _) = fx.run_with(&server, &options(), config(), Leantar::at(leantar.clone()));
    result.unwrap();
    assert_eq!(links(&olean_path(&fx, "Mathlib.A")), 1);
    let (result, _) = fx.run_shared(&server, &store, &leantar);
    let summary = result.unwrap();
    assert_eq!((summary.linked, summary.up_to_date), (3, 0), "{summary:?}");
    assert_eq!(links(&olean_path(&fx, "Mathlib.A")), 2);
    assert!(tree::record(&fx.root).is_some());
}

// zan makes the record from the unpack, from the traces that it reads when
// there is nothing to unpack, or from the linked files.
#[test]
fn each_get_writes_the_same_record_of_the_build_files() {
    let (_store_dir, store) = tree_store();
    let fx = Fixture::new();
    let server = module_server(&fx.hashes(), 0);
    let leantar = unpacking_leantar(&fx);
    let path = fx.root.join(".lake/zan/mathlib-unpacked-v1");
    let take = || {
        let text = fs::read_to_string(&path).unwrap();
        fs::remove_file(&path).unwrap();
        text
    };
    let copy = || {
        fx.run_with(&server, &options(), config(), Leantar::at(leantar.clone()))
            .0
            .unwrap()
    };
    let link = || fx.run_shared(&server, &store, &leantar).0.unwrap();
    assert_eq!(copy().unpacked, 3);
    let unpacked = take();
    assert_eq!(unpacked.lines().count(), 3, "{unpacked}");
    assert_eq!(copy().up_to_date, 3);
    assert_eq!(take(), unpacked);
    assert_eq!(link().linked, 3);
    assert_eq!(take(), unpacked);
    assert_eq!(link().up_to_date, 3);
    assert_eq!(take(), unpacked);
}

/// Write the build files of each module as the `lake exe cache get` of
/// Mathlib leaves them: the files of [`module_ltar`], with mode 644, the
/// time of the archive, and no journal or record of zan. Its `.ltar` files
/// are in the cache of Mathlib, not in the cache of zan.
fn unpack_as_lake(fx: &Fixture, hashes: &HashMap<&'static str, u64>) {
    use std::os::unix::fs::PermissionsExt;
    let archive_time = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for (module, _, _) in MODULES {
        let want = zan_hash::Hash::of_bytes(&olean(module));
        let trace = format!(
            r#"{{"depHash": "{:016x}", "outputs": {{"o": ["{want}.olean"]}}}}"#,
            hashes[module] & 0xff
        );
        for (path, bytes) in [
            (trace_path(fx, module), trace.into_bytes()),
            (olean_path(fx, module), olean(module)),
        ] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            let file = fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(archive_time).unwrap();
        }
    }
}

// An old Mathlib runs its own `get` in the hook of `lake update`, and
// `zan new` runs the get of zan after it.
#[test]
fn a_get_takes_the_files_that_the_get_of_mathlib_unpacked() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = module_server(&hashes, 0);
    unpack_as_lake(&fx, &hashes);
    settle();
    let leantar = unpacking_leantar(&fx);
    let (result, events) = fx.run_with(&server, &options(), config(), Leantar::at(leantar.clone()));
    let summary = result.unwrap();
    assert_eq!(notes(&events), Vec::<&str>::new());
    // zan downloads each file to read its header, and unpacks nothing.
    assert_eq!(
        (summary.downloaded, summary.unpacked, summary.up_to_date),
        (3, 0, 3),
        "{summary:?}"
    );
    assert_eq!(summary.missing, 0);
    assert_eq!(fx.log(), "");
    for (module, _, _) in MODULES {
        let file = olean_path(&fx, module);
        assert_eq!(fs::read(&file).unwrap(), olean(module));
        assert_eq!(mode(&file), 0o644);
    }
    // The get is complete. The `.ltar` files that it downloaded can be too
    // young to trust, so a second get after a pause writes the record.
    settle();
    let (result, _) = fx.run_with(&server, &options(), config(), Leantar::at(leantar.clone()));
    let summary = result.unwrap();
    assert_eq!(
        (summary.downloaded, summary.unpacked, summary.up_to_date),
        (0, 0, 3),
        "{summary:?}"
    );
    // The record has the path of `leantar` in its key.
    let project = Project::open(&fx.root).unwrap();
    let summary = fresh(&project, &options(), &fx.cache, &leantar).expect("nothing changed");
    assert_eq!((summary.modules, summary.up_to_date), (3, 3));

    // With a build tree, zan links the files of the tree in their place.
    let (_store_dir, store) = tree_store();
    let (result, _) = fx.run_shared(&server, &store, &leantar);
    let summary = result.unwrap();
    assert_eq!((summary.linked, summary.missing), (3, 0), "{summary:?}");
    for (module, _, _) in MODULES {
        let file = olean_path(&fx, module);
        assert_eq!(fs::read(&file).unwrap(), olean(module));
        assert_eq!(links(&file), 2, "{module}");
    }
}

// A process that is killed during the build leaves a tree with no marker.
// One that is killed during the links leaves a module with no trace.
#[test]
fn a_killed_get_is_finished_by_the_next_one() {
    let (_store_dir, store) = tree_store();
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = module_server(&hashes, 0);
    let leantar = unpacking_leantar(&fx);
    fx.run_shared(&server, &store, &leantar).0.unwrap();
    let (tree_dir, marker) = the_tree(&store);

    fs::remove_file(&marker).unwrap();
    fs::remove_file(trace_path(&fx, "Mathlib.A")).unwrap();
    let (result, _) = fx.run_shared(&server, &store, &leantar);
    let summary = result.unwrap();
    // The tree is built again from the cache, and each module is linked
    // again, because the old links are to the old tree.
    assert_eq!(
        (summary.unpacked, summary.downloaded),
        (3, 0),
        "{summary:?}"
    );
    assert_eq!(summary.linked, 3, "{summary:?}");
    assert!(marker.is_file());
    assert_eq!(the_tree(&store).0, tree_dir);
    assert_eq!(
        fs::read(olean_path(&fx, "Mathlib.A")).unwrap(),
        olean("Mathlib.A")
    );
    assert!(trace_path(&fx, "Mathlib.A").is_file());

    // A module with no trace is linked again. The others stay.
    fs::remove_file(trace_path(&fx, "Batteries.B")).unwrap();
    let (result, _) = fx.run_shared(&server, &store, &leantar);
    let summary = result.unwrap();
    assert_eq!((summary.linked, summary.up_to_date), (1, 2), "{summary:?}");
    assert!(trace_path(&fx, "Batteries.B").is_file());
}

/// The directory of the fixture of [`link_and_unshare_at_the_same_time`],
/// for its child.
const RACE_DIR: &str = "ZAN_TEST_RACE_DIR";
/// The store of the same test.
const RACE_STORE: &str = "ZAN_TEST_RACE_STORE";

// One process links the tree into a project again and again, while this
// process replaces the links by copies. Each time that this process holds
// the lock of the project, no linked file is there without the record.
#[test]
fn link_and_unshare_at_the_same_time() {
    let (_store_dir, store) = tree_store();
    let fx = Fixture::new();
    let server = module_server(&fx.hashes(), 0);
    let leantar = unpacking_leantar(&fx);
    fx.run_shared(&server, &store, &leantar).0.unwrap();

    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["race_child", "--exact", "--ignored", "--test-threads=1"])
        .env(RACE_DIR, &fx.dir)
        .env(RACE_STORE, store.root())
        .spawn()
        .unwrap();
    let mut copied = 0;
    let mut rounds = 0;
    loop {
        let done = child.try_wait().unwrap().is_some();
        copied += tree::unshare(&fx.root, |_| {}).unwrap().unwrap_or(0);
        links_have_a_record(&fx);
        rounds += 1;
        if done {
            break;
        }
    }
    assert!(child.wait().unwrap().success());
    assert!(copied >= 3, "{copied} files in {rounds} rounds");
    assert!(fx.root.join(tree::LOCK).is_file());
}

/// With the lock of the project: a build file with a second name, which
/// is in the tree, comes with the record.
fn links_have_a_record(fx: &Fixture) {
    use std::os::unix::fs::MetadataExt;
    let _lock = zan_fs::LockOptions::exclusive()
        .lock(&fx.root.join(tree::LOCK), |_| {})
        .unwrap();
    let linked: Vec<_> = MODULES
        .iter()
        .map(|(module, _, _)| olean_path(fx, module))
        .filter(|path| fs::metadata(path).is_ok_and(|meta| meta.nlink() > 1))
        .collect();
    assert!(
        linked.is_empty() || tree::record(&fx.root).is_some(),
        "linked with no record: {linked:?}"
    );
}

// The child of `link_and_unshare_at_the_same_time`: it links the tree
// into the project of its parent again and again.
#[test]
#[ignore = "a child process of link_and_unshare_at_the_same_time"]
fn race_child() {
    let (Some(dir), Some(store)) = (std::env::var_os(RACE_DIR), std::env::var_os(RACE_STORE))
    else {
        return;
    };
    let fx = Fixture::open(Path::new(&dir));
    let store = Store::open(PathBuf::from(store)).unwrap().sync(false);
    let server = module_server(&fx.hashes(), 0);
    let leantar = fx.log.with_file_name("unpacking-leantar");
    for _ in 0..30 {
        fx.run_shared(&server, &store, &leantar).0.unwrap();
    }
}

#[test]
fn a_missing_file_unpacks_into_the_project() {
    let (_store_dir, store) = tree_store();
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let mut some = hashes.clone();
    some.remove("Mathlib");
    let server = module_server(&some, 0);
    let leantar = unpacking_leantar(&fx);
    let (result, events) = fx.run_shared(&server, &store, &leantar);
    let summary = result.unwrap();
    assert_eq!((summary.missing, summary.linked), (1, 0), "{summary:?}");
    assert_eq!(summary.unpacked, 2, "{summary:?}");
    assert_eq!(summary.downloaded, 2, "{summary:?}");
    let notes = notes(&events);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].contains("No location has 1 of the files"),
        "{}",
        notes[0]
    );
    assert!(
        store
            .shared_dirs(zan_store::MATHLIB_TREES)
            .unwrap()
            .is_empty()
    );
    assert_eq!(links(&olean_path(&fx, "Mathlib.A")), 1);
    assert_eq!(tree::record(&fx.root), None);
    assert_eq!(fs::read_dir(store.tmp()).unwrap().count(), 0);
}

#[test]
fn modules_on_the_command_line_do_not_use_a_tree() {
    let (_store_dir, store) = tree_store();
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = module_server(&hashes, 0);
    let leantar = unpacking_leantar(&fx);
    let shared = Shared {
        store: &store,
        toolchain: TOOLCHAIN.trim().to_owned(),
        clone: false,
    };
    let only_a = Options {
        items: vec!["Mathlib.A".to_owned()],
        ..options()
    };
    let (result, events) = fx.run_cx(
        &server,
        &only_a,
        config(),
        Leantar::at(leantar),
        Some(shared),
    );
    let summary = result.unwrap();
    assert_eq!(summary.linked, 0, "{summary:?}");
    assert_eq!(notes(&events).len(), 1, "{events:?}");
    assert!(
        store
            .shared_dirs(zan_store::MATHLIB_TREES)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn two_gets_at_the_same_time_build_one_tree() {
    let (_store_dir, store) = tree_store();
    let one = Fixture::new();
    let two = Fixture::new();
    let hashes = one.hashes();
    let server = module_server(&hashes, 0);
    let leantar_one = unpacking_leantar(&one);
    let leantar_two = unpacking_leantar(&two);
    let (a, b) = std::thread::scope(|scope| {
        let a = scope.spawn(|| one.run_shared(&server, &store, &leantar_one));
        let b = scope.spawn(|| two.run_shared(&server, &store, &leantar_two));
        (a.join().unwrap(), b.join().unwrap())
    });
    let (a, b) = (a.0.unwrap(), b.0.unwrap());
    assert_eq!(a.unpacked + b.unpacked, 3, "{a:?} {b:?}");
    assert_eq!((a.linked, b.linked), (3, 3), "{a:?} {b:?}");
    let (tree_dir, _) = the_tree(&store);
    let in_tree = tree_dir.join(".lake/packages/mathlib/.lake/build/lib/lean/Mathlib/A.olean");
    assert_eq!(links(&in_tree), 3);
}

// Lake writes the `.hash` files in place, for example with the artifact
// cache on or with `--rehash`, so each project gets its own copies.
#[test]
fn hash_files_are_copies() {
    let (_store_dir, store) = tree_store();
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = module_server(&hashes, 0);
    let hashing = hashing_leantar(&fx);
    fx.run_shared(&server, &store, &hashing).0.unwrap();
    let hash = olean_path(&fx, "Mathlib.A").with_extension("olean.hash");
    assert_eq!((links(&hash), mode(&hash)), (1, 0o644));
    assert_eq!(
        fs::read_to_string(&hash).unwrap(),
        zan_hash::Hash::of_bytes(&olean("Mathlib.A")).to_string()
    );
    assert_eq!(links(&olean_path(&fx, "Mathlib.A")), 2);

    // The tree has a pack of its `.hash` files, and the check of the tree
    // finds nothing wrong with it.
    let (tree_dir, marker) = the_tree(&store);
    assert_eq!(mode(&tree_dir.join(tree::HASH_PACK)), 0o444);
    let reports = tree::verify_tree(&tree_dir, &fs::read(&marker).unwrap(), 2).unwrap();
    assert!(
        reports.iter().all(|r| r.report.bad.is_empty()),
        "{reports:?}"
    );

    // A `get` that was killed after the copy of a `.hash` file and before
    // the trace left a module with no trace. The next `get` copies the
    // `.hash` file again over the old one.
    fs::remove_file(trace_path(&fx, "Mathlib.A")).unwrap();
    fs::write(&hash, "01").unwrap();
    let (result, _) = fx.run_shared(&server, &store, &hashing);
    let summary = result.unwrap();
    assert_eq!((summary.linked, summary.up_to_date), (1, 2), "{summary:?}");
    assert_eq!(
        fs::read_to_string(&hash).unwrap(),
        zan_hash::Hash::of_bytes(&olean("Mathlib.A")).to_string()
    );
    // A tree from an older zan has no pack. Its links read the single
    // `.hash` files.
    fs::remove_file(tree_dir.join(tree::HASH_PACK)).unwrap();
    fs::remove_file(trace_path(&fx, "Mathlib.A")).unwrap();
    fs::write(&hash, "01").unwrap();
    let (result, _) = fx.run_shared(&server, &store, &hashing);
    let summary = result.unwrap();
    assert_eq!((summary.linked, summary.up_to_date), (1, 2), "{summary:?}");
    assert_eq!(
        fs::read_to_string(&hash).unwrap(),
        zan_hash::Hash::of_bytes(&olean("Mathlib.A")).to_string()
    );
}

// zan reads a pack only if it is whole and is the pack of its tree. With
// any other pack, a link reads the single `.hash` files, with no note and
// no warning, and the project gets the same private copy as with no pack.
#[test]
fn a_bad_pack_is_not_used() {
    let (_store_dir, store) = tree_store();
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = module_server(&hashes, 0);
    let hashing = hashing_leantar(&fx);
    fx.run_shared(&server, &store, &hashing).0.unwrap();
    let (tree_dir, _) = the_tree(&store);
    let id = tree_dir.file_name().unwrap().to_str().unwrap().to_owned();
    let hash = olean_path(&fx, "Mathlib.A").with_extension("olean.hash");
    let file = hash.strip_prefix(&fx.root).unwrap();
    let in_tree = tree_dir.join(file);
    let right = fs::read(&in_tree).unwrap();
    let real = fs::read(tree_dir.join(tree::HASH_PACK)).unwrap();
    let text = file
        .components()
        .map(|part| part.as_os_str().to_str().unwrap())
        .collect::<Vec<_>>()
        .join("/");
    let text = text.as_str();
    let packed: &[u8] = b"packed";

    // A link from the tree after a kill of `get` before the trace.
    let link = |pack: &[u8]| {
        zan_fs::clean_file(tree_dir.join(tree::HASH_PACK));
        fs::write(tree_dir.join(tree::HASH_PACK), pack).unwrap();
        fs::remove_file(trace_path(&fx, "Mathlib.A")).unwrap();
        fs::write(&hash, "01").unwrap();
        let (result, events) = fx.run_shared(&server, &store, &hashing);
        let summary = result.unwrap();
        assert_eq!((summary.linked, summary.up_to_date), (1, 2), "{summary:?}");
        assert_eq!((links(&hash), mode(&hash)), (1, 0o644));
        assert_eq!(fs::read(&in_tree).unwrap(), right);
        let said: Vec<String> = events
            .iter()
            .filter_map(|e| match e {
                Event::Note(text) | Event::Warning(text) => Some(text.clone()),
                _ => None,
            })
            .collect();
        (fs::read(&hash).unwrap(), said)
    };

    // A whole pack of the tree is used, so the cases below test the pack.
    let (bytes, said) = link(&made_pack(&id, &[(text, packed)]));
    assert_eq!(bytes, b"packed");
    let (bytes, quiet) = link(&real);
    assert_eq!(bytes, right);
    assert_eq!(said, quiet);

    let mut changed = real.clone();
    changed[real.len() / 2] ^= 1;
    let bad = [
        ("cut", real[..real.len() / 2].to_vec()),
        ("changed", changed),
        ("of another tree", made_pack("other", &[(text, packed)])),
        (
            "with a path out of the tree",
            made_pack(&id, &[("../out.olean.hash", packed), (text, packed)]),
        ),
    ];
    for (what, pack) in bad {
        let (bytes, said) = link(&pack);
        assert_eq!(bytes, right, "a pack {what}");
        assert_eq!(said, quiet, "a pack {what}");
    }
    assert!(!tree_dir.with_file_name("out.olean.hash").exists());
}

/// A whole pack of the tree `id` with `files`: the format of the pack
/// module, written again here so that the test does not trust it.
fn made_pack(id: &str, files: &[(&str, &[u8])]) -> Vec<u8> {
    fn field(out: &mut Vec<u8>, bytes: &[u8]) {
        out.extend_from_slice(&u32::try_from(bytes.len()).unwrap().to_le_bytes());
        out.extend_from_slice(bytes);
    }
    let mut out = b"zan hashes v1\n".to_vec();
    field(&mut out, id.as_bytes());
    for (path, bytes) in files {
        field(&mut out, path.as_bytes());
        field(&mut out, bytes);
    }
    let hash = blake3::hash(&out);
    out.extend_from_slice(hash.as_bytes());
    out
}

/// A `leantar` that also writes a `.hash` file next to each `.olean`,
/// with the hash from the trace, as Lake does.
fn hashing_leantar(fx: &Fixture) -> PathBuf {
    // Each run writes only the `.hash` files of its own modules, as the
    // real `leantar` does. Runs of `leantar` can overlap.
    leantar_program(
        fx,
        "hashing-leantar",
        r#"printf '%s' "$json" | sed -n 's/.*\["\([0-9a-f]*\)\.olean.*/\1/p' | tr -d '\n' > "$olean.hash""#,
    )
}

// Before an older Lake runs, the proxy gives the project its own copy of
// each linked file and removes the record. The copies keep the time of
// the tree, so the next `get` finds the modules in place.
#[test]
fn unshare_copies_each_linked_file() {
    let (_store_dir, store) = tree_store();
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = module_server(&hashes, 0);
    let leantar = unpacking_leantar(&fx);
    fx.run_shared(&server, &store, &leantar).0.unwrap();
    let (tree_dir, _) = the_tree(&store);
    let in_tree = tree_dir.join(".lake/packages/mathlib/.lake/build/lib/lean/Mathlib/A.olean");
    let before = state(&in_tree);
    assert_eq!(before.2, 2);

    assert_eq!(tree::unshare(&fx.root, |_| {}).unwrap(), Some(3));
    assert_eq!(tree::record(&fx.root), None);
    let file = olean_path(&fx, "Mathlib.A");
    assert_eq!((links(&file), mode(&file)), (1, 0o644));
    assert_eq!(fs::read(&file).unwrap(), olean("Mathlib.A"));
    assert_eq!(
        fs::metadata(&file).unwrap().modified().unwrap(),
        fs::metadata(&in_tree).unwrap().modified().unwrap()
    );
    assert_eq!(state(&in_tree), (before.0, 0o444, 1));
    assert_eq!(tree::unshare(&fx.root, |_| {}).unwrap(), None);

    let (result, _) = fx.run_shared(&server, &store, &leantar);
    let summary = result.unwrap();
    assert_eq!((summary.linked, summary.up_to_date), (0, 3), "{summary:?}");
}

/// Check that each file of the tree has one name, mode 0444 and the bytes
/// that it had, and that the check of the tree finds nothing wrong.
fn assert_tree_unchanged(store: &Store) {
    let (tree_dir, marker) = the_tree(store);
    assert!(marker.is_file());
    for (module, package, path) in MODULES {
        let in_tree = tree_dir
            .join(package)
            .join(".lake/build/lib/lean")
            .join(format!("{path}.olean"));
        assert_eq!(state(&in_tree), (olean(module), 0o444, 1), "{module}");
    }
    let reports = tree::verify_tree(&tree_dir, &fs::read(marker).unwrap(), 2).unwrap();
    assert!(
        reports.iter().all(|r| r.report.bad.is_empty()),
        "{reports:?}"
    );
}

// `--link-mode copy` copies the links of a project before the get. The
// get with no tree then finds each module in place. It downloads nothing
// and runs no `leantar`, and the get after it finds the record.
#[test]
fn a_get_after_the_copy_finds_the_modules_in_place() {
    let (_store_dir, store) = tree_store();
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = module_server(&hashes, 0);
    let leantar = unpacking_leantar(&fx);
    fx.run_shared(&server, &store, &leantar).0.unwrap();
    // The record of a get holds the path of its `leantar`.
    let fresh_now = || {
        let project = Project::open(&fx.root).unwrap();
        fresh(&project, &options(), &fx.cache, &leantar)
    };
    assert!(fresh_now().is_some());

    assert_eq!(tree::unshare(&fx.root, |_| {}).unwrap(), Some(3));
    assert_eq!(tree::record(&fx.root), None);
    for (module, _, _) in MODULES {
        let file = olean_path(&fx, module);
        assert_eq!(state(&file), (olean(module), 0o644, 1), "{module}");
    }
    assert_tree_unchanged(&store);

    let requests = server.requests().len();
    let log = fx.log();
    let (result, _) = fx.run_with(&server, &options(), config(), Leantar::at(leantar.clone()));
    let summary = result.unwrap();
    assert_eq!(
        (summary.unpacked, summary.up_to_date),
        (0, 3),
        "{summary:?}"
    );
    assert_eq!(server.requests().len(), requests);
    assert_eq!(fx.log(), log);
    let fresh = fresh_now().unwrap();
    assert_eq!(fresh.up_to_date, 3, "{fresh:?}");
    assert_eq!(tree::record(&fx.root), None);
}

// After an update to another Mathlib, the project still links the old
// tree. The copy takes the old files, and the get replaces the modules
// that changed. The old tree stays as it was.
#[test]
fn a_copy_after_an_update_leaves_the_old_tree_alone() {
    let (_store_dir, store) = tree_store();
    let fx = Fixture::new();
    let old = fx.hashes();
    let server = module_server(&old, 0);
    let leantar = unpacking_leantar(&fx);
    fx.run_shared(&server, &store, &leantar).0.unwrap();

    write(
        &fx.mathlib().join("Mathlib/A.lean"),
        "module\n\npublic import Batteries.B\nimport Lean.Elab\n\ndef a := 3\n",
    );
    let new = fx.hashes();
    assert_ne!(new["Mathlib.A"], old["Mathlib.A"]);
    assert_eq!(new["Batteries.B"], old["Batteries.B"]);
    let server = module_server(&new, 0);

    assert_eq!(tree::unshare(&fx.root, |_| {}).unwrap(), Some(3));
    assert_eq!(tree::record(&fx.root), None);
    assert_tree_unchanged(&store);

    let (result, _) = fx.run_with(&server, &options(), config(), Leantar::at(leantar.clone()));
    let summary = result.unwrap();
    assert_eq!(
        (summary.unpacked, summary.up_to_date),
        (2, 1),
        "{summary:?}"
    );
    for (module, _, _) in MODULES {
        assert_eq!(links(&olean_path(&fx, module)), 1, "{module}");
    }
    let trace = fs::read_to_string(trace_path(&fx, "Mathlib.A")).unwrap();
    assert!(
        trace.contains(&format!("{:016x}", new["Mathlib.A"] & 0xff)),
        "{trace}"
    );
    assert_tree_unchanged(&store);
}

// A tool that writes into a file of the project as root writes into the
// tree. The check of the tree finds it.
#[test]
fn the_check_of_a_tree_finds_a_changed_file() {
    let (_store_dir, store) = tree_store();
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = module_server(&hashes, 0);
    let leantar = unpacking_leantar(&fx);
    fx.run_shared(&server, &store, &leantar).0.unwrap();
    let olean = olean_path(&fx, "Mathlib.A");
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&olean, fs::Permissions::from_mode(0o644)).unwrap();
    }
    let mut bytes = fs::read(&olean).unwrap();
    bytes[0] ^= 1;
    fs::OpenOptions::new()
        .write(true)
        .open(&olean)
        .and_then(|mut file| std::io::Write::write_all(&mut file, &bytes))
        .unwrap();
    let (tree_dir, marker) = the_tree(&store);
    let reports = tree::verify_tree(&tree_dir, &fs::read(marker).unwrap(), 2).unwrap();
    let bad: Vec<_> = reports.iter().flat_map(|r| &r.report.bad).collect();
    assert_eq!(bad.len(), 1, "{reports:?}");
    assert_eq!(bad[0].module, "Mathlib.A");
    assert!(tree::describe(&reports).contains("Mathlib/A.olean"));
}

/// The bytes, the mode and the number of names of a file.
fn state(path: &Path) -> (Vec<u8>, u32, u64) {
    (fs::read(path).unwrap(), mode(path), links(path))
}

// `get!` unpacks into the project over the links. The new files replace
// the links, so the tree keeps its bytes and its mode, and the project no
// longer names the tree.
#[test]
fn a_forced_get_leaves_the_tree_alone() {
    let (_store_dir, store) = tree_store();
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = module_server(&hashes, 0);
    let leantar = unpacking_leantar(&fx);
    fx.run_shared(&server, &store, &leantar).0.unwrap();
    let (tree_dir, _) = the_tree(&store);
    let in_tree = tree_dir.join(".lake/packages/mathlib/.lake/build/lib/lean/Mathlib/A.olean");
    let before = state(&in_tree);
    assert_eq!((before.1, before.2), (0o444, 2));

    let shared = Shared {
        store: &store,
        toolchain: TOOLCHAIN.trim().to_owned(),
        clone: false,
    };
    let forced = Options {
        force_unpack: true,
        ..options()
    };
    let (result, events) = fx.run_cx(
        &server,
        &forced,
        config(),
        Leantar::at(leantar),
        Some(shared),
    );
    let summary = result.unwrap();
    assert_eq!((summary.unpacked, summary.linked), (3, 0), "{summary:?}");
    assert!(
        notes(&events).iter().any(|n| n.contains("`get!`")),
        "{events:?}"
    );
    let after = state(&in_tree);
    assert_eq!(after.0, before.0);
    assert_eq!(after.1, 0o444);
    // The project has its own file now, so only the tree has this one.
    assert_eq!(after.2, 1);
    assert_eq!(links(&olean_path(&fx, "Mathlib.A")), 1);
    assert_eq!(tree::record(&fx.root), None);
}

// The store lost the tree and the `.ltar` files, but the project still has
// its build files. zan downloads nothing to build the tree again.
#[test]
fn build_files_in_place_need_no_new_tree() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let (_tmp, store) = tree_store();
    let server = module_server(&hashes, 0);
    let leantar = unpacking_leantar(&fx);
    let run = || fx.run_shared(&server, &store, &leantar).0.unwrap();
    assert_eq!(run().linked, 3);
    let (tree, marker) = the_tree(&store);
    set_writable(&tree, true);
    fs::remove_dir_all(&tree).unwrap();
    fs::remove_file(&marker).unwrap();
    empty_cache(&fx);

    let summary = run();
    assert_eq!(
        (summary.downloaded, summary.linked, summary.up_to_date),
        (0, 0, 3),
        "{summary:?}"
    );
    assert_eq!(server.requests().len(), 3);
}

// A module with a missing file is linked again, also when its trace is
// in place.
#[test]
fn a_missing_ilean_file_is_linked_again() {
    let (_store_dir, store) = tree_store();
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = module_server(&hashes, 0);
    // This `leantar` also writes an `.ilean` file next to each `.olean`.
    let leantar = unpacking_leantar(&fx);
    let with_ilean = fx.log.with_file_name("ilean-leantar");
    write_program(
        &with_ilean,
        &format!(
            r#"#!/bin/sh
'{}' "$@" || exit 1
find . -name '*.olean' -exec sh -c 'cp "$1" "${{1%.olean}}.ilean"' sh {{}} \;
"#,
            leantar.display()
        ),
    );
    fx.run_shared(&server, &store, &with_ilean).0.unwrap();
    let ilean = olean_path(&fx, "Mathlib.A").with_extension("ilean");
    assert_eq!(links(&ilean), 2);
    fs::remove_file(&ilean).unwrap();
    let (result, _) = fx.run_shared(&server, &store, &with_ilean);
    let summary = result.unwrap();
    assert_eq!((summary.linked, summary.up_to_date), (1, 2), "{summary:?}");
    assert_eq!(links(&ilean), 2);
}

// A store that zan cannot write is not an error. zan unpacks into the
// project.
#[test]
fn a_read_only_store_unpacks_into_the_project() {
    use std::os::unix::fs::PermissionsExt;
    let (_store_dir, store) = tree_store();
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = module_server(&hashes, 0);
    let leantar = unpacking_leantar(&fx);
    // The probe file is there, so the probe works, but zan cannot make the
    // lock of the tree.
    let bucket = store.root().join(zan_store::MATHLIB_TREES);
    fs::create_dir_all(&bucket).unwrap();
    fs::write(bucket.join("link-probe"), "").unwrap();
    fs::set_permissions(&bucket, fs::Permissions::from_mode(0o555)).unwrap();
    if fs::write(bucket.join("root-can-write"), "").is_ok() {
        // Root can write into the directory, so this test has no meaning.
        return;
    }
    let (result, events) = fx.run_shared(&server, &store, &leantar);
    fs::set_permissions(&bucket, fs::Permissions::from_mode(0o755)).unwrap();
    let summary = result.unwrap();
    assert_eq!((summary.unpacked, summary.linked), (3, 0), "{summary:?}");
    let notes = notes(&events);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].starts_with("The store failed"), "{}", notes[0]);
    assert_eq!(links(&olean_path(&fx, "Mathlib.A")), 1);
    assert_eq!(tree::record(&fx.root), None);
}

/// Put the file of each module of [`Fixture`] into the cache and run
/// [`trial`] on them. `change` gets the bytes of the file of `Mathlib.A`.
/// Gives the number of good files. The directory of the trial must be empty
/// after it.
fn run_trial(fx: &Fixture, leantar: &Path, change: impl Fn(&mut Vec<u8>)) -> Result<usize, Error> {
    fs::create_dir_all(&fx.cache).unwrap();
    for (module, hash) in fx.hashes() {
        let mut bytes = module_ltar(module, hash, &olean(module));
        // The fake `leantar` does not know the base directory, so the file
        // names it. The first 12 bytes are the header.
        let text = String::from_utf8(bytes.split_off(12)).unwrap();
        let text = text.replace(".lake/packages/mathlib/", "mathlib/");
        bytes.extend_from_slice(text.as_bytes());
        if module == "Mathlib.A" {
            change(&mut bytes);
        }
        fs::write(fx.cache.join(ltar_name(hash)), bytes).unwrap();
    }
    let project = Project::open(&fx.root).unwrap();
    let wanted = roots::resolve(&project, &[]).unwrap();
    let modules = hash::hash_modules(&project, &wanted, 2).unwrap().modules;
    assert_eq!(modules.len(), 3);
    let dir = fx.dir.join("trial");
    fs::create_dir_all(&dir).unwrap();
    let good = AtomicUsize::new(0);
    let result = trial(&project, &modules, &fx.cache, leantar, &dir, &|n| {
        good.fetch_add(n, Ordering::SeqCst);
    });
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    result.map(|()| good.into_inner())
}

/// The reason of the error for the file of `Mathlib.A`.
fn bad_archive(result: Result<usize, Error>) -> String {
    match result {
        Err(Error::BadArchive { module, why, .. }) if module == "Mathlib.A" => why,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_trial_reads_each_file_to_its_end() {
    let fx = Fixture::new();
    let leantar = unpacking_leantar(&fx);
    assert_eq!(run_trial(&fx, &leantar, |_| ()).unwrap(), 3);
    // It leaves the project as it was.
    for (module, _, _) in MODULES {
        assert!(!olean_path(&fx, module).exists(), "{module}");
    }

    // One changed byte at the end, in the `.olean` file.
    let why = bad_archive(run_trial(&fx, &leantar, |bytes| {
        *bytes.last_mut().unwrap() ^= 1;
    }));
    assert!(why.contains("A.olean"), "{why}");

    // The header has the hash of another trace.
    let why = bad_archive(run_trial(&fx, &leantar, |bytes| bytes[5] ^= 1));
    assert!(why.starts_with("its header has the hash"), "{why}");

    // The build files of another module.
    let why = bad_archive(run_trial(&fx, &leantar, |bytes| {
        let text = String::from_utf8(bytes.split_off(12)).unwrap();
        bytes.extend_from_slice(text.replace("Mathlib/A.", "Mathlib/X.").as_bytes());
    }));
    assert_eq!(why, "it has no trace of the module");
}

#[test]
fn a_trial_names_the_file_that_leantar_cannot_unpack() {
    let fx = Fixture::new();
    let picky = fx.log.with_file_name("picky");
    write_program(
        &picky,
        &format!(
            "#!/bin/sh\nlist=$(cat)\nfor f in $(printf '%s' \"$list\" | grep -o '[^\"]*\\.ltar'); do\n  if grep -q DAMAGED \"$f\"; then echo bad >&2; exit 1; fi\ndone\nprintf '%s' \"$list\" | exec '{}' \"$@\"\n",
            unpacking_leantar(&fx).display()
        ),
    );
    let why = bad_archive(run_trial(&fx, &picky, |bytes| {
        bytes.extend_from_slice(b"DAMAGED");
    }));
    assert_eq!(why, "`leantar` cannot unpack it");

    // A `leantar` that never works says nothing about the files.
    let broken = fx.log.with_file_name("broken");
    write_program(&broken, "#!/bin/sh\ncat > /dev/null\nexit 1\n");
    let result = run_trial(&fx, &broken, |_| ());
    assert!(matches!(result, Err(Error::Leantar { .. })), "{result:?}");
}

/// The path of the record of the build files.
const UNPACKED: &str = ".lake/zan/mathlib-unpacked-v1";

/// The directory `dir` is on a file system that can clone. Without
/// clones, a `get` in clone mode unpacks into each project.
fn can_clone(dir: &Path) -> bool {
    let probe = tempfile::tempdir_in(dir).unwrap();
    let a = probe.path().join("a");
    fs::write(&a, b"probe").unwrap();
    let ok = zan_fs::LinkMode::Clone
        .link(&a, &probe.path().join("b"))
        .is_ok();
    // CI sets this on an XFS disk, so that a test does not pass because
    // it skipped the clones.
    assert!(
        ok || std::env::var_os("ZAN_TEST_MUST_CLONE").is_none(),
        "ZAN_TEST_MUST_CLONE is set, but {} cannot clone",
        dir.display()
    );
    ok
}

/// The one clone tree in the store.
fn the_clone_tree(store: &Store) -> PathBuf {
    let dirs = store.shared_dirs(zan_store::MATHLIB_CLONE_TREES).unwrap();
    assert_eq!(dirs.len(), 1, "{dirs:?}");
    assert!(dirs[0].is_complete());
    dirs[0].path().to_path_buf()
}

/// The record of the build files in the project.
fn unpacked_record(fx: &Fixture) -> String {
    let text = fs::read_to_string(fx.root.join(UNPACKED)).unwrap();
    assert_eq!(text.lines().count(), 3, "{text}");
    text
}

/// Each project has its own files, with the bytes of a plain unpack, and
/// no record of a tree.
fn has_own_files(fx: &Fixture) {
    for (module, _, _) in MODULES {
        let file = olean_path(fx, module);
        assert_eq!(fs::read(&file).unwrap(), olean(module), "{module}");
        assert_eq!(links(&file), 1, "{module}");
        let hash = file.with_extension("olean.hash");
        assert_eq!(
            fs::read_to_string(&hash).unwrap(),
            zan_hash::Hash::of_bytes(&olean(module)).to_string(),
            "{module}"
        );
    }
    assert_eq!(tree::record(&fx.root), None);
}

// The first project unpacks. The second makes the clone tree from the
// files of the first and clones it, and the third clones the tree. Both
// run no `leantar`. Without clones, each project unpacks.
#[test]
fn three_projects_clone_one_tree() {
    let (_store_dir, store) = tree_store();
    let projects = [Fixture::new(), Fixture::new(), Fixture::new()];
    let hashes = projects[0].hashes();
    let server = module_server(&hashes, 0);
    let mut counts = Vec::new();
    for fx in &projects {
        let leantar = hashing_leantar(fx);
        let summary = fx.run_clone(&server, &store, &leantar).0.unwrap();
        counts.push((summary.unpacked, summary.linked));
        has_own_files(fx);
        assert_eq!(unpacked_record(fx), unpacked_record(&projects[0]));
    }
    if can_clone(store.root()) {
        assert_eq!(counts, [(3, 0), (0, 3), (0, 3)]);
        assert_eq!(projects[1].log(), "");
        assert_eq!(projects[2].log(), "");
        let tree = the_clone_tree(&store);
        let in_tree = tree.join(".lake/packages/mathlib/.lake/build/lib/lean/Mathlib/A.olean");
        assert_eq!(fs::read(in_tree).unwrap(), olean("Mathlib.A"));
    } else {
        assert_eq!(counts, [(3, 0), (3, 0), (3, 0)]);
    }
}

// The tree takes a `.hash` file of the first project only if it has the
// exact text that an unpack writes. Lake reads a `.hash` file with a new
// line at its end as no hash, so zan unpacks that module into the tree.
#[test]
fn a_hash_file_that_differs_is_not_cloned() {
    let (_store_dir, store) = tree_store();
    let one = Fixture::new();
    let two = Fixture::new();
    let hashes = one.hashes();
    let server = module_server(&hashes, 0);
    one.run_clone(&server, &store, &hashing_leantar(&one))
        .0
        .unwrap();
    let hash = olean_path(&one, "Mathlib.A").with_extension("olean.hash");
    let good = fs::read_to_string(&hash).unwrap();
    fs::write(&hash, format!("{good}\n")).unwrap();

    let summary = two
        .run_clone(&server, &store, &hashing_leantar(&two))
        .0
        .unwrap();
    has_own_files(&two);
    if can_clone(store.root()) {
        assert_eq!((summary.unpacked, summary.linked), (1, 3), "{summary:?}");
        let tree = the_clone_tree(&store);
        let in_tree = tree.join(".lake/packages/mathlib/.lake/build/lib/lean/Mathlib/A.olean.hash");
        assert_eq!(fs::read_to_string(in_tree).unwrap(), good);
    }
    // zan does not change the first project.
    assert_eq!(fs::read_to_string(&hash).unwrap(), format!("{good}\n"));
}

// A file of the tree that does not have the size of the list of the tree
// makes zan remove the tree and make it again.
#[test]
fn a_damaged_clone_tree_is_made_again() {
    let (_store_dir, store) = tree_store();
    let projects = [Fixture::new(), Fixture::new(), Fixture::new()];
    let hashes = projects[0].hashes();
    let server = module_server(&hashes, 0);
    for fx in &projects[..2] {
        fx.run_clone(&server, &store, &hashing_leantar(fx))
            .0
            .unwrap();
    }
    if !can_clone(store.root()) {
        return;
    }
    let tree = the_clone_tree(&store);
    let in_tree = tree.join(".lake/packages/mathlib/.lake/build/lib/lean/Mathlib/A.olean");
    fs::write(&in_tree, b"a longer and damaged olean").unwrap();

    let last = &projects[2];
    let (result, events) = last.run_clone(&server, &store, &hashing_leantar(last));
    let summary = result.unwrap();
    assert_eq!((summary.unpacked, summary.linked), (0, 3), "{summary:?}");
    assert!(
        notes(&events)
            .iter()
            .any(|note| note.contains("does not have the files of its list")),
        "{events:?}"
    );
    has_own_files(last);
    let tree = the_clone_tree(&store);
    let in_tree = tree.join(".lake/packages/mathlib/.lake/build/lib/lean/Mathlib/A.olean");
    assert_eq!(fs::read(in_tree).unwrap(), olean("Mathlib.A"));
}

// The list of the tree has the change time of each file, so a change that
// keeps the size and the time of a file shows too.
#[test]
fn a_clone_tree_with_a_change_of_the_same_size_is_made_again() {
    let (_store_dir, store) = tree_store();
    let projects = [Fixture::new(), Fixture::new(), Fixture::new()];
    let server = module_server(&projects[0].hashes(), 0);
    for fx in &projects[..2] {
        fx.run_clone(&server, &store, &hashing_leantar(fx))
            .0
            .unwrap();
    }
    if !can_clone(store.root()) {
        return;
    }
    let rel = ".lake/packages/mathlib/.lake/build/lib/lean/Mathlib/A.olean";
    let in_tree = the_clone_tree(&store).join(rel);
    let time = fs::metadata(&in_tree).unwrap().modified().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    fs::write(&in_tree, vec![b'x'; olean("Mathlib.A").len()]).unwrap();
    let file = fs::File::options().write(true).open(&in_tree).unwrap();
    file.set_modified(time).unwrap();
    drop(file);

    let last = &projects[2];
    let leantar = hashing_leantar(last);
    let summary = last.run_clone(&server, &store, &leantar).0.unwrap();
    assert_eq!((summary.unpacked, summary.linked), (0, 3), "{summary:?}");
    has_own_files(last);
    let in_tree = the_clone_tree(&store).join(rel);
    assert_eq!(fs::read(in_tree).unwrap(), olean("Mathlib.A"));
}

// The `.ltar` files are gone, for example after `zan gc`. The record of the
// first project proves its files, and the record of the tree goes to each
// project that clones it, so nobody downloads.
#[test]
fn a_clone_needs_no_ltar_files() {
    let (_store_dir, store) = tree_store();
    let projects = [Fixture::new(), Fixture::new(), Fixture::new()];
    let server = module_server(&projects[0].hashes(), 0);
    let run = |fx: &Fixture| {
        fx.run_clone(&server, &store, &hashing_leantar(fx))
            .0
            .unwrap()
    };
    assert_eq!(run(&projects[0]).unpacked, 3);
    if !can_clone(store.root()) {
        return;
    }
    let requests = server.requests().len();
    for fx in &projects[1..] {
        let _ = fs::remove_dir_all(clone_cache(&store));
        let summary = run(fx);
        assert_eq!((summary.downloaded, summary.linked), (0, 3), "{summary:?}");
        has_own_files(fx);
        assert_eq!(unpacked_record(fx), unpacked_record(&projects[0]));
        // The next `get` finds each file in place.
        let summary = run(fx);
        assert_eq!((summary.linked, summary.up_to_date), (0, 3), "{summary:?}");
    }
    assert_eq!(server.requests().len(), requests);
}

// With no `.ltar` file and no line in the record, nothing says that a build
// file of the first project is right. zan downloads the `.ltar` file.
#[test]
fn a_clone_tree_downloads_the_files_that_nothing_proves() {
    for (lines, downloaded, unpacked, linked) in [(2, 1, 1, 3), (0, 3, 3, 0)] {
        let (_store_dir, store) = tree_store();
        let (one, two) = (Fixture::new(), Fixture::new());
        let server = module_server(&one.hashes(), 0);
        one.run_clone(&server, &store, &hashing_leantar(&one))
            .0
            .unwrap();
        if !can_clone(store.root()) {
            return;
        }
        let record = unpacked_record(&one);
        let some: Vec<&str> = record.split_inclusive('\n').take(lines).collect();
        fs::write(one.root.join(UNPACKED), some.concat()).unwrap();
        fs::remove_dir_all(clone_cache(&store)).unwrap();

        let (result, events) = two.run_clone(&server, &store, &hashing_leantar(&two));
        let summary = result.unwrap();
        assert_eq!(
            (summary.downloaded, summary.unpacked, summary.linked),
            (downloaded, unpacked, linked),
            "{lines}: {summary:?} {events:?}"
        );
        has_own_files(&two);
        assert_eq!(unpacked_record(&two), record);
    }
}

// The first project built a module again with other content, and its trace
// is right for it. The record says that these are not the files of the
// `.ltar` file.
#[test]
fn a_module_that_the_first_project_built_is_not_cloned() {
    let (_store_dir, store) = tree_store();
    let (one, two) = (Fixture::new(), Fixture::new());
    let server = module_server(&one.hashes(), 0);
    one.run_clone(&server, &store, &hashing_leantar(&one))
        .0
        .unwrap();
    let file = olean_path(&one, "Mathlib.A");
    let (old, new) = (olean("Mathlib.A"), b"built here".to_vec());
    let (old_hash, new_hash) = (
        zan_hash::Hash::of_bytes(&old).to_string(),
        zan_hash::Hash::of_bytes(&new).to_string(),
    );
    let trace = trace_path(&one, "Mathlib.A");
    let text = fs::read_to_string(&trace).unwrap();
    assert!(text.contains(&old_hash), "{text}");
    fs::write(&trace, text.replace(&old_hash, &new_hash)).unwrap();
    fs::write(&file, new).unwrap();
    fs::write(file.with_extension("olean.hash"), new_hash).unwrap();

    let summary = two
        .run_clone(&server, &store, &hashing_leantar(&two))
        .0
        .unwrap();
    has_own_files(&two);
    if can_clone(store.root()) {
        assert_eq!((summary.unpacked, summary.linked), (1, 3), "{summary:?}");
    }
}

// A file of the project changed and kept its size, and the `.ltar` files
// are gone. The clone replaces the files of this module only.
#[test]
fn a_changed_build_file_is_cloned_again() {
    let (_store_dir, store) = tree_store();
    let (one, two) = (Fixture::new(), Fixture::new());
    let server = module_server(&one.hashes(), 0);
    for fx in [&one, &two] {
        fx.run_clone(&server, &store, &hashing_leantar(fx))
            .0
            .unwrap();
    }
    if !can_clone(store.root()) {
        return;
    }
    let file = olean_path(&two, "Mathlib.A");
    fs::write(&file, vec![b'x'; olean("Mathlib.A").len()]).unwrap();
    fs::remove_dir_all(clone_cache(&store)).unwrap();
    let summary = two
        .run_clone(&server, &store, &hashing_leantar(&two))
        .0
        .unwrap();
    assert_eq!(
        (summary.downloaded, summary.linked, summary.up_to_date),
        (0, 1, 2),
        "{summary:?}"
    );
    has_own_files(&two);
}

// A project that has its build files needs no tree, so zan makes none.
#[test]
fn a_project_with_its_files_in_place_makes_no_clone_tree() {
    let (_store_dir, store) = tree_store();
    let (one, two) = (Fixture::new(), Fixture::new());
    let server = module_server(&one.hashes(), 0);
    for fx in [&one, &two] {
        fx.run_with(
            &server,
            &options(),
            config(),
            Leantar::at(hashing_leantar(fx)),
        )
        .0
        .unwrap();
    }
    for fx in [&one, &two] {
        let summary = fx
            .run_clone(&server, &store, &hashing_leantar(fx))
            .0
            .unwrap();
        // The shared cache has no `.ltar` files, and the record of each
        // project proves its files.
        assert_eq!(
            (summary.downloaded, summary.linked, summary.up_to_date),
            (0, 0, 3),
            "{summary:?}"
        );
    }
    let dirs = store.shared_dirs(zan_store::MATHLIB_CLONE_TREES).unwrap();
    assert_eq!(dirs.len(), 0, "{dirs:?}");
}

// A project with links to a tree changes to clones. It then uses no tree
// of links, so its record of that tree goes.
#[test]
fn clones_replace_the_links_of_another_mathlib() {
    let (_store_dir, store) = tree_store();
    let (one, two) = (Fixture::new(), Fixture::new());
    let old = module_server(&two.hashes(), 0);
    two.run_shared(&old, &store, &hashing_leantar(&two))
        .0
        .unwrap();
    assert!(tree::record(&two.root).is_some());
    for fx in [&one, &two] {
        // Each other module imports this one, so each module changes.
        let source = fx.root.join(".lake/packages/batteries/Batteries/B.lean");
        let text = fs::read_to_string(&source).unwrap();
        write(&source, &format!("{text}def c := 3\n"));
    }
    let server = module_server(&one.hashes(), 0);
    for fx in [&one, &two] {
        fx.run_clone(&server, &store, &hashing_leantar(fx))
            .0
            .unwrap();
        has_own_files(fx);
    }
}

// Two projects that clone at the same time both get their files, and
// the store has one tree.
#[test]
fn two_gets_at_the_same_time_clone_one_tree() {
    let (_store_dir, store) = tree_store();
    let projects = [Fixture::new(), Fixture::new(), Fixture::new()];
    let hashes = projects[0].hashes();
    let server = module_server(&hashes, 0);
    projects[0]
        .run_clone(&server, &store, &hashing_leantar(&projects[0]))
        .0
        .unwrap();
    let (two, three) = (&projects[1], &projects[2]);
    let (leantar_two, leantar_three) = (hashing_leantar(two), hashing_leantar(three));
    let (a, b) = std::thread::scope(|scope| {
        let a = scope.spawn(|| two.run_clone(&server, &store, &leantar_two));
        let b = scope.spawn(|| three.run_clone(&server, &store, &leantar_three));
        (a.join().unwrap(), b.join().unwrap())
    });
    let (a, b) = (a.0.unwrap(), b.0.unwrap());
    has_own_files(two);
    has_own_files(three);
    if can_clone(store.root()) {
        assert_eq!((a.unpacked, b.unpacked), (0, 0), "{a:?} {b:?}");
        assert_eq!((a.linked, b.linked), (3, 3), "{a:?} {b:?}");
        the_clone_tree(&store);
    }
}
