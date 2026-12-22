//! `get` against a local HTTP server, a project on disk and a fake
//! `leantar` that writes down what it gets.

#![cfg(unix)]

mod common;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::server::{Reply, Server};
use zan_cache_mathlib::hash::{content_hash, file_hash, ltar_name, path_hash, root_hash};
use zan_cache_mathlib::location::{CANONICAL_REPO, Settings};
use zan_cache_mathlib::{Context, Error, Event, Options, Project, Summary, archives, fresh, get};
use zan_errors::Code;
use zan_http::{Client, Config};
use zan_imports::Name;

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
    _dir: tempfile::TempDir,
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
        let cache = dir.path().join("cache");
        Fixture {
            root,
            cache,
            leantar,
            log,
            _dir: dir,
        }
    }

    fn mathlib(&self) -> PathBuf {
        self.root.join(".lake/packages/mathlib")
    }

    /// The hashes that `lake exe cache` gives, from the formula.
    fn hashes(&self) -> HashMap<&'static str, u64> {
        let root = root_hash(&self.mathlib()).unwrap();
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
        let base = server.url("");
        let (settings, _) =
            Settings::from_lookup(|name| (name == "MATHLIB_CACHE_BASE_URL").then(|| base.clone()))
                .unwrap();
        let client = Client::new(config).unwrap();
        let cx = Context {
            client: &client,
            cache_dir: self.cache.clone(),
            staging: None,
            leantar: self.leantar.clone(),
            settings,
        };
        let project = Project::open(&self.root).unwrap();
        let events = Mutex::new(Vec::new());
        let result = get(&project, options, &cx, &|event| {
            events.lock().unwrap().push(event);
        });
        (result, events.into_inner().unwrap())
    }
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
fn a_file_that_no_location_has_is_missing() {
    let fx = Fixture::new();
    let hashes = fx.hashes();
    let server = server(&[hashes["Mathlib"], hashes["Batteries.B"]]);
    let (result, _) = fx.run(&server, &options(), config());
    let summary = result.unwrap();
    assert_eq!((summary.downloaded, summary.missing), (2, 1));
    assert_eq!(summary.unpacked, 2);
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
