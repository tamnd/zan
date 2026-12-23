//! Check the modules that `leantar` unpacked, and keep a list of the
//! modules that zan did not check yet.
//!
//! Before zan runs `leantar` on a batch of files, it writes the modules of
//! the batch to a list in [`DIR`]. When it has checked them against their
//! traces and removed the files that failed, it removes the list. If zan is
//! killed in between, the list stays, and the next [`crate::get`] checks
//! these modules first. So zan never leaves a file that failed the check.
//!
//! Each run of `get` has a name, `<pid>-<time>-<try>`, and holds a lock on
//! `<name>.lock` while it runs. Its lists are `<name>.0`, `<name>.1` and so
//! on. A `get` checks only the lists of runs whose lock is free.
//!
//! The lists are in the project, so a cloned repository can bring one. zan
//! does not trust them: a line names the `.ltar` file only by its name in
//! the cache of this run, and zan uses a line only when its module and
//! package are what the project has.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use zan_fs::{LockError, LockFile, LockOptions};
use zan_imports::Name;

use crate::error::Error;
use crate::hash::module_path;
use crate::project::{LIB_DIR, Project};
use crate::unpack::Item;
use crate::verify::{self, Bad, BadKind, IR_DIR};

/// The directory of the lists, relative to the project.
pub(crate) const DIR: &str = ".lake/zan/mathlib-unchecked-v1";

/// The extensions of the build files of a module that `leantar` writes.
pub(crate) const EXTENSIONS: [&str; 9] = [
    "olean",
    "olean.server",
    "olean.private",
    "ilean",
    "ir",
    "ir.sig",
    "c",
    "bc",
    "ltar",
];

/// How many names zan tries for its run before it gives up. Another `get`
/// can lock a new lock file for a moment, when it looks for runs that
/// stopped.
const TRIES: usize = 5;

/// The lists of one run of `get`.
pub(crate) struct Journal {
    dir: PathBuf,
    run: String,
    next: AtomicUsize,
    lock: Option<LockFile>,
}

impl Journal {
    /// Start the lists of this run in the project at `root`.
    pub(crate) fn open(root: &Path) -> Result<Self, Error> {
        let dir = root.join(DIR);
        fs::create_dir_all(&dir).map_err(|e| Error::io("create", &dir, e))?;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_nanos());
        let mut attempt = 0;
        loop {
            let run = format!("{}-{nanos}-{attempt}", std::process::id());
            let path = dir.join(format!("{run}.lock"));
            match LockOptions::exclusive().try_lock(&path) {
                Ok(lock) => {
                    return Ok(Self {
                        dir,
                        run,
                        next: AtomicUsize::new(0),
                        lock: Some(lock),
                    });
                }
                Err(LockError::WouldBlock { .. }) if attempt + 1 < TRIES => attempt += 1,
                Err(e) => return Err(lock_error(e, &path)),
            }
        }
    }

    /// Write the list of a batch, before `leantar` unpacks it. Give the
    /// number of the list to [`Journal::done`] after the check.
    pub(crate) fn note(&self, items: &[Item]) -> Result<usize, Error> {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let path = self.list(n);
        let mut text = String::new();
        for item in items {
            let Some(package) = &item.package else {
                continue;
            };
            let Some(file) = item.file.file_name() else {
                continue;
            };
            let line = serde_json::json!([
                file.to_string_lossy(),
                package.to_string_lossy(),
                item.module,
            ]);
            text.push_str(&line.to_string());
            text.push('\n');
        }
        fs::write(&path, text).map_err(|e| Error::io("write", &path, e))?;
        Ok(n)
    }

    /// The modules of list `n` are checked.
    pub(crate) fn done(&self, n: usize) {
        zan_fs::clean_file(self.list(n));
    }

    /// The path of list `n` of this run.
    fn list(&self, n: usize) -> PathBuf {
        self.dir.join(format!("{}.{n}", self.run))
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        if let Some(lock) = self.lock.take() {
            let path = lock.path().to_owned();
            drop(lock);
            zan_fs::clean_file(path);
        }
    }
}

fn lock_error(e: LockError, path: &Path) -> Error {
    match e {
        LockError::Io(e) => Error::fs(&e),
        other => Error::io("lock", path, io::Error::other(other.to_string())),
    }
}

/// A module whose files failed the check. zan removed them and the `.ltar`
/// file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Failed {
    /// The index of the module in the items.
    pub(crate) index: usize,
    /// The first file that failed, with its path relative to the project.
    pub(crate) bad: Bad,
}

impl Failed {
    /// What is wrong with the file, for a message.
    pub(crate) fn why(&self) -> String {
        match &self.bad.kind {
            BadKind::Missing => "is missing".to_owned(),
            BadKind::Differs { want, got } => {
                format!("has the hash {got:016x}, but the trace says {want:016x}")
            }
            BadKind::Trace(why) | BadKind::Pack(why) => why.clone(),
        }
    }
}

/// Check the modules of `items` after `leantar` unpacked them into the
/// project at `root`.
///
/// For each module that fails, zan removes its trace, its build files and
/// its `.ltar` file. A wrong `.hash` file alone is not a failure: zan
/// removes it, and Lake hashes the file again. zan does not check a module
/// with no trace, because `leantar` did not unpack it, and it ignores a
/// file that the trace names but that is not there, because the `.ltar`
/// file does not have each output of Lake.
pub(crate) fn check(root: &Path, items: &[Item], jobs: usize) -> Result<Vec<Failed>, Error> {
    let mut packages: BTreeMap<&Path, Vec<usize>> = BTreeMap::new();
    for (index, item) in items.iter().enumerate() {
        let Some(package) = &item.package else {
            continue;
        };
        let trace = module_path(&Name::parse(&item.module), "trace");
        if root.join(package).join(LIB_DIR).join(trace).is_file() {
            packages.entry(package).or_default().push(index);
        }
    }
    let mut failed = Vec::new();
    for (package, indexes) in packages {
        let dir = root.join(package);
        let modules: Vec<&str> = indexes.iter().map(|&i| items[i].module.as_str()).collect();
        let report =
            verify::check(&dir, &modules, jobs).map_err(|e| Error::io("check", &dir, e))?;
        let by_name: HashMap<&str, usize> = indexes
            .iter()
            .map(|&i| (items[i].module.as_str(), i))
            .collect();
        let mut first: BTreeMap<usize, Bad> = BTreeMap::new();
        for bad in report.bad {
            if matches!(bad.kind, BadKind::Missing) {
                continue;
            }
            if bad.path.extension().is_some_and(|ext| ext == "hash") {
                remove(&dir.join(&bad.path))?;
                continue;
            }
            if let Some(&index) = by_name.get(bad.module.as_str()) {
                first.entry(index).or_insert(Bad {
                    path: package.join(&bad.path),
                    ..bad
                });
            }
        }
        for (index, bad) in first {
            remove_module(&dir, &items[index].module)?;
            remove(&items[index].file)?;
            failed.push(Failed { index, bad });
        }
    }
    failed.sort_by_key(|failed| failed.index);
    Ok(failed)
}

/// Remove the trace of `module` in the package at `dir`, and then its
/// build files and their `.hash` files.
pub(crate) fn remove_module(dir: &Path, module: &str) -> Result<(), Error> {
    let name = Name::parse(module);
    // The trace goes first, so that Lake and zan see the module as not built
    // if zan stops here.
    remove(&dir.join(LIB_DIR).join(module_path(&name, "trace")))?;
    for ext in EXTENSIONS {
        for build in [LIB_DIR, IR_DIR] {
            let path = dir.join(build).join(module_path(&name, ext));
            let mut hash = path.clone().into_os_string();
            hash.push(".hash");
            remove(&path)?;
            remove(Path::new(&hash))?;
        }
    }
    Ok(())
}

/// Remove a file. A file that is not there is not an error.
fn remove(path: &Path) -> Result<(), Error> {
    match zan_fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(Error::io("remove", path, e)),
        _ => Ok(()),
    }
}

/// Check the modules in the lists of runs that stopped before they checked
/// them, and remove the files that fail. `failed` gets each module that
/// failed.
///
/// The `.ltar` files are in `cache`. zan skips a line that it cannot use
/// (see [`item`]), a list that is not a plain file and a directory of
/// lists that is a symbolic link.
pub(crate) fn recover(
    project: &Project,
    cache: &Path,
    jobs: usize,
    failed: &dyn Fn(&Item, &Failed),
) -> Result<(), Error> {
    let root = project.root();
    let dir = root.join(DIR);
    match fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::io("read", &dir, e)),
    }
    let entries = fs::read_dir(&dir).map_err(|e| Error::io("read", &dir, e))?;
    // The lists of each run, by the name of the run.
    let mut runs: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for entry in entries {
        let entry = entry.map_err(|e| Error::io("read", &dir, e))?;
        let name = entry.file_name();
        let Some((run, rest)) = name.to_str().and_then(|name| name.split_once('.')) else {
            continue;
        };
        if run.is_empty() || !run.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
            continue;
        }
        // `file_type` does not follow a symbolic link.
        let plain = entry.file_type().is_ok_and(|kind| kind.is_file());
        let lists = runs.entry(run.to_owned()).or_default();
        if plain && rest.parse::<usize>().is_ok() {
            lists.push(entry.path());
        }
    }
    for (run, lists) in runs {
        // A run with no lists can be one that has made its lock file and
        // not locked it yet. zan leaves it alone.
        if lists.is_empty() {
            continue;
        }
        let path = dir.join(format!("{run}.lock"));
        match fs::symlink_metadata(&path) {
            Ok(meta) if !meta.is_file() => continue,
            _ => {}
        }
        let lock = match LockOptions::exclusive().try_lock(&path) {
            Ok(lock) => lock,
            Err(LockError::WouldBlock { .. }) => continue,
            Err(e) => return Err(lock_error(e, &path)),
        };
        for list in lists {
            // Another `get` can have checked and removed the list since zan
            // read the directory.
            let bytes = match fs::read(&list) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(Error::io("read", &list, e)),
            };
            // A stop can cut the last line in the middle of a character.
            // That line is not valid, but the lines before it are.
            let items: Vec<Item> = String::from_utf8_lossy(&bytes)
                .lines()
                .filter_map(|line| item(line, project, cache))
                .collect();
            for bad in check(root, &items, jobs)? {
                failed(&items[bad.index], &bad);
            }
            remove(&list)?;
        }
        drop(lock);
        remove(&path)?;
    }
    Ok(())
}

/// Read one line of a list, or give `None` if zan cannot use it.
///
/// A line is `["<16 hex digits>.ltar", "<package>", "<module>"]`. zan uses
/// it only when the module name is valid and the project finds the module
/// in that package, whose path is relative and has no `..`. A line that a
/// killed run did not end gives `None`; `leantar` did not start on its
/// batch.
fn item(line: &str, project: &Project, cache: &Path) -> Option<Item> {
    let [file, package, module]: [String; 3] = serde_json::from_str(line).ok()?;
    let hex = file.strip_suffix(".ltar")?;
    if hex.len() != 16 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    if !valid_module(&module) {
        return None;
    }
    let package = PathBuf::from(package);
    let normal = package.components().all(|part| {
        matches!(
            part,
            std::path::Component::Normal(_) | std::path::Component::CurDir
        )
    });
    if !normal || project.source_dir(&Name::parse(&module)) != Some(package.as_path()) {
        return None;
    }
    Some(Item {
        file: cache.join(file),
        in_mathlib: false,
        module,
        package: Some(package),
    })
}

/// A module name whose path stays in the build directory: parts that are
/// not empty, with no path separator and no escape.
fn valid_module(module: &str) -> bool {
    !module.is_empty()
        && module.split('.').all(|part| {
            !part.is_empty() && !part.contains(['/', '\\', ':', '\0', '\u{ab}', '\u{bb}'])
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use zan_hash::Hash;

    /// The name of the `.ltar` file of the module in the tests.
    const LTAR: &str = "00000000000000ab.ltar";

    /// A project at `root` with no packages. It has `Mathlib.lean` and the
    /// sources of `A`.
    fn project(root: &Path) -> Project {
        let manifest = r#"{"version": "1.1.0", "packagesDir": ".lake/packages", "packages": [], "name": "x", "lakeDir": ".lake"}"#;
        fs::write(root.join("lake-manifest.json"), manifest).unwrap();
        fs::write(root.join("Mathlib.lean"), "").unwrap();
        fs::create_dir_all(root.join("A")).unwrap();
        Project::open(root).unwrap()
    }

    /// Write module `A.B` into the project at `root`, with a trace that has
    /// the hash of its `.olean`, and its `.ltar` file in `root/cache`.
    fn module(root: &Path, olean: &[u8]) -> Item {
        let lib = root.join(LIB_DIR).join("A");
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join("B.olean"), olean).unwrap();
        let hash = Hash::of_bytes(b"good");
        let trace =
            serde_json::json!({"depHash": "1", "outputs": {"o": [format!("{hash}.olean")]}});
        fs::write(lib.join("B.trace"), trace.to_string()).unwrap();
        let cache = root.join("cache");
        fs::create_dir_all(&cache).unwrap();
        let file = cache.join(LTAR);
        fs::write(&file, "LTR4").unwrap();
        Item {
            file,
            in_mathlib: false,
            module: "A.B".to_owned(),
            package: Some(PathBuf::from(".")),
        }
    }

    #[test]
    fn a_bad_module_loses_its_files_and_its_ltar() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let good = module(root, b"good");
        assert_eq!(check(root, std::slice::from_ref(&good), 1).unwrap(), []);
        let bad = module(root, b"gooe");
        let failed = check(root, std::slice::from_ref(&bad), 1).unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(
            failed[0].bad.path,
            Path::new(".").join(LIB_DIR).join("A/B.olean")
        );
        assert!(
            failed[0].why().starts_with("has the hash"),
            "{}",
            failed[0].why()
        );
        let lib = root.join(LIB_DIR).join("A");
        assert!(!lib.join("B.trace").exists());
        assert!(!lib.join("B.olean").exists());
        assert!(!bad.file.exists());
    }

    #[test]
    fn a_wrong_hash_file_alone_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let item = module(root, b"good");
        let hash = root.join(LIB_DIR).join("A/B.olean.hash");
        fs::write(&hash, "0000000000000001").unwrap();
        assert_eq!(check(root, std::slice::from_ref(&item), 1).unwrap(), []);
        assert!(!hash.exists());
        assert!(item.file.exists());
    }

    #[test]
    fn a_list_that_a_run_left_is_checked() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let project = project(root);
        let item = module(root, b"gooe");
        let seen = std::sync::Mutex::new(Vec::new());
        let count = |item: &Item, failed: &Failed| {
            seen.lock()
                .unwrap()
                .push((item.module.clone(), failed.bad.path.clone()));
        };
        let journal = Journal::open(root).unwrap();
        journal.note(std::slice::from_ref(&item)).unwrap();
        // The run still holds its lock, so another run does not touch its
        // list.
        recover(&project, &root.join("cache"), 1, &count).unwrap();
        assert!(seen.lock().unwrap().is_empty());
        assert!(item.file.exists());
        // The run ends with no check, as after a kill: the list stays.
        drop(journal);
        recover(&project, &root.join("cache"), 1, &count).unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            [(
                "A.B".to_owned(),
                Path::new(".").join(LIB_DIR).join("A/B.olean")
            )]
        );
        assert!(!item.file.exists());
        assert_eq!(fs::read_dir(root.join(DIR)).unwrap().count(), 0);
    }

    #[test]
    fn a_planted_list_removes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let project = project(root);
        // `A.B` fails the check, so a line that zan used would remove files.
        let item = module(root, b"gooe");
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join(LTAR);
        fs::write(&victim, "keep").unwrap();
        let other = outside.path().join("other");
        fs::create_dir_all(other.join(LIB_DIR).join("A")).unwrap();
        fs::write(other.join(LIB_DIR).join("A/B.trace"), "{}").unwrap();
        let lines = [
            serde_json::json!([victim.to_string_lossy(), ".", "A.B"]),
            serde_json::json!(["../00000000000000ab.ltar", ".", "A.B"]),
            serde_json::json!([LTAR, other.to_string_lossy(), "A.B"]),
            serde_json::json!([LTAR, "A/../.", "A.B"]),
            serde_json::json!([LTAR, "./A", "A.B"]),
            serde_json::json!([LTAR, ".", "A/B"]),
            serde_json::json!([LTAR, ".", "A..B"]),
            serde_json::json!([LTAR, ".", "\u{ab}A/../A\u{bb}.B"]),
        ];
        let mut text = String::new();
        for line in lines {
            text.push_str(&line.to_string());
            text.push('\n');
        }
        let lists = root.join(DIR);
        fs::create_dir_all(&lists).unwrap();
        let mut bytes = text.into_bytes();
        // The first byte of a character that a kill cut.
        bytes.push(0xc3);
        fs::write(lists.join("1-1-0.0"), &bytes).unwrap();
        // A list that is a symbolic link is not read, also when its lines
        // are good.
        let good = outside.path().join("good");
        fs::write(
            &good,
            format!("{}\n", serde_json::json!([LTAR, ".", "A.B"])),
        )
        .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&good, lists.join("2-2-0.0")).unwrap();

        let seen = AtomicUsize::new(0);
        let count = |_: &Item, _: &Failed| {
            seen.fetch_add(1, Ordering::Relaxed);
        };
        recover(&project, &root.join("cache"), 1, &count).unwrap();
        assert_eq!(seen.load(Ordering::Relaxed), 0);
        assert!(victim.exists());
        assert!(other.join(LIB_DIR).join("A/B.trace").exists());
        assert!(item.file.exists());
        assert!(root.join(LIB_DIR).join("A/B.olean").exists());
        assert!(good.exists());
    }

    #[test]
    fn a_line_that_a_kill_cut_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let project = project(root);
        let cache = Path::new("/c");
        assert_eq!(
            item(r#"["00000000000000ab.ltar", "."#, &project, cache),
            None
        );
        let full = item(r#"["00000000000000ab.ltar", ".", "A.B"]"#, &project, cache).unwrap();
        assert_eq!(full.file, cache.join(LTAR));
        assert_eq!(full.module, "A.B");
        assert_eq!(full.package.as_deref(), Some(Path::new(".")));
    }

    #[test]
    fn module_names_with_a_path_in_them_are_not_valid() {
        assert!(valid_module("Mathlib.Data.Nat"));
        for bad in ["", ".", "A.", ".A", "A..B", "A/B", "A\\B", "\u{ab}..\u{bb}"] {
            assert!(!valid_module(bad), "{bad}");
        }
    }
}
