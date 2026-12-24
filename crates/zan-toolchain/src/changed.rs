//! The source files of Lean that another program changed.
//!
//! The files of a toolchain are read-only, and most of them are hard links
//! of store objects. An editor can still change one: VS Code makes the file
//! writable and writes into it when the user selects "Overwrite". The
//! object changes too, and so does each toolchain with the same file.

use std::fs;
use std::panic::resume_unwind;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::SystemTime;

use zan_store::{Node, ObjectId, Store, Tree};

use crate::{Error, RECEIPT};

/// A source file of Lean with another content than at the install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedSource {
    /// The path of the file in the toolchain.
    pub path: PathBuf,
    /// The object with the right content.
    pub object: ObjectId,
    /// Whether the file is executable.
    pub exec: bool,
}

/// The most threads that look at the source files of one toolchain.
const THREADS: usize = 8;

/// The `.lean` files under `src/` of the toolchain `dir` that do not have
/// the content that `tree` gives.
///
/// zan reads only the metadata of a file that is read-only and older than
/// the receipt. It reads each other file and compares the content. A file
/// that zan cannot read is not in the list.
pub fn changed_sources(dir: &Path, tree: &Tree) -> Vec<ChangedSource> {
    let installed = fs::metadata(dir.join(RECEIPT))
        .and_then(|m| m.modified())
        .ok();
    let sources: Vec<(&str, ObjectId, bool)> = tree
        .entries()
        .iter()
        .filter(|entry| is_source(&entry.path))
        .filter_map(|entry| match entry.node {
            Node::File { object, exec } => Some((entry.path.as_str(), object, exec)),
            _ => None,
        })
        .collect();
    if sources.is_empty() {
        return Vec::new();
    }
    // Do not take the metadata from a directory listing, although that is
    // faster on Windows. After a write through one hard link, NTFS lists the
    // old attributes, size and time at the other links until a program opens
    // them, so zan would miss the change in the other toolchains.
    let threads = thread::available_parallelism().map_or(4, |n| n.get().min(THREADS));
    thread::scope(|scope| {
        let parts: Vec<_> =
            sources
                .chunks(sources.len().div_ceil(threads))
                .map(|part| {
                    scope.spawn(move || {
                        part.iter()
                            .filter_map(|&(rel, object, exec)| {
                                changed_file(dir, rel, object, installed)
                                    .map(|path| ChangedSource { path, object, exec })
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
        parts
            .into_iter()
            .flat_map(|part| part.join().unwrap_or_else(|e| resume_unwind(e)))
            .collect()
    })
}

/// The path of the file `rel` in `dir` if its content is not `object`.
fn changed_file(
    dir: &Path,
    rel: &str,
    object: ObjectId,
    installed: Option<SystemTime>,
) -> Option<PathBuf> {
    let mut path = dir.to_path_buf();
    path.extend(rel.split('/'));
    let meta = fs::symlink_metadata(&path).ok()?;
    let old = matches!((meta.modified(), installed), (Ok(time), Some(at)) if time <= at);
    if meta.permissions().readonly() && old {
        return None;
    }
    let bytes = fs::read(&path).ok()?;
    (ObjectId::of(&bytes) != object).then_some(path)
}

/// Put the right content back at each of `changed`, from the store. The
/// result has the files whose object is missing or damaged.
pub(crate) fn restore(
    store: &Store,
    changed: Vec<ChangedSource>,
) -> Result<Vec<ChangedSource>, Error> {
    let mut left = Vec::new();
    for file in changed {
        if !store.restore_file(&file.path, &file.object, file.exec)? {
            left.push(file);
        }
    }
    Ok(left)
}

fn is_source(path: &str) -> bool {
    path.starts_with("src/") && Path::new(path).extension().is_some_and(|e| e == "lean")
}
