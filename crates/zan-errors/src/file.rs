//! The code and the hint for an error of the file system.

use std::io;
use std::path::Path;

use crate::{Code, Diagnostic};

impl Code {
    /// The code for an error of the file system: [`Code::PermissionDenied`],
    /// [`Code::DiskFull`] or [`Code::Internal`].
    ///
    /// On Windows a file that another process has open gives
    /// [`Code::PermissionDenied`] too. Windows uses "access denied" for that
    /// case and for a missing permission, so zan cannot tell them apart.
    pub fn of_io(e: &io::Error) -> Self {
        match e.kind() {
            _ if in_use(e) => Code::PermissionDenied,
            io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
                Code::PermissionDenied
            }
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Code::DiskFull,
            _ => Code::Internal,
        }
    }
}

impl Diagnostic {
    /// Add a hint if `e` can come from a file that another process has open
    /// on Windows. `path` is the file or the directory of the error.
    #[must_use]
    pub fn in_use_hint(self, path: &Path, e: &io::Error) -> Self {
        if in_use(e) {
            self.hint(in_use_text(path))
        } else {
            self
        }
    }

    /// Add a hint for an error of a file in the store of zan, if the user
    /// cannot write there: the store is on a read-only file system or
    /// belongs to another user.
    #[must_use]
    pub fn store_hint(self) -> Self {
        if self.code == Code::PermissionDenied {
            self.hint("You cannot write in the store of zan. Set `ZAN_CACHE_DIR` to a directory that you can write")
        } else {
            self
        }
    }
}

/// The hint for a file or a directory that another process has open on
/// Windows. Windows gives "access denied" both for such a file and for a
/// missing permission, so the hint names both.
pub fn in_use_text(path: &Path) -> String {
    format!(
        "Close the editors and Lean servers and run the command again. If it still fails, check that you may change `{}`",
        path.display()
    )
}

/// Whether Windows gives this error for a file that another process has
/// open: "access denied" (5), a sharing violation (32) or a lock violation
/// (33). An [`io::Error`] can wrap the error with the number, for example
/// as an error with a path.
fn in_use(e: &io::Error) -> bool {
    let raw = e.raw_os_error().or_else(|| {
        e.get_ref()?
            .source()?
            .downcast_ref::<io::Error>()?
            .raw_os_error()
    });
    cfg!(windows) && matches!(raw, Some(5 | 32 | 33))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt;

    /// An error with a path, as other crates make them.
    #[derive(Debug)]
    struct AtPath(io::Error);

    impl fmt::Display for AtPath {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("failed to rename `x`")
        }
    }

    impl std::error::Error for AtPath {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn the_kind_gives_the_code() {
        for (kind, code) in [
            (io::ErrorKind::PermissionDenied, Code::PermissionDenied),
            (io::ErrorKind::ReadOnlyFilesystem, Code::PermissionDenied),
            (io::ErrorKind::StorageFull, Code::DiskFull),
            (io::ErrorKind::NotFound, Code::Internal),
        ] {
            assert_eq!(Code::of_io(&io::Error::from(kind)), code, "{kind:?}");
        }
    }

    /// The numbers have a different meaning on other systems, so only
    /// Windows gives the hint.
    #[test]
    fn a_file_in_use_gives_a_hint_on_windows() {
        let sharing = || io::Error::from_raw_os_error(32);
        for e in [sharing(), io::Error::other(AtPath(sharing()))] {
            let code = Code::of_io(&e);
            let d = Diagnostic::new(code, "failed").in_use_hint(Path::new("lib/A.olean"), &e);
            if cfg!(windows) {
                assert_eq!(code, Code::PermissionDenied);
                assert!(d.hints()[0].contains("`lib/A.olean`"), "{d:?}");
            } else {
                assert_eq!(code, Code::Internal);
                assert!(d.hints().is_empty(), "{d:?}");
            }
        }
        let missing = io::Error::from(io::ErrorKind::NotFound);
        let d = Diagnostic::new(Code::Internal, "failed").in_use_hint(Path::new("x"), &missing);
        assert!(d.hints().is_empty(), "{d:?}");
    }
}
