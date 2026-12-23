//! Shared directories: a directory in a bucket that zan builds one time
//! and that many projects then read.
//!
//! A shared directory `<bucket>/<name>` has two files next to it. The
//! bucket is a path relative to the store root, for example
//! `mathlib-trees-v1` or `git-v1/<repository>/zan-trees`.
//!
//! - `<name>.lock`: a builder holds it exclusively, a reader holds it
//!   shared, and gc removes the directory only when it can take the lock.
//!   zan never removes a lock file, because another process can wait on
//!   it. A caller that guards the directory with a lock of its own, for
//!   example the lock of a repository, does not need this file.
//! - `<name>.ok`: the marker. It comes last, after the directory is
//!   complete. A directory with no marker is a leftover of a build that
//!   stopped. The next build removes it, and so does gc.
//!
//! A build fills a staging directory in `tmp/`, then [`SharedBuild::seal`]
//! makes the files read-only, and [`SharedBuild::publish`] moves the
//! directory into place with one rename and writes the marker. For
//! example, the Mathlib build trees use it:
//!
//! ```no_run
//! # fn main() -> Result<(), zan_store::Error> {
//! let store = zan_store::Store::open("/home/me/.cache/zan")?;
//! let dir = store.shared_dir(zan_store::MATHLIB_TREES, "0123abcd");
//! let lock = dir.lock_exclusive(|_| {})?;
//! if !dir.is_complete() {
//!     let build = dir.build(&store, &lock)?;
//!     std::fs::write(build.path().join("file"), b"data").unwrap();
//!     build.seal()?;
//!     build.publish(b"format 1\n")?;
//! }
//! # Ok(())
//! # }
//! ```
//!
//! The marker holds what the caller wants, for example a format version.
//! Its modification time is the last use: [`SharedDir::touch`] sets it, and
//! [`Store::sweep_shared`] removes a directory that no project uses when
//! its marker is older than the keep period.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use zan_fs::{LockFile, LockKind, LockOptions};

use crate::error::Error;
use crate::maintain::{StoreLock, own_bytes, remove_tree};
use crate::store::{Staging, Store};

/// The extension of the marker file, `<name>.ok`.
pub const SHARED_MARKER_EXT: &str = "ok";

/// The extension of the lock file, `<name>.lock`.
pub const SHARED_LOCK_EXT: &str = "lock";

/// A directory `<bucket>/<name>` that zan builds one time and shares.
///
/// The name must be one path component, must not start with a dot and
/// must not end in `.ok` or `.lock`. A hash in hex, or a name with a
/// commit, is a good name.
#[derive(Debug, Clone)]
pub struct SharedDir {
    bucket: String,
    name: String,
    path: PathBuf,
    lock: PathBuf,
    marker: PathBuf,
}

impl Store {
    /// The shared directory `name` in `bucket`. This makes no file.
    pub fn shared_dir(&self, bucket: &str, name: &str) -> SharedDir {
        let dir = self.root().join(bucket);
        SharedDir {
            bucket: bucket.to_owned(),
            name: name.to_owned(),
            path: dir.join(name),
            lock: dir.join(format!("{name}.{SHARED_LOCK_EXT}")),
            marker: dir.join(format!("{name}.{SHARED_MARKER_EXT}")),
        }
    }

    /// The shared directories in `bucket`, sorted by name. A missing
    /// bucket has none.
    pub fn shared_dirs(&self, bucket: &str) -> Result<Vec<SharedDir>, Error> {
        let dir = self.root().join(bucket);
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(Error::io("read directory", &dir)(e)),
        };
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(Error::io("read directory", &dir))?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            // `file_type` does not follow a symbolic link.
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) && is_shared_name(&name) {
                names.push(name);
            }
        }
        names.sort();
        Ok(names
            .iter()
            .map(|name| self.shared_dir(bucket, name))
            .collect())
    }

    /// Remove the shared directories of `bucket` that nobody needs, or
    /// count them in a dry run. The caller holds the store lock.
    ///
    /// zan skips a directory whose lock another process holds. It removes
    /// a directory with no marker, because no build runs for it, and a
    /// marker with no directory. It removes a complete directory when
    /// `used` gives `false` for its name and its marker did not change in
    /// `keep`. The marker goes first, so a reader that comes later sees an
    /// incomplete directory and builds it again.
    pub fn sweep_shared(
        &self,
        _lock: &StoreLock,
        bucket: &str,
        used: &dyn Fn(&str) -> bool,
        keep: Duration,
        now: SystemTime,
        dry_run: bool,
    ) -> Result<SharedSweep, Error> {
        let mut swept = SharedSweep::default();
        let dir = self.root().join(bucket);
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(swept),
            Err(e) => return Err(Error::io("read directory", &dir)(e)),
        };
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(Error::io("read directory", &dir))?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if let Some(base) = name.strip_suffix(&format!(".{SHARED_MARKER_EXT}")) {
                // A stray file `.ok` has the empty base name, and the
                // directory of that name is the bucket itself.
                if is_shared_name(base) {
                    names.push(base.to_owned());
                }
            } else if is_shared_name(&name) && entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                names.push(name);
            }
        }
        names.sort();
        names.dedup();
        for name in names {
            let shared = self.shared_dir(bucket, &name);
            let lock = match LockOptions::exclusive().try_lock(&shared.lock) {
                Ok(lock) => lock,
                Err(zan_fs::LockError::WouldBlock { .. } | zan_fs::LockError::Timeout { .. }) => {
                    swept.busy += 1;
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            let marker = fs::metadata(&shared.marker).ok();
            let present = fs::symlink_metadata(&shared.path).is_ok();
            let remove = match &marker {
                None => true,
                Some(_) if !present => true,
                Some(_) if used(&name) => false,
                Some(meta) => {
                    let age = meta
                        .modified()
                        .ok()
                        .and_then(|time| now.duration_since(time).ok())
                        .unwrap_or_default();
                    let bytes = if present {
                        own_bytes(std::slice::from_ref(&shared.path))?
                    } else {
                        0
                    };
                    if age < keep {
                        swept.unused += 1;
                        swept.unused_bytes += bytes;
                        false
                    } else {
                        true
                    }
                }
            };
            if !remove {
                continue;
            }
            if present {
                swept.removed += 1;
                swept.bytes += own_bytes(std::slice::from_ref(&shared.path))?;
            }
            if !dry_run {
                shared.remove(self)?;
            }
            drop(lock);
        }
        Ok(swept)
    }
}

/// What [`Store::sweep_shared`] removed, or would remove in a dry run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SharedSweep {
    /// The directories that gc removed.
    pub removed: u64,
    /// The disk bytes that their removal freed. A file that a project
    /// links too frees nothing.
    pub bytes: u64,
    /// The complete directories that nobody uses and that are newer than
    /// the keep period.
    pub unused: u64,
    /// The bytes that their removal would free.
    pub unused_bytes: u64,
    /// The directories whose lock another process held.
    pub busy: u64,
}

/// The name can be a shared directory: one component, no leading dot, and
/// not a marker or a lock file.
fn is_shared_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains(['/', '\\'])
        && !name.ends_with(&format!(".{SHARED_MARKER_EXT}"))
        && !name.ends_with(&format!(".{SHARED_LOCK_EXT}"))
}

impl SharedDir {
    /// The directory, `<bucket>/<name>`.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The name of the directory in its bucket.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The lock file, `<bucket>/<name>.lock`.
    pub fn lock_path(&self) -> &Path {
        &self.lock
    }

    /// The marker file, `<bucket>/<name>.ok`.
    pub fn marker_path(&self) -> &Path {
        &self.marker
    }

    /// The directory is there and has its marker.
    pub fn is_complete(&self) -> bool {
        self.marker.is_file() && self.path.is_dir()
    }

    /// The content of the marker, if the directory is complete.
    pub fn marker(&self) -> Option<Vec<u8>> {
        if !self.path.is_dir() {
            return None;
        }
        fs::read(&self.marker).ok()
    }

    /// Take the lock shared, as a reader does. If another process holds it
    /// exclusively, this calls `on_wait` with its process id and waits with
    /// no time limit.
    pub fn lock_shared(&self, on_wait: impl FnOnce(Option<u32>)) -> Result<LockFile, Error> {
        self.lock(LockOptions::shared(), on_wait)
    }

    /// Take the lock exclusively, as a builder does. If another process
    /// holds it, this calls `on_wait` with its process id and waits with no
    /// time limit.
    pub fn lock_exclusive(&self, on_wait: impl FnOnce(Option<u32>)) -> Result<LockFile, Error> {
        self.lock(LockOptions::exclusive(), on_wait)
    }

    fn lock(
        &self,
        options: LockOptions,
        on_wait: impl FnOnce(Option<u32>),
    ) -> Result<LockFile, Error> {
        if let Some(parent) = self.lock.parent() {
            fs::create_dir_all(parent).map_err(Error::io("create directory", parent))?;
        }
        Ok(options.timeout(None).lock(&self.lock, on_wait)?)
    }

    /// Start a build. `lock` must be an exclusive lock that guards this
    /// directory: the lock that [`SharedDir::lock_exclusive`] gives, or a
    /// lock of the caller that covers the directory, for example the lock
    /// of a repository.
    ///
    /// This removes the marker, an old directory and the staging
    /// directories of builds that stopped, and gives a new staging
    /// directory. Dropping the build removes the staging directory.
    pub fn build<'s>(&self, store: &'s Store, lock: &LockFile) -> Result<SharedBuild<'s>, Error> {
        if lock.kind() != LockKind::Exclusive {
            return Err(Error::io("build", &self.path)(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the build needs an exclusive lock",
            )));
        }
        self.remove(store)?;
        let prefix = self.staging_prefix();
        if let Ok(entries) = fs::read_dir(store.tmp()) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(rest) = name.to_str().and_then(|name| name.strip_prefix(&prefix)) else {
                    continue;
                };
                if is_unique_suffix(rest) {
                    let path = entry.path();
                    remove_tree(&path).map_err(Error::io("remove", &path))?;
                }
            }
        }
        Ok(SharedBuild {
            store,
            staging: store.staging(&prefix)?,
            dir: self.clone(),
        })
    }

    /// Record a use: set the time of the marker to now. A failure only
    /// makes the directory look older to gc, so it is ignored.
    pub fn touch(&self) {
        if let Ok(file) = fs::File::options().write(true).open(&self.marker) {
            let _ = file.set_modified(SystemTime::now());
        }
    }

    /// Remove the marker, for example after a check found damage. The next
    /// build makes the directory again.
    pub fn invalidate(&self) -> Result<(), Error> {
        remove_file(&self.marker)
    }

    /// Remove the marker first, then the directory. The caller holds an
    /// exclusive lock that guards the directory. Gives `true` if the
    /// directory was there.
    pub fn remove(&self, store: &Store) -> Result<bool, Error> {
        remove_file(&self.marker)?;
        if fs::symlink_metadata(&self.path).is_err() {
            return Ok(false);
        }
        store.discard(&self.path)?;
        Ok(true)
    }

    /// The start of the names of the staging directories of this
    /// directory in `tmp/`.
    fn staging_prefix(&self) -> String {
        format!(
            "shared.{}.{}",
            self.bucket.replace(['/', '\\'], "."),
            self.name
        )
    }
}

/// `rest` is the part that [`crate::store::unique`] adds to a name:
/// `-<pid>-<count>-<nanos>`.
fn is_unique_suffix(rest: &str) -> bool {
    let Some(rest) = rest.strip_prefix('-') else {
        return false;
    };
    let parts: Vec<&str> = rest.split('-').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// A build of a [`SharedDir`] in a staging directory.
#[derive(Debug)]
pub struct SharedBuild<'s> {
    store: &'s Store,
    staging: Staging,
    dir: SharedDir,
}

impl SharedBuild<'_> {
    /// The staging directory. Fill it with the content.
    pub fn path(&self) -> &Path {
        self.staging.path()
    }

    /// Make each file read-only: mode 0444, or 0555 for a file that one
    /// can run. Directories get 0755, so that the owner can still remove
    /// the tree. Symbolic links stay as they are.
    pub fn seal(&self) -> Result<(), Error> {
        seal(self.staging.path())
    }

    /// Move the staging directory into place with one rename, then write
    /// the marker with `marker` in it. A store that does not sync (see
    /// [`Store::sync`]) also writes the marker with no sync.
    pub fn publish(self, marker: &[u8]) -> Result<(), Error> {
        use std::io::Write as _;
        let SharedBuild {
            store,
            staging,
            dir,
        } = self;
        store.publish(staging, &dir.path)?;
        let mut file = zan_fs::AtomicOptions::new()
            .sync(store.syncs())
            .sync_dir(store.syncs())
            .create(&dir.marker)?;
        file.write_all(marker)
            .map_err(Error::io("write", file.temp_path()))?;
        file.commit()?;
        Ok(())
    }
}

/// Set the modes of [`SharedBuild::seal`] in the tree at `root`.
fn seal(root: &Path) -> Result<(), Error> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        set_mode(&dir, true)?;
        let entries = fs::read_dir(&dir).map_err(Error::io("read directory", &dir))?;
        for entry in entries {
            let entry = entry.map_err(Error::io("read directory", &dir))?;
            let kind = entry
                .file_type()
                .map_err(Error::io("read directory", &dir))?;
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                set_mode(&entry.path(), false)?;
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn set_mode(path: &Path, dir: bool) -> Result<(), Error> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if dir {
        0o755
    } else {
        let meta = fs::symlink_metadata(path).map_err(Error::io("read metadata", path))?;
        if meta.permissions().mode() & 0o111 == 0 {
            0o444
        } else {
            0o555
        }
    };
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(Error::io("set the mode of", path))
}

#[cfg(not(unix))]
fn set_mode(path: &Path, dir: bool) -> Result<(), Error> {
    if dir {
        return Ok(());
    }
    let mut permissions = fs::metadata(path)
        .map_err(Error::io("read metadata", path))?
        .permissions();
    permissions.set_readonly(true);
    fs::set_permissions(path, permissions).map_err(Error::io("set the mode of", path))
}

/// Remove a file. A file that is not there is not an error.
fn remove_file(path: &Path) -> Result<(), Error> {
    match zan_fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(Error::io("remove", path)(e)),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_skip_markers_locks_and_dots() {
        assert!(is_shared_name("0123abcd"));
        assert!(is_shared_name("batteries@1234"));
        assert!(!is_shared_name("0123abcd.ok"));
        assert!(!is_shared_name("0123abcd.lock"));
        assert!(!is_shared_name(".hidden"));
        assert!(!is_shared_name("a/b"));
        assert!(!is_shared_name(""));
    }

    #[test]
    fn the_suffix_is_the_one_of_unique() {
        let name = crate::store::unique("shared.b.n");
        let rest = name.strip_prefix("shared.b.n").unwrap();
        assert!(is_unique_suffix(rest), "{rest}");
        assert!(!is_unique_suffix("-x-1-2-3"));
        assert!(!is_unique_suffix("x-1-2"));
        assert!(!is_unique_suffix(""));
    }
}
