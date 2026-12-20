//! `CACHEDIR.TAG`, the standard mark for cache directories.
//!
//! Backup tools (restic, borg, `tar --exclude-caches`, rsync with
//! `--exclude-caches`) skip a directory that has this file. See
//! <https://bford.info/cachedir/>.

use std::fs;
use std::io;
use std::path::Path;

use crate::atomic::write_atomic;
use crate::error::{Context, Result};

/// The file name.
pub const CACHEDIR_TAG: &str = "CACHEDIR.TAG";

/// The signature that must start the file.
pub const SIGNATURE: &str = "Signature: 8a477f597d28d172789f06886806bc55";

/// The full text that zan writes.
pub const CONTENT: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by zan.\n# For information about cache directory tags, see https://bford.info/cachedir/\n";

/// Writes `CACHEDIR.TAG` in `dir` if the directory does not have a valid tag.
/// Returns `true` if it wrote the file.
pub fn ensure_cachedir_tag(dir: &Path) -> Result<bool> {
    if is_cachedir(dir)? {
        return Ok(false);
    }
    write_atomic(&dir.join(CACHEDIR_TAG), CONTENT.as_bytes())?;
    Ok(true)
}

/// Returns `true` if `dir` has a `CACHEDIR.TAG` that starts with the signature.
pub fn is_cachedir(dir: &Path) -> Result<bool> {
    let path = dir.join(CACHEDIR_TAG);
    match fs::read(&path) {
        Ok(bytes) => Ok(bytes.starts_with(SIGNATURE.as_bytes())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).at("read", &path),
    }
}
