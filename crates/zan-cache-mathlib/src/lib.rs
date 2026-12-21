//! Get the Mathlib build cache, as `lake exe cache get` does.
//!
//! Mathlib keeps the build files of each module in one `.ltar` file on
//! `cache.mathlib.org`. The name of the file is a hash of the source of the
//! module and of its imports. This crate computes the same hashes as
//! Mathlib's `cache` program, downloads the files that are not in the local
//! cache, and unpacks them with the `leantar` of the toolchain.
//!
//! zan downloads many files at the same time on one HTTP client. While
//! files arrive, one `leantar` process unpacks the files that arrived
//! before it started. A file that is unpacked already, because its trace
//! has the hash in the `.ltar` header, is not unpacked again.
//!
//! The steps are public, so that other tools can use them:
//! [`hash::hash_modules`] gives the hashes, [`location::Settings`] gives
//! the URLs, and [`get`] does all of it.

mod download;
mod error;
mod parallel;
mod unpack;

pub mod hash;
pub mod location;
pub mod project;
pub mod roots;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, PoisonError};
use std::thread;

use zan_imports::{Name, Part};

pub use download::MAX_FILE_SIZE;
pub use error::{Error, Mismatch};
pub use project::Project;
pub use unpack::{MAGICS, is_ltar, ltar_dep_hash, trace_dep_hash};

use crate::download::{Downloader, Fetched};
use crate::hash::{Module, ltar_name, module_path};
use crate::location::{CANONICAL_REPO, Location, Settings};
use crate::project::LIB_DIR;
use crate::unpack::{Item, Unpacker};

/// What the user asks for.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Modules and paths, as `lake exe cache get` takes them. Empty means
    /// all of Mathlib.
    pub items: Vec<String>,
    /// Download each file again, also if it is in the cache.
    pub force_download: bool,
    /// Unpack each file again, also if the build files are there.
    pub force_unpack: bool,
    /// Unpack the files. Without this, zan only downloads them.
    pub unpack: bool,
    /// The GitHub repository of Mathlib, such as `me/mathlib4`. Without
    /// it, zan asks Git for the remote of the Mathlib checkout.
    pub repo: Option<String>,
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
    pub leantar: PathBuf,
    /// The settings from the environment.
    pub settings: Settings,
}

/// Something that happened, for the progress display.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event {
    /// A message for the user that does not stop the command.
    Warning(String),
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
    /// A `leantar` batch is done.
    Unpacked {
        /// The files in the batch.
        files: usize,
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
    /// The files that were unpacked already.
    pub up_to_date: usize,
}

/// Get the cache for `project`: compute the hashes, download what is
/// missing, and unpack.
///
/// `report` gets the events. It can run on any thread.
///
/// If some downloads fail, zan still unpacks the files that it has, and
/// then gives [`Error::Download`].
pub fn get(
    project: &Project,
    options: &Options,
    cx: &Context<'_>,
    report: &(dyn Fn(Event) + Sync),
) -> Result<Summary, Error> {
    project.check()?;
    let threads = thread::available_parallelism().map_or(4, std::num::NonZero::get);
    let roots = roots::resolve(project, &options.items)?;
    let hashes = hash::hash_modules(project, &roots, threads)?;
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
    if options.unpack && !cx.leantar.is_file() {
        return Err(Error::NoLeantar(cx.leantar.clone()));
    }

    let locations = if to_download.is_empty() {
        Vec::new()
    } else {
        let mathlib_dir = project.root().join(project.mathlib_dir());
        let repo = options
            .repo
            .clone()
            .or_else(|| location::detect_repo(&mathlib_dir))
            .unwrap_or_else(|| CANONICAL_REPO.to_owned());
        cx.settings
            .locations(&repo, || location::head_commit(&mathlib_dir))
    };
    let job = Job {
        project,
        options,
        cx,
        report,
        counts: Counts::default(),
    };
    let unpacked = job.run(&cached, &to_download, &locations, threads);

    let counts = job.counts;
    let (failed, first) = counts
        .failures
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(first) = first {
        return Err(Error::Download {
            failed,
            first: Box::new(first),
        });
    }
    unpacked?;
    Ok(Summary {
        modules: hashes.modules.len(),
        cached: cached.len(),
        downloaded: counts.downloaded.into_inner(),
        bytes: counts.bytes.into_inner(),
        missing: counts.missing.into_inner(),
        unpacked: counts.unpacked.into_inner(),
        up_to_date: counts.up_to_date.into_inner(),
    })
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
    /// The number of failed downloads, and the first error.
    failures: Mutex<(usize, Option<Error>)>,
}

/// One call of [`get`]. Its threads share it.
struct Job<'a> {
    project: &'a Project,
    options: &'a Options,
    cx: &'a Context<'a>,
    report: &'a (dyn Fn(Event) + Sync),
    counts: Counts,
}

impl Job<'_> {
    /// Unpack the cached files, and download and unpack the others. One
    /// thread runs `leantar` while the other threads download.
    fn run(
        &self,
        cached: &[&Module],
        to_download: &[&Module],
        locations: &[Location],
        threads: usize,
    ) -> Result<(), Error> {
        let unpacker = Unpacker {
            leantar: self.cx.leantar.clone(),
            root: self.project.root().to_path_buf(),
            mathlib_dir: self.project.mathlib_dir().to_path_buf(),
            force: self.options.force_unpack,
        };
        let downloader = Downloader {
            client: self.cx.client,
            locations,
            dir: &self.cx.cache_dir,
            staging: self.cx.staging.as_deref(),
        };
        let next = AtomicUsize::new(0);
        thread::scope(|scope| {
            let (sender, receiver) = mpsc::channel::<Item>();
            let leantar = self.options.unpack.then(|| {
                let unpacker = &unpacker;
                scope.spawn(move || {
                    unpacker.pipeline(&receiver, &|files| {
                        self.counts.unpacked.fetch_add(files, Ordering::Relaxed);
                        (self.report)(Event::Unpacked { files });
                    })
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

    /// Download the file of `module`, and send it to `leantar`.
    fn download(&self, downloader: &Downloader<'_>, module: &Module, sender: &Sender<Item>) {
        match downloader.fetch(&ltar_name(module.hash)) {
            Ok(Fetched::Downloaded { bytes, .. }) => {
                self.counts.downloaded.fetch_add(1, Ordering::Relaxed);
                self.counts.bytes.fetch_add(bytes, Ordering::Relaxed);
                if self.options.unpack {
                    self.queue(self.needs(module), sender);
                }
            }
            Ok(Fetched::Missing) => {
                self.counts.missing.fetch_add(1, Ordering::Relaxed);
            }
            Err(e) => {
                let mut failures = self
                    .counts
                    .failures
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                failures.0 += 1;
                failures.1.get_or_insert(e);
            }
        }
    }

    /// The file of `module` to unpack, or `None` if it is unpacked already.
    fn needs(&self, module: &Module) -> Option<Item> {
        let file = self.cx.cache_dir.join(ltar_name(module.hash));
        if !self.options.force_unpack && is_unpacked(self.project, module, &file) {
            return None;
        }
        Some(Item {
            file,
            in_mathlib: !self.project.is_mathlib() && in_mathlib(&module.name),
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

/// The build files of `module` are there already: its trace has the hash
/// that the header of the `.ltar` file has.
fn is_unpacked(project: &Project, module: &Module, ltar: &Path) -> bool {
    let Some(src) = project.source_dir(&module.name) else {
        return false;
    };
    let trace = project
        .root()
        .join(src)
        .join(LIB_DIR)
        .join(module_path(&module.name, "trace"));
    match (ltar_dep_hash(ltar), trace_dep_hash(&trace)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}
