//! Kill `get` while the real `leantar` unpacks, and check that the next
//! run makes the same files as a plain unpack.
//!
//! The test needs `leantar` 0.1.21 or newer. Set `ZAN_TEST_LEANTAR` to its
//! path. Without it, the test does nothing. `ZAN_TEST_KILL_SEED` sets the
//! seed of the kill points, `ZAN_TEST_KILL_ROUNDS` the number of rounds and
//! `ZAN_TEST_KILL_MODULES` the number of modules. The test of the clones
//! also needs `ZAN_TEST_KILL_CLONE_DIR`, a directory on a file system that
//! can clone, for example XFS or btrfs.

#![cfg(unix)]

mod common;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::server::{Reply, Server, noise};
use zan_cache_mathlib::hash::{
    content_hash, file_hash, ltar_name, module_path, path_hash, root_hash,
};
use zan_cache_mathlib::location::{CANONICAL_REPO, Settings};
use zan_cache_mathlib::{Context, Event, Leantar, Options, Project, Shared, get};
use zan_hash::Hash;
use zan_http::{Client, Config};
use zan_imports::Name;
use zan_store::Store;

const LEANTAR: &str = "ZAN_TEST_LEANTAR";
const SEED: &str = "ZAN_TEST_KILL_SEED";
const ROUNDS: &str = "ZAN_TEST_KILL_ROUNDS";
const MODULES: &str = "ZAN_TEST_KILL_MODULES";
/// The directory of the test, for the child.
const CHILD_DIR: &str = "ZAN_TEST_KILL_DIR";
/// The URL of the server of the parent, for the child.
const CHILD_URL: &str = "ZAN_TEST_KILL_URL";
/// Set when the child links the files from a tree in the store. With the
/// value `clone`, the child clones them.
const CHILD_SHARED: &str = "ZAN_TEST_KILL_SHARED";
/// The project of the child, if it is not [`Paths::root`].
const CHILD_PROJECT: &str = "ZAN_TEST_KILL_PROJECT";
/// A directory on a file system that can clone, for the test of the
/// clones.
const CLONE_DIR: &str = "ZAN_TEST_KILL_CLONE_DIR";
/// The program that the child runs in front of `leantar`, as zan runs the
/// `leantar` of tamnd/leantar. The child then writes its warnings and
/// details to the file `events` of its directory.
const CHILD_FORK: &str = "ZAN_TEST_KILL_FORK";

const TOOLCHAIN: &str = "leanprover/lean4:v4.36.0\n";
const MANIFEST: &str = r#"{"version": "1.1.0", "packagesDir": ".lake/packages", "packages": [{"url": "https://github.com/x/mathlib", "type": "git", "subDir": null, "scope": "x", "rev": "1111111111111111111111111111111111111111", "name": "mathlib", "manifestFile": "lake-manifest.json", "inputRev": "main", "inherited": false, "configFile": "lakefile.lean"}], "name": "proj", "lakeDir": ".lake"}"#;
const MATHLIB_MANIFEST: &str = r#"{"version": "1.1.0", "packagesDir": ".lake/packages", "packages": [], "name": "mathlib", "lakeDir": ".lake"}"#;

fn write(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

/// A small random number source, so that a seed gives the same rounds.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A number in `0..n`.
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    /// A fraction in `lo..hi`.
    #[allow(clippy::cast_precision_loss, reason = "a fraction of a time")]
    fn fraction(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * (self.below(1 << 20) as f64 / f64::from(1 << 20))
    }
}

/// The names of the modules: `Mathlib.D03.M0042`, in folders of 100.
fn names(count: usize) -> Vec<String> {
    (0..count)
        .map(|i| format!("Mathlib.D{:02}.M{i:04}", i / 100))
        .collect()
}

/// The paths of the test.
struct Paths {
    dir: PathBuf,
}

impl Paths {
    fn root(&self) -> PathBuf {
        self.dir.join("proj")
    }

    fn mathlib(&self) -> PathBuf {
        self.root().join(".lake/packages/mathlib")
    }

    fn build(&self) -> PathBuf {
        self.mathlib().join(".lake/build")
    }

    fn cache(&self) -> PathBuf {
        self.dir.join("cache")
    }

    /// Each `.ltar` file of both versions, for the server.
    fn ltars(&self) -> PathBuf {
        self.dir.join("ltars")
    }

    fn store(&self) -> PathBuf {
        self.dir.join("store")
    }

    /// The build directory of Mathlib in `project`.
    fn build_of(project: &Path) -> PathBuf {
        project.join(".lake/packages/mathlib/.lake/build")
    }

    /// Write the project and Mathlib, with no sources of the modules.
    fn write_project(&self, modules: &[String]) {
        let root = self.root();
        write(&root.join("lakefile.lean"), b"require mathlib\n");
        write(&root.join("lean-toolchain"), TOOLCHAIN.as_bytes());
        write(&root.join("lake-manifest.json"), MANIFEST.as_bytes());
        let mathlib = self.mathlib();
        write(&mathlib.join("lakefile.lean"), b"-- Mathlib\n");
        zan_cache_mathlib::key::sample::write(&mathlib, 5).unwrap();
        write(&mathlib.join("lean-toolchain"), TOOLCHAIN.as_bytes());
        write(
            &mathlib.join("lake-manifest.json"),
            MATHLIB_MANIFEST.as_bytes(),
        );
        let imports = modules.iter().fold(String::new(), |mut text, module| {
            let _ = writeln!(text, "import {module}");
            text
        });
        write(&mathlib.join("Mathlib.lean"), imports.as_bytes());
    }

    /// The source of `module` at `version`.
    fn source(module: &str, version: u32) -> String {
        format!("def x := \"{module} {version}\"\n")
    }

    /// Write the sources of the modules at `version`.
    fn set_version(&self, modules: &[String], version: u32) {
        for module in modules {
            let path = self
                .mathlib()
                .join(module_path(&Name::parse(module), "lean"));
            write(&path, Self::source(module, version).as_bytes());
        }
    }

    /// The hash of each module, as `lake exe cache` computes it, at
    /// `version`, and the hash of `Mathlib`.
    fn hashes(&self, modules: &[String], version: u32) -> (Vec<u64>, u64) {
        let root = root_hash(&self.mathlib(), 5).unwrap();
        let hashes: Vec<u64> = modules
            .iter()
            .map(|module| {
                let name = Name::parse(module);
                let source = Self::source(module, version);
                file_hash(root, path_hash(&name), content_hash(source.as_bytes()), &[])
            })
            .collect();
        let text = fs::read(self.mathlib().join("Mathlib.lean")).unwrap();
        let top = file_hash(
            root,
            path_hash(&Name::parse("Mathlib")),
            content_hash(&text),
            &hashes,
        );
        (hashes, top)
    }
}

/// Write the build files of `module` under `package`, as Lake does, and
/// give their paths relative to `package`, the trace first.
fn build_files(package: &Path, module: &str, hash: u64, seed: u64) -> Vec<String> {
    let name = Name::parse(module);
    let lib = |ext: &str| {
        Path::new(".lake/build/lib/lean")
            .join(module_path(&name, ext))
            .to_string_lossy()
            .into_owned()
    };
    let ir = |ext: &str| {
        Path::new(".lake/build/ir")
            .join(module_path(&name, ext))
            .to_string_lossy()
            .into_owned()
    };
    let size = |n: u64| usize::try_from(20 + (seed.wrapping_mul(n) >> 56)).unwrap();
    let files = [
        (lib("olean"), "o", noise(size(3), seed)),
        (lib("ilean"), "i", noise(size(5), seed ^ 1)),
        (lib("ir"), "r", noise(size(7), seed ^ 2)),
        (ir("c"), "c", noise(size(11), seed ^ 3)),
    ];
    let mut outputs = serde_json::Map::new();
    outputs.insert("m".into(), true.into());
    let mut paths = vec![lib("trace")];
    for (path, key, bytes) in &files {
        let hash = Hash::of_bytes(bytes);
        let ext = Path::new(path).extension().unwrap().to_string_lossy();
        let output = format!("{hash}.{ext}");
        if *key == "o" {
            outputs.insert("o".into(), vec![output].into());
        } else {
            outputs.insert((*key).into(), output.into());
        }
        write(&package.join(path), bytes);
        write(
            &package.join(format!("{path}.hash")),
            hash.to_string().as_bytes(),
        );
        paths.push(path.clone());
        paths.push(format!("{path}.hash"));
    }
    let trace = serde_json::json!({
        "schemaVersion": "2025-09-10",
        "depHash": format!("{hash:016x}"),
        "outputs": outputs,
    });
    write(&package.join(&paths[0]), trace.to_string().as_bytes());
    paths
}

/// Pack the `.ltar` file of each module at `version` with `leantar`, into
/// [`Paths::ltars`].
fn pack(paths: &Paths, leantar: &Path, modules: &[String], version: u32) {
    let (hashes, top) = paths.hashes(modules, version);
    let package = paths.dir.join(format!("pack-{version}"));
    let mut jobs: Vec<(String, u64)> = modules.iter().cloned().zip(hashes).collect();
    jobs.push(("Mathlib".to_owned(), top));
    let out = paths.ltars();
    fs::create_dir_all(&out).unwrap();
    std::thread::scope(|scope| {
        for chunk in jobs.chunks(jobs.len().div_ceil(4)) {
            let package = &package;
            let out = &out;
            scope.spawn(move || {
                for (module, hash) in chunk {
                    let files = build_files(package, module, *hash, *hash);
                    let status = Command::new(leantar)
                        .current_dir(package)
                        .arg(out.join(ltar_name(*hash)))
                        .args(&files)
                        .status()
                        .unwrap();
                    assert!(status.success(), "leantar could not pack {module}");
                }
            });
        }
    });
    fs::remove_dir_all(&package).unwrap();
}

/// What a file under the build directory is: its mode, its size and the
/// hash of its bytes.
type Listing = BTreeMap<PathBuf, (u32, u64, String)>;

/// Each file and directory under `dir`.
fn listing(dir: &Path) -> Listing {
    let mut found = Listing::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        let Ok(entries) = fs::read_dir(&next) else {
            continue;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let rel = path.strip_prefix(dir).unwrap().to_path_buf();
            let mode = meta.permissions().mode() & 0o7777;
            if meta.is_dir() {
                found.insert(rel, (mode, 0, "dir".to_owned()));
                stack.push(path);
            } else {
                let bytes = fs::read(&path).unwrap();
                let hash = blake3::hash(&bytes).to_hex().to_string();
                found.insert(rel, (mode, meta.len(), hash));
            }
        }
    }
    found
}

/// The paths where two listings differ, at most `max` of them.
fn differences(want: &Listing, got: &Listing, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    for (path, entry) in want {
        match got.get(path) {
            None => out.push(format!("missing {}", path.display())),
            Some(other) if other != entry => {
                out.push(format!("differs {} {entry:?} {other:?}", path.display()));
            }
            Some(_) => {}
        }
    }
    for path in got.keys().filter(|path| !want.contains_key(*path)) {
        out.push(format!("extra {}", path.display()));
    }
    out.truncate(max);
    out
}

/// Start a child process that runs one `get`, in its own process group.
fn start_child(paths: &Paths, url: &str, shared: bool) -> Child {
    start_child_with(paths, url, shared, None)
}

/// Start a child as [`start_child`] does, with `fork` in front of
/// `leantar` if it is given.
fn start_child_with(paths: &Paths, url: &str, shared: bool, fork: Option<&Path>) -> Child {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["kill_child", "--exact", "--ignored", "--test-threads=1"])
        .env(CHILD_DIR, &paths.dir)
        .env(CHILD_URL, url)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    if shared {
        command.env(CHILD_SHARED, "1");
    } else {
        command.env_remove(CHILD_SHARED);
    }
    match fork {
        Some(fork) => command.env(CHILD_FORK, fork),
        None => command.env_remove(CHILD_FORK),
    };
    command.spawn().unwrap()
}

/// Start a child that clones the build files into `project`.
fn start_clone(paths: &Paths, url: &str, project: &Path) -> Child {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["kill_child", "--exact", "--ignored", "--test-threads=1"])
        .env(CHILD_DIR, &paths.dir)
        .env(CHILD_URL, url)
        .env(CHILD_SHARED, "clone")
        .env(CHILD_PROJECT, project)
        .env_remove(CHILD_FORK)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    command.spawn().unwrap()
}

/// Run a child to the end, and give its time.
fn wait_for(child: Child, start: Instant) -> Duration {
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "the get failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    start.elapsed()
}

/// Run one `get` in a child process to the end, and give its time.
fn run_child(paths: &Paths, url: &str, shared: bool) -> Duration {
    let start = Instant::now();
    wait_for(start_child(paths, url, shared), start)
}

/// Start a `get` and kill its process group, with `leantar`, after
/// `after`. Give true if the child was still running then.
fn start_and_kill(paths: &Paths, url: &str, shared: bool, after: Duration) -> bool {
    kill_after(start_child(paths, url, shared), after)
}

/// Kill the process group of `child`, with `leantar`, after `after`.
/// Give true if the child was still running then.
fn kill_after(mut child: Child, after: Duration) -> bool {
    std::thread::sleep(after);
    let running = child.try_wait().unwrap().is_none();
    let group = format!("-{}", child.id());
    let _ = Command::new("kill").args(["-9", "--", &group]).status();
    let _ = child.wait();
    // `leantar` is in the same group. Wait until it is gone too.
    for _ in 0..100 {
        let alive = Command::new("kill")
            .args(["-0", "--", &group])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !alive {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    running
}

/// Remove the build files and the state of zan from the project.
fn clean(paths: &Paths) {
    for dir in [
        paths.mathlib().join(".lake"),
        paths.root().join(".lake/zan"),
    ] {
        if dir.exists() {
            fs::remove_dir_all(&dir).unwrap();
        }
    }
}

fn env_number(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

/// Make a state that a kill can leave: start from no build files, or from
/// the files of the other version, as after an update of Mathlib.
fn start_state(paths: &Paths, modules: &[String], url: &str, round: u64, shared: bool) -> u32 {
    clean(paths);
    let version = u32::try_from(round % 2).unwrap();
    if version == 1 {
        paths.set_version(modules, 0);
        run_child(paths, url, shared);
    }
    paths.set_version(modules, version);
    version
}

/// The project, the server and the files of the runs that nobody stopped.
struct Bench {
    paths: Paths,
    modules: Vec<String>,
    url: String,
    /// The files after a run that nobody stopped, for each version, with
    /// and without a tree.
    want: BTreeMap<(u32, bool), Listing>,
    /// The time of that run.
    time: BTreeMap<(u32, bool), Duration>,
}

/// What one round found.
struct Round {
    /// The kill came while the `get` ran.
    running: bool,
    /// The kill left a module with its trace and without all its files.
    torn: bool,
    /// What went wrong after the last run, if anything.
    failure: Option<String>,
}

impl Bench {
    /// Run one `get` to the end for each version, with and without a tree,
    /// and keep the files.
    fn references(&mut self) {
        let count = self.modules.len();
        for shared in [false, true] {
            for version in [0, 1] {
                clean(&self.paths);
                self.paths.set_version(&self.modules, version);
                let took = run_child(&self.paths, &self.url, shared);
                let found = listing(&self.paths.build());
                let traces = found
                    .keys()
                    .filter(|path| path.extension().is_some_and(|ext| ext == "trace"))
                    .count();
                assert_eq!(traces, count + 1);
                self.want.insert((version, shared), found);
                self.time.insert((version, shared), took);
            }
        }
    }

    /// Kill a `get`, sometimes kill the repair too, run `get` to the end and
    /// compare the files.
    #[allow(clippy::print_stdout, reason = "the result of each round")]
    fn round(&self, rng: &mut Rng, round: u64) -> Round {
        let (paths, url) = (&self.paths, self.url.as_str());
        let shared = round % 4 >= 2;
        let version = start_state(paths, &self.modules, url, round, shared);
        let reference = &self.want[&(version, shared)];
        let full = self.time[&(version, shared)];
        let after = full.mul_f64(rng.fraction(0.05, 0.95));
        let running = start_and_kill(paths, url, shared, after);
        let torn = is_torn(reference, &listing(&paths.build()));
        let mut note =
            format!("round {round}: version {version}, shared {shared}, kill at {after:?}");
        let lists = paths.root().join(".lake/zan/mathlib-unchecked-v1");
        // zan 0.0.10 and `lake exe cache get` keep no list. In a clean
        // project the next run must then find the missing files itself.
        // It does not remove the temporary files of modules with no
        // trace, so the compare skips them. It also does not look for the
        // `.hash` files: a kill between a file and its `.hash` leaves a
        // module that Lake finds up to date, because Lake hashes the file
        // again when the `.hash` file is missing. So the compare accepts a
        // missing `.hash` file when the file beside it is correct. And it
        // accepts the mode 0600 that `leantar` gives each file, because zan
        // changes only the modes of files that it unpacked itself.
        let no_list = round.is_multiple_of(8);
        if no_list {
            let _ = fs::remove_dir_all(&lists);
            note.push_str(", lists removed");
        }
        if rng.below(3) == 0 {
            let again = full.mul_f64(rng.fraction(0.05, 0.95));
            let _ = write!(note, ", repair killed at {again:?}");
            start_and_kill(paths, url, shared, again);
        }
        if rng.below(4) == 0 {
            let (hashes, _) = paths.hashes(&self.modules, version);
            for _ in 0..5 {
                let index = usize::try_from(rng.below(hashes.len() as u64)).unwrap();
                let _ = fs::remove_file(paths.cache().join(ltar_name(hashes[index])));
            }
            note.push_str(", 5 .ltar files removed");
        }
        run_child(paths, url, shared);
        let mut got = listing(&paths.build());
        if no_list {
            let before = got.len();
            got.retain(|path, _| {
                !path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".tmp")
            });
            let _ = write!(note, ", {} temporary files left", before - got.len());
            let hashes = missing_hashes(reference, &got);
            let _ = write!(note, ", {} .hash files missing", hashes.len());
            for path in hashes {
                got.insert(path.clone(), reference[&path].clone());
            }
            let private = open_private(reference, &mut got);
            let _ = write!(note, ", {private} private files");
        }
        let diff = differences(reference, &got, 10);
        let left = fs::read_dir(&lists).map_or(0, Iterator::count);
        let _ = write!(note, ": torn {torn}, {} differences", diff.len());
        println!("{note}");
        let failure = (!diff.is_empty() || left != 0)
            .then(|| format!("{note}, {left} lists left: {diff:#?}"));
        Round {
            running,
            torn,
            failure,
        }
    }
}

/// Give each file of `got` that has the bytes of `reference` and the mode
/// of a file of `leantar` the mode of `reference`. Give their number.
fn open_private(reference: &Listing, got: &mut Listing) -> usize {
    let mut count = 0;
    for (path, (mode, size, hash)) in got.iter_mut() {
        let Some((want, want_size, want_hash)) = reference.get(path) else {
            continue;
        };
        if *mode == 0o600 && mode != want && size == want_size && hash == want_hash {
            *mode = *want;
            count += 1;
        }
    }
    count
}

/// The `.hash` files of `reference` that are missing in `got`, where the
/// file beside the `.hash` file is in `got` and the same as in `reference`.
fn missing_hashes(reference: &Listing, got: &Listing) -> Vec<PathBuf> {
    reference
        .keys()
        .filter(|path| path.extension().is_some_and(|ext| ext == "hash"))
        .filter(|path| !got.contains_key(*path))
        .filter(|path| {
            let file = path.with_extension("");
            got.get(&file)
                .is_some_and(|entry| reference.get(&file) == Some(entry))
        })
        .cloned()
        .collect()
}

/// True if a kill left a module with the trace of `reference` and with a
/// file that differs, or a file under a temporary name.
fn is_torn(reference: &Listing, left: &Listing) -> bool {
    left.keys().any(|path| {
        let name = path.file_name().unwrap().to_string_lossy();
        name.starts_with(".tmp")
            || (name.ends_with(".trace")
                && reference.get(path) == left.get(path)
                && ["olean", "ilean", "ir"].iter().any(|ext| {
                    let file = path.with_extension(ext);
                    left.get(&file) != reference.get(&file)
                }))
    })
}

/// The build files of the trees in the store.
fn tree_files(store: &Path) -> Listing {
    let mut files = listing(store);
    files.retain(|path, _| {
        path.extension().is_some_and(|ext| {
            ["olean", "ilean", "ir", "c", "trace", "hash"]
                .iter()
                .any(|e| ext == *e)
        })
    });
    files
}

// The rounds alternate between a clean project and an update from the
// other version, and between a plain unpack and links from a tree. Some
// rounds kill the repair too, some remove `.ltar` files from the cache
// so that the repair downloads them again, and some remove the lists of
// the killed run. After the last run, the files
// must be the same as after a run that nobody stopped. Only a round with
// no lists can lack a `.hash` file, and only beside a correct file. Only
// there can a correct file still have the mode that `leantar` gave it.
#[test]
#[allow(clippy::print_stdout, reason = "the seed and the counts of the test")]
fn a_killed_unpack_ends_with_the_files_of_a_plain_unpack() {
    let Some(leantar) = std::env::var_os(LEANTAR) else {
        return;
    };
    let leantar = PathBuf::from(leantar);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let seed = env_number(SEED, now);
    let rounds = env_number(ROUNDS, 24);
    let count = usize::try_from(env_number(MODULES, 2000)).unwrap();
    println!("seed {seed}, {rounds} rounds, {count} modules");
    let mut rng = Rng(seed);

    let (_tmp, _server, mut bench) = setup(&leantar, count);
    bench.references();
    println!("plain runs: {:?}", bench.time);
    let store_before = tree_files(&bench.paths.store());

    let (mut running, mut torn, mut failures) = (0, 0, Vec::new());
    for round in 0..rounds {
        let found = bench.round(&mut rng, round);
        running += usize::from(found.running);
        torn += usize::from(found.torn);
        failures.extend(found.failure);
    }
    println!("{running} of {rounds} kills stopped a running get, {torn} left a torn module");
    // zan never writes into a file of a tree after it made the tree.
    let store_after = tree_files(&bench.paths.store());
    let changed: Vec<_> = store_before
        .iter()
        .filter(|(path, entry)| store_after.get(*path).is_some_and(|e| e != *entry))
        .map(|(path, _)| path)
        .collect();
    assert!(changed.is_empty(), "files of a tree changed: {changed:?}");
    assert!(failures.is_empty(), "seed {seed}: {failures:#?}");
    assert!(
        torn >= 3,
        "only {torn} kills left a torn module (seed {seed})"
    );
}

/// Make the project with `count` modules, pack both versions with
/// `leantar`, put each `.ltar` file in the cache, and start a server that
/// has them. Keep the directory and the server while the bench runs.
fn setup(leantar: &Path, count: usize) -> (tempfile::TempDir, Server, Bench) {
    setup_in(tempfile::tempdir().unwrap(), leantar, count)
}

/// [`setup`] in the directory `tmp`.
fn setup_in(
    tmp: tempfile::TempDir,
    leantar: &Path,
    count: usize,
) -> (tempfile::TempDir, Server, Bench) {
    let paths = Paths {
        dir: tmp.path().to_path_buf(),
    };
    let modules = names(count);
    paths.write_project(&modules);
    for version in [0, 1] {
        paths.set_version(&modules, version);
        pack(&paths, leantar, &modules, version);
    }
    fill_cache(&paths);
    let ltars = paths.ltars();
    let server = Server::start(move |_, request| {
        let name = request.path.rsplit('/').next().unwrap_or_default();
        match fs::read(ltars.join(name)) {
            Ok(bytes) if !name.is_empty() => Reply::ok(&bytes),
            _ => Reply::status(404),
        }
    });
    let bench = Bench {
        paths,
        modules,
        url: server.url(""),
        want: BTreeMap::new(),
        time: BTreeMap::new(),
    };
    (tmp, server, bench)
}

/// Put each `.ltar` file of both versions in the cache.
fn fill_cache(paths: &Paths) {
    fs::create_dir_all(paths.cache()).unwrap();
    for entry in fs::read_dir(paths.ltars()).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), paths.cache().join(entry.file_name())).unwrap();
    }
}

/// Run one `get` in a child process to the end, and give true if it
/// worked.
fn get_works(paths: &Paths, url: &str) -> bool {
    get_works_with(paths, url, None)
}

/// Run one `get` as [`get_works`] does, with `fork` in front of `leantar`
/// if it is given.
#[allow(clippy::print_stdout, reason = "the output of a get that failed")]
fn get_works_with(paths: &Paths, url: &str, fork: Option<&Path>) -> bool {
    let child = start_child_with(paths, url, false, fork);
    let output = child.wait_with_output().unwrap();
    if !output.status.success() {
        println!(
            "the get failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    output.status.success()
}

// A damaged `.ltar` file in the cache, in the middle of a batch. The real
// `leantar` removes a file that is cut short itself, and exits with 0; it
// fails on a file with a bad header, and keeps it. After two runs of `get`
// the project must be complete in both cases, and the cache must have the
// file from the server again.
#[test]
#[allow(clippy::print_stdout, reason = "the result of each case")]
fn a_damaged_ltar_file_in_a_batch_is_downloaded_again() {
    let Some(leantar) = std::env::var_os(LEANTAR) else {
        return;
    };
    let (_tmp, _server, bench) = setup(Path::new(&leantar), 60);
    let (paths, url) = (&bench.paths, bench.url.as_str());
    clean(paths);
    paths.set_version(&bench.modules, 0);
    run_child(paths, url, false);
    let want = listing(&paths.build());

    let (hashes, _) = paths.hashes(&bench.modules, 0);
    let mut names: Vec<String> = hashes.iter().map(|&hash| ltar_name(hash)).collect();
    names.sort();
    let name = &names[names.len() / 2];
    let good = fs::read(paths.ltars().join(name)).unwrap();
    for (case, bytes) in [
        ("cut short", good[..good.len() / 2].to_vec()),
        ("bad header", [b"XXXX".as_slice(), &good[4..]].concat()),
    ] {
        clean(paths);
        fill_cache(paths);
        fs::write(paths.cache().join(name), &bytes).unwrap();
        let first = get_works(paths, url);
        let second = get_works(paths, url);
        let diff = differences(&want, &listing(&paths.build()), 10);
        println!(
            "{case}: first get works {first}, second get works {second}, {} differences",
            diff.len()
        );
        assert!(second, "{case}: the second get failed");
        assert!(diff.is_empty(), "{case}: {diff:#?}");
        assert_eq!(
            fs::read(paths.cache().join(name)).unwrap(),
            good,
            "{case}: the cache does not have the file again"
        );
    }
}

// After a power cut, one `.ltar` file can have a good header and damaged
// data. With all other modules unpacked, `leantar` gets that one file in a
// batch. One `get` must download it again and complete the project.
#[test]
#[allow(clippy::print_stdout, reason = "the result")]
fn a_single_ltar_file_with_damaged_data_is_downloaded_again() {
    let Some(leantar) = std::env::var_os(LEANTAR) else {
        return;
    };
    let (_tmp, _server, bench) = setup(Path::new(&leantar), 20);
    let (paths, url) = (&bench.paths, bench.url.as_str());
    clean(paths);
    paths.set_version(&bench.modules, 0);
    run_child(paths, url, false);
    let want = listing(&paths.build());

    let (hashes, _) = paths.hashes(&bench.modules, 0);
    let module = &bench.modules[7];
    let file = paths.cache().join(ltar_name(hashes[7]));
    let good = fs::read(&file).unwrap();
    let mut bytes = good.clone();
    let start = good.len() / 3;
    let mut x: u32 = 1;
    for byte in &mut bytes[start..start + (good.len() / 3).min(200)] {
        x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        *byte = x.to_le_bytes()[2];
    }
    fs::remove_file(&file).unwrap();
    fs::write(&file, &bytes).unwrap();
    let trace = paths
        .build()
        .join("lib/lean")
        .join(format!("{}.trace", module.replace('.', "/")));
    fs::remove_file(trace).unwrap();

    let works = get_works(paths, url);
    let diff = differences(&want, &listing(&paths.build()), 10);
    println!(
        "one damaged file: get works {works}, {} differences",
        diff.len()
    );
    assert!(works, "the get failed");
    assert!(diff.is_empty(), "{diff:#?}");
    assert_eq!(
        fs::read(&file).unwrap(),
        good,
        "the cache does not have the file again"
    );
}

// The same damaged file, with a fork in front of the real `leantar`, as zan
// runs the `leantar` of tamnd/leantar. The fork fails on the batch, and the
// real `leantar` fails on it again with `-f`. zan must then find the bad
// file with the real `leantar` only, so the fork fails one time. The
// warning must name the `.ltar` file and not the fork.
#[test]
fn a_damaged_ltar_file_makes_the_fork_fail_one_time() {
    let Some(leantar) = std::env::var_os(LEANTAR) else {
        return;
    };
    let (_tmp, _server, bench) = setup(Path::new(&leantar), 60);
    let (paths, url) = (&bench.paths, bench.url.as_str());
    clean(paths);
    paths.set_version(&bench.modules, 0);
    run_child(paths, url, false);
    let want = listing(&paths.build());

    let (hashes, _) = paths.hashes(&bench.modules, 0);
    let mut names: Vec<String> = hashes.iter().map(|&hash| ltar_name(hash)).collect();
    names.sort();
    let name = &names[names.len() / 2];
    let good = fs::read(paths.ltars().join(name)).unwrap();
    clean(paths);
    fill_cache(paths);
    fs::write(
        paths.cache().join(name),
        [b"XXXX".as_slice(), &good[4..]].concat(),
    )
    .unwrap();

    // The fork writes the exit code of each run to `runs`.
    let runs = paths.dir.join("runs");
    let fork = paths.dir.join("tamnd-leantar");
    let script = format!(
        "#!/bin/sh\n'{}' \"$@\"\ncode=$?\necho $code >> '{}'\nexit $code\n",
        Path::new(&leantar).display(),
        runs.display()
    );
    write(&fork, script.as_bytes());
    fs::set_permissions(&fork, fs::Permissions::from_mode(0o755)).unwrap();

    let works = get_works_with(paths, url, Some(&fork));
    let runs = fs::read_to_string(&runs).unwrap();
    let failed = runs.lines().filter(|code| *code != "0").count();
    let events = fs::read_to_string(paths.dir.join("events")).unwrap();
    assert_eq!(failed, 1, "the runs of the fork: {runs}");
    let warnings: Vec<&str> = events
        .lines()
        .filter(|line| line.starts_with("warning"))
        .collect();
    assert!(
        warnings.iter().any(|line| line.contains(name.as_str())),
        "{events}"
    );
    assert!(
        !warnings.iter().any(|line| line.contains("tamnd-leantar")),
        "{events}"
    );
    if !works {
        assert!(get_works(paths, url), "the second get failed");
    }
    let diff = differences(&want, &listing(&paths.build()), 10);
    assert!(diff.is_empty(), "{diff:#?}");
    assert_eq!(
        fs::read(paths.cache().join(name)).unwrap(),
        good,
        "the cache does not have the file again"
    );
}

/// Copy the files and directories under `from` to `to`, with their modes.
fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// The directory `dir` is on a file system that can clone.
fn can_clone(dir: &Path) -> bool {
    let probe = tempfile::tempdir_in(dir).unwrap();
    let a = probe.path().join("a");
    fs::write(&a, b"probe").unwrap();
    zan_fs::LinkMode::Clone
        .link(&a, &probe.path().join("b"))
        .is_ok()
}

/// The Mathlib build files of the complete clone tree in `store`, if
/// there is one.
fn clone_tree_files(store: &Path) -> Option<Listing> {
    let bucket = store.join(zan_store::MATHLIB_CLONE_TREES);
    let marker = fs::read_dir(&bucket)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "ok"))?;
    Some(listing(&Paths::build_of(&marker.with_extension(""))))
}

/// The files of `got` without their modes, to compare a tree, whose files
/// zan does not give to the user.
fn without_modes(got: &Listing) -> BTreeMap<&PathBuf, (u64, &String)> {
    got.iter()
        .map(|(path, (_, size, hash))| (path, (*size, hash)))
        .collect()
}

// Kill a `get` that makes a clone tree from the files of another project,
// or that clones the files from a complete tree. The rounds alternate:
// the even rounds start with no tree. After the last run, the project
// must have the files of a plain unpack, a complete tree must have the
// same files, and the other project must not change.
#[test]
#[allow(clippy::print_stdout, reason = "the seed and the counts of the test")]
fn a_killed_clone_ends_with_the_files_of_a_plain_unpack() {
    let (Some(leantar), Some(base)) = (std::env::var_os(LEANTAR), std::env::var_os(CLONE_DIR))
    else {
        return;
    };
    let base = PathBuf::from(base);
    assert!(can_clone(&base), "{} cannot clone", base.display());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let seed = env_number(SEED, now);
    let rounds = env_number(ROUNDS, 24);
    let count = usize::try_from(env_number(MODULES, 2000)).unwrap();
    println!("clones: seed {seed}, {rounds} rounds, {count} modules");
    let mut rng = Rng(seed);
    let (_tmp, _server, bench) = setup_in(
        tempfile::tempdir_in(&base).unwrap(),
        Path::new(&leantar),
        count,
    );
    let (paths, url) = (&bench.paths, bench.url.as_str());
    let root = paths.root();
    clean(paths);
    paths.set_version(&bench.modules, 0);
    run_child(paths, url, false);
    let want = listing(&paths.build());
    // The other project unpacked the files before, so a `get` there notes
    // it as the source of the next tree.
    let other = paths.dir.join("other");
    copy_tree(&root, &other);
    let bucket = paths.store().join(zan_store::MATHLIB_CLONE_TREES);
    let clone = |project: &Path| wait_for(start_clone(paths, url, project), Instant::now());
    let new_tree = || {
        if bucket.exists() {
            fs::remove_dir_all(&bucket).unwrap();
        }
        clone(&other);
    };
    new_tree();
    clean(paths);
    let fill = clone(&root);
    assert_eq!(
        differences(&want, &listing(&paths.build()), 10),
        Vec::<String>::new()
    );
    let tree = clone_tree_files(&paths.store()).expect("the get made no clone tree");
    assert_eq!(without_modes(&tree), without_modes(&want));
    clean(paths);
    let from_tree = clone(&root);
    println!("plain runs: fill {fill:?}, clone {from_tree:?}");

    let lists = root.join(".lake/zan/mathlib-unchecked-v1");
    let (mut running, mut failures) = (0, Vec::new());
    for round in 0..rounds {
        clean(paths);
        let fills = round % 2 == 0;
        if fills {
            new_tree();
        }
        let span = if fills { fill } else { from_tree };
        let after = span.mul_f64(rng.fraction(0.05, 0.95));
        running += usize::from(kill_after(start_clone(paths, url, &root), after));
        let mut note = format!("round {round}: fill {fills}, kill at {after:?}");
        if rng.below(3) == 0 {
            let again = span.mul_f64(rng.fraction(0.05, 0.95));
            let _ = write!(note, ", repair killed at {again:?}");
            kill_after(start_clone(paths, url, &root), again);
        }
        clone(&root);
        let diff = differences(&want, &listing(&paths.build()), 10);
        let tree = clone_tree_files(&paths.store());
        let tree_differs = tree.is_some_and(|tree| without_modes(&tree) != without_modes(&want));
        let left = fs::read_dir(&lists).map_or(0, Iterator::count);
        let _ = write!(
            note,
            ": {} differences, tree differs {tree_differs}",
            diff.len()
        );
        println!("{note}");
        if !diff.is_empty() || tree_differs || left != 0 {
            failures.push(format!("{note}, {left} lists left: {diff:#?}"));
        }
    }
    println!("{running} of {rounds} kills stopped a running get");
    let source = differences(&want, &listing(&Paths::build_of(&other)), 10);
    assert!(source.is_empty(), "the other project changed: {source:#?}");
    assert!(failures.is_empty(), "seed {seed}: {failures:#?}");
}

// The child of `a_killed_unpack_ends_with_the_files_of_a_plain_unpack`:
// one `get` in the project of its parent.
#[test]
#[ignore = "a child process of a_killed_unpack_ends_with_the_files_of_a_plain_unpack"]
fn kill_child() {
    let (Some(dir), Some(url), Some(leantar)) = (
        std::env::var_os(CHILD_DIR),
        std::env::var(CHILD_URL).ok(),
        std::env::var_os(LEANTAR),
    ) else {
        return;
    };
    let paths = Paths {
        dir: PathBuf::from(dir),
    };
    let (settings, _) =
        Settings::from_lookup(|name| (name == "MATHLIB_CACHE_BASE_URL").then(|| url.clone()))
            .unwrap();
    let client = Client::new(Config {
        allow_http: true,
        ..Config::default()
    })
    .unwrap();
    let store = Store::open(paths.store()).unwrap().sync(false);
    let shared = std::env::var_os(CHILD_SHARED).map(|value| Shared {
        store: &store,
        toolchain: TOOLCHAIN.trim().to_owned(),
        clone: value == "clone",
    });
    let fork = std::env::var_os(CHILD_FORK);
    let leantar = match &fork {
        Some(fork) => Leantar::at(PathBuf::from(fork)).or_else(Leantar::at(PathBuf::from(leantar))),
        None => Leantar::at(PathBuf::from(leantar)),
    };
    let cx = Context {
        client: &client,
        cache_dir: paths.cache(),
        staging: None,
        leantar,
        settings,
        hash_dir: None,
        shared,
    };
    let options = Options {
        unpack: true,
        repo: Some(CANONICAL_REPO.to_owned()),
        ..Options::default()
    };
    let root = std::env::var_os(CHILD_PROJECT).map_or_else(|| paths.root(), PathBuf::from);
    let project = Project::open(&root).unwrap();
    let events = std::sync::Mutex::new(String::new());
    let report = |event: Event| {
        let line = match event {
            Event::Warning(text) => format!("warning: {text}\n"),
            Event::Detail(text) => format!("detail: {text}\n"),
            _ => return,
        };
        events.lock().unwrap().push_str(&line);
    };
    let result = get(&project, &options, &cx, &report);
    if fork.is_some() {
        write(&paths.dir.join("events"), events.lock().unwrap().as_bytes());
    }
    let summary = result.unwrap();
    assert_eq!(summary.missing, 0, "{summary:?}");
}
