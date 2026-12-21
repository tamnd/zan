//! The error type of `zan-catalogue`.

use std::fmt;

use zan_errors::{Code, Diagnostic};

use crate::codec::DecodeError;
use crate::upstream::FormatError;

/// An error from the catalogue.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// A catalogue in the binary form cannot be read.
    Decode(DecodeError),
    /// Data from `release.lean-lang.org` or GitHub cannot be read.
    Format(FormatError),
}

impl Error {
    /// The zan error code for this error.
    pub fn code(&self) -> Code {
        match self {
            Error::Decode(_) => Code::Invariant,
            Error::Format(_) => Code::VerifyFailed,
        }
    }

    /// Make a diagnostic with the code, the message and a hint.
    pub fn to_diagnostic(&self) -> Diagnostic {
        let diagnostic = Diagnostic::new(self.code(), self.to_string());
        match self {
            Error::Decode(_) => {
                diagnostic.hint("Run `zan cache clean`, then run the command again")
            }
            Error::Format(_) => diagnostic
                .hint("The server sent data that zan cannot read. Run the command again later"),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Decode(e) => e.fmt(f),
            Error::Format(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl From<DecodeError> for Error {
    fn from(e: DecodeError) -> Self {
        Error::Decode(e)
    }
}

impl From<FormatError> for Error {
    fn from(e: FormatError) -> Self {
        Error::Format(e)
    }
}
