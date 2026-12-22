//! Retries for a file that another process holds open on Windows.

use std::io;
use std::thread;
use std::time::Duration;

/// About how long [`retry_busy`] waits in total before it gives up.
pub const BUSY_WAIT: Duration = Duration::from_secs(2);

/// Whether the error says that another process holds the file, or a file
/// in the directory, open.
///
/// On Windows a delete or a rename then fails with "access denied" (5), a
/// sharing violation (32) or a lock violation (33). A virus scanner that
/// reads a new file causes this too, for a short time. On other systems
/// the result is always `false`, because an open file does not stop a
/// delete or a rename there.
pub fn is_busy(e: &io::Error) -> bool {
    cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33))
}

/// Run `op`, and run it again while it fails with a busy error (see
/// [`is_busy`]). The first wait is 10 ms, and each wait is two times the
/// one before, up to 500 ms, for about [`BUSY_WAIT`] in total. The result
/// is the last result of `op`.
pub fn retry_busy<T>(mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut wait = Duration::from_millis(10);
    let mut waited = Duration::ZERO;
    loop {
        match op() {
            Err(e) if is_busy(&e) && waited < BUSY_WAIT => {
                thread::sleep(wait);
                waited += wait;
                wait = (wait * 2).min(Duration::from_millis(500));
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_that_is_not_busy_returns_at_once() {
        let mut calls = 0;
        let result: io::Result<()> = retry_busy(|| {
            calls += 1;
            Err(io::Error::from(io::ErrorKind::NotFound))
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(calls, 1);
    }

    #[test]
    fn a_busy_error_is_tried_again() {
        let mut calls = 0;
        let result = retry_busy(|| {
            calls += 1;
            if calls < 3 {
                Err(io::Error::from_raw_os_error(32))
            } else {
                Ok(calls)
            }
        });
        if cfg!(windows) {
            assert_eq!(result.unwrap(), 3);
        } else {
            assert_eq!(result.unwrap_err().raw_os_error(), Some(32));
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_delete_waits_for_a_handle_without_share_delete() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("held");
        std::fs::write(&path, b"x").unwrap();
        let file = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&path)
            .unwrap();
        assert!(is_busy(&std::fs::remove_file(&path).unwrap_err()));
        let closer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            drop(file);
        });
        retry_busy(|| std::fs::remove_file(&path)).unwrap();
        closer.join().unwrap();
        assert!(!path.exists());
    }
}
