//! Build trees that projects clone.
//!
//! With the link mode `clone`, projects with the same Mathlib share the
//! data of their build files through copy-on-write clones (Btrfs, XFS and
//! APFS). A clone is a file of its own: a write or a `chmod` in one
//! project never changes the store or another project.
//!
//! The first project unpacks the `.ltar` files as with `copy`. When it is
//! complete, zan only writes its path to `<id>.source` next to the tree.
//! The path is a hint only: if the project is gone or belongs to another
//! user, the next project unpacks as with `copy`. The second project
//! makes the tree `mathlib-clone-trees-v1/<id>` from it: zan clones the
//! build files of each module of the first project into a new directory
//! in `tmp/`, and then hashes the clones, not the files of the first
//! project, and compares them with the trace. The trace must be the one of
//! the `.ltar` file of the module: it has the `depHash` in the header of
//! that file, or the digest in the record of the first project (see
//! [`crate::proof`]). A module that fails, or that the first project does
//! not have, comes from its `.ltar` file, which zan downloads if it is not
//! in the cache. Then zan writes the record of the tree and [`LIST`],
//! renames the tree into place and writes the marker last.
//!
//! Before each use, zan compares the tree with [`LIST`]: the names, the
//! sizes and the change times (`ctime`) of all files. A clone does not
//! change the `ctime` of its source. A write, a rename or a `chmod` does,
//! and a program cannot set it back. A tree that differs is not used. zan
//! removes it and makes it again from the project in `<id>.source`, or
//! unpacks into the project if that project is gone. Then zan clones the
//! files of each module into the project, the trace last. The project gets
//! the record of the tree too, so a later `get` needs no `.ltar` file.
//!
//! zan tries one clone into the project first. If the file system has no
//! clones, or the store is on another file system, zan unpacks into the
//! project as with `copy`. A clone that fails later becomes a copy.

use std::collections::{BTreeSet, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use zan_imports::Name;
use zan_store::{SharedDir, Store};

use crate::error::Error;
use crate::hash::{Hashes, ltar_name, module_path};
use crate::parallel;
use crate::project::{LIB_DIR, Project};
use crate::proof::{Digest, Digests, Record};
use crate::tree::{self, Linked, ProjectLock, Shared};
use crate::unchecked::{self, EXTENSIONS};
use crate::unpack::{dep_hash, ltar_dep_hash, read_trace, trace_dep_hash};
use crate::verify::IR_DIR;
use crate::{Event, Options};

/// The file at the root of a tree that lists its files, each with its
/// size and change time. zan writes it last, before the marker.
pub(crate) const LIST: &str = "zan-clone-list";

/// The first line of [`LIST`].
const LIST_HEADER: &str = "zan clone list v1\n";

/// The file in the bucket that the clone probe clones. A clone of an empty
/// file can work where a clone of data does not, so it has one block.
const PROBE: &str = "clone-probe";

/// The size of [`PROBE`].
const PROBE_BYTES: usize = 4096;

/// The threads that clone the files into the project.
const CLONE_THREADS: usize = 8;

/// What the temporary name of a cloned build directory has after `build`.
const TEMP: &str = ".zan-clone";

/// The tree of clones for one project.
#[derive(Debug)]
pub(crate) struct Plan {
    /// The tree in the store.
    pub(crate) dir: SharedDir,
    /// Each module with its package directory, relative to the project.
    modules: Vec<(Name, PathBuf)>,
    /// The hash of each module of [`Plan::modules`], in the same order.
    hashes: Vec<u64>,
    /// The text of the marker.
    marker: String,
}

/// The tree of clones for `project`, or why zan does not use one. The
/// reason is a note for `-v`.
pub(crate) fn plan(
    project: &Project,
    options: &Options,
    shared: &Shared<'_>,
    hashes: &Hashes,
) -> Result<Plan, String> {
    let full = tree::full_modules(project, options, hashes)?;
    let id = full.id(&shared.toolchain, project);
    let marker = full.marker(&shared.toolchain, project);
    let dir = shared.store.shared_dir(zan_store::MATHLIB_CLONE_TREES, &id);
    probe(shared.store, project)?;
    Ok(Plan {
        dir,
        modules: full.modules,
        hashes: hashes.modules.iter().map(|module| module.hash).collect(),
        marker,
    })
}

/// Clone a file from the bucket of the trees into the Mathlib package of
/// the project. A failure is the reason not to use a tree.
fn probe(store: &Store, project: &Project) -> Result<(), String> {
    let bucket = store.root().join(zan_store::MATHLIB_CLONE_TREES);
    let source = bucket.join(PROBE);
    let target_dir = project.root().join(project.mathlib_dir()).join(".lake");
    let target = target_dir.join(format!("zan-clone-probe-{}", std::process::id()));
    let ready = fs::create_dir_all(&bucket).and_then(|()| {
        if fs::metadata(&source).is_ok_and(|meta| meta.len() == PROBE_BYTES as u64) {
            Ok(())
        } else {
            zan_fs::write_atomic(&source, &[b'z'; PROBE_BYTES]).map_err(io::Error::from)
        }
    });
    let why = if let Err(e) = ready {
        format!("zan cannot write {}: {e}", source.display())
    } else if let Err(e) = fs::create_dir_all(&target_dir) {
        format!("zan cannot write {}: {e}", target_dir.display())
    } else {
        zan_fs::clean_file(&target);
        let cloned = zan_fs::LinkMode::Clone.link(&source, &target);
        zan_fs::clean_file(&target);
        match cloned.map_err(io::Error::from) {
            Ok(()) => return Ok(()),
            Err(e) => match e.kind() {
                io::ErrorKind::CrossesDevices => {
                    "the store and the project are on different file systems".to_owned()
                }
                io::ErrorKind::Unsupported => {
                    "the file system of the project has no clones".to_owned()
                }
                _ => format!(
                    "a clone from {} to {} failed: {e}",
                    source.display(),
                    target.display()
                ),
            },
        }
    };
    Err(format!("{why}, so zan unpacks into the project"))
}

impl Plan {
    /// The tree has a marker, and the marker is the one of this plan.
    pub(crate) fn complete(&self) -> bool {
        self.dir.marker().as_deref() == Some(self.marker.as_bytes())
    }

    /// The text of the marker, for [`zan_store::SharedBuild::publish`].
    pub(crate) fn marker(&self) -> &[u8] {
        self.marker.as_bytes()
    }

    /// Each module with its package directory, relative to the project.
    pub(crate) fn modules(&self) -> &[(Name, PathBuf)] {
        &self.modules
    }

    /// The files of the tree, if it is complete and has the files of its
    /// [`LIST`], with the same sizes and change times. zan reads only the
    /// metadata of the files.
    pub(crate) fn usable(&self) -> Option<HashSet<PathBuf>> {
        if !self.complete() {
            return None;
        }
        let root = self.dir.path();
        let want = fs::read(root.join(LIST)).ok()?;
        let (text, files) = listing(root).ok()?;
        (text.as_bytes() == want.as_slice()).then_some(files)
    }

    /// The file that names the project with the files for the tree.
    fn source_path(&self) -> PathBuf {
        let mut path = self.dir.path().as_os_str().to_owned();
        path.push(".source");
        PathBuf::from(path)
    }

    /// The project that an earlier `get` unpacked the same modules into,
    /// if it is still there and it is not `project`. This is a hint only:
    /// the check of the clones decides which files zan takes. A hint or a
    /// project of another user, or a project that is a symbolic link, is
    /// not used.
    pub(crate) fn source(&self, project: &Project) -> Option<PathBuf> {
        let path = self.source_path();
        let meta = fs::symlink_metadata(&path).ok()?;
        if !meta.is_file() || !zan_fs::is_mine(&meta) {
            return None;
        }
        let text = fs::read_to_string(&path).ok()?;
        let source = PathBuf::from(text.trim_end_matches('\n'));
        let mine = std::path::absolute(project.root()).ok()?;
        if !source.is_absolute() || source == mine {
            return None;
        }
        let root = fs::symlink_metadata(&source).ok()?;
        (root.is_dir() && zan_fs::is_mine(&root) && source.join(project.mathlib_dir()).is_dir())
            .then_some(source)
    }

    /// Note that `project` has the files for the tree. A failure only
    /// means that the next project unpacks too.
    /// The hint of another user stays as it is.
    pub(crate) fn note_source(&self, project: &Project) {
        let path = self.source_path();
        if fs::symlink_metadata(&path).is_ok_and(|meta| !zan_fs::is_mine(&meta)) {
            return;
        }
        if let Ok(root) = std::path::absolute(project.root()) {
            let mut text = root.into_os_string().into_encoded_bytes();
            text.push(b'\n');
            let _ = zan_fs::write_atomic(&path, &text);
        }
    }
}

/// Take the lock of the tree: shared to clone it, exclusive to build it.
/// `report` gets [`Event::WaitingForTree`] when another process holds it.
pub(crate) fn lock(
    plan: &Plan,
    exclusive: bool,
    report: &(dyn Fn(Event) + Sync),
) -> Result<zan_fs::LockFile, Error> {
    let wait = |pid| report(Event::WaitingForTree { pid });
    let locked = if exclusive {
        plan.dir.lock_exclusive(wait)
    } else {
        plan.dir.lock_shared(wait)
    };
    locked.map_err(Error::Store)
}

/// The text of [`LIST`] for the tree at `root`, and its files. Each line
/// has the size, the change time and the path, with `/`, sorted by path.
/// [`LIST`] itself is not in it. The walk reads only the names, and
/// [`CLONE_THREADS`] threads read the metadata.
fn listing(root: &Path) -> io::Result<(String, HashSet<PathBuf>)> {
    let mut found = Vec::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        for entry in fs::read_dir(root.join(&rel))? {
            let entry = entry?;
            let path = rel.join(entry.file_name());
            let kind = entry.file_type()?;
            if kind.is_dir() {
                stack.push(path);
            } else if path != Path::new(LIST) {
                found.push((slashes(&path), path, kind.is_file()));
            }
        }
    }
    found.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let chunks: Vec<&[(String, PathBuf, bool)]> = found.chunks(512).collect();
    let stamps = parallel::map(&chunks, CLONE_THREADS, |chunk| {
        chunk
            .iter()
            .map(|(_, path, is_file)| {
                // A symbolic link or another kind of file has no place in
                // a tree, so it gets a text that no list has.
                if *is_file {
                    fs::symlink_metadata(root.join(path)).map(|meta| stamp(&meta))
                } else {
                    Ok("-".to_owned())
                }
            })
            .collect::<io::Result<Vec<String>>>()
    });
    let mut all = Vec::with_capacity(found.len());
    for chunk in stamps {
        all.extend(chunk?);
    }
    let mut text = String::from(LIST_HEADER);
    let mut files = HashSet::with_capacity(found.len());
    for ((name, path, _), stamp) in found.into_iter().zip(all) {
        let _ = writeln!(text, "{stamp}\t{name}");
        files.insert(path);
    }
    Ok((text, files))
}

/// The size and the change time of a file, for its line in [`LIST`].
#[cfg(unix)]
fn stamp(meta: &fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    format!("{}\t{}.{:09}", meta.len(), meta.ctime(), meta.ctime_nsec())
}

/// The size of a file and the time of its last write, for its line in
/// [`LIST`]. zan makes no clone tree on such a system.
#[cfg(not(unix))]
fn stamp(meta: &fs::Metadata) -> String {
    let time = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |time| time.as_nanos());
    format!("{}\t{time}", meta.len())
}

/// The path with `/` between its parts.
fn slashes(path: &Path) -> String {
    path.iter()
        .map(|part| part.to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Write [`LIST`] into the tree at `root`.
pub(crate) fn write_list(root: &Path) -> Result<(), Error> {
    let (text, _) = listing(root).map_err(|e| Error::io("read", root, e))?;
    let path = root.join(LIST);
    fs::write(&path, text).map_err(|e| Error::io("write", &path, e))
}

/// The project that gives the files for a tree. zan reads a file in it
/// only if the file and each directory above it, up to the root of the
/// project, are no symbolic links.
struct Source<'a> {
    /// The root of the project.
    root: &'a Path,
    /// The directories, relative to the root, that are no symbolic links.
    plain: Mutex<HashSet<PathBuf>>,
}

impl Source<'_> {
    /// The file at `rel` is a plain file, inside the project.
    fn has(&self, rel: &Path) -> bool {
        let mut dirs: Vec<&Path> = rel
            .ancestors()
            .skip(1)
            .filter(|dir| !dir.as_os_str().is_empty())
            .collect();
        dirs.reverse();
        for dir in dirs {
            if self
                .plain
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(dir)
            {
                continue;
            }
            if !fs::symlink_metadata(self.root.join(dir)).is_ok_and(|meta| meta.is_dir()) {
                return false;
            }
            self.plain
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(dir.to_owned());
        }
        fs::symlink_metadata(self.root.join(rel)).is_ok_and(|meta| meta.is_file())
    }
}

/// What [`fill`] did.
#[derive(Debug, Default)]
pub(crate) struct Filled {
    /// The digests of the modules whose clones passed the check.
    pub(crate) digests: Digests,
    /// The modules to unpack into the tree: the source has no complete
    /// files for them, or their clones failed the check.
    pub(crate) unpack: HashSet<Name>,
}

/// Clone the build files of each module of `plan` from the project at
/// `source` into the new tree at `tree`, and check the clones.
///
/// # Errors
///
/// A clone that fails for another reason than a missing file, for example
/// when the source is on another file system or the disk is full. Then
/// the tree is not usable, and zan unpacks into the project.
pub(crate) fn fill(
    source: &Path,
    tree: &Path,
    plan: &Plan,
    cache_dir: &Path,
    jobs: usize,
) -> Result<Filled, Error> {
    let items: Vec<(&(Name, PathBuf), u64)> = plan
        .modules
        .iter()
        .zip(plan.hashes.iter().copied())
        .collect();
    let record = Record::read(source);
    let source = Source {
        root: source,
        plain: Mutex::new(HashSet::new()),
    };
    let results = parallel::map(&items, jobs, |((name, package), hash)| {
        let want = Want {
            dep_hash: ltar_dep_hash(&cache_dir.join(ltar_name(*hash))),
            digest: record.line(&name.to_string(), *hash),
        };
        fill_module(&source, tree, name, package, &want)
    });
    let mut filled = Filled::default();
    for (((name, _), _), result) in items.iter().zip(results) {
        if let Some(digest) = result? {
            filled.digests.insert(name.to_string(), digest);
        } else {
            filled.unpack.insert(name.clone());
        }
    }
    Ok(filled)
}

/// What the trace of a module must have, so that its build files are the
/// files of the `.ltar` file. With neither of the two, nothing ties the
/// trace to the `.ltar` file.
struct Want<'a> {
    /// The `depHash` in the header of the `.ltar` file, if zan has it.
    dep_hash: Option<u64>,
    /// The digest in the record of the source (see [`crate::proof`]).
    digest: Option<&'a str>,
}

impl Want<'_> {
    /// `digest` is as this says.
    fn is(&self, digest: &Digest) -> bool {
        (self.dep_hash.is_some() || self.digest.is_some())
            && self.dep_hash.is_none_or(|want| want == digest.dep_hash)
            && self.digest.is_none_or(|want| want == digest.text)
    }
}

/// Clone the trace of one module and the files that it names from
/// `source` into `tree`, and check the clones. The result is `None` if
/// the module must come from its `.ltar` file. Then the tree has no file
/// of the module.
///
/// zan checks the clones, not the source:
/// - The trace must parse, name at least one file and be as in `want`. zan
///   does not compare its other fields, such as the log of the build.
/// - Each file that the trace names must be in the source, have a kind of
///   [`EXTENSIONS`] and hash to its value in the trace.
/// - Each of these files must have a `.hash` file with exactly the text
///   that Lake writes for that value (see [`exact`]).
fn fill_module(
    source: &Source<'_>,
    tree: &Path,
    name: &Name,
    package: &Path,
    want: &Want<'_>,
) -> Result<Option<Digest>, Error> {
    let trace = package.join(LIB_DIR).join(module_path(name, "trace"));
    // The project can have another Mathlib now. Then zan clones nothing.
    let have = trace_dep_hash(&source.root.join(&trace));
    if have.is_none() || want.dep_hash.is_some_and(|want| have != Some(want)) {
        return Ok(None);
    }
    if !clone_new(source, &trace, tree)? {
        return Ok(None);
    }
    let module = name.to_string();
    let discard = || unchecked::remove_module(&tree.join(package), &module).map(|()| None);
    let Some(json) = read_trace(&tree.join(&trace)) else {
        return discard();
    };
    let outputs = match json.get("outputs").map(zan_trace::output_artifacts) {
        Some(Ok(Some(outputs))) if !outputs.is_empty() => outputs,
        // The trace names no file, so zan cannot check the files.
        _ => return discard(),
    };
    let Some(digest) = dep_hash(&json)
        .map(|dep_hash| Digest::new(dep_hash, &outputs))
        .filter(|digest| want.is(digest))
    else {
        return discard();
    };
    for (_, artifact) in outputs {
        // A file of another kind would stay in the tree when the module
        // is discarded, so zan takes only the kinds that it can remove.
        if !EXTENSIONS.contains(&artifact.ext.as_str()) {
            return discard();
        }
        let file = module_path(name, &artifact.ext);
        // Lake puts C files in `ir` and the other files in `lib/lean`.
        let mut places = [LIB_DIR, IR_DIR];
        if artifact.ext == "c" || artifact.ext == "bc" {
            places.reverse();
        }
        let mut found = None;
        for place in places {
            let rel = package.join(place).join(&file);
            if clone_new(source, &rel, tree)? {
                found = Some(rel);
                break;
            }
        }
        let Some(rel) = found else {
            return discard();
        };
        let hash = hash_path(&rel);
        if !clone_new(source, &hash, tree)? {
            return discard();
        }
        // The check reads the clones. A change of the source after the
        // clone does not change them.
        let exact = exact(&tree.join(&rel), &tree.join(&hash), artifact.hash)
            .map_err(|e| Error::io("read", &tree.join(&rel), e))?;
        if !exact {
            return discard();
        }
    }
    Ok(Some(digest))
}

/// The path of the `.hash` file of the build file at `path`.
fn hash_path(path: &Path) -> PathBuf {
    let mut hash = path.as_os_str().to_owned();
    hash.push(".hash");
    PathBuf::from(hash)
}

/// The clone at `file` and the clone of its `.hash` file at `hash` have
/// the bytes that an unpack writes for a build file whose hash in the
/// trace is `want`. The bytes of the file must hash to `want`, with no
/// change of line ends. The `.hash` file must have exactly the 16
/// lowercase hex digits of `want`, as Lake writes them. A missing file, a
/// `.hash` file that Lake cannot read, and any other text fail. A module
/// that fails comes from its `.ltar` file.
///
/// # Errors
///
/// An error other than a missing file.
fn exact(file: &Path, hash: &Path, want: zan_hash::Hash) -> io::Result<bool> {
    let read = |path: &Path| match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    };
    let Some(bytes) = read(file)? else {
        return Ok(false);
    };
    if zan_hash::Hash::of_bytes(&bytes) != want {
        return Ok(false);
    }
    let text = read(hash)?;
    Ok(text.as_deref() == Some(zan_trace::write_hash_file(want).as_bytes()))
}

/// Clone the file at `rel` in `source` to the new file at `rel` in `tree`.
/// The result is `false` if the source has no plain file there.
fn clone_new(source: &Source<'_>, rel: &Path, tree: &Path) -> Result<bool, Error> {
    if !source.has(rel) {
        return Ok(false);
    }
    let (from, to) = (source.root.join(rel), tree.join(rel));
    let (from, to) = (from.as_path(), to.as_path());
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).map_err(|e| Error::io("create", parent, e))?;
    }
    match zan_fs::LinkMode::Clone
        .link(from, to)
        .map_err(io::Error::from)
    {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound && !from.exists() => Ok(false),
        // A trace can name one file two times.
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(true),
        Err(e) => Err(Error::io("clone", from, e)),
    }
}

/// Clone the build files of the tree of `plan` into the project.
///
/// `files` are the files of the tree, from [`Plan::usable`]. A module
/// whose trace has the `depHash` of the tree's trace, and whose files are
/// in the project with the sizes of the tree, stays as it is. A module of
/// `changed` has a wrong file in the project and never stays. For each
/// other module, zan removes the trace and the build files, clones the
/// build files and clones the trace last. If zan stops in between, the
/// module has no trace that zan can read, and the next `get` clones or
/// unpacks it again. A module whose directories zan just made has nothing
/// to remove. On macOS a package with no build directory in the
/// project gets its whole build directory with one `clonefile`. The
/// caller holds the lock of the project.
pub(crate) fn clone_into(
    project: &Project,
    plan: &Plan,
    files: &HashSet<PathBuf>,
    changed: &HashSet<u64>,
    threads: usize,
    _lock: &ProjectLock,
) -> Result<Linked, Error> {
    let tree = plan.dir.path();
    let root = project.root();
    let whole = clone_packages(tree, root, &plan.modules)?;
    let dirs: BTreeSet<&Path> = files
        .iter()
        .filter(|file| !whole.iter().any(|package| file.starts_with(package)))
        .filter_map(|file| file.parent())
        .collect();
    let mut fresh = HashSet::new();
    for dir in dirs {
        if make_dir(&root.join(dir))? {
            fresh.insert(dir);
        }
    }
    let (done, single): (Vec<_>, Vec<_>) = plan
        .modules
        .iter()
        .zip(&plan.hashes)
        .partition(|((_, package), _)| whole.contains(package));
    let jobs = CLONE_THREADS.min(threads.max(1));
    let results = parallel::map(&single, jobs, |((name, package), hash)| {
        let old = if is_fresh(&fresh, name, package) {
            Old::Absent
        } else if changed.contains(hash) {
            Old::Wrong
        } else {
            Old::Unknown
        };
        clone_module(tree, root, files, (name, package), old)
    });
    let mut linked = Linked {
        linked: done.len(),
        up_to_date: 0,
    };
    for result in results {
        if result? {
            linked.linked += 1;
        } else {
            linked.up_to_date += 1;
        }
    }
    plan.dir.touch();
    Ok(linked)
}

/// What the project has of a module before zan clones it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Old {
    /// Nothing: zan just made the directories of the module.
    Absent,
    /// A wrong file, so no file stays.
    Wrong,
    /// zan has to look.
    Unknown,
}

/// Make the directory `path` with its parents. The result is `true` if it
/// was not there.
fn make_dir(path: &Path) -> Result<bool, Error> {
    let made = match fs::create_dir(path) {
        Ok(()) => return Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => true,
        Err(_) => false,
    };
    fs::create_dir_all(path).map_err(|e| Error::io("create", path, e))?;
    Ok(made)
}

/// zan made both directories with build files of the module, so there is no
/// old file to look for. A new project has about 140,000 names to look for,
/// and on a slow machine that takes a second.
fn is_fresh(fresh: &HashSet<&Path>, name: &Name, package: &Path) -> bool {
    [LIB_DIR, IR_DIR].iter().all(|build| {
        package
            .join(build)
            .join(module_path(name, "trace"))
            .parent()
            .is_some_and(|dir| fresh.contains(dir))
    })
}

/// Clone one module, given with its package, from `tree` into `root`. Files
/// that are in place stay if `old` allows it, and the result is then
/// `false`.
fn clone_module(
    tree: &Path,
    root: &Path,
    files: &HashSet<PathBuf>,
    (name, package): (&Name, &Path),
    old: Old,
) -> Result<bool, Error> {
    let trace = package.join(LIB_DIR).join(module_path(name, "trace"));
    if !files.contains(&trace) {
        let path = tree.join(&trace);
        return Err(Error::io(
            "read",
            &path,
            io::Error::new(io::ErrorKind::NotFound, "the tree has no trace"),
        ));
    }
    let mut mine = Vec::new();
    for ext in EXTENSIONS {
        for build in [LIB_DIR, IR_DIR] {
            let file = package.join(build).join(module_path(name, ext));
            let mut hash = file.clone().into_os_string();
            hash.push(".hash");
            for path in [file, PathBuf::from(hash)] {
                if files.contains(&path) {
                    mine.push(path);
                }
            }
        }
    }
    if old == Old::Unknown && in_place(tree, root, &trace, &mine) {
        return Ok(false);
    }
    if old != Old::Absent {
        unchecked::remove_module(&root.join(package), &name.to_string())?;
    }
    for file in &mine {
        clone_file(&tree.join(file), &root.join(file))?;
    }
    // A new trace has its mode before it has data, so a trace that zan can
    // read is right. A file with a temporary name could stay after a kill.
    clone_file(&tree.join(&trace), &root.join(&trace))?;
    Ok(true)
}

/// The module in the project has the files of the tree: its trace has the
/// `depHash` of the tree's trace, and each file of the tree is in the
/// project with the same size.
fn in_place(tree: &Path, root: &Path, trace: &Path, files: &[PathBuf]) -> bool {
    let Some(have) = trace_dep_hash(&root.join(trace)) else {
        return false;
    };
    trace_dep_hash(&tree.join(trace)) == Some(have)
        && files.iter().all(|file| {
            match (
                fs::symlink_metadata(root.join(file)),
                fs::metadata(tree.join(file)),
            ) {
                (Ok(mine), Ok(theirs)) => mine.is_file() && mine.len() == theirs.len(),
                _ => false,
            }
        })
}

/// Clone `from` to `to`, or copy it if the file system refuses the clone.
/// An old `to` is replaced.
fn clone_file(from: &Path, to: &Path) -> Result<(), Error> {
    let cloned = match zan_fs::clone_or_copy(from, to) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            zan_fs::remove_file(to).map_err(|e| Error::io("remove", to, e))?;
            zan_fs::clone_or_copy(from, to)
        }
        result => result,
    };
    cloned
        .map(drop)
        .map_err(|e| Error::io("clone", to, io::Error::from(e)))
}

/// On macOS, clone the whole build directory of each package of `modules`
/// from the tree into the project with one `clonefile`, if the project has
/// no build directory for the package yet. The clone goes to a temporary
/// name first and then is renamed into place, so the project never has a
/// half cloned directory. The result is the packages that got a clone. A
/// package with a build directory, or a clone that fails, gets its files
/// one by one.
fn clone_packages(
    tree: &Path,
    root: &Path,
    modules: &[(Name, PathBuf)],
) -> Result<HashSet<PathBuf>, Error> {
    let mut cloned = HashSet::new();
    if !cfg!(target_os = "macos") {
        return Ok(cloned);
    }
    let packages: BTreeSet<&PathBuf> = modules.iter().map(|(_, package)| package).collect();
    for package in packages {
        let from = tree.join(package).join(".lake/build");
        let to = root.join(package).join(".lake/build");
        let Some(parent) = to.parent() else {
            continue;
        };
        if !from.is_dir() || fs::symlink_metadata(&to).is_ok() {
            continue;
        }
        fs::create_dir_all(parent).map_err(|e| Error::io("create", parent, e))?;
        // A clone that stopped leaves its temporary name.
        let prefix = format!("build{TEMP}-");
        if let Ok(entries) = fs::read_dir(parent) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with(&prefix) {
                    zan_fs::clean_dir(entry.path());
                }
            }
        }
        let temp = parent.join(format!("{prefix}{}", std::process::id()));
        match zan_fs::clone_dir(&from, &temp) {
            Ok(()) => {
                zan_fs::rename(&temp, &to).map_err(|e| Error::io("rename", &temp, e))?;
                cloned.insert(package.clone());
            }
            Err(_) => zan_fs::clean_dir(&temp),
        }
    }
    Ok(cloned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_shows_each_change_of_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("staging");
        let file = root.join("a/b/C.olean");
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::write(&file, b"12345").unwrap();
        fs::write(root.join("a/D.trace"), b"{}").unwrap();
        write_list(&root).unwrap();
        // The rename of the tree into place changes no line.
        let place = dir.path().join("tree");
        fs::rename(&root, &place).unwrap();
        let (root, file) = (place.clone(), place.join("a/b/C.olean"));
        let text = fs::read_to_string(root.join(LIST)).unwrap();
        let names: Vec<(&str, &str)> = text
            .lines()
            .skip(1)
            .map(|line| {
                (
                    line.split_once('\t').unwrap().0,
                    line.rsplit_once('\t').unwrap().1,
                )
            })
            .collect();
        assert_eq!(names, [("2", "a/D.trace"), ("5", "a/b/C.olean")]);
        let (again, files) = listing(&root).unwrap();
        assert_eq!(again, text);
        assert_eq!(files.len(), 2);

        // Neither a clone of the file nor a read changes its line.
        let _ = zan_fs::clone_or_copy(&file, &dir.path().join("clone"));
        assert_eq!(listing(&root).unwrap().0, text);

        // A write of the same size shows, also with the old time.
        let time = fs::metadata(&file).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&file, b"54321").unwrap();
        let open = fs::File::options().write(true).open(&file).unwrap();
        open.set_modified(time).unwrap();
        drop(open);
        if cfg!(unix) {
            assert_ne!(listing(&root).unwrap().0, text);
        }
        fs::write(&file, b"1234").unwrap();
        assert_ne!(listing(&root).unwrap().0, text);
    }

    #[test]
    fn only_a_module_in_new_directories_has_no_old_files() {
        let dir = tempfile::tempdir().unwrap();
        let package = Path::new("p");
        let [lib, ir] = [LIB_DIR, IR_DIR].map(|build| package.join(build));
        // The top directory of the C files is there, the others are new.
        fs::create_dir_all(dir.path().join(&ir)).unwrap();
        let dirs = [lib.clone(), lib.join("A"), ir.clone(), ir.join("A")];
        let fresh: HashSet<&Path> = dirs
            .iter()
            .filter(|rel| make_dir(&dir.path().join(rel)).unwrap())
            .map(PathBuf::as_path)
            .collect();
        assert_eq!(fresh.len(), 3);
        assert!(is_fresh(&fresh, &Name::parse("A.B"), package));
        assert!(!is_fresh(&fresh, &Name::parse("A"), package));
        assert!(!is_fresh(&fresh, &Name::parse("A.B"), Path::new("q")));
        for rel in &dirs {
            assert!(!make_dir(&dir.path().join(rel)).unwrap());
        }
    }

    #[test]
    fn a_hash_file_must_have_exactly_the_text_of_lake() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("A.olean");
        let hash = dir.path().join("A.olean.hash");
        let want = zan_hash::Hash::of_bytes(b"olean");
        let text = zan_trace::write_hash_file(want);
        fs::write(&file, b"olean").unwrap();
        fs::write(&hash, &text).unwrap();
        assert!(exact(&file, &hash, want).unwrap());

        let other = zan_trace::write_hash_file(zan_hash::Hash::of_bytes(b"other"));
        let wrong: [(&str, Vec<u8>); 4] = [
            ("17 bytes", format!("{text}x").into_bytes()),
            ("8 bytes", text.as_bytes()[..8].to_vec()),
            ("empty", Vec::new()),
            ("16 digits of another value", other.into_bytes()),
        ];
        for (what, bytes) in wrong {
            assert_eq!(bytes.len() == 16, what.starts_with("16"), "{what}");
            fs::write(&hash, &bytes).unwrap();
            assert!(!exact(&file, &hash, want).unwrap(), "{what}");
        }

        fs::remove_file(&hash).unwrap();
        assert!(!exact(&file, &hash, want).unwrap(), "no .hash file");
        fs::write(&hash, &text).unwrap();
        fs::write(&file, b"olean, changed").unwrap();
        assert!(!exact(&file, &hash, want).unwrap(), "a changed file");
        fs::remove_file(&file).unwrap();
        assert!(!exact(&file, &hash, want).unwrap(), "no file");
    }

    #[cfg(unix)]
    #[test]
    fn a_source_file_behind_a_symbolic_link_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("p");
        let outside = dir.path().join("outside");
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(root.join("a/b/C.olean"), b"1").unwrap();
        fs::write(outside.join("D.olean"), b"2").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("a/out")).unwrap();
        std::os::unix::fs::symlink(outside.join("D.olean"), root.join("a/b/D.olean")).unwrap();
        let source = Source {
            root: &root,
            plain: Mutex::new(HashSet::new()),
        };
        assert!(source.has(Path::new("a/b/C.olean")));
        assert!(!source.has(Path::new("a/out/D.olean")));
        assert!(!source.has(Path::new("a/b/D.olean")));
        assert!(!source.has(Path::new("a/b/E.olean")));
    }
}
