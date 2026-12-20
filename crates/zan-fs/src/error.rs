use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

/// A file system error with the operation and the path that failed.
#[derive(Debug)]
pub struct Error {
    op: &'static str,
    path: PathBuf,
    source: io::Error,
}

impl Error {
    pub(crate) fn new(op: &'static str, path: &Path, source: io::Error) -> Self {
        Self {
            op,
            path: path.to_path_buf(),
            source,
        }
    }

    /// The operation that failed, for example "rename".
    pub fn op(&self) -> &'static str {
        self.op
    }

    /// The path that the operation used.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The kind of the underlying I/O error.
    pub fn kind(&self) -> io::ErrorKind {
        self.source.kind()
    }

    /// The underlying I/O error.
    pub fn io(&self) -> &io::Error {
        &self.source
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "failed to {} `{}`", self.op, self.path.display())
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

impl From<Error> for io::Error {
    fn from(err: Error) -> Self {
        io::Error::new(err.source.kind(), err)
    }
}

/// A result with a [`Error`].
pub type Result<T> = std::result::Result<T, Error>;

/// Adds the operation and the path to an I/O result.
pub(crate) trait Context<T> {
    fn at(self, op: &'static str, path: &Path) -> Result<T>;
}

impl<T> Context<T> for io::Result<T> {
    fn at(self, op: &'static str, path: &Path) -> Result<T> {
        self.map_err(|err| Error::new(op, path, err))
    }
}
