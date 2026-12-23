//! The error type of `zan-trace`.

use std::fmt;

use zan_errors::{Code, Diagnostic};

/// An error from reading a trace.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// A `.trace` file has a form that Lake cannot read. Lake builds again
    /// when it finds such a file.
    Format(String),
}

impl Error {
    /// The zan error code for this error.
    pub fn code(&self) -> Code {
        match self {
            Error::Format(_) => Code::ToolOutput,
        }
    }

    /// Make a diagnostic with the code, the message and a hint.
    pub fn to_diagnostic(&self) -> Diagnostic {
        let diagnostic = Diagnostic::new(self.code(), self.to_string());
        match self {
            Error::Format(_) => diagnostic.hint("Run `lake build` to write the trace again"),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Format(why) => write!(f, "The trace cannot be read: {why}"),
        }
    }
}

impl std::error::Error for Error {}
