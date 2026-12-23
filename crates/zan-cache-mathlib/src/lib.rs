//! Get the Mathlib build cache, as `lake exe cache get` does.
//!
//! Mathlib keeps the build files of each module in one `.ltar` file on
//! `cache.mathlib.org`. The name of the file is a hash of the source of the
//! module and of its imports. This crate computes the same hashes as
//! Mathlib's `cache` program, downloads the files that are not in the local
//! cache, and unpacks them with the `leantar` of the toolchain.
//!
//! zan downloads many files at the same time on one HTTP client. While
//! files arrive, some `leantar` processes side by side unpack the files
//! that arrived before they started. A file that is unpacked already,
//! because its trace has the hash in the `.ltar` header, is not unpacked
//! again.
//!
//! After the unpack, zan hashes the build files of each module that it
//! unpacked and compares them with the hashes in its trace (see
//! [`verify`]). For a module that fails, zan removes its files and its
//! `.ltar` file and downloads the file again. A second failure is an
//! error.
//!
//! After a `get` that leaves every file in place, zan writes a record of
//! the stamps of the files that the result depends on. [`fresh`] checks
//! this record, which takes a few stats per module instead of reading
//! each file.
//!
//! With [`Context::shared`], zan unpacks the files one time into a build
//! tree in the store and hard links the build files into the project (see
//! [`tree`]).
//!
//! The steps are public, so that other tools can use them:
//! [`hash::hash_modules`] gives the hashes, [`location::Settings`] gives
//! the URLs, and [`get`] does all of it.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

mod download;
mod error;
mod pack;
mod parallel;
mod stamp;
mod state;
mod unchecked;
mod unpack;

pub mod archives;
pub mod hash;
pub mod hash_list;
pub mod location;
pub mod needed;
pub mod project;
pub mod roots;
pub mod tree;
pub mod verify;

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::SystemTime;
use std::{fmt, thread};

use zan_imports::{Name, Part};

pub use download::MAX_FILE_SIZE;
pub use error::{Error, Mismatch};
pub use project::Project;
pub use tree::{First, Shared, TreeKind};
pub use unpack::{MAGICS, is_ltar, ltar_dep_hash, trace_dep_hash};

use crate::download::{Downloader, Fetched};
use crate::hash::{CACHE_ROOTS, Hashes, Module, ltar_name, module_path};
use crate::location::{CANONICAL_REPO, Location, Settings};
use crate::project::{LIB_DIR, MANIFEST, TOOLCHAIN};
use crate::stamp::Stamp;
use crate::state::Entry;
use crate::unchecked::Journal;
use crate::unpack::{Item, Unpacker};

/// What the user asks for.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Modules and paths, as `lake exe cache get` takes them. Empty means
    /// all of Mathlib.
    pub items: Vec<String>,
    /// Get only the modules that the files of the project import, with
    /// their imports (see [`needed`]). `items` must then be empty.
    pub needed: bool,
    /// Download each file again, also if it is in the cache.
    pub force_download: bool,
    /// Unpack each file again, also if the build files are there.
    pub force_unpack: bool,
    /// Unpack the files. Without this, zan only downloads them.
    pub unpack: bool,
    /// The GitHub repository of Mathlib, such as `me/mathlib4`. Without
    /// it, zan asks Git for the remote of the Mathlib checkout.
    pub repo: Option<String>,
    /// The package clones that have the files of their commit and no
    /// other change: the directory relative to the project, and the
    /// commit. A full `get` can then use the module hashes that it saved
    /// for these commits (see [`Context::hash_dir`]).
    pub clean: Vec<(PathBuf, String)>,
}

/// Where the files go and how zan gets them.
#[derive(Debug)]
pub struct Context<'a> {
    /// The HTTP client.
    pub client: &'a zan_http::Client,
    /// The directory of the `.ltar` files.
    pub cache_dir: PathBuf,
    /// A directory for temporary files on the same file system as
    /// `cache_dir`. Without it, zan puts them in `cache_dir`.
    pub staging: Option<PathBuf>,
    /// The `leantar` program of the toolchain.
    pub leantar: Leantar<'a>,
    /// The settings from the environment.
    pub settings: Settings,
    /// The directory of the saved module hashes. Without it, zan computes
    /// the hashes each time.
    pub hash_dir: Option<PathBuf>,
    /// Link the build files from a tree in the store. `None` unpacks into
    /// the project.
    pub shared: Option<Shared<'a>>,
}

/// The `leantar` program. Its path can come late: zan can install the
/// toolchain while the files download, and only the unpack needs it.
pub struct Leantar<'a> {
    path: OnceLock<Option<PathBuf>>,
    wait: Option<Box<dyn Fn() -> Option<PathBuf> + Send + Sync + 'a>>,
    failed: Option<Box<dyn Fn() -> bool + Send + Sync + 'a>>,
}

impl<'a> Leantar<'a> {
    /// The program at `path`.
    pub fn at(path: PathBuf) -> Self {
        Leantar {
            path: OnceLock::from(Some(path)),
            wait: None,
            failed: None,
        }
    }

    /// The program that `wait` gives. zan calls `wait` the first time it
    /// needs the program, on any thread, and only once. `None` means that
    /// there is no toolchain; then [`get`] gives [`Error::NoToolchain`].
    ///
    /// `failed` must not wait. It tells if `wait` will give `None`. When it
    /// does, [`get`] starts no more downloads, because it cannot unpack
    /// them.
    pub fn later(
        wait: impl Fn() -> Option<PathBuf> + Send + Sync + 'a,
        failed: impl Fn() -> bool + Send + Sync + 'a,
    ) -> Self {
        Leantar {
            path: OnceLock::new(),
            wait: Some(Box::new(wait)),
            failed: Some(Box::new(failed)),
        }
    }

    /// There is no program, or there will be none. This does not wait.
    pub fn failed(&self) -> bool {
        match self.path.get() {
            Some(path) => path.is_none(),
            None => self.failed.as_ref().is_some_and(|failed| failed()),
        }
    }

    /// The path, if it is known without a wait.
    pub fn known(&self) -> Option<&Path> {
        self.path.get()?.as_deref()
    }

    /// The path. This waits for the toolchain the first time.
    pub fn path(&self) -> Option<&Path> {
        self.path
            .get_or_init(|| self.wait.as_ref().and_then(|wait| wait()))
            .as_deref()
    }

    /// The path, as [`Leantar::path`]. When zan must wait for it, `report`
    /// gets [`Event::WaitingForToolchain`] before the wait and
    /// [`Event::ToolchainDone`] after it, so that the user sees the wait.
    fn reported(&self, report: &(dyn Fn(Event) + Sync)) -> Option<&Path> {
        if let Some(path) = self.path.get() {
            return path.as_deref();
        }
        report(Event::WaitingForToolchain);
        let path = self.path();
        report(Event::ToolchainDone);
        path
    }
}

impl fmt::Debug for Leantar<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.path.get() {
            Some(path) => f.debug_tuple("Leantar").field(path).finish(),
            None => f.write_str("Leantar(later)"),
        }
    }
}

/// Something that happened, for the progress display.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event {
    /// A message for the user that does not stop the command.
    Warning(String),
    /// A detail for the user who asks for more output.
    Detail(String),
    /// zan has the hashes. `cached` files are in the cache and
    /// `to_download` files are not.
    Hashed {
        /// The modules with a hash.
        modules: usize,
        /// The files in the local cache.
        cached: usize,
        /// The files to download.
        to_download: usize,
    },
    /// zan starts to download from these locations.
    Downloading {
        /// The root URLs, in the order that zan tries them.
        from: Vec<String>,
    },
    /// One more file is done: downloaded, missing or failed.
    Progress {
        /// The files that are done.
        done: usize,
        /// The files to download.
        total: usize,
        /// The bytes downloaded.
        bytes: u64,
    },
    /// The unpack waits for the toolchain, which zan installs.
    WaitingForToolchain,
    /// The wait for the toolchain is over. The install worked or failed.
    ToolchainDone,
    /// A `leantar` batch is done.
    Unpacked {
        /// The files in the batch.
        files: usize,
    },
    /// A detail for the user, for example why zan does not link a build
    /// tree. Show it only when the user asks for details.
    Note(String),
    /// Another process builds the tree that this `get` links, and zan waits
    /// for it.
    WaitingForTree {
        /// The process that holds the lock, if zan knows it.
        pid: Option<u32>,
    },
    /// Another process links or copies the build files of this project,
    /// and zan waits for it.
    WaitingForProject {
        /// The process that holds the lock, if zan knows it.
        pid: Option<u32>,
    },
}

/// What `get` did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Summary {
    /// The modules with a hash.
    pub modules: usize,
    /// The files that were in the local cache.
    pub cached: usize,
    /// The files that zan downloaded.
    pub downloaded: usize,
    /// The bytes that zan downloaded.
    pub bytes: u64,
    /// The files that no location has.
    pub missing: usize,
    /// The files that zan unpacked.
    pub unpacked: usize,
    /// The files that were unpacked already. With a build tree, the
    /// modules whose links were in place already.
    pub up_to_date: usize,
    /// For a get of the modules that the project needs: the modules that a
    /// get of all would have. `None` for other gets, and when the project
    /// imports no module of the cache.
    pub all: Option<usize>,
    /// For a get of the modules that the project needs: a digest of the
    /// hashes of its modules (see [`closure_digest`]). A cache of the
    /// build of the project can name the closure with it.
    pub closure: Option<u64>,
    /// The modules that zan linked from a build tree.
    pub linked: usize,
}

/// The FNV-1a hash of the sorted `hashes`, as little-endian bytes. The same
/// set of modules gives the same digest on each machine and in each
/// version of zan.
#[must_use]
pub fn closure_digest(hashes: impl IntoIterator<Item = u64>) -> u64 {
    let mut sorted: Vec<u64> = hashes.into_iter().collect();
    sorted.sort_unstable();
    sorted.dedup();
    let mut digest: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in sorted.iter().flat_map(|hash| hash.to_le_bytes()) {
        digest ^= u64::from(byte);
        digest = digest.wrapping_mul(0x0100_0000_01b3);
    }
    digest
}

/// The number of threads for hashing and for stats.
fn threads() -> usize {
    thread::available_parallelism().map_or(4, std::num::NonZero::get)
}

/// Check the record that the last [`get`] in `project` wrote. If the
/// options are the same and no file that the record names changed, there
/// is nothing to do, and this gives the summary of a `get` that finds
/// every file up to date.
///
/// This reads no source and no trace. It only stats the files that the
/// record names. A `get` with `items` or `needed`, or with
/// `force_download`, `force_unpack` or without `unpack`, has no record, so
/// it gives `None`.
///
/// `cache_dir` and `leantar` are the paths of [`Context`].
pub fn fresh(
    project: &Project,
    options: &Options,
    cache_dir: &Path,
    leantar: &Path,
) -> Option<Summary> {
    // A record from zan 0.0.6 or older comes with no list of archives.
    if !keeps_record(options) || !archives::exists(project.root()) {
        return None;
    }
    let key = record_key(project, cache_dir, leantar);
    let modules = usize::try_from(state::check(project.root(), &key, threads())?).ok()?;
    Some(Summary {
        modules,
        cached: modules,
        up_to_date: modules,
        ..Summary::default()
    })
}

/// A `get` with these options writes a record when it ends with every
/// file in place.
fn keeps_record(options: &Options) -> bool {
    options.items.is_empty()
        && !options.needed
        && options.unpack
        && !options.force_download
        && !options.force_unpack
}

/// The key of the record: the version of zan and the paths that the
/// result depends on.
fn record_key(project: &Project, cache_dir: &Path, leantar: &Path) -> Vec<u8> {
    state::key(&[
        project.root().as_os_str().as_encoded_bytes(),
        project.mathlib_dir().as_os_str().as_encoded_bytes(),
        cache_dir.as_os_str().as_encoded_bytes(),
        leantar.as_os_str().as_encoded_bytes(),
    ])
}

/// Get the cache for `project`: compute the hashes, download what is
/// missing, and unpack.
///
/// `report` gets the events. It can run on any thread.
///
/// If some downloads fail, zan still unpacks the files that it has, and
/// then gives [`Error::Download`]. If [`Leantar::failed`] says that there
/// will be no toolchain, zan starts no more downloads, keeps the files that
/// it has, and gives [`Error::NoToolchain`].
///
/// This always does the full work. Call [`fresh`] first to skip it when
/// nothing changed.
pub fn get(
    project: &Project,
    options: &Options,
    cx: &Context<'_>,
    report: &(dyn Fn(Event) + Sync),
) -> Result<Summary, Error> {
    // The stamps of the inputs come from before zan reads them, so that a
    // change while zan works shows in the next check.
    reset_record(project, options);
    let (started, inputs) = settled_inputs(project, keeps_record(options));
    project.check()?;
    let threads = threads();
    // A run that stopped before it checked the files that it unpacked left
    // a list of them. Their `.ltar` files are gone after this when they
    // failed, so this run downloads them again.
    unchecked::recover(project, &cx.cache_dir, threads, &|item, failed| {
        report(Event::Warning(format!(
            "An earlier run unpacked `{}` and stopped before the check. The file `{}` {}, so zan removed the files of the module.",
            item.module,
            failed.bad.path.display(),
            failed.why()
        )));
    })?;
    let Some((hashes, all)) = hash_roots(project, options, cx, threads, report)? else {
        return Ok(Summary::default());
    };
    warn_gaps(&hashes, report);

    fs::create_dir_all(&cx.cache_dir).map_err(|e| Error::io("create", &cx.cache_dir, e))?;
    if let Some(staging) = &cx.staging {
        fs::create_dir_all(staging).map_err(|e| Error::io("create", staging, e))?;
    }
    let (cached, to_download): (Vec<&Module>, Vec<&Module>) =
        hashes.modules.iter().partition(|module| {
            !options.force_download && cx.cache_dir.join(ltar_name(module.hash)).is_file()
        });
    report(Event::Hashed {
        modules: hashes.modules.len(),
        cached: cached.len(),
        to_download: to_download.len(),
    });
    if options.unpack
        && let Some(leantar) = cx.leantar.known()
        && !leantar.is_file()
    {
        return Err(Error::NoLeantar(leantar.to_owned()));
    }

    let mut summary = Summary {
        modules: hashes.modules.len(),
        cached: cached.len(),
        all,
        closure: options
            .needed
            .then(|| closure_digest(hashes.modules.iter().map(|module| module.hash))),
        ..Summary::default()
    };
    let work = Work {
        project,
        options,
        cx,
        report,
        threads,
    };
    let modules = (cached.as_slice(), to_download.as_slice());
    let mut linked = false;
    if let Some(shared) = &cx.shared {
        match tree::plan(project, options, shared, &hashes) {
            Ok(plan) => linked = work.share(shared, &plan, modules, &mut summary)?,
            Err(why) => report(Event::Note(why)),
        }
    }
    if !linked {
        work.unpack(&hashes, modules, &mut summary)?;
        // The files that zan unpacked replace the links, so the project no
        // longer uses the tree, and gc can remove it.
        if summary.unpacked > 0 {
            tree::forget(project.root(), report)?;
        }
    }
    let names = hashes.modules.iter().map(|module| ltar_name(module.hash));
    archives::save(
        project.root(),
        names,
        !options.items.is_empty() || options.needed,
    );
    let complete =
        summary.missing == 0 && hashes.missing_sources.is_empty() && hashes.uncovered.is_empty();
    // The key has the path of `leantar`. Without a toolchain, nothing was
    // to unpack, and zan keeps no record, so the next `get` looks again.
    let leantar = if complete && keeps_record(options) {
        cx.leantar.reported(report)
    } else {
        None
    };
    if let Some(leantar) = leantar {
        let (sources, builds) = module_dirs(project, &hashes);
        let mut entries = inputs;
        entries.extend(stamps(project.root(), sources));
        for entry in &mut entries {
            entry.1 = entry.1.trusted(started);
        }
        // The directory of the `.ltar` files is not in the project, so its
        // path is absolute. `Path::join` keeps an absolute path as it is.
        let outputs = builds.into_iter().chain([cx.cache_dir.clone()]);
        entries.extend(settled_outputs(project.root(), outputs));
        let key = record_key(project, &cx.cache_dir, leantar);
        state::save(project.root(), &key, summary.modules as u64, entries);
    }
    Ok(summary)
}

/// The hashes of the modules that `options` ask for. For a get of the
/// modules that the project needs, also the number of modules of a get of
/// all. `None` when the project imports no module of the cache.
fn hash_roots(
    project: &Project,
    options: &Options,
    cx: &Context<'_>,
    threads: usize,
    report: &(dyn Fn(Event) + Sync),
) -> Result<Option<(Hashes, Option<usize>)>, Error> {
    if !options.needed {
        return Ok(Some((module_hashes(project, options, cx, threads)?, None)));
    }
    if !options.items.is_empty() {
        return Err(Error::BadArgument {
            argument: "--needed".to_owned(),
            reason: "it takes no modules".to_owned(),
        });
    }
    let needed = needed::find(project, threads)?;
    report_needed(&needed, report);
    if needed.roots.is_empty() {
        return Ok(None);
    }
    let everything = roots::resolve(project, &[])?;
    let (hashes, all) = hash::hash_and_count(project, &needed.roots, &everything, threads)?;
    Ok(Some((hashes, Some(all))))
}

/// Warn for the sources that are missing and for the modules that the
/// cache does not cover.
fn warn_gaps(hashes: &Hashes, report: &(dyn Fn(Event) + Sync)) {
    for path in &hashes.missing_sources {
        report(Event::Warning(format!(
            "{} not found. Skipping all files that depend on it.",
            path.display()
        )));
    }
    for name in &hashes.uncovered {
        report(Event::Warning(format!(
            "{name} is not covered by the olean cache."
        )));
    }
}

/// Tell what [`needed::find`] found.
fn report_needed(needed: &needed::Needed, report: &(dyn Fn(Event) + Sync)) {
    for (path, why) in &needed.unreadable {
        report(Event::Warning(format!(
            "zan cannot read the imports of `{}`: {why}. It gets no module for that file.",
            path.display()
        )));
    }
    for name in &needed.absent {
        report(Event::Detail(format!(
            "No source file has the module `{name}`, which a file of the project imports. zan does not get it."
        )));
    }
    let packages = if needed.packages.is_empty() {
        String::new()
    } else {
        format!(" and of {}", needed.packages.join(", "))
    };
    report(Event::Detail(format!(
        "Read the imports of {} {} of the project{packages}: {} {} of the Mathlib cache.",
        needed.files,
        if needed.files == 1 { "file" } else { "files" },
        needed.roots.len(),
        if needed.roots.len() == 1 {
            "module"
        } else {
            "modules"
        },
    )));
}

/// The hashes of the modules that `options` asks for.
///
/// For a full `get` where each package with a root of the cache is in
/// [`Options::clean`], zan uses the hashes that it saved for these commits,
/// and saves them after it computed them.
fn module_hashes(
    project: &Project,
    options: &Options,
    cx: &Context<'_>,
    threads: usize,
) -> Result<Hashes, Error> {
    let saved = match &cx.hash_dir {
        Some(dir) if options.items.is_empty() => {
            hash_list::key(project, &options.clean)?.map(|key| (dir, key))
        }
        _ => None,
    };
    if let Some((dir, key)) = &saved
        && let Some(hashes) = hash_list::load(dir, key)
    {
        return Ok(hashes);
    }
    let roots = roots::resolve(project, &options.items)?;
    let hashes = hash::hash_modules(project, &roots, threads)?;
    if let Some((dir, key)) = &saved {
        hash_list::save(dir, key, &hashes);
    }
    Ok(hashes)
}

/// The stamps of the inputs, and the time from before zan took them.
///
/// A `get` that keeps a record must be able to trust these stamps. An
/// input can be too young for that, for example a manifest that `zan new`
/// just wrote, or a package directory with the `.lake` that
/// [`reset_record`] just made. zan then waits only for the rest of
/// [`stamp::RACY`] after the newest change, and takes the stamps again.
fn settled_inputs(project: &Project, keep: bool) -> (SystemTime, Vec<Entry>) {
    let started = SystemTime::now();
    let inputs = input_stamps(project);
    if keep && let Some(wait) = stamp::wait(inputs.iter().map(|entry| entry.1), started) {
        thread::sleep(wait);
        return (SystemTime::now(), input_stamps(project));
    }
    (started, inputs)
}

/// The stamps of the build directories and the `.ltar` directory for the
/// record, each one trusted or racy.
///
/// `leantar` and the downloads changed these directories a short time
/// ago. zan waits only for the rest of [`stamp::RACY`] after the newest
/// change, and then takes again the stamps that were too young. On a warm
/// `zan new` the other work after the unpack takes longer than that, so
/// zan does not wait.
fn settled_outputs(root: &Path, paths: impl IntoIterator<Item = PathBuf>) -> Vec<Entry> {
    let first = SystemTime::now();
    let mut entries: Vec<Entry> = stamps(root, paths).collect();
    let again = stamp::wait(entries.iter().map(|entry| entry.1), first).map(|wait| {
        thread::sleep(wait);
        SystemTime::now()
    });
    for (path, stamp) in &mut entries {
        let trusted = stamp.trusted(first);
        *stamp = match again {
            Some(now) if trusted != *stamp => Stamp::of(&root.join(&*path)).trusted(now),
            _ => trusted,
        };
    }
    entries
}

/// The stamps of the files other than sources that the hashes depend on:
/// the toolchain and manifest files of the project and of Mathlib,
/// Mathlib's `lakefile.lean`, and the paths that decide where the sources
/// of each library are.
fn input_stamps(project: &Project) -> Vec<Entry> {
    let mathlib = project.mathlib_dir();
    let mut paths = vec![
        PathBuf::from(TOOLCHAIN),
        PathBuf::from(MANIFEST),
        mathlib.join("lakefile.lean"),
        mathlib.join(TOOLCHAIN),
        mathlib.join(MANIFEST),
    ];
    for dir in project.search_path() {
        if dir.as_os_str() == "." {
            // The project directory changes for many reasons, such as an
            // editor's swap file, so zan stats only the paths that count.
            for root in CACHE_ROOTS {
                paths.push(PathBuf::from(root));
                paths.push(PathBuf::from(format!("{root}.lean")));
            }
        } else {
            // A package directory changes when a file or directory is added
            // at its top, which covers each library root in it.
            paths.push(dir.clone());
        }
    }
    stamps(project.root(), paths).collect()
}

/// Remove the record of the last `get`. When this `get` keeps a record,
/// also make the `.lake` directory in each package directory of the
/// search path that has none.
///
/// The record stamps each package directory, and a new `.lake` in it
/// changes that stamp. `leantar` makes the directory when it unpacks the
/// first file of a package, as after a new clone. If zan stamped the
/// package before that, the record of this `get` would never hold. The
/// stamp of a package with a new `.lake` is young, so
/// [`settled_inputs`] waits before it takes it.
fn reset_record(project: &Project, options: &Options) {
    state::forget(project.root());
    if !keeps_record(options) {
        return;
    }
    for dir in project.search_path() {
        // The record stamps no project directory, only paths in it.
        if dir.as_os_str() == "." {
            continue;
        }
        let dir = project.root().join(dir);
        if dir.is_dir() {
            let _ = fs::create_dir(dir.join(".lake"));
        }
    }
}

/// The stamp of each path, relative to `root`.
fn stamps(root: &Path, paths: impl IntoIterator<Item = PathBuf>) -> impl Iterator<Item = Entry> {
    paths.into_iter().map(move |path| {
        let stamp = Stamp::of(&root.join(&path));
        (path, stamp)
    })
}

/// The directories that the record stamps for the modules of `hashes`:
/// first the directories of the sources, then the directories of the
/// traces.
///
/// For a module `A.B.C` in the package at `src`, these are `src/A/B` and
/// `src/.lake/build/lib/lean/A/B`. The package directory `src` itself is
/// an input already.
///
/// zan stamps directories, not files. A file that is added, removed or
/// renamed changes the stamp of its directory, and a directory that is
/// removed has no stamp. Lean, `leantar` and `git` write each file to a
/// new name and then rename it, so each of them changes the directory.
/// Lake writes a trace in place, but only after Lean wrote the `.olean`
/// next to it.
///
/// The full `get`, as Mathlib's, decides from the trace alone whether the
/// files of a module are in place. So the directories in `ir`, and the
/// other files next to a trace, do not change what it does.
fn module_dirs(project: &Project, hashes: &Hashes) -> (BTreeSet<PathBuf>, BTreeSet<PathBuf>) {
    let mut sources = BTreeSet::new();
    let mut builds = BTreeSet::new();
    for module in &hashes.modules {
        let Some(src) = project.source_dir(&module.name) else {
            continue;
        };
        let file = module_path(&module.name, "lean");
        let Some(dir) = file.parent() else {
            continue;
        };
        if !dir.as_os_str().is_empty() {
            sources.insert(src.join(dir));
        }
        builds.insert(src.join(LIB_DIR).join(dir));
    }
    (sources, builds)
}

/// The threads of one `leantar` process. Each `leantar` uses only a part
/// of its threads well, so zan runs one process for each pair of cores.
/// On a busy 16 core machine, 8 processes with 2 threads each unpacked the
/// 9,117 files of Mathlib in 199 s, and 1 process with 16 threads in 407 s.
const LEANTAR_THREADS: usize = 2;

/// The most `leantar` processes that run at the same time. More processes
/// than this wait on the disk more than they unpack.
const MAX_LEANTAR: usize = 8;

/// The memory that zan sets aside for one `leantar` process. One process
/// with 2 threads used at most 12 MiB while it unpacked Mathlib, so this
/// leaves room for larger files.
const LEANTAR_MEMORY: u64 = 64 << 20;

/// The number of `leantar` processes for `threads` threads, when `memory`
/// bytes are free: one for each [`LEANTAR_THREADS`] threads, at most one
/// for each [`LEANTAR_MEMORY`] bytes, at most [`MAX_LEANTAR`], and at
/// least one.
fn leantar_processes(threads: usize, memory: Option<u64>) -> usize {
    let by_memory = memory.map_or(usize::MAX, |bytes| {
        usize::try_from(bytes / LEANTAR_MEMORY).unwrap_or(usize::MAX)
    });
    (threads / LEANTAR_THREADS)
        .min(by_memory)
        .clamp(1, MAX_LEANTAR)
}

/// The memory that new processes can use, from `MemAvailable` in
/// `/proc/meminfo`. `None` if zan cannot read it, for example on macOS and
/// Windows.
fn available_memory() -> Option<u64> {
    let text = fs::read_to_string("/proc/meminfo").ok()?;
    let line = text
        .lines()
        .find(|line| line.starts_with("MemAvailable:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    kib.checked_mul(1024)
}

/// The counts that the threads of [`get`] add to.
#[derive(Default)]
struct Counts {
    done: AtomicUsize,
    downloaded: AtomicUsize,
    missing: AtomicUsize,
    bytes: AtomicU64,
    unpacked: AtomicUsize,
    up_to_date: AtomicUsize,
    /// The downloads stopped because there is no toolchain.
    stopped: AtomicBool,
    /// The number of failed downloads, and the first error.
    failures: Mutex<(usize, Option<Error>)>,
}

impl Counts {
    /// The error of the job, if any. A failed install comes first, because
    /// it stopped the downloads. Then come the failed downloads, because
    /// zan still unpacks the other files, and then the unpack.
    fn error(&mut self, unpacked: Result<(), Error>) -> Result<(), Error> {
        if *self.stopped.get_mut() {
            return Err(Error::NoToolchain);
        }
        let failures = self
            .failures
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        if let (failed, Some(first)) = std::mem::take(failures) {
            return Err(Error::Download {
                failed,
                first: Box::new(first),
            });
        }
        unpacked
    }

    /// Add the counts to `summary`.
    fn add_to(self, summary: &mut Summary) {
        summary.downloaded += self.downloaded.into_inner();
        summary.bytes += self.bytes.into_inner();
        summary.missing += self.missing.into_inner();
        summary.unpacked += self.unpacked.into_inner();
        summary.up_to_date += self.up_to_date.into_inner();
    }
}

/// What the steps of a `get` with a build tree share.
#[derive(Clone, Copy)]
struct Work<'a> {
    project: &'a Project,
    options: &'a Options,
    cx: &'a Context<'a>,
    report: &'a (dyn Fn(Event) + Sync),
    threads: usize,
}

impl Work<'_> {
    /// Unpack the files into the project, with no build tree.
    fn unpack(
        self,
        hashes: &Hashes,
        modules: (&[&Module], &[&Module]),
        summary: &mut Summary,
    ) -> Result<(), Error> {
        // A tree that zan could not finish leaves its downloads in the
        // cache, so look again.
        let again: (Vec<&Module>, Vec<&Module>);
        let (cached, to_download) = if summary.downloaded > 0 {
            again = hashes
                .modules
                .iter()
                .partition(|module| self.cx.cache_dir.join(ltar_name(module.hash)).is_file());
            (again.0.as_slice(), again.1.as_slice())
        } else {
            modules
        };
        let journal = if self.options.unpack {
            Some(Journal::open(self.project.root())?)
        } else {
            None
        };
        let job = Job::new(
            self.project,
            self.options,
            self.cx,
            self.report,
            self.project.root(),
            journal,
        );
        let unpacked = job.run(cached, to_download, self.threads);
        let mut counts = job.counts;
        counts.error(unpacked)?;
        counts.add_to(summary);
        Ok(())
    }

    /// Link the build files from the tree of `plan`, and build the tree
    /// first if it is not complete. Give `false` if zan could not build a
    /// complete tree, or if the store failed; then the project must unpack
    /// the files itself. A failure in the project stays an error.
    fn share(
        self,
        shared: &Shared<'_>,
        plan: &tree::Plan,
        modules: (&[&Module], &[&Module]),
        summary: &mut Summary,
    ) -> Result<bool, Error> {
        match self.share_or_fail(shared, plan, modules, summary) {
            Err(e) if store_fault(&e, shared.store.root()) => {
                (self.report)(Event::Note(format!(
                    "The store failed, so zan unpacks into the project: {e}"
                )));
                Ok(false)
            }
            result => result,
        }
    }

    /// [`Work::share`] without the fallback for a store that failed.
    fn share_or_fail(
        self,
        shared: &Shared<'_>,
        plan: &tree::Plan,
        modules: (&[&Module], &[&Module]),
        summary: &mut Summary,
    ) -> Result<bool, Error> {
        // The lock order: the project first, then the tree.
        let project_lock = tree::ProjectLock::take(self.project.root(), |pid| {
            (self.report)(Event::WaitingForProject { pid });
        })?;
        let mut lock = tree::lock(plan, false, self.report)?;
        if !plan.complete() {
            drop(lock);
            lock = tree::lock(plan, true, self.report)?;
            if !plan.complete() {
                match plan.kind {
                    TreeKind::Hardlink => {
                        if !self.build(shared, plan, &lock, modules, summary)? {
                            return Ok(false);
                        }
                    }
                    TreeKind::Clone(First::Defer) => {
                        if !plan.wanted() {
                            plan.want();
                            return Ok(false);
                        }
                        if !self.build(shared, plan, &lock, modules, summary)? {
                            return Ok(false);
                        }
                        plan.unwant();
                    }
                    TreeKind::Clone(First::Clone) => {
                        self.clone_first(shared, plan, &lock, modules, summary)?;
                        return Ok(true);
                    }
                }
            }
        }
        let linked = tree::link(self.project, plan, self.threads, &project_lock)?;
        drop(lock);
        drop(project_lock);
        summary.linked = linked.linked;
        summary.up_to_date = linked.up_to_date;
        Ok(true)
    }

    /// Unpack each file into a new tree, check it and publish it. `lock` is
    /// the exclusive lock of the tree.
    fn build(
        self,
        shared: &Shared<'_>,
        plan: &tree::Plan,
        lock: &zan_fs::LockFile,
        (cached, to_download): (&[&Module], &[&Module]),
        summary: &mut Summary,
    ) -> Result<bool, Error> {
        let build = plan.dir.build(shared.store, lock).map_err(Error::Store)?;
        let links = plan.kind == TreeKind::Hardlink;
        let job = Job {
            // A tree for clones needs no pack.
            hashes: links.then(Mutex::default),
            ..Job::new(
                self.project,
                self.options,
                self.cx,
                self.report,
                build.path(),
                None,
            )
        };
        let ran = job.run(cached, to_download, self.threads);
        let hashes = job.hashes.map_or_else(HashMap::new, |hashes| {
            hashes.into_inner().unwrap_or_else(PoisonError::into_inner)
        });
        let mut counts = job.counts;
        counts.error(ran)?;
        let missing = *counts.missing.get_mut();
        summary.downloaded += *counts.downloaded.get_mut();
        summary.bytes += *counts.bytes.get_mut();
        if missing > 0 {
            (self.report)(Event::Note(format!(
                "No location has {missing} of the files, so zan unpacks into the project and builds no tree."
            )));
            return Ok(false);
        }
        if let Some(module) = plan.first_missing(build.path()) {
            (self.report)(Event::Note(format!(
                "The tree has no trace for `{module}` after the unpack, so zan unpacks into the project."
            )));
            return Ok(false);
        }
        summary.unpacked += *counts.unpacked.get_mut();
        if links {
            tree::write_pack(build.path(), plan.dir.name(), &hashes, self.threads)?;
            build.seal().map_err(Error::Store)?;
        }
        build.publish(plan.marker()).map_err(Error::Store)?;
        Ok(true)
    }

    /// Unpack into the project, and clone each module into a new tree for
    /// clones right after its check ([`First::Clone`]). The project needs
    /// no link after this. A failure in the tree only stops the tree: the
    /// project still gets its files, and the next `get` tries the tree
    /// again. `lock` is the exclusive lock of the tree.
    fn clone_first(
        self,
        shared: &Shared<'_>,
        plan: &tree::Plan,
        lock: &zan_fs::LockFile,
        (cached, to_download): (&[&Module], &[&Module]),
        summary: &mut Summary,
    ) -> Result<(), Error> {
        let build = plan.dir.build(shared.store, lock).map_err(Error::Store)?;
        let root = self.project.root();
        let job = Job {
            clone_into: Some(build.path()),
            ..Job::new(
                self.project,
                self.options,
                self.cx,
                self.report,
                root,
                Some(Journal::open(root)?),
            )
        };
        let ran = job.run(cached, to_download, self.threads);
        let failed = job
            .clone_failed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let mut counts = job.counts;
        counts.error(ran)?;
        let missing = *counts.missing.get_mut();
        counts.add_to(summary);
        let why = if let Some(e) = failed {
            format!("zan could not clone the files into the store: {e}")
        } else if missing > 0 {
            format!("no location has {missing} of the files")
        } else {
            // The modules that were in place before the unpack.
            let filled = plan
                .modules()
                .iter()
                .filter(|(name, package)| !tree::has_trace(build.path(), package, name))
                .try_for_each(|(name, package)| {
                    tree::clone_module(root, build.path(), package, &name.to_string())
                });
            match (filled, plan.first_missing(build.path())) {
                (Err(e), _) => format!("zan could not clone the files into the store: {e}"),
                (Ok(()), Some(module)) => format!("the project has no trace for `{module}`"),
                (Ok(()), None) => match build.publish(plan.marker()) {
                    Ok(()) => return Ok(()),
                    Err(e) => format!("zan could not publish the tree: {e}"),
                },
            }
        };
        (self.report)(Event::Note(format!(
            "The files are in the project, but {why}, so zan builds no tree."
        )));
        Ok(())
    }
}

/// The error comes from the store, not from the project or the network:
/// the store itself, `leantar` while it writes into a new tree, or a file
/// in the store. zan can then unpack into the project.
fn store_fault(error: &Error, store: &Path) -> bool {
    match error {
        Error::Store(_) | Error::Leantar { .. } => true,
        Error::Io { path, .. } => path.starts_with(store),
        _ => false,
    }
}

/// One call of [`get`]. Its threads share it.
struct Job<'a> {
    project: &'a Project,
    options: &'a Options,
    cx: &'a Context<'a>,
    report: &'a (dyn Fn(Event) + Sync),
    /// The directory that `leantar` unpacks into: the project, or a new
    /// build tree with the layout of the project.
    root: &'a Path,
    counts: Counts,
    /// The root URLs, which zan finds when it first needs them.
    locations: OnceLock<Vec<Location>>,
    /// The lists of the modules that zan did not check yet. `None` when
    /// zan does not unpack.
    journal: Option<Journal>,
    /// The modules that failed the check, to download again.
    retry: Mutex<Vec<Item>>,
    /// The `.hash` files that zan read after the check of each module,
    /// for the pack of a new tree. `None` when zan builds no tree.
    hashes: Option<Mutex<HashMap<PathBuf, Vec<u8>>>>,
    /// The new tree for clones that gets a clone of each module after its
    /// check ([`First::Clone`]).
    clone_into: Option<&'a Path>,
    /// The first clone into [`Job::clone_into`] that failed. zan then
    /// stops the clones, but not the unpack.
    clone_failed: Mutex<Option<Error>>,
}

impl<'a> Job<'a> {
    /// A job with no counts yet.
    fn new(
        project: &'a Project,
        options: &'a Options,
        cx: &'a Context<'a>,
        report: &'a (dyn Fn(Event) + Sync),
        root: &'a Path,
        journal: Option<Journal>,
    ) -> Self {
        Job {
            project,
            options,
            cx,
            report,
            root,
            counts: Counts::default(),
            locations: OnceLock::new(),
            journal,
            retry: Mutex::new(Vec::new()),
            hashes: None,
            clone_into: None,
            clone_failed: Mutex::new(None),
        }
    }

    /// Unpack the cached files, and download and unpack the others. Some
    /// threads run `leantar` while the other threads download.
    fn run(
        &self,
        cached: &[&Module],
        to_download: &[&Module],
        threads: usize,
    ) -> Result<(), Error> {
        let locations: &[Location] = if to_download.is_empty() {
            &[]
        } else {
            self.locations()
        };
        let downloader = self.downloader(locations);
        let next = AtomicUsize::new(0);
        thread::scope(|scope| {
            let (sender, receiver) = mpsc::channel::<Item>();
            let leantar = self.options.unpack.then(|| {
                scope.spawn(move || {
                    // A `get` with nothing to unpack needs no toolchain, so
                    // zan asks for `leantar` when the first file comes.
                    let Ok(first) = receiver.recv() else {
                        return Ok(());
                    };
                    let program = self
                        .cx
                        .leantar
                        .reported(self.report)
                        .ok_or(Error::NoToolchain)?;
                    if !program.is_file() {
                        return Err(Error::NoLeantar(program.to_owned()));
                    }
                    let unpacker = Unpacker {
                        leantar: program.to_owned(),
                        root: self.root.to_path_buf(),
                        mathlib_dir: self.project.mathlib_dir().to_path_buf(),
                        force: self.options.force_unpack,
                        processes: leantar_processes(threads, available_memory()),
                        threads: LEANTAR_THREADS.min(threads),
                    };
                    unpacker.pipeline(Some(first), receiver, &|batch| {
                        self.unpack(&unpacker, batch, false)
                    })?;
                    // The downloads are done, because the channel is closed.
                    self.retry(&unpacker)
                })
            });

            if self.options.unpack {
                for module in parallel::map(cached, threads, |module| self.needs(module)) {
                    self.queue(module, &sender);
                }
            }

            let total = to_download.len();
            if total > 0 {
                (self.report)(Event::Downloading {
                    from: locations.iter().map(|l| l.root().to_owned()).collect(),
                });
                let jobs = self
                    .cx
                    .settings
                    .parallel
                    .min(self.cx.client.config().per_host.max(1))
                    .min(total);
                for _ in 0..jobs {
                    let sender = sender.clone();
                    let (next, downloader) = (&next, &downloader);
                    scope.spawn(move || {
                        while let Some(module) =
                            to_download.get(next.fetch_add(1, Ordering::Relaxed))
                        {
                            // Without a toolchain, zan cannot unpack the
                            // files. It keeps the files that it has, and
                            // gives the error of the install now, not after
                            // gigabytes of downloads.
                            if self.options.unpack && self.cx.leantar.failed() {
                                self.counts.stopped.store(true, Ordering::Relaxed);
                                break;
                            }
                            self.download(downloader, module, &sender);
                            (self.report)(Event::Progress {
                                done: self.counts.done.fetch_add(1, Ordering::Relaxed) + 1,
                                total,
                                bytes: self.counts.bytes.load(Ordering::Relaxed),
                            });
                        }
                    });
                }
            }
            drop(sender);
            leantar.map_or(Ok(()), |handle| {
                handle
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
        })
    }

    /// The root URLs, in the order that zan tries them.
    fn locations(&self) -> &[Location] {
        self.locations.get_or_init(|| {
            let mathlib_dir = self.project.root().join(self.project.mathlib_dir());
            let repo = self
                .options
                .repo
                .clone()
                .or_else(|| location::detect_repo(&mathlib_dir))
                .unwrap_or_else(|| CANONICAL_REPO.to_owned());
            self.cx
                .settings
                .locations(&repo, || location::head_commit(&mathlib_dir))
        })
    }

    fn downloader<'b>(&'b self, locations: &'b [Location]) -> Downloader<'b> {
        Downloader {
            client: self.cx.client,
            locations,
            dir: &self.cx.cache_dir,
            staging: self.cx.staging.as_deref(),
        }
    }

    /// Download the file `name`. Count it, and give `true` if zan has it
    /// now.
    fn fetch(&self, downloader: &Downloader<'_>, name: &str) -> bool {
        match downloader.fetch(name) {
            Ok(Fetched::Downloaded { bytes, .. }) => {
                self.counts.downloaded.fetch_add(1, Ordering::Relaxed);
                self.counts.bytes.fetch_add(bytes, Ordering::Relaxed);
                true
            }
            Ok(Fetched::Missing) => {
                self.counts.missing.fetch_add(1, Ordering::Relaxed);
                false
            }
            Err(e) => {
                let mut failures = self
                    .counts
                    .failures
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                failures.0 += 1;
                failures.1.get_or_insert(e);
                false
            }
        }
    }

    /// Download the file of `module`, and send it to `leantar`.
    fn download(&self, downloader: &Downloader<'_>, module: &Module, sender: &Sender<Item>) {
        if self.fetch(downloader, &ltar_name(module.hash)) && self.options.unpack {
            self.queue(self.needs(module), sender);
        }
    }

    /// Unpack `batch` with one `leantar`, and check its modules. A module
    /// that fails the check goes to the list to download again, or, when
    /// this is the `second` time, gives [`Error::Damaged`].
    fn unpack(&self, unpacker: &Unpacker, batch: &[Item], second: bool) -> Result<(), Error> {
        if batch.is_empty() {
            return Ok(());
        }
        let list = self
            .journal
            .as_ref()
            .map(|journal| journal.note(batch))
            .transpose()?;
        let ran = unpacker.run(batch);
        // Also after a failure: `leantar` can have unpacked some files.
        let failed = unchecked::check(self.root, batch, unpacker.threads)?;
        if let (Some(journal), Some(list)) = (&self.journal, list) {
            journal.done(list);
        }
        ran?;
        let files = batch.len() - failed.len();
        self.counts.unpacked.fetch_add(files, Ordering::Relaxed);
        if let Some(hashes) = &self.hashes {
            // Read them now, while they are in memory.
            let mut read = HashMap::new();
            for (index, item) in batch.iter().enumerate() {
                if let Some(package) = &item.package
                    && !failed.iter().any(|failed| failed.index == index)
                {
                    tree::read_hashes(self.root, package, &item.module, &mut read);
                }
            }
            hashes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend(read);
        }
        if let Some(into) = self.clone_into {
            // The lock is short, so that the threads clone at the same time.
            let clone_failed = || {
                self.clone_failed
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
            };
            for (index, item) in batch.iter().enumerate() {
                if clone_failed().is_some() {
                    break;
                }
                if let Some(package) = &item.package
                    && !failed.iter().any(|failed| failed.index == index)
                    && let Err(e) = tree::clone_module(self.root, into, package, &item.module)
                {
                    clone_failed().get_or_insert(e);
                }
            }
        }
        (self.report)(Event::Unpacked { files });
        let mut retry = self.retry.lock().unwrap_or_else(PoisonError::into_inner);
        for failed in failed {
            let item = &batch[failed.index];
            if second {
                return Err(Error::Damaged {
                    module: item.module.clone(),
                    path: failed.bad.path.clone(),
                    why: failed.why(),
                });
            }
            (self.report)(Event::Warning(format!(
                "The file `{}` of `{}` {}. zan removed the files of the module and downloads them again.",
                failed.bad.path.display(),
                item.module,
                failed.why()
            )));
            retry.push(item.clone());
        }
        Ok(())
    }

    /// Download the files of the modules that failed the check again, and
    /// unpack and check them.
    fn retry(&self, unpacker: &Unpacker) -> Result<(), Error> {
        let items = std::mem::take(&mut *self.retry.lock().unwrap_or_else(PoisonError::into_inner));
        if items.is_empty() {
            return Ok(());
        }
        let downloader = self.downloader(self.locations());
        let items: Vec<Item> = items
            .into_iter()
            .filter(|item| {
                let name = item.file.file_name().unwrap_or_default().to_string_lossy();
                self.fetch(&downloader, &name)
            })
            .collect();
        self.unpack(unpacker, &items, true)
    }

    /// The file of `module` to unpack, or `None` if it is unpacked already.
    fn needs(&self, module: &Module) -> Option<Item> {
        let file = self.cx.cache_dir.join(ltar_name(module.hash));
        if !self.options.force_unpack && is_unpacked(self.project, self.root, module, &file) {
            return None;
        }
        Some(Item {
            file,
            in_mathlib: !self.project.is_mathlib() && in_mathlib(&module.name),
            module: module.name.to_string(),
            package: self.project.source_dir(&module.name).map(Path::to_path_buf),
        })
    }

    /// Send `item` to `leantar`, or count it as up to date.
    fn queue(&self, item: Option<Item>, sender: &Sender<Item>) {
        match item {
            // The receiver stops only after an error, which `get` gives.
            Some(item) => {
                let _ = sender.send(item);
            }
            None => {
                self.counts.up_to_date.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// The module is part of the `Mathlib` library (`isFromMathlib`).
fn in_mathlib(name: &Name) -> bool {
    matches!(name.parts().first(), Some(Part::Str(root)) if root == "Mathlib")
}

/// The build files of `module` are there already under `root`: its trace
/// has the hash that the header of the `.ltar` file has.
fn is_unpacked(project: &Project, root: &Path, module: &Module, ltar: &Path) -> bool {
    let Some(src) = project.source_dir(&module.name) else {
        return false;
    };
    let trace = root
        .join(src)
        .join(LIB_DIR)
        .join(module_path(&module.name, "trace"));
    match (ltar_dep_hash(ltar), trace_dep_hash(&trace)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_closure_digest_depends_on_the_set_only() {
        assert_eq!(closure_digest([2, 1, 2]), 0x7717_9803_63c8_e066);
        assert_eq!(closure_digest([1, 2]), closure_digest([2, 1]));
        assert_ne!(closure_digest([1, 2]), closure_digest([1, 3]));
    }

    #[test]
    fn leantar_processes_follow_cores_and_memory() {
        let gib = 1 << 30;
        assert_eq!(leantar_processes(16, None), 8);
        assert_eq!(leantar_processes(64, None), MAX_LEANTAR);
        assert_eq!(leantar_processes(4, Some(64 * gib)), 2);
        assert_eq!(leantar_processes(1, None), 1);
        assert_eq!(leantar_processes(16, Some(LEANTAR_MEMORY * 3)), 3);
        assert_eq!(leantar_processes(16, Some(0)), 1);
    }
}
