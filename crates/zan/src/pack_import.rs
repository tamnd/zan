//! `zan pack import`: load a bundle of `zan pack` into the store, so that
//! the project opens on a computer with no network.
//!
//! A bundle comes from another person, so zan trusts nothing in it. Each
//! part first goes to a file in the staging directory of the store, and
//! into the store only after its own check:
//! - a toolchain archive has the SHA-256 of the catalogue in this zan;
//! - git finds the commit and all its files in a Git pack, and makes the id
//!   of each object from its bytes (see `zan_git::Quarantine`);
//! - a build file of Mathlib has the hash of the list in the bundle. This
//!   proves only that it is the file of the person who made the bundle. So
//!   zan says this, with the bundle id, before it unpacks anything.
//!
//! The import never runs a program from the bundle, also not the zan in it.
//! No name in the bundle becomes a path: zan makes each file name itself,
//! so a reserved name or two names that differ only in case do no harm.
//!
//! Each part appears in the store with one rename. A second import after a
//! kill goes on from there.

use std::fs::{self, File};
use std::io::{self, Read as _, Write};
use std::path::{Path, PathBuf};

use zan_cache_mathlib::{hash::ltar_name, is_ltar};
use zan_catalogue::Platform;
use zan_cli::args::GlobalArgs;
use zan_errors::{Code, Diagnostic};
use zan_fs::{AtomicOptions, LockFile};
use zan_git::{GitStore, Origin, Quarantine, RemoteUrl, Rev};
use zan_output::{Event, format};
use zan_pack::{Index, Kind, Reader, platform_name};
use zan_store::Store;
use zan_toolchain::Target;

use crate::Output;
use crate::cache_get::{archives_lock, cache_dir, user_cache_dir};
use crate::disk;
use crate::sync::and_list;
use crate::toolchain::{Bar, Context, open_store, show_outcome};
use crate::update::LazyGit;

/// What a toolchain takes on the disk for each byte of its archive, if the
/// catalogue does not have the size. The releases have about 6.
const UNPACKED: u64 = 7;

/// `zan pack import <file>`.
pub(crate) fn run(file: &Path, global: &GlobalArgs, out: &Output) -> Result<(), Diagnostic> {
    let cx = Context::new(global)?;
    let path = cx.cwd.join(file);
    let input = File::open(&path).map_err(|e| {
        Diagnostic::new(Code::of_io(&e), format!("cannot open `{}`", path.display()))
            .cause(e.to_string())
    })?;
    let mut reader = Reader::open(input).map_err(|e| e.to_diagnostic())?;
    announce(&path, &reader, out);

    let target = check_toolchains(reader.index(), &cx)?;
    let store = open_store(&cx.dirs)?;
    // An import never asks a remote.
    let git = LazyGit::new(&store, true);
    let commits = Commits::read(reader.index(), &git)?;
    let archives = Archives::open(reader.index(), store.root(), out)?;
    check_disk(reader.index(), &store, &target, &commits, &archives)?;

    let staging = store.staging("pack").map_err(|e| e.to_diagnostic())?;
    let mut counts = Counts::default();
    let mut told = false;
    while let Some(i) = reader.next() {
        match reader.index().kind(i) {
            // The user updates zan in the usual way.
            Kind::Zan(_) => reader.skip().map_err(|e| e.to_diagnostic())?,
            Kind::Git(n) => {
                let dir = staging.path().join(format!("git-{n}"));
                commits.import(n, &mut reader, &dir, &mut counts)?;
            }
            Kind::Toolchain(n) if reader.index().archives()[n].platform == target.0 => {
                let archive = staging.path().join("toolchain");
                install(&mut reader, &store, &target.1, &archive, out)?;
            }
            Kind::Toolchain(_) => reader.skip().map_err(|e| e.to_diagnostic())?,
            Kind::Mathlib(hash) => {
                if !std::mem::replace(&mut told, true) {
                    out.summary("Checking the build files of Mathlib");
                }
                archives.import(hash, &mut reader, &store, &mut counts)?;
            }
        }
    }
    let index = reader.index().clone();
    let id = reader.id().to_string();
    reader.finish().map_err(|e| e.to_diagnostic())?;
    report(&path, &index, &id, &counts, out);
    Ok(())
}

/// Say what the file is and what its parts are worth, before zan unpacks
/// any of them.
fn announce(path: &Path, reader: &Reader<File>, out: &Output) {
    let index = reader.index();
    out.summary(&format!(
        "Reading {}: {} for {}, made by zan {}",
        path.display(),
        index.toolchain(),
        and_list(&platforms(index)),
        index.zan()
    ));
    out.summary(&format!("Bundle id: {}", reader.id()));
    out.note("the build files in a bundle are only as trustworthy as the person who made it. Ask that person for the bundle id, in another way than you got the bundle, and stop if it is not the same");
}

fn platforms(index: &Index) -> Vec<String> {
    index
        .archives()
        .iter()
        .map(|a| platform_name(a.platform).to_owned())
        .collect()
}

/// Compare each toolchain archive in the index with the catalogue of this
/// zan. Gives the platform of this computer, and its archive.
fn check_toolchains(
    index: &Index,
    cx: &Context,
) -> Result<(Platform, Target<'static>), Diagnostic> {
    let wrong = |text: String| Diagnostic::new(Code::VerifyFailed, text);
    let host = Platform::host();
    let mut found = None;
    for archive in index.archives() {
        let platform = archive.platform;
        let target = zan_toolchain::resolve(index.toolchain(), &cx.cwd, cx.catalogue(), platform)
            .map_err(|e| {
            e.to_diagnostic()
                .detail("zan only installs a toolchain that is in its catalogue")
                .hint(format!(
                    "zan {} made the bundle. Use this version of zan, or a newer one",
                    index.zan()
                ))
        })?;
        // Not a channel, and not a short form of the name.
        if target.name.to_string() != index.toolchain() {
            return Err(wrong(format!(
                "the bundle does not name its toolchain in full: `{}`",
                index.toolchain()
            )));
        }
        if target.release.asset_name(platform) != archive.asset || target.sha256 != archive.sha256.0
        {
            return Err(wrong(format!(
                "the archive of {} for {} in the bundle is not the one of the release",
                index.toolchain(),
                platform_name(platform)
            ))
            .detail(format!(
                "its SHA-256 is {}, and the release has {}",
                archive.sha256,
                zan_fetch::Sha256(target.sha256)
            )));
        }
        if host == Some(platform) {
            found = Some((platform, target));
        }
    }
    found.ok_or_else(|| {
        let this = host.map_or("this computer", platform_name);
        Diagnostic::new(
            Code::NoPlatformBuild,
            format!(
                "the bundle is for {}, and not for {this}",
                and_list(&platforms(index))
            ),
        )
        .hint(format!(
            "Ask for a bundle that `zan pack` made with `--platform {}`",
            host.map_or("PLATFORM", platform_name)
        ))
    })
}

/// A commit of the index.
struct Wanted {
    url: RemoteUrl,
    rev: Rev,
    /// The store has the commit with all its files.
    present: bool,
}

struct Commits<'a> {
    /// `None` if the bundle has no Git package. Then zan needs no git.
    repos: Option<&'a GitStore>,
    commits: Vec<Wanted>,
}

impl<'a> Commits<'a> {
    fn read(index: &Index, git: &'a LazyGit<'_>) -> Result<Self, Diagnostic> {
        if index.commits().is_empty() {
            return Ok(Self {
                repos: None,
                commits: Vec::new(),
            });
        }
        // The first thing that this does is to look for git.
        let repos = git.repos().map_err(|e| e.to_diagnostic())?;
        let mut commits = Vec::with_capacity(index.commits().len());
        for commit in index.commits() {
            let error = |e: zan_git::Error| e.to_diagnostic();
            // The manifest of the project names the same URL, and `http` is
            // allowed there.
            let url = RemoteUrl::parse(&commit.url, Origin::User).map_err(error)?;
            if url.scheme() == zan_git::Scheme::File || url.normalized() != commit.url {
                return Err(Diagnostic::new(
                    Code::VerifyFailed,
                    format!(
                        "the bundle has a package with a URL that `zan pack` does not write: {}",
                        zan_git::redact(&commit.url)
                    ),
                ));
            }
            let rev = Rev::parse(&commit.rev).map_err(error)?;
            let present = repos.open(&url).is_ok_and(|repo| repo.has_all(&rev));
            commits.push(Wanted { url, rev, present });
        }
        Ok(Self {
            repos: Some(repos),
            commits,
        })
    }

    /// Check the next part, the pack of commit `n`, in the new directory
    /// `dir`, and put it into the store.
    fn import(
        &self,
        n: usize,
        reader: &mut Reader<File>,
        dir: &Path,
        counts: &mut Counts,
    ) -> Result<(), Diagnostic> {
        let wanted = &self.commits[n];
        let Some(repos) = self.repos.filter(|_| !wanted.present) else {
            counts.git_present += 1;
            return reader.skip().map_err(|e| e.to_diagnostic());
        };
        let error = |e: zan_git::Error| {
            e.to_diagnostic()
                .detail(format!("the package is {}", wanted.url.normalized()))
        };
        let quarantine = Quarantine::new(repos.git(), dir, &wanted.rev).map_err(error)?;
        copy(reader, &quarantine.pack())?;
        repos
            .open(&wanted.url)
            .and_then(|repo| repo.import_pack(&quarantine))
            .map_err(error)?;
        zan_fs::clean_dir(dir);
        counts.git_new += 1;
        Ok(())
    }
}

/// Copy the next part to the new file `path`.
fn copy(reader: &mut Reader<File>, path: &Path) -> Result<(), Diagnostic> {
    let mut file = File::create_new(path).map_err(|e| write_error(path, &e))?;
    reader.copy_to(&mut file).map_err(|e| e.to_diagnostic())
}

fn write_error(path: &Path, e: &io::Error) -> Diagnostic {
    Diagnostic::new(Code::of_io(e), format!("cannot write `{}`", path.display()))
        .cause(e.to_string())
}

/// Install the toolchain from the next part. This also puts back the
/// changed source files of an installed toolchain.
fn install(
    reader: &mut Reader<File>,
    store: &Store,
    target: &Target<'_>,
    archive: &Path,
    out: &Output,
) -> Result<(), Diagnostic> {
    copy(reader, archive)?;
    let name = target.name.to_string();
    let mut bar = Bar::new(out, &name, target.asset.size);
    let outcome = zan_toolchain::install_file(store, archive, target, &mut |event| {
        bar.event(event);
    });
    bar.clear();
    zan_fs::clean_file(archive);
    show_outcome(outcome.map_err(|e| e.to_diagnostic())?, &name, out);
    Ok(())
}

/// The directory of the build files of Mathlib.
struct Archives {
    dir: PathBuf,
    /// The directory is the one of the store, so that a file in the staging
    /// directory is on the same disk.
    in_store: bool,
    /// Keeps `zan gc` from the files.
    _lock: Option<LockFile>,
}

impl Archives {
    fn open(index: &Index, store_root: &Path, out: &Output) -> Result<Self, Diagnostic> {
        let dir = cache_dir(store_root);
        let in_store = user_cache_dir().is_none();
        let used = (0..index.parts().len()).any(|i| matches!(index.kind(i), Kind::Mathlib(_)));
        if used {
            fs::create_dir_all(&dir).map_err(|e| write_error(&dir, &e))?;
        }
        let lock = if used && in_store {
            Some(archives_lock(&dir, out)?)
        } else {
            None
        };
        Ok(Self {
            dir,
            in_store,
            _lock: lock,
        })
    }

    /// Put the next part into the directory as the file for `hash`. A file
    /// that is there already stays: the bundle must not change what other
    /// projects use. Only a file that is no `.ltar` file goes.
    fn import(
        &self,
        hash: u64,
        reader: &mut Reader<File>,
        store: &Store,
        counts: &mut Counts,
    ) -> Result<(), Diagnostic> {
        let path = self.dir.join(ltar_name(hash));
        if let Some(file) = open_ltar(&path) {
            let mut compare = Compare { file, same: true };
            reader
                .copy_to(&mut compare)
                .map_err(|e| e.to_diagnostic())?;
            if compare.same() {
                counts.mathlib_present += 1;
            } else {
                counts.mathlib_kept += 1;
            }
            return Ok(());
        }
        let error = |e: zan_fs::Error| {
            Diagnostic::new(
                Code::of_io(e.io()),
                format!("cannot write `{}`", path.display()),
            )
            .cause(e.to_string())
        };
        let mut options = AtomicOptions::new().sync(false).sync_dir(false);
        if self.in_store {
            options = options.staging(store.tmp());
        }
        let file = options.create(&path).map_err(error)?;
        let mut out = Start {
            file: file.file(),
            start: Vec::with_capacity(4),
        };
        reader.copy_to(&mut out).map_err(|e| e.to_diagnostic())?;
        if !is_ltar(&out.start) {
            return Err(Diagnostic::new(
                Code::VerifyFailed,
                format!(
                    "`{}` in the bundle is no archive of build files",
                    ltar_name(hash)
                ),
            ));
        }
        file.commit().map_err(error)?;
        counts.mathlib_new += 1;
        Ok(())
    }
}

/// The file at `path`, if it starts as an `.ltar` file does.
fn open_ltar(path: &Path) -> Option<File> {
    let mut start = [0; 4];
    File::open(path).ok()?.read_exact(&mut start).ok()?;
    // Open it again, to read it from its start.
    is_ltar(&start).then(|| File::open(path).ok()).flatten()
}

/// Writes to a file and keeps the first 4 bytes.
struct Start<'a> {
    file: &'a File,
    start: Vec<u8>,
}

impl Write for Start<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = self.file.write(data)?;
        let more = 4 - self.start.len();
        self.start.extend_from_slice(&data[..n.min(more)]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// Compares what comes with a file, and writes nothing.
struct Compare {
    file: File,
    same: bool,
}

impl Compare {
    /// The file had the same bytes, and no more.
    fn same(mut self) -> bool {
        self.same && matches!(self.file.read(&mut [0]), Ok(0))
    }
}

impl Write for Compare {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.same {
            let mut other = vec![0; data.len()];
            self.same = self.file.read_exact(&mut other).is_ok() && other == data;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// All that the import writes must fit on the disk of the store.
fn check_disk(
    index: &Index,
    store: &Store,
    target: &(Platform, Target<'_>),
    commits: &Commits<'_>,
    archives: &Archives,
) -> Result<(), Diagnostic> {
    let mut store_needs = 0u64;
    let mut mathlib_needs = 0u64;
    for (i, part) in index.parts().iter().enumerate() {
        match index.kind(i) {
            // git also writes an index.
            Kind::Git(n) if !commits.commits[n].present => {
                store_needs = store_needs.saturating_add(part.size.saturating_mul(5) / 4);
            }
            Kind::Toolchain(n) if index.archives()[n].platform == target.0 => {
                store_needs = store_needs.saturating_add(part.size);
                let dir = store.root().join("toolchains-v1").join(target.1.dir_name());
                if !dir.is_dir() {
                    let size = target
                        .1
                        .asset
                        .unpacked
                        .map_or(part.size.saturating_mul(UNPACKED), |u| u.size);
                    store_needs = store_needs.saturating_add(size);
                }
            }
            Kind::Mathlib(hash) if open_ltar(&archives.dir.join(ltar_name(hash))).is_none() => {
                mathlib_needs = mathlib_needs.saturating_add(part.size);
            }
            _ => {}
        }
    }
    if archives.in_store {
        store_needs = store_needs.saturating_add(mathlib_needs);
    } else {
        disk::check(&archives.dir, mathlib_needs, "the import of the bundle")?;
    }
    disk::check(store.root(), store_needs, "the import of the bundle").map_err(|e| {
        if mathlib_needs == 0 {
            e
        } else {
            e.detail("the unpacked build files of Mathlib need more space later, about 8 GB")
        }
    })
}

/// What the import did.
#[derive(Default)]
struct Counts {
    git_new: u64,
    git_present: u64,
    mathlib_new: u64,
    mathlib_present: u64,
    /// The files that are different in the bundle. The store keeps its own.
    mathlib_kept: u64,
}

fn report(path: &Path, index: &Index, id: &str, counts: &Counts, out: &Output) {
    out.event(
        &Event::new("pack.imported", out.elapsed_ms())
            .field("file", path.to_string_lossy().into_owned())
            .field("id", id)
            .field("toolchain", index.toolchain())
            .field("git_new", counts.git_new)
            .field("git_present", counts.git_present)
            .field("mathlib_new", counts.mathlib_new)
            .field("mathlib_present", counts.mathlib_present)
            .field("mathlib_kept", counts.mathlib_kept),
    );
    if counts.mathlib_kept > 0 {
        out.note(&format!(
            "the store has other content for {} of Mathlib than the bundle, and zan kept the files of the store. If `zan sync --offline` finds a damaged one, run `zan cache clean` and import the bundle again",
            format::count(counts.mathlib_kept, "build file", "build files")
        ));
    }
    let mut new = Vec::new();
    if counts.git_new > 0 {
        new.push(format::count(counts.git_new, "Git package", "Git packages"));
    }
    if counts.mathlib_new > 0 {
        new.push(format::count(
            counts.mathlib_new,
            "Mathlib build file",
            "Mathlib build files",
        ));
    }
    if new.is_empty() {
        out.summary("The store has all of the bundle");
    } else {
        out.summary(&format!("Added {} to the store", and_list(&new)));
    }
    out.summary("Run `zan sync --offline` in the project to use it");
}
