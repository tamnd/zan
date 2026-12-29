//! Checkout: make a tree appear at a path, with links into the store.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use zan_fs::{LinkMode, Linker, crash_point};

use crate::error::Error;
use crate::store::{Staging, Store, sync_tree, unique};
use crate::tree::{Node, Tree};

/// The result of [`Store::checkout`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checkout {
    /// The number of files.
    pub files: u64,
    /// The link mode that the linker committed to, or `None` if the tree
    /// has no files.
    pub mode: Option<LinkMode>,
}

impl Store {
    /// Make the files of `tree` appear at `dest`.
    ///
    /// zan builds the tree in a new directory next to `dest`, links each
    /// file from the store with `linker`, makes the symlinks after the files,
    /// syncs the directories and renames the new directory to `dest`. Thus
    /// `dest` is missing or complete, never partly there. If `dest` exists,
    /// the result is [`Error::Exists`].
    ///
    /// Directories are always new and writable. A file that is a hard link
    /// shares the read-only mode of its object.
    pub fn checkout(&self, tree: &Tree, dest: &Path, linker: &Linker) -> Result<Checkout, Error> {
        if fs::symlink_metadata(dest).is_ok() {
            return Err(Error::Exists(dest.to_path_buf()));
        }
        let parent = match dest.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        };
        fs::create_dir_all(&parent).map_err(Error::io("create directory", &parent))?;
        let name = dest
            .file_name()
            .map_or_else(|| "tree".into(), |n| n.to_string_lossy().into_owned());
        let staging = new_dir(&parent, &format!(".zan-new-{name}"))?;
        let root = staging.path();
        let mut files = 0;
        let mut links = Vec::new();
        for entry in tree.entries() {
            let path = join(root, &entry.path);
            match &entry.node {
                Node::Dir => fs::create_dir(&path).map_err(Error::io("create directory", &path))?,
                Node::File { object, exec } => {
                    let source = self.object_path(object, *exec);
                    match linker.link(&source, &path) {
                        Ok(_) => files += 1,
                        Err(e) if e.kind() == io::ErrorKind::NotFound && !source.exists() => {
                            return Err(Error::MissingObject {
                                object: *object,
                                exec: *exec,
                            });
                        }
                        Err(e) => return Err(e.into()),
                    }
                    crash_point("checkout-linked");
                }
                Node::Symlink { target } => links.push((path, target)),
            }
        }
        for (path, target) in links {
            symlink(target, &path).map_err(Error::io("create symlink", &path))?;
        }
        sync_tree(root)?;
        crash_point("checkout-synced");
        match zan_fs::rename(root, dest) {
            Ok(()) => {
                crash_point("checkout-renamed");
                staging.keep();
                zan_fs::sync_dir(&parent)?;
                Ok(Checkout {
                    files,
                    mode: linker.committed(),
                })
            }
            Err(_) if fs::symlink_metadata(dest).is_ok() => Err(Error::Exists(dest.to_path_buf())),
            Err(e) => Err(Error::io("rename", root)(e)),
        }
    }
}

/// Make a new directory with a unique name in `parent`.
fn new_dir(parent: &Path, name: &str) -> Result<Staging, Error> {
    loop {
        let path = parent.join(unique(name));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(Staging::new(path)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(Error::io("create directory", path)(e)),
        }
    }
}

/// Join a relative path with `/` separators to `root`.
pub(crate) fn join(root: &Path, rel: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    path.extend(rel.split('/'));
    path
}

#[cfg(unix)]
fn symlink(target: &str, path: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, path)
}

#[cfg(windows)]
fn symlink(target: &str, path: &Path) -> io::Result<()> {
    let target = target.replace('/', "\\");
    let resolved = path.parent().map(|p| p.join(&target));
    if resolved.is_some_and(|p| p.is_dir()) {
        std::os::windows::fs::symlink_dir(&target, path)
    } else {
        std::os::windows::fs::symlink_file(&target, path)
    }
}
