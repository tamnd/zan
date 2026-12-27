//! The bucket `cc-objects-v1`: object files that a C compiler made.
//!
//! A file is `<ab>/<key>-<hash>`. The key is the BLAKE3-256 of all that the
//! compiler reads, as 64 hex digits, and its first 2 digits are the shard.
//! The hash is the one of Lake, as 16 hex digits: the caller checks the
//! content with it, and gives it to Lake with the file. This crate does not
//! compute the two.
//!
//! No other data in the store refers to these files, and a build that does
//! not find one compiles again. So readers and writers take no lock.

use std::collections::HashMap;
use std::fs::{self, FileTimes};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use crate::COMPILED;
use crate::error::Error;
use crate::maintain::{
    PruneOptions, Pruned, dirs, disk_bytes, files, remove_read_only, stat, touched,
};
use crate::store::Store;

/// Prune removes a compiled file that no build used for this time.
pub const COMPILED_AGE: Duration = Duration::from_hours(30 * 24);

/// How old the last use of a file must be before a new use writes it down.
const USE_STEP: Duration = Duration::from_hours(24);

/// A file in the bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledFile {
    /// The path.
    pub path: PathBuf,
    /// The hash of Lake in the name.
    pub hash: String,
}

impl CompiledFile {
    /// Say that a build uses the file now, so that prune keeps it. An error
    /// changes nothing for the build, so there is none.
    pub fn used(&self) {
        let now = SystemTime::now();
        let old = |meta: fs::Metadata| {
            now.duration_since(touched(&meta))
                .is_ok_and(|age| age > USE_STEP)
        };
        if fs::metadata(&self.path).is_ok_and(old)
            && let Ok(file) = fs::File::options().write(true).open(&self.path)
        {
            let _ = file.set_times(FileTimes::new().set_modified(now));
        }
    }

    /// Remove a file whose content does not have its hash.
    pub fn remove(&self) {
        zan_fs::clean_file(&self.path);
    }
}

impl Store {
    /// The compiled files in the store, by their keys. If two files have the
    /// same key, this gives the first one by name.
    pub fn compiled(&self) -> Result<HashMap<String, CompiledFile>, Error> {
        let mut out = HashMap::new();
        for (shard, _) in dirs(&self.root().join(COMPILED))? {
            for (path, name) in files(&shard)? {
                if let Some((key, hash)) = parts(&name) {
                    out.entry(key.to_owned()).or_insert_with(|| CompiledFile {
                        path,
                        hash: hash.to_owned(),
                    });
                }
            }
        }
        Ok(out)
    }

    /// Put a clone or a copy of `file` into the store. `key` has 64 hex
    /// digits, and `hash` has 16.
    pub fn put_compiled(&self, key: &str, hash: &str, file: &Path) -> Result<(), Error> {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        debug_assert!(is_hex(key, 64) && is_hex(hash, 16), "{key}-{hash}");
        let shard = self.root().join(COMPILED).join(&key[..2]);
        fs::create_dir_all(&shard).map_err(Error::io("create", &shard))?;
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = self
            .tmp()
            .join(format!("compiled-{}-{n}", std::process::id()));
        let target = shard.join(format!("{key}-{hash}"));
        let done = zan_fs::clone_or_copy(file, &tmp)
            .map_err(Error::from)
            .and_then(|_| zan_fs::rename(&tmp, &target).map_err(Error::io("rename", &tmp)));
        if done.is_err() {
            zan_fs::clean_file(&tmp);
        }
        done
    }

    /// Remove the compiled files that no build used for [`COMPILED_AGE`].
    pub(crate) fn prune_compiled(
        &self,
        options: &PruneOptions,
        pruned: &mut Pruned,
    ) -> Result<(), Error> {
        let cutoff = options
            .now
            .checked_sub(COMPILED_AGE)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        for (shard, _) in dirs(&self.root().join(COMPILED))? {
            for (path, _) in files(&shard)? {
                let Some(meta) = stat(&path)? else { continue };
                if touched(&meta) > cutoff {
                    continue;
                }
                if !options.dry_run {
                    remove_read_only(&path)?;
                }
                pruned.compiled += 1;
                pruned.compiled_bytes += disk_bytes(&meta);
            }
        }
        Ok(())
    }
}

/// The key and the hash in the name of a file.
fn parts(name: &str) -> Option<(&str, &str)> {
    let (key, hash) = name.split_once('-')?;
    (is_hex(key, 64) && is_hex(hash, 16)).then_some((key, hash))
}

fn is_hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}
