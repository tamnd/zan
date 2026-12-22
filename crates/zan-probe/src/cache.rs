//! The probe cache on disk.
//!
//! The cache directory holds two kinds of files:
//!
//! - `<key>.json` is the output of one probe run, as the probe printed it.
//! - `imports/<id>.json` lists the local imports of one configuration file,
//!   from its last probe run. `<id>` is a hash of the file's path.
//! - `run/` holds the output file of each probe run while it runs. When zan
//!   asks Lake in place of the probe, it also holds Lake's copy of the
//!   package directory and Lake's TOML.
//!
//! The key holds the bytes of each local import, so zan must know the
//! imports before it can compute the key. The import list of the last run
//! gives them. If the lakefile changes its imports, the lakefile bytes change
//! too, so the key misses and the next run writes a new list.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::Error;

/// The probe cache in one directory.
#[derive(Debug, Clone)]
pub(crate) struct Cache {
    dir: PathBuf,
}

impl Cache {
    pub(crate) fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The path of the output with this key.
    pub(crate) fn output_path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.json"))
    }

    /// The output with this key, if the cache has it.
    pub(crate) fn output(&self, key: &str) -> Result<Option<Vec<u8>>, Error> {
        read_optional(&self.output_path(key))
    }

    /// Store an output under its key.
    pub(crate) fn put_output(&self, key: &str, bytes: &[u8]) -> Result<(), Error> {
        ensure_dir(&self.dir)?;
        zan_fs::write_atomic(&self.output_path(key), bytes)?;
        Ok(())
    }

    fn imports_path(&self, config_file: &Path) -> PathBuf {
        let id = blake3::hash(config_file.as_os_str().as_encoded_bytes()).to_hex();
        self.dir.join("imports").join(format!("{}.json", &id[..32]))
    }

    /// The local imports of the last run for this configuration file.
    ///
    /// A missing or broken list gives an empty list. That is safe: the key
    /// then misses for a lakefile with local imports, and zan runs the
    /// probe again.
    pub(crate) fn imports(&self, config_file: &Path) -> Result<Vec<String>, Error> {
        let Some(bytes) = read_optional(&self.imports_path(config_file))? else {
            return Ok(Vec::new());
        };
        let list: Option<Vec<String>> = serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|v| match v {
                serde_json::Value::Array(items) => items
                    .into_iter()
                    .map(|i| i.as_str().map(str::to_owned))
                    .collect(),
                _ => None,
            });
        Ok(list.unwrap_or_default())
    }

    /// Store the local imports of a run for this configuration file.
    pub(crate) fn put_imports(&self, config_file: &Path, imports: &[String]) -> Result<(), Error> {
        let path = self.imports_path(config_file);
        if let Some(parent) = path.parent() {
            ensure_dir(parent)?;
        }
        let json = serde_json::Value::from(imports.to_vec()).to_string();
        zan_fs::write_atomic(&path, json.as_bytes())?;
        Ok(())
    }
}

static RUNS: AtomicU64 = AtomicU64::new(0);

impl Cache {
    /// A new path for the output file of one probe run. No other process
    /// or thread gets the same path.
    pub(crate) fn run_file(&self) -> Result<PathBuf, Error> {
        self.run_base().map(|p| p.with_extension("json"))
    }

    /// A new path in `run/`, with no extension. No other process or thread
    /// gets the same path.
    pub(crate) fn run_base(&self) -> Result<PathBuf, Error> {
        let dir = self.dir.join("run");
        ensure_dir(&dir)?;
        Ok(dir.join(format!(
            "{}-{}",
            std::process::id(),
            RUNS.fetch_add(1, Ordering::Relaxed)
        )))
    }
}

fn ensure_dir(dir: &Path) -> Result<(), Error> {
    fs::create_dir_all(dir).map_err(Error::io("create", dir))
}

/// Read a file, or `None` if it does not exist.
pub(crate) fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, Error> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io("read", path)(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outputs_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().join("probe"));
        assert_eq!(cache.output("k").unwrap(), None);
        cache.put_output("k", b"{}").unwrap();
        assert_eq!(cache.output("k").unwrap().as_deref(), Some(&b"{}"[..]));
    }

    #[test]
    fn imports_round_trip_per_file() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path());
        let a = Path::new("/w/lakefile.lean");
        let b = Path::new("/w/sub/lakefile.lean");
        assert_eq!(cache.imports(a).unwrap(), Vec::<String>::new());
        cache.put_imports(a, &["/w/A.olean".to_owned()]).unwrap();
        assert_eq!(cache.imports(a).unwrap(), ["/w/A.olean"]);
        assert_eq!(cache.imports(b).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn a_broken_import_list_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path());
        let a = Path::new("/w/lakefile.lean");
        cache.put_imports(a, &[]).unwrap();
        fs::write(cache.imports_path(a), b"[1, 2").unwrap();
        assert_eq!(cache.imports(a).unwrap(), Vec::<String>::new());
    }
}
