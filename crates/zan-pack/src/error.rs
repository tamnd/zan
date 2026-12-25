//! The error type of `zan-pack`.

use std::fmt;
use std::io;

use zan_errors::{Code, Diagnostic};

use crate::index::FORMAT;

/// An error from writing or reading a bundle.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The file does not start as a bundle does.
    NotABundle,
    /// A newer zan made the bundle.
    NewerFormat {
        /// The format number in the bundle.
        found: u64,
    },
    /// The index breaks a rule of the format.
    BadIndex(String),
    /// The file has something else where the index lists a part.
    BadEntry {
        /// The path of the part that the index lists.
        path: String,
        /// The offset in the file.
        offset: u64,
    },
    /// The file ends too early.
    Truncated {
        /// The offset of the end.
        offset: u64,
    },
    /// The file has data after the last part.
    TrailingData {
        /// The offset of the data.
        offset: u64,
    },
    /// The bytes of a part are not the ones that the index lists.
    BadPart {
        /// The path of the part.
        path: String,
    },
    /// The data for a new part does not have the size that the writer
    /// planned.
    SizeChanged {
        /// The path of the part.
        path: String,
        /// The planned size in bytes.
        expected: u64,
    },
    /// A read of the bundle, or of the data for a part, failed.
    Read {
        /// The path of the part.
        path: String,
        /// The cause.
        source: io::Error,
    },
    /// A write failed.
    Write {
        /// The path of the part.
        path: String,
        /// The cause.
        source: io::Error,
    },
}

impl Error {
    pub(crate) fn read(path: &str) -> impl FnOnce(io::Error) -> Self {
        let path = path.to_owned();
        move |source| Error::Read { path, source }
    }

    pub(crate) fn write(path: &str) -> impl FnOnce(io::Error) -> Self {
        let path = path.to_owned();
        move |source| Error::Write { path, source }
    }

    /// The zan error code for this error.
    pub fn code(&self) -> Code {
        match self {
            Error::NotABundle
            | Error::NewerFormat { .. }
            | Error::BadIndex(_)
            | Error::BadEntry { .. }
            | Error::Truncated { .. }
            | Error::TrailingData { .. }
            | Error::BadPart { .. }
            | Error::SizeChanged { .. } => Code::VerifyFailed,
            Error::Read { source, .. } | Error::Write { source, .. } => Code::of_io(source),
        }
    }

    /// Makes a diagnostic with the code, the message, the cause and a hint.
    pub fn to_diagnostic(&self) -> Diagnostic {
        let mut diagnostic = Diagnostic::new(self.code(), self.to_string());
        if let Some(source) = std::error::Error::source(self) {
            diagnostic = diagnostic.cause_chain(source);
        }
        match self {
            Error::NewerFormat { .. } => diagnostic.hint("Use a newer zan"),
            Error::BadEntry { .. }
            | Error::Truncated { .. }
            | Error::TrailingData { .. }
            | Error::BadPart { .. } => {
                diagnostic.hint("Copy the bundle again, and compare the bundle id with its maker")
            }
            Error::SizeChanged { .. } => diagnostic.hint("Run the command again"),
            _ => diagnostic,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NotABundle => f.write_str("the file is not a bundle of zan pack"),
            Error::NewerFormat { found } => write!(
                f,
                "the bundle has format {found}, and this zan reads format {FORMAT}"
            ),
            Error::BadIndex(why) => write!(f, "the index of the bundle is not valid: {why}"),
            Error::BadEntry { path, offset } => write!(
                f,
                "the bundle does not have `{path}` at byte {offset}, where its index lists it"
            ),
            Error::Truncated { offset } => {
                write!(f, "the bundle is not complete: it ends at byte {offset}")
            }
            Error::TrailingData { offset } => write!(
                f,
                "the bundle has data after its last part, at byte {offset}"
            ),
            Error::BadPart { path } => write!(
                f,
                "`{path}` in the bundle does not match the BLAKE3 in its index"
            ),
            Error::SizeChanged { path, expected } => write!(
                f,
                "the data for `{path}` does not have {expected} bytes any more"
            ),
            Error::Read { path, .. } => write!(f, "zan could not read the data of `{path}`"),
            Error::Write { path, .. } => write!(f, "zan could not write the data of `{path}`"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Read { source, .. } | Error::Write { source, .. } => Some(source),
            _ => None,
        }
    }
}
