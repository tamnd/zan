//! File system primitives for zan: atomic writes, advisory locks, link modes
//! and `CACHEDIR.TAG`.
//!
//! Each error carries the operation and the path that failed, so that the
//! caller can show the path to the user without more work.

mod atomic;
mod busy;
mod cachedir;
mod clone;
mod error;
mod link;
mod lock;

pub use atomic::{
    AtomicFile, AtomicOptions, fsync_reports_earlier_errors, is_temp_name, start_write, sync_dir,
    sync_filesystem, syncfs_reports_errors, write_atomic,
};
pub use busy::{BUSY_WAIT, is_busy, retry_busy};
pub use cachedir::{
    CACHEDIR_TAG, CONTENT as CACHEDIR_CONTENT, SIGNATURE as CACHEDIR_SIGNATURE,
    ensure_cachedir_tag, is_cachedir,
};
pub use clone::{CloneGroup, clone_group, loaded_by_dyld};
pub use error::{Error, Result};
pub use link::{LinkMode, Linker, UnknownLinkMode, clone_or_copy, hard_link, link_or_copy};
pub use lock::{
    DEFAULT_TIMEOUT, LockError, LockFile, LockKind, LockOptions, TIMEOUT_VAR, holder,
    parse_timeout, wait_time,
};
