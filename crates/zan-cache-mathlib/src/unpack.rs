//! Unpack `.ltar` files with the `leantar` of the toolchain.
//!
//! zan gives `leantar` a JSON list of files on standard input, as
//! `Cache/IO.lean` of Mathlib does. A file of a Mathlib module in a project
//! that is not Mathlib gets `{"file": ..., "base": <Mathlib dir>}`, so that
//! its build files go into the Mathlib package. Every other file is a plain
//! string.
//!
//! The `.ltar` file of a module that is not Mathlib's has paths such as
//! `.lake/packages/batteries/.lake/build/...`, relative to the project. A
//! package can be somewhere else, for example in the directory of `zan
//! vendor`. `leantar` then unpacks into a new directory in the `.lake` of
//! that package, a [`Stage`], and zan moves the files from there.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Mutex, PoisonError};
use std::thread;

use crate::error::Error;

/// The most files that one `leantar` process gets. When many files wait,
/// this spreads them over the processes.
pub(crate) const MAX_BATCH: usize = 256;

/// The magic bytes at the start of each version of the `.ltar` format.
pub const MAGICS: [&[u8; 4]; 4] = [b"LTAR", b"LTR2", b"LTR3", b"LTR4"];

/// The bytes start with the magic of an `.ltar` file.
pub fn is_ltar(start: &[u8]) -> bool {
    MAGICS.iter().any(|magic| start.starts_with(*magic))
}

/// The Lake trace hash in the header of an `.ltar` file.
///
/// In `LTAR`, `LTR2` and `LTR3` the 8 bytes after the magic are the hash,
/// little endian. In `LTR4` one flag byte comes first: 1 means the hash
/// follows, 0 means the file has no hash (`leantar -s`). Such a file gives
/// `None`, so zan always unpacks it, and `leantar` then says that it needs
/// a hash.
pub fn ltar_dep_hash(path: &Path) -> Option<u64> {
    let mut header = [0u8; 13];
    let mut file = File::open(path).ok()?;
    file.read_exact(&mut header[..12]).ok()?;
    if !is_ltar(&header) {
        return None;
    }
    let start = if header.starts_with(b"LTR4") {
        if header[4] != 1 {
            return None;
        }
        file.read_exact(&mut header[12..]).ok()?;
        5
    } else {
        4
    };
    let mut hash = [0u8; 8];
    hash.copy_from_slice(&header[start..start + 8]);
    Some(u64::from_le_bytes(hash))
}

/// The `depHash` of a Lake `.trace` file.
pub fn trace_dep_hash(path: &Path) -> Option<u64> {
    dep_hash(&read_trace(path)?)
}

/// The JSON of a Lake `.trace` file, or `None` if zan cannot read it.
pub(crate) fn read_trace(path: &Path) -> Option<serde_json::Value> {
    let text = std::fs::read(path).ok()?;
    serde_json::from_slice(&text).ok()
}

/// The `depHash` of the JSON of a Lake `.trace` file.
pub(crate) fn dep_hash(json: &serde_json::Value) -> Option<u64> {
    let hex = json.get("depHash")?.as_str()?;
    if hex.is_empty() {
        return None;
    }
    u64::from_str_radix(hex, 16).ok()
}

/// One file to unpack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Item {
    /// The `.ltar` file in the cache.
    pub(crate) file: PathBuf,
    /// The module is part of the `Mathlib` library and the project is not
    /// Mathlib, so the file needs the Mathlib directory as its base.
    pub(crate) in_mathlib: bool,
    /// The module, for example `Mathlib.Algebra.Group.Defs`.
    pub(crate) module: String,
    /// The directory of the package of the module, relative to the project.
    /// `None` if no package has the module; zan does not check it then.
    pub(crate) package: Option<PathBuf>,
    /// The trace of the module is the trace of the file, but a build file
    /// that it names is missing. `leantar` with no `-f` skips such a
    /// module, so zan removes its build files before `leantar` runs.
    pub(crate) incomplete: bool,
}

/// The `leantar` command for one project.
#[derive(Debug, Clone)]
pub(crate) struct Unpacker {
    /// The directory of the project. `leantar` runs there.
    pub(crate) root: PathBuf,
    /// The Mathlib directory, relative to the project.
    pub(crate) mathlib_dir: PathBuf,
    /// The packages that are not where their `.ltar` files put them, see
    /// [`crate::Project::moved`].
    pub(crate) moved: BTreeMap<PathBuf, PathBuf>,
    /// Pass `-f`, so that `leantar` writes over files that are there.
    pub(crate) force: bool,
    /// The number of `leantar` processes that run at the same time.
    pub(crate) processes: usize,
    /// The number of threads of each `leantar` process.
    pub(crate) threads: usize,
}

/// The directory that `leantar` unpacks the files of one moved package
/// into. zan removes it when it drops this.
#[derive(Debug)]
struct Stage {
    /// The directory, relative to the project.
    dir: PathBuf,
    /// The full path of the directory.
    full: PathBuf,
}

impl Stage {
    /// Make a new directory in the `.lake` of `package`, so that zan can
    /// rename the files into the package.
    fn new(root: &Path, package: &Path) -> Result<Self, Error> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = package
            .join(".lake")
            .join(format!(".zan.{}-{n}.tmp", std::process::id()));
        let full = root.join(&dir);
        fs::create_dir_all(&full).map_err(|e| Error::io("create directory", &full, e))?;
        Ok(Stage { dir, full })
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        zan_fs::clean_dir(&self.full);
    }
}

/// Move each file in `from` to the same place in `to`, over a file that is
/// there. It is no error if there is no `from`.
fn move_files(from: &Path, to: &Path) -> Result<(), Error> {
    let entries = match fs::read_dir(from) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::io("read", from, e)),
    };
    fs::create_dir_all(to).map_err(|e| Error::io("create directory", to, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| Error::io("read", from, e))?;
        let (old, new) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type().map_err(|e| Error::io("read", &old, e))?;
        if kind.is_dir() {
            move_files(&old, &new)?;
        } else {
            zan_fs::rename(&old, &new).map_err(|e| Error::io("write", &new, e))?;
        }
    }
    Ok(())
}

impl Unpacker {
    /// A new [`Stage`] for each moved package that has a module in `items`.
    fn stages<'a>(&self, items: &'a [Item]) -> Result<BTreeMap<&'a Path, Stage>, Error> {
        let mut stages = BTreeMap::new();
        for item in items {
            if let Some(package) = &item.package
                && !item.in_mathlib
                && self.moved.contains_key(package)
                && !stages.contains_key(package.as_path())
            {
                stages.insert(package.as_path(), Stage::new(&self.root, package)?);
            }
        }
        Ok(stages)
    }

    /// The JSON list that `leantar -j -` reads.
    fn config(&self, items: &[Item], stages: &BTreeMap<&Path, Stage>) -> String {
        let list: Vec<serde_json::Value> = items
            .iter()
            .map(|item| {
                let file = item.file.to_string_lossy().into_owned();
                if item.in_mathlib {
                    serde_json::json!({
                        "file": file,
                        "base": self.mathlib_dir.to_string_lossy(),
                    })
                } else if let Some(package) = &item.package
                    && let Some(stage) = stages.get(package.as_path())
                {
                    serde_json::json!({
                        "file": file,
                        "base": stage.dir.to_string_lossy(),
                    })
                } else {
                    serde_json::Value::String(file)
                }
            })
            .collect();
        serde_json::Value::Array(list).to_string()
    }

    /// Unpack one batch of files with one process of the program
    /// `leantar`. `again` passes `-f` also without [`Unpacker::force`],
    /// for a batch on which another `leantar` failed.
    pub(crate) fn run(&self, leantar: &Path, again: bool, items: &[Item]) -> Result<(), Error> {
        if items.is_empty() {
            return Ok(());
        }
        let stages = self.stages(items)?;
        let mut command = Command::new(leantar);
        if self.force || again {
            command.arg("-f");
        }
        command
            .args(["-x", "--delete-corrupted", "-j", "-"])
            .env("RAYON_NUM_THREADS", self.threads.max(1).to_string())
            .current_dir(&self.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        let mut child = command.spawn().map_err(|e| Error::io("run", leantar, e))?;
        let config = self.config(items, &stages);
        let written = child
            .stdin
            .take()
            .map(|mut stdin| stdin.write_all(config.as_bytes()));
        // Only a process that does not start gives the operation `run`
        // (see `Job::unpack_batch`).
        let status = child
            .wait()
            .map_err(|e| Error::io("wait for", leantar, e))?;
        if !status.success() {
            return Err(Error::Leantar {
                status: status.to_string(),
                files: items.len(),
            });
        }
        if let Some(Err(e)) = written {
            return Err(Error::io("write to", leantar, e));
        }
        for (package, stage) in &stages {
            if let Some(inside) = self.moved.get(*package) {
                move_files(&stage.full.join(inside), &self.root.join(package))?;
            }
        }
        #[cfg(unix)]
        self.open(items);
        Ok(())
    }

    /// Let other users read the build files of `items`, see [`crate::modes`].
    #[cfg(unix)]
    fn open(&self, items: &[Item]) {
        let modules = items.iter().map(|item| {
            let package = match &item.package {
                Some(package) => self.root.join(package),
                None if item.in_mathlib => self.root.join(&self.mathlib_dir),
                None => self.root.clone(),
            };
            (package, item.module.clone())
        });
        crate::modes::open(&self.root, modules);
    }

    /// Unpack the files that come from `items` until the channel closes.
    ///
    /// Each of the `processes` threads takes the files that wait, up to
    /// [`MAX_BATCH`], and gives them to `work`, which runs one `leantar`
    /// for them with [`Unpacker::run`]. After the first failure, zan drops
    /// the files that come later and gives the error.
    ///
    /// One `leantar` uses a few cores at most, so on a machine with many
    /// cores some processes side by side unpack Mathlib much faster than
    /// one process with many threads.
    pub(crate) fn pipeline(
        &self,
        first: Option<Item>,
        items: Receiver<Item>,
        work: &(dyn Fn(&[Item]) -> Result<(), Error> + Sync),
    ) -> Result<(), Error> {
        let items = Mutex::new((first, items));
        let failure = Mutex::new(None);
        thread::scope(|scope| {
            for _ in 0..self.processes.max(1) {
                scope.spawn(|| {
                    while let Some(batch) = next_batch(&items) {
                        if lock(&failure).is_some() {
                            continue;
                        }
                        if let Err(e) = work(&batch) {
                            lock(&failure).get_or_insert(e);
                        }
                    }
                });
            }
        });
        failure
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .map_or(Ok(()), Err)
    }
}

/// Wait for the next file, and take the files that wait after it, up to
/// [`MAX_BATCH`]. A file that the caller took from the channel before
/// comes first. This gives `None` when the channel is closed and empty.
fn next_batch(items: &Mutex<(Option<Item>, Receiver<Item>)>) -> Option<Vec<Item>> {
    let mut guard = lock(items);
    let (taken, items) = &mut *guard;
    let first = match taken.take() {
        Some(item) => item,
        None => items.recv().ok()?,
    };
    let mut batch = vec![first];
    batch.extend(items.try_iter().take(MAX_BATCH - 1));
    Some(batch)
}

/// Lock `mutex`. A thread that panicked does not leave bad data here, so
/// the lock is still good.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magic_and_hash() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ltar");
        let mut bytes = b"LTR3".to_vec();
        bytes.extend_from_slice(&0x0123_4567_89ab_cdefu64.to_le_bytes());
        bytes.extend_from_slice(b"rest");
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(ltar_dep_hash(&path), Some(0x0123_4567_89ab_cdef));
        std::fs::write(&path, b"<html>xxxxxxxxx").unwrap();
        assert_eq!(ltar_dep_hash(&path), None);
        assert!(!is_ltar(b"LT"));
    }

    #[test]
    fn each_format_version_is_an_ltar_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ltar");
        for magic in [b"LTAR", b"LTR2", b"LTR3"] {
            let mut bytes = magic.to_vec();
            bytes.extend_from_slice(&7u64.to_le_bytes());
            assert!(is_ltar(&bytes), "{magic:?}");
            std::fs::write(&path, &bytes).unwrap();
            assert_eq!(ltar_dep_hash(&path), Some(7), "{magic:?}");
        }
        assert!(!is_ltar(b"LTR5\0\0\0\0\0\0\0\0"));
    }

    #[test]
    fn version_4_has_a_flag_before_the_hash() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ltar");
        let mut bytes = b"LTR4\x01".to_vec();
        bytes.extend_from_slice(&7u64.to_le_bytes());
        bytes.extend_from_slice(b"./a.trace\0");
        assert!(is_ltar(&bytes));
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(ltar_dep_hash(&path), Some(7));
        // `leantar -s` writes flag 0 and no hash; the path comes next.
        std::fs::write(&path, b"LTR4\x00./.lake/build/lib/lean/A.trace\0").unwrap();
        assert_eq!(ltar_dep_hash(&path), None);
        // A flag 1 with the hash cut short.
        std::fs::write(&path, b"LTR4\x01\x07\0\0\0\0\0\0").unwrap();
        assert_eq!(ltar_dep_hash(&path), None);
    }

    #[test]
    fn trace_hash() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.trace");
        std::fs::write(&path, r#"{"depHash": "00000000000000ff", "inputs": []}"#).unwrap();
        assert_eq!(trace_dep_hash(&path), Some(255));
        std::fs::write(&path, "{}").unwrap();
        assert_eq!(trace_dep_hash(&path), None);
    }

    #[test]
    fn config_uses_a_base_for_mathlib_files() {
        let unpacker = Unpacker {
            root: PathBuf::from("."),
            mathlib_dir: PathBuf::from(".lake/packages/mathlib"),
            moved: BTreeMap::new(),
            force: false,
            processes: 1,
            threads: 1,
        };
        let items = [
            Item {
                file: PathBuf::from("/c/a.ltar"),
                in_mathlib: true,
                module: "Mathlib.A".to_owned(),
                package: None,
                incomplete: false,
            },
            Item {
                file: PathBuf::from("/c/b.ltar"),
                in_mathlib: false,
                module: "B".to_owned(),
                package: None,
                incomplete: false,
            },
        ];
        assert_eq!(
            unpacker.config(&items, &BTreeMap::new()),
            r#"[{"file":"/c/a.ltar","base":".lake/packages/mathlib"},"/c/b.ltar"]"#
        );
    }

    /// A `leantar` that copies its input to a new file in `dir`, and that
    /// fails if `dir/fail` exists.
    #[cfg(unix)]
    fn fake_leantar(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let leantar = dir.join("leantar");
        std::fs::write(
            &leantar,
            format!(
                "#!/bin/sh\n[ -e '{d}/fail' ] && exit 1\ncat > \"$(mktemp '{d}/out.XXXXXX')\"\n",
                d = dir.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&leantar, std::fs::Permissions::from_mode(0o755)).unwrap();
        leantar
    }

    #[cfg(unix)]
    fn send(count: usize) -> Receiver<Item> {
        let (sender, receiver) = std::sync::mpsc::channel();
        for i in 0..count {
            sender
                .send(Item {
                    file: PathBuf::from(format!("{i}.ltar")),
                    in_mathlib: false,
                    module: format!("M{i}"),
                    package: None,
                    incomplete: false,
                })
                .unwrap();
        }
        receiver
    }

    #[cfg(unix)]
    #[test]
    fn processes_share_the_files() {
        let dir = tempfile::tempdir().unwrap();
        let leantar = fake_leantar(dir.path());
        let unpacker = Unpacker {
            root: dir.path().to_path_buf(),
            mathlib_dir: PathBuf::from("m"),
            moved: BTreeMap::new(),
            force: false,
            processes: 4,
            threads: 2,
        };
        let batches = Mutex::new(Vec::new());
        unpacker
            .pipeline(None, send(1000), &|batch| {
                unpacker.run(&leantar, false, batch)?;
                lock(&batches).push(batch.len());
                Ok(())
            })
            .unwrap();
        let batches = batches.into_inner().unwrap();
        assert_eq!(batches.iter().sum::<usize>(), 1000);
        assert!(batches.iter().all(|&n| n <= MAX_BATCH), "{batches:?}");
        // Each file went to exactly one leantar.
        let mut seen = Vec::new();
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let path = entry.unwrap().path();
            if path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("out.")
            {
                let text = std::fs::read_to_string(&path).unwrap();
                let list: Vec<String> = serde_json::from_str(&text).unwrap();
                seen.extend(list);
            }
        }
        seen.sort();
        let mut want: Vec<String> = (0..1000).map(|i| format!("{i}.ltar")).collect();
        want.sort();
        assert_eq!(seen, want);
    }

    #[cfg(unix)]
    #[test]
    fn a_failure_drops_the_other_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("fail"), "").unwrap();
        let leantar = fake_leantar(dir.path());
        let unpacker = Unpacker {
            root: dir.path().to_path_buf(),
            mathlib_dir: PathBuf::from("m"),
            moved: BTreeMap::new(),
            force: false,
            processes: 3,
            threads: 1,
        };
        let done = Mutex::new(0);
        let e = unpacker
            .pipeline(None, send(600), &|batch| {
                unpacker.run(&leantar, false, batch)?;
                *lock(&done) += batch.len();
                Ok(())
            })
            .unwrap_err();
        assert!(matches!(e, Error::Leantar { .. }), "{e:?}");
        assert_eq!(done.into_inner().unwrap(), 0);
    }
}
