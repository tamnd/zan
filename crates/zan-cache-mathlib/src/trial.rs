//! Check `.ltar` files without a project to unpack them into.
//!
//! `zan pack` gives the files to a person with no network, who cannot get
//! a damaged one again. The name of a file and the hash in its header say
//! nothing about its other bytes, so the only complete check is an unpack:
//! `leantar` reads all of the file, and Lake's hashes in the trace then
//! show whether the build files are the right ones (see [`crate::verify`]).
//!
//! zan unpacks one batch after another into a directory of its own and
//! removes it at once, so all of Mathlib needs little free space.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::{fs, thread};

use crate::error::Error;
use crate::hash::{Module, ltar_name, module_path};
use crate::project::LIB_DIR;
use crate::unpack::{Item, MAX_BATCH, Unpacker};
use crate::{
    LEANTAR_THREADS, Project, available_memory, in_mathlib, leantar_processes, ltar_dep_hash,
    parallel, trace_dep_hash, unchecked,
};

/// Where the build files of Mathlib go, in the directory of a batch.
const MATHLIB: &str = "mathlib";

/// Check the `.ltar` file of each module in `modules`:
/// - `leantar` can unpack all of it;
/// - the hash in its header is the hash of the trace in it;
/// - the build files have the hashes that the trace has, as after a `get`.
///
/// `dir` is a directory for the unpacked files. It is empty again after the
/// call, also after an error. `done` gets the number of files of each batch
/// that is good.
///
/// # Errors
///
/// [`Error::BadArchive`] with the first file that is not good. As in a
/// `get`, zan or `leantar` can remove such a file, so that the next `get`
/// downloads it again.
pub fn trial(
    project: &Project,
    modules: &[Module],
    cache_dir: &Path,
    leantar: &Path,
    dir: &Path,
    done: &(dyn Fn(usize) + Sync),
) -> Result<(), Error> {
    let items: Vec<Item> = modules
        .iter()
        .map(|module| Item {
            file: cache_dir.join(ltar_name(module.hash)),
            in_mathlib: in_mathlib(&module.name),
            module: module.name.to_string(),
            package: package(project, module),
            incomplete: false,
        })
        .collect();
    let batches: Vec<(usize, &[Item])> = items.chunks(MAX_BATCH).enumerate().collect();
    let threads = thread::available_parallelism().map_or(4, std::num::NonZero::get);
    let failed = AtomicBool::new(false);
    let results = parallel::map(
        &batches,
        leantar_processes(threads, available_memory()),
        |&(n, batch)| {
            if failed.load(Ordering::Relaxed) {
                return Ok(());
            }
            let result = in_new_dir(&dir.join(format!("trial-{n}")), |root| {
                check(root, leantar, LEANTAR_THREADS.min(threads), batch)
            });
            match &result {
                Ok(()) => done(batch.len()),
                Err(_) => failed.store(true, Ordering::Relaxed),
            }
            result
        },
    );
    results.into_iter().collect()
}

/// The directory of the package of `module` in the directory of a batch.
/// The paths in an `.ltar` file come from the computer that built Mathlib,
/// so they do not follow the directories of this project.
fn package(project: &Project, module: &Module) -> Option<PathBuf> {
    if in_mathlib(&module.name) {
        return Some(MATHLIB.into());
    }
    let source = project.source_dir(&module.name)?;
    Some(match source.file_name() {
        Some(name) => Path::new(".lake/packages").join(name),
        None => ".".into(),
    })
}

/// Call `work` with the new directory `dir`, and remove it.
fn in_new_dir(dir: &Path, work: impl FnOnce(&Path) -> Result<(), Error>) -> Result<(), Error> {
    let base = dir.join(MATHLIB);
    fs::create_dir_all(&base).map_err(|e| Error::io("create directory", &base, e))?;
    let result = work(dir);
    zan_fs::clean_dir(dir);
    result
}

fn check(root: &Path, leantar: &Path, threads: usize, batch: &[Item]) -> Result<(), Error> {
    let unpacker = Unpacker {
        root: root.to_owned(),
        mathlib_dir: MATHLIB.into(),
        moved: BTreeMap::new(),
        force: false,
        processes: 1,
        threads,
    };
    if let Err(e) = unpacker.run(leantar, false, batch) {
        return Err(match e {
            Error::Leantar { .. } => find_bad(root, &unpacker, leantar, batch).unwrap_or(e),
            e => e,
        });
    }
    let bad = |item: &Item, why: String| Error::BadArchive {
        module: item.module.clone(),
        path: item.file.clone(),
        why,
    };
    for item in batch {
        let module = module_path(&zan_imports::Name::parse(&item.module), "trace");
        let trace = item
            .package
            .as_ref()
            .and_then(|package| trace_dep_hash(&root.join(package).join(LIB_DIR).join(module)));
        let why = match (ltar_dep_hash(&item.file), trace) {
            (Some(header), Some(trace)) if header == trace => continue,
            (Some(header), Some(trace)) => {
                format!("its header has the hash {header:016x}, but its trace has {trace:016x}")
            }
            (_, None) => "it has no trace of the module".to_owned(),
            (None, _) => "its header has no hash".to_owned(),
        };
        return Err(bad(item, why));
    }
    // A build file that the trace names and the archive lacks is no error,
    // as in a `get`.
    match unchecked::check(root, batch, threads)?.failed.first() {
        Some(failed) => Err(bad(
            &batch[failed.index],
            format!("`{}` {}", failed.bad.path.display(), failed.why()),
        )),
        None => Ok(()),
    }
}

/// `leantar` failed on `batch`. Give the error for the first file that it
/// cannot unpack alone. `None` if it cannot unpack any of them: then the
/// files are not the cause.
fn find_bad(root: &Path, unpacker: &Unpacker, leantar: &Path, batch: &[Item]) -> Option<Error> {
    let mut worked = batch.len() == 1;
    let mut bad = None;
    for (n, item) in batch.iter().enumerate() {
        let one = std::slice::from_ref(item);
        let ran = in_new_dir(&root.join(format!("one-{n}")), |dir| {
            let unpacker = Unpacker {
                root: dir.to_owned(),
                ..unpacker.clone()
            };
            unpacker.run(leantar, false, one)
        });
        match ran {
            Ok(()) => worked = true,
            Err(_) => bad = bad.or(Some(item)),
        }
        if let (true, Some(item)) = (worked, bad) {
            return Some(Error::BadArchive {
                module: item.module.clone(),
                path: item.file.clone(),
                why: "`leantar` cannot unpack it".to_owned(),
            });
        }
    }
    None
}
