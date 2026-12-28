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
//! again. When the `.ltar` file is not in the cache, zan checks the build
//! files against the record of the last `get`, and downloads the file only
//! if one of them is not right.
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

mod clones;
mod download;
mod error;
#[cfg(unix)]
mod modes;
mod pack;
mod parallel;
mod proof;
mod stamp;
mod state;
mod trial;
mod unchecked;
mod unpack;

pub mod archives;
pub mod hash;
pub mod hash_list;
pub mod key;
pub mod location;
pub mod needed;
pub mod project;
pub mod roots;
pub mod tree;
pub mod verify;

use std::collections::{BTreeSet, HashMap, HashSet};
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
pub use tree::Shared;
pub use trial::trial;
pub use unpack::{MAGICS, is_ltar, ltar_dep_hash, trace_dep_hash};

use crate::download::{Downloader, Fetched};
use crate::hash::{Hashes, Module, ltar_name, module_path};
use crate::key::Key;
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
    /// The `leantar` of the toolchain, when this program can be another
    /// one (see [`Leantar::or_else`]).
    fallback: Option<Box<Leantar<'a>>>,
    /// The program failed on a batch, so the rest of the `get` uses
    /// `fallback`.
    broken: AtomicBool,
    /// The times that this program failed, so that `fallback` took its
    /// place.
    failures: AtomicUsize,
    /// zan could not start this program.
    not_started: AtomicBool,
}

impl<'a> Leantar<'a> {
    /// The program at `path`.
    pub fn at(path: PathBuf) -> Self {
        Leantar {
            path: OnceLock::from(Some(path)),
            wait: None,
            failed: None,
            fallback: None,
            broken: AtomicBool::new(false),
            failures: AtomicUsize::new(0),
            not_started: AtomicBool::new(false),
        }
    }

    /// This program, and `fallback` for a batch on which it fails. Then
    /// [`get`] unpacks that batch again with `fallback` and `-f`, so that
    /// no file of the failed run stays, and uses `fallback` for the rest
    /// of the `get`. The user sees an error only when `fallback` fails
    /// too. zan uses this for the `leantar` of tamnd/leantar, with the
    /// `leantar` of the toolchain as `fallback`.
    #[must_use]
    pub fn or_else(mut self, fallback: Leantar<'a>) -> Self {
        self.fallback = Some(Box::new(fallback));
        self
    }

    /// The times that this program failed and the fallback took its
    /// place: it was not there, or it failed on a batch.
    pub fn failures(&self) -> usize {
        self.failures.load(Ordering::Relaxed)
    }

    /// The program for the next batch, and the fallback for it if that
    /// program fails. After a failure the fallback is the program. When
    /// `wait` gives no program, the fallback is the program too; this is
    /// no failure, because the program did not run.
    fn current(&self, report: &(dyn Fn(Event) + Sync)) -> (Option<&Path>, Option<&Leantar<'a>>) {
        let Some(fallback) = self.fallback.as_deref() else {
            return (self.reported(report), None);
        };
        if !self.broken.load(Ordering::Relaxed) {
            if let Some(path) = self.reported(report) {
                return (Some(path), Some(fallback));
            }
            self.broken.store(true, Ordering::Relaxed);
        }
        (fallback.reported(report), None)
    }

    /// zan could not start the program, and the fallback took its place.
    /// The file of the program is bad then, for example empty after a
    /// power loss, and the caller can remove it.
    pub fn not_started(&self) -> bool {
        self.not_started.load(Ordering::Relaxed)
    }

    /// The program failed: use the fallback from now on.
    fn fall_back(&self) {
        self.broken.store(true, Ordering::Relaxed);
        self.failures.fetch_add(1, Ordering::Relaxed);
    }

    /// The program for the first batch. A program that is not there is a
    /// failure when a fallback can take its place, and gives
    /// [`Error::NoLeantar`] when none can.
    fn start(&self, report: &(dyn Fn(Event) + Sync)) -> Result<(), Error> {
        let (program, fallback) = self.current(report);
        let program = program.ok_or(Error::NoToolchain)?;
        if program.is_file() {
            return Ok(());
        }
        let Some(fallback) = fallback else {
            return Err(Error::NoLeantar(program.to_owned()));
        };
        self.fall_back();
        report(Event::Detail(format!(
            "`{}` is not there. zan unpacks with the `leantar` of the toolchain.",
            program.display()
        )));
        fallback.start(report)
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
            fallback: None,
            broken: AtomicBool::new(false),
            failures: AtomicUsize::new(0),
            not_started: AtomicBool::new(false),
        }
    }

    /// There is no program, or there will be none. This does not wait.
    /// With a fallback, both must fail.
    pub fn failed(&self) -> bool {
        let failed = match self.path.get() {
            Some(path) => path.is_none(),
            None => self.failed.as_ref().is_some_and(|failed| failed()),
        };
        failed
            && self
                .fallback
                .as_ref()
                .is_none_or(|fallback| fallback.failed())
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
    /// For a get of the modules that the project needs: a digest of the
    /// hashes of its modules (see [`closure_digest`]). A cache of the
    /// build of the project can name the closure with it.
    pub closure: Option<u64>,
    /// The modules that zan linked from a build tree.
    pub linked: usize,
    /// The times that the `leantar` of [`Leantar::or_else`] failed, so
    /// that its fallback took its place.
    pub leantar_failures: usize,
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

/// Take the lock of the project for a `get` that unpacks, and repair the
/// modules of an earlier run that stopped.
///
/// A run that stopped before it checked the files that it unpacked left a
/// list of them. zan removes their build files, and this run unpacks them
/// again. A `get` of some modules unpacks only the ones that it gets. The
/// others then have no trace, so Lake and the next full `get` see that they
/// are missing.
///
/// In a project that zan cannot write to, there is no lock and no repair,
/// and this gives `None`. A `get` with nothing to unpack still works
/// there.
fn lock_and_repair(
    project: &Project,
    options: &Options,
    report: &(dyn Fn(Event) + Sync),
) -> Result<Option<tree::ProjectLock>, Error> {
    let lock = match tree::ProjectLock::take_for_get(project.root(), |pid| {
        report(Event::WaitingForProject { pid });
    }) {
        Ok(lock) => lock,
        Err(e) if read_only(&e) => {
            report(Event::Note(format!(
                "zan cannot lock the project, so it does not look for an earlier run that stopped: {e}"
            )));
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    let then = if options.needed || !options.items.is_empty() {
        "removed their build files. This run unpacks again only the modules that it gets, and `zan cache get` gets the others."
    } else {
        "removed their build files and unpacks them again."
    };
    unchecked::recover(project, &|count| {
        report(Event::Warning(format!(
            "An earlier run stopped while it unpacked {count} {}. zan {then}",
            if count == 1 { "module" } else { "modules" }
        )));
    })?;
    Ok(Some(lock))
}

/// The error says that zan cannot write to the place.
fn read_only(error: &Error) -> bool {
    let kind = match error {
        Error::Io { source, .. } => source.kind(),
        Error::ProjectLock(zan_fs::LockError::Io(e)) => e.io().kind(),
        _ => return false,
    };
    matches!(
        kind,
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
    )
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
    // One `get` at a time unpacks into the project, so that the repair
    // does not remove the files that another `get` unpacks now.
    let project_lock = if options.unpack {
        lock_and_repair(project, options, report)?
    } else {
        None
    };
    let Some(hashes) = hash_roots(project, options, cx, threads, report)? else {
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
    let unpacked = proof::Record::read(project.root());
    let proven = prove(project, options, &unpacked, &to_download, threads, report)?;
    // The files that no build file replaces. A build tree needs all files.
    let to_get: Vec<&Module> = to_download
        .iter()
        .filter(|module| !proven.right.contains(&module.hash))
        .copied()
        .collect();
    report(Event::Hashed {
        modules: hashes.modules.len(),
        cached: cached.len(),
        to_download: to_get.len(),
    });
    if options.unpack
        && cx.leantar.fallback.is_none()
        && let Some(leantar) = cx.leantar.known()
        && !leantar.is_file()
    {
        return Err(Error::NoLeantar(leantar.to_owned()));
    }

    let mut summary = Summary {
        modules: hashes.modules.len(),
        cached: cached.len(),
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
        hashes: &hashes,
        proven: &proven,
    };
    let modules = (cached.as_slice(), to_download.as_slice());
    let shared = work.take_shared(project_lock.as_ref(), modules, &to_get, &mut summary)?;
    let mut found = proof::Digests::new();
    if shared.files == Files::Unpack {
        let modules = (cached.as_slice(), to_get.as_slice());
        summary.up_to_date += proven.right.len();
        found = work.unpack(modules, project_lock.is_some(), &mut summary)?;
    }
    if shared.files != Files::Linked {
        // `forget` takes the lock itself.
        drop(project_lock);
        // The files that zan unpacked or cloned replace the links, so the
        // project no longer uses the tree of links, and gc can remove it.
        if summary.unpacked + summary.linked > 0 {
            tree::forget(project.root(), report)?;
        }
    }
    let names = hashes.modules.iter().map(|module| ltar_name(module.hash));
    let some = !options.items.is_empty() || options.needed;
    archives::save(project.root(), names, some);
    if options.unpack {
        work.save_record(&shared.files, unpacked, found, &summary, some);
    }
    let complete =
        summary.missing == 0 && hashes.missing_sources.is_empty() && hashes.uncovered.is_empty();
    // The next project with these modules can make a tree from the files
    // of this one.
    if complete
        && shared.files == Files::Unpack
        && let Some(plan) = &shared.clones
        && !plan.complete()
    {
        plan.note_source(project);
    }
    summary.leantar_failures = cx.leantar.failures();
    // The key has the path of the `leantar` that unpacks now. Without a
    // toolchain, nothing was to unpack, and zan keeps no record, so the
    // next `get` looks again.
    if complete
        && keeps_record(options)
        && let Some(leantar) = cx.leantar.current(report).0
    {
        save_record(project, &hashes, &cx.cache_dir, leantar, (started, inputs));
    }
    Ok(summary)
}

/// Write the record for the next [`fresh`]. `inputs` are the stamps from
/// before the `get` read the inputs, and the time from before that.
fn save_record(
    project: &Project,
    hashes: &Hashes,
    cache_dir: &Path,
    leantar: &Path,
    (started, inputs): (SystemTime, Vec<Entry>),
) {
    let (sources, builds) = module_dirs(project, hashes);
    let mut entries = inputs;
    entries.extend(stamps(project.root(), sources));
    for entry in &mut entries {
        entry.1 = entry.1.trusted(started);
    }
    // The directory of the `.ltar` files is not in the project, so its
    // path is absolute. `Path::join` keeps an absolute path as it is.
    let outputs = builds.into_iter().chain([cache_dir.to_owned()]);
    entries.extend(settled_outputs(project.root(), outputs));
    let key = record_key(project, cache_dir, leantar);
    state::save(project.root(), &key, hashes.modules.len() as u64, entries);
}

/// Find the modules of `to_download` whose build files are in the project
/// and right (see [`proof`]). A `get` that only downloads, or that must
/// download or unpack each file again, needs the `.ltar` files.
fn prove(
    project: &Project,
    options: &Options,
    record: &proof::Record,
    to_download: &[&Module],
    threads: usize,
    report: &(dyn Fn(Event) + Sync),
) -> Result<proof::Proven, Error> {
    if !options.unpack || options.force_download || options.force_unpack {
        return Ok(proof::Proven::default());
    }
    let count = record.count(to_download);
    if count == 0 {
        return Ok(proof::Proven::default());
    }
    report(Event::Detail(format!(
        "The cache does not have the files of {count} unpacked {}. zan checks the build files in the project.",
        if count == 1 { "module" } else { "modules" }
    )));
    let proven = record.prove(project, to_download, threads)?;
    if let Some((module, path)) = &proven.first {
        let count = proven.changed.len();
        report(Event::Warning(if count == 1 {
            format!(
                "The file `{}` of `{module}` changed or is missing, so zan gets the module again.",
                path.display()
            )
        } else {
            format!(
                "{count} modules have build files that changed or are missing, so zan gets them again. The first is `{}` of `{module}`.",
                path.display()
            )
        }));
    }
    Ok(proven)
}

/// Each file that is not in the cache is of a module whose build files are
/// right, and there is at least one.
fn in_place(proven: &proof::Proven, to_get: &[&Module]) -> bool {
    !proven.right.is_empty() && to_get.is_empty()
}

/// The hashes of the modules that `options` ask for. `None` when the
/// project imports no module of the cache.
///
/// For a get of the modules that the project needs, zan reads only the
/// sources of these modules. All of Mathlib is about 9,200 files. With
/// Defender on, the first read of all of them after a checkout takes about
/// 45 s on a Windows runner. Later reads take less than 1 s.
fn hash_roots(
    project: &Project,
    options: &Options,
    cx: &Context<'_>,
    threads: usize,
    report: &(dyn Fn(Event) + Sync),
) -> Result<Option<Hashes>, Error> {
    if !options.needed {
        return module_hashes(project, options, cx, threads).map(Some);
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
    hash::hash_modules(project, &needed.roots, threads).map(Some)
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
/// Mathlib's `lakefile.lean`, the files of the cache key ([`key::FILES`]),
/// and the paths that decide where the sources of each library are.
fn input_stamps(project: &Project) -> Vec<Entry> {
    let mathlib = project.mathlib_dir();
    let mut paths = vec![
        PathBuf::from(TOOLCHAIN),
        PathBuf::from(MANIFEST),
        mathlib.join("lakefile.lean"),
        mathlib.join(TOOLCHAIN),
        mathlib.join(MANIFEST),
    ];
    paths.extend(key::FILES.iter().map(|file| mathlib.join(file)));
    // The roots only choose the paths to stat. If zan cannot read the key,
    // the get stops with that error before it keeps a record.
    let roots = Key::read(&project.root().join(mathlib)).map_or_else(|_| Vec::new(), |k| k.roots);
    for dir in project.search_path() {
        if dir.as_os_str() == "." {
            // The project directory changes for many reasons, such as an
            // editor's swap file, so zan stats only the paths that count.
            for root in &roots {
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
    /// The modules of this `get`.
    hashes: &'a Hashes,
    /// What zan knows of the modules whose `.ltar` file is not in the cache.
    proven: &'a proof::Proven,
}

/// Where the build files of the project come from.
#[derive(Debug, PartialEq, Eq)]
enum Files {
    /// The project unpacks the `.ltar` files itself.
    Unpack,
    /// The files are hard links to a tree in the store.
    Linked,
    /// The files are clones of a tree in the store.
    Cloned(proof::Record),
}

/// What [`Work::take_shared`] did.
struct Taken {
    /// Where the build files of the project come from.
    files: Files,
    /// The tree of clones, if the project can use one.
    clones: Option<clones::Plan>,
}

impl From<Files> for Taken {
    fn from(files: Files) -> Self {
        Self {
            files,
            clones: None,
        }
    }
}

impl Work<'_> {
    /// Unpack the files into the project, with no build tree. zan keeps
    /// the lists of [`Journal`] only when it holds the lock of the project,
    /// that is when it is `locked`. Give the digests of the modules.
    fn unpack(
        self,
        modules: (&[&Module], &[&Module]),
        locked: bool,
        summary: &mut Summary,
    ) -> Result<proof::Digests, Error> {
        // A tree that zan could not finish leaves its downloads in the
        // cache, so look again.
        let again: (Vec<&Module>, Vec<&Module>);
        let (cached, to_download) = if summary.downloaded > 0 {
            again = modules
                .0
                .iter()
                .chain(modules.1)
                .copied()
                .partition(|module| self.cx.cache_dir.join(ltar_name(module.hash)).is_file());
            (again.0.as_slice(), again.1.as_slice())
        } else {
            modules
        };
        let journal = if self.options.unpack && locked {
            Some(Journal::open(self.project.root())?)
        } else {
            None
        };
        let job = Job {
            lacking: unchecked::read_lacking(self.project.root()),
            changed: self.proven.changed.clone(),
            ..Job::new(
                self.project,
                self.options,
                self.cx,
                self.report,
                self.project.root(),
                journal,
            )
        };
        let unpacked = job.run(cached, to_download, self.threads);
        job.finish();
        let mut counts = job.counts;
        counts.error(unpacked)?;
        counts.add_to(summary);
        Ok(job
            .digests
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner))
    }

    /// Link the build files from the tree of `plan`, and build the tree
    /// first if it is not complete. Give `false` if zan could not build a
    /// complete tree, or if the store failed; then the project must unpack
    /// the files itself. A failure in the project stays an error.
    fn share(
        self,
        shared: &Shared<'_>,
        plan: &tree::Plan,
        project_lock: &tree::ProjectLock,
        modules: (&[&Module], &[&Module]),
        summary: &mut Summary,
    ) -> Result<bool, Error> {
        match self.share_or_fail(shared, plan, project_lock, modules, summary) {
            Err(e) if store_fault(&e, shared.store.root()) => {
                (self.report)(Event::Note(format!(
                    "The store failed, so zan unpacks into the project: {e}"
                )));
                Ok(false)
            }
            result => result,
        }
    }

    /// [`Work::share`] without the fallback for a store that failed. The
    /// caller holds `project_lock`.
    fn share_or_fail(
        self,
        shared: &Shared<'_>,
        plan: &tree::Plan,
        project_lock: &tree::ProjectLock,
        modules: (&[&Module], &[&Module]),
        summary: &mut Summary,
    ) -> Result<bool, Error> {
        // The lock order: the project first, then the tree.
        let mut lock = tree::lock(plan, false, self.report)?;
        if !plan.complete() {
            drop(lock);
            lock = tree::lock(plan, true, self.report)?;
            if !plan.complete() && !self.build(shared, plan, &lock, modules, summary)? {
                return Ok(false);
            }
        }
        let linked = tree::link(self.project, plan, self.threads, project_lock)?;
        drop(lock);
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
        let job = Job {
            hashes: Some(Mutex::default()),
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
        job.finish();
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
        tree::write_pack(build.path(), plan.dir.name(), hashes, self.threads)?;
        build.seal().map_err(Error::Store)?;
        build.publish(plan.marker()).map_err(Error::Store)?;
        Ok(true)
    }
}

impl Work<'_> {
    /// Take the build files from a tree in the store if `cx` has one:
    /// clones or hard links. `to_get` are the modules with no `.ltar` file
    /// and no right build files.
    fn take_shared(
        self,
        project_lock: Option<&tree::ProjectLock>,
        modules: (&[&Module], &[&Module]),
        to_get: &[&Module],
        summary: &mut Summary,
    ) -> Result<Taken, Error> {
        let Some(shared) = &self.cx.shared else {
            return Ok(Files::Unpack.into());
        };
        let note = |why| {
            (self.report)(Event::Note(why));
            Ok(Files::Unpack.into())
        };
        // A plan needs an unpack, and then zan holds the lock, unless it
        // cannot write to the project.
        if shared.clone {
            let plan = match clones::plan(self.project, self.options, shared, self.hashes) {
                Ok(plan) => plan,
                Err(why) => return note(why),
            };
            let Some(lock) = project_lock else {
                return Ok(Files::Unpack.into());
            };
            let files = self.clone_tree(shared, &plan, lock, modules, to_get, summary)?;
            let clones = Some(plan);
            return Ok(Taken { files, clones });
        }
        let plan = match tree::plan(self.project, self.options, shared, self.hashes) {
            Ok(plan) => plan,
            Err(why) => return note(why),
        };
        let Some(lock) = project_lock else {
            return Ok(Files::Unpack.into());
        };
        // The project has all its build files, so zan downloads nothing to
        // build a tree.
        if in_place(self.proven, to_get) && !plan.complete() {
            return Ok(Files::Unpack.into());
        }
        let linked = self.share(shared, &plan, lock, modules, summary)?;
        Ok(if linked { Files::Linked } else { Files::Unpack }.into())
    }

    /// Clone the build files from the tree in the store. If the tree is not
    /// complete, make it first from the files of an earlier project.
    ///
    /// The project must unpack the files itself if there is no such
    /// project, or if zan could not make the tree. It does so too if it has
    /// most of the files, because the check of a tree then takes longer
    /// than the unpack of the others.
    fn clone_tree(
        self,
        shared: &Shared<'_>,
        plan: &clones::Plan,
        project_lock: &tree::ProjectLock,
        modules: (&[&Module], &[&Module]),
        to_get: &[&Module],
        summary: &mut Summary,
    ) -> Result<Files, Error> {
        let most = self.absent() * 2 > self.hashes.modules.len();
        // A complete tree saves the downloads of a few modules too.
        if !most && (to_get.is_empty() || !plan.complete()) {
            return Ok(Files::Unpack);
        }
        let cloned = self
            .usable_tree(shared, plan, modules, most, summary)
            .and_then(|usable| {
                let Some((files, lock)) = usable else {
                    return Ok(Files::Unpack);
                };
                let changed = &self.proven.changed;
                let linked = clones::clone_into(
                    self.project,
                    plan,
                    &files,
                    changed,
                    self.threads,
                    project_lock,
                )?;
                let record = proof::Record::read(plan.dir.path());
                drop(lock);
                summary.linked = linked.linked;
                summary.up_to_date = linked.up_to_date;
                Ok(Files::Cloned(record))
            });
        match cloned {
            Err(e) if store_fault(&e, shared.store.root()) => {
                (self.report)(Event::Note(format!(
                    "The store failed, so zan unpacks into the project: {e}"
                )));
                Ok(Files::Unpack)
            }
            result => result,
        }
    }

    /// The number of modules whose build files are not in the project. As
    /// in [`unpacked`], the trace decides. The unpack finds a module that
    /// has its trace and not all its files.
    fn absent(self) -> usize {
        let absent = parallel::map(&self.hashes.modules, self.threads, |module| {
            if self.proven.right.contains(&module.hash) {
                return false;
            }
            let Some(src) = self.project.source_dir(&module.name) else {
                return true;
            };
            let dir = self.project.root().join(src).join(LIB_DIR);
            let have = trace_dep_hash(&dir.join(module_path(&module.name, "trace")));
            let ltar = self.cx.cache_dir.join(ltar_name(module.hash));
            self.proven.changed.contains(&module.hash)
                || have.is_none()
                || have != ltar_dep_hash(&ltar)
        });
        absent.into_iter().filter(|absent| *absent).count()
    }

    /// The files of the tree of `plan`, and the lock that keeps the tree.
    /// If the tree is not usable and zan may `build` it, make it first from
    /// the files of an earlier project.
    fn usable_tree(
        self,
        shared: &Shared<'_>,
        plan: &clones::Plan,
        modules: (&[&Module], &[&Module]),
        build: bool,
        summary: &mut Summary,
    ) -> Result<Option<(HashSet<PathBuf>, zan_fs::LockFile)>, Error> {
        // The lock order: the project first, then the tree.
        let lock = clones::lock(plan, false, self.report)?;
        if let Some(files) = plan.usable() {
            return Ok(Some((files, lock)));
        }
        drop(lock);
        if !build {
            return Ok(None);
        }
        let lock = clones::lock(plan, true, self.report)?;
        // Another `get` can have made the tree while this one waited.
        if let Some(files) = plan.usable() {
            return Ok(Some((files, lock)));
        }
        if plan.complete() {
            (self.report)(Event::Note(
                "The build tree in the store does not have the files of its list, so zan makes it again.".to_owned(),
            ));
            plan.dir.remove(shared.store).map_err(Error::Store)?;
        }
        let Some(source) = plan.source(self.project) else {
            return Ok(None);
        };
        if !self.fill_tree(shared, plan, &lock, &source, modules, summary)? {
            return Ok(None);
        }
        Ok(plan.usable().map(|files| (files, lock)))
    }

    /// Make the tree of `plan` from the files of the project at `source`:
    /// clone and check each module, unpack the others, and publish the
    /// tree. `lock` is the exclusive lock of the tree. Give `false` if zan
    /// could not make the tree.
    fn fill_tree(
        self,
        shared: &Shared<'_>,
        plan: &clones::Plan,
        lock: &zan_fs::LockFile,
        source: &Path,
        (cached, to_download): (&[&Module], &[&Module]),
        summary: &mut Summary,
    ) -> Result<bool, Error> {
        let build = plan.dir.build(shared.store, lock).map_err(Error::Store)?;
        let cache_dir = &self.cx.cache_dir;
        let filled = match clones::fill(source, build.path(), plan, cache_dir, self.threads) {
            Ok(filled) => filled,
            Err(e) => {
                (self.report)(Event::Note(format!(
                    "zan could not clone the build files of {}, so it unpacks into the project: {e}",
                    source.display()
                )));
                return Ok(false);
            }
        };
        let cloned = filled.digests.len();
        // An unpack into the tree and then a clone takes longer than an
        // unpack into the project.
        if filled.unpack.len() > cloned {
            (self.report)(Event::Note(format!(
                "{} has the files of only {cloned} modules, so zan unpacks into the project.",
                source.display()
            )));
            return Ok(false);
        }
        let unpack = |module: &&&Module| filled.unpack.contains(&module.name);
        let cached: Vec<&Module> = cached.iter().filter(unpack).copied().collect();
        let to_download: Vec<&Module> = to_download.iter().filter(unpack).copied().collect();
        // The project needs no download for a module that is in place.
        if to_download
            .iter()
            .any(|module| self.proven.right.contains(&module.hash))
        {
            (self.report)(Event::Note(
                "The project has files that a tree must download, so zan unpacks into the project."
                    .to_owned(),
            ));
            return Ok(false);
        }
        let mut digests = filled.digests;
        let mut unpacked = 0;
        if !filled.unpack.is_empty() {
            let job = Job::new(
                self.project,
                self.options,
                self.cx,
                self.report,
                build.path(),
                None,
            );
            let ran = job.run(&cached, &to_download, self.threads);
            job.finish();
            digests.extend(
                job.digests
                    .into_inner()
                    .unwrap_or_else(PoisonError::into_inner),
            );
            let mut counts = job.counts;
            counts.error(ran)?;
            summary.downloaded += *counts.downloaded.get_mut();
            summary.bytes += *counts.bytes.get_mut();
            unpacked = *counts.unpacked.get_mut();
            let missing = *counts.missing.get_mut();
            if missing > 0 {
                (self.report)(Event::Note(format!(
                    "No location has {missing} of the files, so zan unpacks into the project and builds no tree."
                )));
                return Ok(false);
            }
        }
        if let Some(module) = tree::first_missing(build.path(), plan.modules()) {
            (self.report)(Event::Note(format!(
                "The tree has no trace for `{module}`, so zan unpacks into the project."
            )));
            return Ok(false);
        }
        // The projects that clone the tree take their record from it.
        proof::Record::default().save(build.path(), &self.hashes.modules, &digests, false);
        clones::write_list(build.path())?;
        build.publish(plan.marker()).map_err(Error::Store)?;
        summary.unpacked += unpacked;
        (self.report)(Event::Note(format!(
            "zan made a build tree in the store from {}: {cloned} modules from clones, {} from the cache.",
            source.display(),
            filled.unpack.len()
        )));
        Ok(true)
    }

    /// Write the record of the build files for the next `get` (see
    /// [`proof`]). `unpacked` is the record of the project from before this
    /// `get`, and `found` are the digests of the unpack. With `some`, this
    /// is a `get` of some modules.
    fn save_record(
        self,
        files: &Files,
        unpacked: proof::Record,
        mut found: proof::Digests,
        summary: &Summary,
        some: bool,
    ) {
        let root = self.project.root();
        let modules = &self.hashes.modules;
        match files {
            // The files are the ones of the tree, and so is the record.
            Files::Cloned(record) => {
                record.clone().save(root, modules, &found, false);
                return;
            }
            Files::Linked => {
                let all: Vec<&Module> = modules.iter().collect();
                if summary.linked > 0 || unpacked.count(&all) < all.len() {
                    let cache_dir = &self.cx.cache_dir;
                    found = proof::of_linked(self.project, modules, cache_dir, self.threads);
                }
            }
            Files::Unpack => {}
        }
        unpacked.save(root, modules, &found, some);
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

/// The most runs of `leantar` that zan makes to find the `.ltar` files
/// that `leantar` cannot unpack in a batch that failed. One bad file in a
/// batch of 8,192 files needs 26 runs.
const MAX_SPLIT_RUNS: usize = 64;

/// The largest batch in which zan takes each `.ltar` file as damaged
/// when `leantar` fails on each file alone. A file with a good header and
/// damaged data, for example after a power cut, does that. In a larger
/// batch it is more probably `leantar` or the disk.
const SMALL_BATCH: usize = 8;

/// What [`Job::split`] found so far.
struct Split {
    /// The runs of `leantar` that zan can still make.
    runs: usize,
    /// The indexes of the `.ltar` files that `leantar` cannot unpack.
    bad: Vec<usize>,
    /// At least one run of `leantar` worked.
    worked: bool,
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
    /// The lines of [`unchecked::LACKING`] when the job started.
    lacking: HashSet<String>,
    /// The modules whose build files changed. zan removes these files
    /// before it unpacks the module, also if the trace looks right.
    changed: HashSet<u64>,
    /// The lines for [`unchecked::LACKING`] that this job found.
    found: Mutex<Vec<String>>,
    /// The modules whose trace names a file that is missing, with the
    /// first such file.
    incomplete: Mutex<Vec<(String, PathBuf)>>,
    /// The digests of the modules whose build files are right, for
    /// [`proof::Record`].
    digests: Mutex<proof::Digests>,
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
            lacking: HashSet::new(),
            changed: HashSet::new(),
            found: Mutex::new(Vec::new()),
            incomplete: Mutex::new(Vec::new()),
            digests: Mutex::default(),
        }
    }

    /// Report the modules that were not complete, in one warning, and
    /// keep the files that the `.ltar` files lack. Call it after
    /// [`Job::run`], also when it failed.
    fn finish(&self) {
        let incomplete = std::mem::take(
            &mut *self
                .incomplete
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        if let Some((module, path)) = incomplete.first() {
            let message = if incomplete.len() == 1 {
                format!(
                    "The module `{module}` had its trace but not its file `{}`, so zan unpacked it again.",
                    path.display()
                )
            } else {
                format!(
                    "{} modules had their trace but not all their build files, so zan unpacked them again. The first is `{module}`, without `{}`.",
                    incomplete.len(),
                    path.display()
                )
            };
            (self.report)(Event::Warning(message));
        }
        let found = std::mem::take(&mut *self.found.lock().unwrap_or_else(PoisonError::into_inner));
        if self.journal.is_some() && !found.is_empty() {
            unchecked::save_lacking(self.root, self.lacking.clone(), found, &self.cx.cache_dir);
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
                    self.cx.leantar.start(self.report)?;
                    let unpacker = Unpacker {
                        root: self.root.to_path_buf(),
                        mathlib_dir: self.project.mathlib_dir().to_path_buf(),
                        moved: self.project.moved(),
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
        // The list names these modules before zan removes their files.
        let incomplete: Vec<Item> = batch
            .iter()
            .filter(|item| item.incomplete)
            .cloned()
            .collect();
        unchecked::discard(self.root, &incomplete)?;
        let bad = match self.unpack_batch(unpacker, batch) {
            Ok(()) => Vec::new(),
            Err(e) => self.find_bad(unpacker, batch, e, list, second)?,
        };
        let unchecked::Checked {
            failed,
            lacking,
            digests,
        } = unchecked::check(self.root, batch, unpacker.threads)?;
        self.keep_digests(batch, digests);
        if let (Some(journal), Some(list)) = (&self.journal, list) {
            journal.done(list);
            // The files are missing right after this unpack, so the
            // `.ltar` files do not have them. The next run must not unpack
            // these modules again for them.
            let lines = lacking
                .iter()
                .map(|(index, path)| unchecked::lacking_line(&batch[*index].file, path));
            self.found
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend(lines);
        }
        let files = batch.len() - failed.len() - bad.len();
        self.counts.unpacked.fetch_add(files, Ordering::Relaxed);
        if let Some(hashes) = &self.hashes {
            // Read them now, while they are in memory.
            let mut read = HashMap::new();
            for (index, item) in batch.iter().enumerate() {
                if let Some(package) = &item.package
                    && !failed.iter().any(|failed| failed.index == index)
                    && !bad.contains(&index)
                {
                    tree::read_hashes(self.root, package, &item.module, &mut read);
                }
            }
            hashes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend(read);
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
        for index in bad {
            let item = &batch[index];
            if second {
                return Err(Error::Damaged {
                    module: item.module.clone(),
                    path: item.file.clone(),
                    why: "`leantar` cannot unpack it".to_owned(),
                });
            }
            if self.cx.client.config().offline {
                return Err(Error::Unreadable {
                    module: item.module.clone(),
                    path: item.file.clone(),
                });
            }
            unchecked::remove(&item.file)?;
            (self.report)(Event::Warning(format!(
                "`leantar` cannot unpack the file `{}` of `{}`. zan removed it and downloads it again.",
                item.file.display(),
                item.module
            )));
            retry.push(item.clone());
        }
        Ok(())
    }

    /// Keep the digests of the modules of `batch` whose trace has the hash
    /// in the header of the `.ltar` file. A digest comes with the index of
    /// its module.
    fn keep_digests(&self, batch: &[Item], digests: Vec<(usize, proof::Digest)>) {
        let digests: Vec<(String, proof::Digest)> = digests
            .into_iter()
            .map(|(index, digest)| (&batch[index], digest))
            .filter(|(item, digest)| ltar_dep_hash(&item.file) == Some(digest.dep_hash))
            .map(|(item, digest)| (item.module.clone(), digest))
            .collect();
        self.digests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(digests);
    }

    /// `leantar` failed on `batch` with `error`. Find the `.ltar` files
    /// that it cannot unpack, and give their indexes.
    ///
    /// zan removes the files of the batch, runs `leantar` on each half, and
    /// does the same again for each half that fails. If no run works, each
    /// file of a batch of [`SMALL_BATCH`] or fewer files is bad, but only
    /// the first time: when the new download fails too, it is `leantar` or
    /// the disk. If no run works in a larger batch, or zan needs more than
    /// [`MAX_SPLIT_RUNS`] runs, `leantar` itself fails, for example on a
    /// full disk. Then zan removes the files of the batch and gives
    /// `error`; the next run unpacks them. `list` is the number of the list
    /// of the batch in the journal.
    fn find_bad(
        &self,
        unpacker: &Unpacker,
        batch: &[Item],
        error: Error,
        list: Option<usize>,
        second: bool,
    ) -> Result<Vec<usize>, Error> {
        // The check removes a module with a damaged file and its `.ltar`
        // file, so that the next run downloads it again. `leantar` can also
        // have renamed the trace of a module and not its other files. A
        // check does not find each missing file, so zan then removes the
        // files of the batch.
        unchecked::check(self.root, batch, unpacker.threads)?;
        unchecked::discard(self.root, batch)?;
        let mut split = Split {
            runs: MAX_SPLIT_RUNS,
            bad: Vec::new(),
            worked: false,
        };
        let mid = batch.len() / 2;
        let found = batch.len() > 1
            && self.split(unpacker, batch, 0..mid, &mut split)?
            && self.split(unpacker, batch, mid..batch.len(), &mut split)?;
        if found && split.worked {
            return Ok(split.bad);
        }
        if !second && batch.len() <= SMALL_BATCH {
            return Ok((0..batch.len()).collect());
        }
        unchecked::discard(self.root, batch)?;
        if let (Some(journal), Some(list)) = (&self.journal, list) {
            journal.done(list);
        }
        Err(error)
    }

    /// Run `leantar` on the items of `batch` in `range`, and if it fails,
    /// on each half. Give `false` when zan has no more runs.
    fn split(
        &self,
        unpacker: &Unpacker,
        batch: &[Item],
        range: std::ops::Range<usize>,
        split: &mut Split,
    ) -> Result<bool, Error> {
        let Some(runs) = split.runs.checked_sub(1) else {
            return Ok(false);
        };
        split.runs = runs;
        let part = &batch[range.clone()];
        if self.unpack_batch(unpacker, part).is_ok() {
            split.worked = true;
            return Ok(true);
        }
        unchecked::discard(self.root, part)?;
        if part.len() == 1 {
            split.bad.push(range.start);
            return Ok(true);
        }
        let mid = range.start + part.len() / 2;
        Ok(self.split(unpacker, batch, range.start..mid, split)?
            && self.split(unpacker, batch, mid..range.end, split)?)
    }

    /// Run `leantar` on `batch`. When the program has a fallback and fails,
    /// the fallback unpacks the whole batch again with `-f`, because the
    /// program can have renamed some of the files into place, and it
    /// unpacks the rest of the `get`.
    fn unpack_batch(&self, unpacker: &Unpacker, batch: &[Item]) -> Result<(), Error> {
        let leantar = &self.cx.leantar;
        let (program, fallback) = leantar.current(self.report);
        let program = program.ok_or(Error::NoToolchain)?;
        let ran = unpacker.run(program, false, batch);
        let (Err(e), Some(fallback)) = (&ran, fallback) else {
            return ran;
        };
        leantar.fall_back();
        // `Unpacker::run` gives this error only when the process does not
        // start.
        if matches!(e, Error::Io { op: "run", .. }) {
            leantar.not_started.store(true, Ordering::Relaxed);
        }
        let other = fallback.reported(self.report).ok_or(Error::NoToolchain)?;
        if !other.is_file() {
            return Err(Error::NoLeantar(other.to_owned()));
        }
        (self.report)(Event::Detail(format!(
            "`{}` failed on a batch of {} files: {e}. zan unpacks the batch again with the `leantar` of the toolchain, and uses it for the rest of the run.",
            program.display(),
            batch.len()
        )));
        unpacker.run(other, true, batch)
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
        let mut incomplete = self.changed.contains(&module.hash);
        if !self.options.force_unpack && !incomplete {
            match unpacked(self.project, self.root, module, &file, &self.lacking) {
                Unpacked::Yes(digest) => {
                    if let Some(digest) = digest {
                        self.digests
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .insert(module.name.to_string(), digest);
                    }
                    return None;
                }
                Unpacked::No => {}
                Unpacked::Lacks(path) => {
                    (self.report)(Event::Detail(format!(
                        "The module `{}` has its trace but not its file `{}`. zan removes the build files of the module and unpacks it again.",
                        module.name,
                        path.display()
                    )));
                    self.incomplete
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push((module.name.to_string(), path));
                    incomplete = true;
                }
            }
        }
        Some(Item {
            file,
            in_mathlib: !self.project.is_mathlib() && in_mathlib(&module.name),
            module: module.name.to_string(),
            package: self.project.source_dir(&module.name).map(Path::to_path_buf),
            incomplete,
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

/// Whether the build files of a module are there already.
#[derive(Debug, PartialEq, Eq)]
enum Unpacked {
    /// The trace has the hash that the header of the `.ltar` file has, and
    /// each file that the trace names is there. A trace with no hashes of
    /// the outputs has no digest.
    Yes(Option<proof::Digest>),
    /// There is no trace, or it has another hash.
    No,
    /// The trace has the hash of the `.ltar` file, but this file that it
    /// names is missing. A `leantar` or a `lake exe cache get` that was
    /// killed can leave a module so, and Lake cannot use it.
    Lacks(PathBuf),
}

/// Whether the build files of `module` under `root` are the files of the
/// `.ltar` file `ltar`.
///
/// zan reads the trace, and looks for each file that its `outputs` name,
/// in the places where [`verify`] looks. It does not read these files, so
/// a file of an older Mathlib with the same name counts as there. A file
/// that has a line in `lacking` ([`unchecked::LACKING`]) is not in the
/// `.ltar` file, so it can be missing.
fn unpacked(
    project: &Project,
    root: &Path,
    module: &Module,
    ltar: &Path,
    lacking: &HashSet<String>,
) -> Unpacked {
    let Some(src) = project.source_dir(&module.name) else {
        return Unpacked::No;
    };
    let dir = root.join(src);
    let trace = dir.join(LIB_DIR).join(module_path(&module.name, "trace"));
    let Some(json) = unpack::read_trace(&trace) else {
        return Unpacked::No;
    };
    let dep_hash = match (ltar_dep_hash(ltar), unpack::dep_hash(&json)) {
        (Some(a), Some(b)) if a == b => a,
        _ => return Unpacked::No,
    };
    // A trace can name no file, and then zan has nothing to look for.
    let Some(Ok(Some(outputs))) = json.get("outputs").map(zan_trace::output_artifacts) else {
        return Unpacked::Yes(None);
    };
    let mut present = Vec::with_capacity(outputs.len());
    for (key, artifact) in outputs {
        let name = module_path(&module.name, &artifact.ext);
        // Lake puts C files in `ir` and the other files in `lib/lean`.
        let mut places = [Path::new(LIB_DIR), Path::new(verify::IR_DIR)];
        if artifact.ext == "c" || artifact.ext == "bc" {
            places.reverse();
        }
        if places
            .iter()
            .any(|place| dir.join(place).join(&name).is_file())
        {
            present.push((key, artifact));
            continue;
        }
        let path = places[0].join(&name);
        if !lacking.contains(&unchecked::lacking_line(ltar, &path)) {
            return Unpacked::Lacks(dir.join(path));
        }
    }
    Unpacked::Yes(Some(proof::Digest::new(dep_hash, &present)))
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

    #[test]
    fn after_a_failure_the_fallback_unpacks_the_rest() {
        let quiet = |_: Event| {};
        let fork = PathBuf::from("/fork");
        let toolchain = PathBuf::from("/toolchain");
        let leantar = Leantar::at(fork.clone()).or_else(Leantar::at(toolchain.clone()));
        let (program, fallback) = leantar.current(&quiet);
        assert_eq!(program, Some(fork.as_path()));
        assert_eq!(fallback.and_then(Leantar::known), Some(toolchain.as_path()));
        leantar.fall_back();
        // The fork does not run again, and no other program is left.
        for _ in 0..2 {
            let (program, fallback) = leantar.current(&quiet);
            assert_eq!(program, Some(toolchain.as_path()));
            assert!(fallback.is_none());
        }
        assert_eq!(leantar.failures(), 1);
    }

    #[test]
    fn a_fork_that_zan_did_not_get_is_no_failure() {
        let quiet = |_: Event| {};
        let toolchain = PathBuf::from("/toolchain");
        let leantar = Leantar::later(|| None, || true).or_else(Leantar::at(toolchain.clone()));
        assert!(!leantar.failed());
        let (program, fallback) = leantar.current(&quiet);
        assert_eq!(program, Some(toolchain.as_path()));
        assert!(fallback.is_none());
        assert_eq!(leantar.failures(), 0);
    }

    #[test]
    fn a_fork_that_is_not_there_gives_the_place_to_the_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let toolchain = dir.path().join("leantar");
        std::fs::write(&toolchain, "").unwrap();
        let details = Mutex::new(Vec::new());
        let report = |event: Event| details.lock().unwrap().push(event);
        let leantar = Leantar::at(dir.path().join("fork")).or_else(Leantar::at(toolchain.clone()));
        leantar.start(&report).unwrap();
        assert_eq!(leantar.current(&report).0, Some(toolchain.as_path()));
        assert_eq!(leantar.failures(), 1);
        assert!(matches!(&details.lock().unwrap()[..], [Event::Detail(_)]));
        let alone = Leantar::at(dir.path().join("fork"));
        assert!(matches!(alone.start(&report), Err(Error::NoLeantar(_))));
    }
}
