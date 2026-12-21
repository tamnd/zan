//! Errors from reading a manifest.

use std::fmt;

use zan_errors::{Code, Diagnostic};

/// A manifest that Lake cannot read.
///
/// `Display` gives the message of Lake for the same file, so that the
/// messages can be compared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The file is not UTF-8.
    Utf8 {
        /// The byte offset of the first byte that is not UTF-8.
        offset: usize,
    },
    /// The file is not JSON.
    Json {
        /// The byte offset of the error.
        offset: usize,
        /// The line of the error, from 1.
        line: usize,
        /// The column of the error in characters, from 1.
        column: usize,
        /// The message of Lean.
        message: String,
    },
    /// The file is JSON, but not a manifest.
    Invalid {
        /// The message of Lake.
        message: String,
        /// The schema version is too new or too old.
        version: bool,
    },
}

impl Error {
    /// The zan error code for this error.
    pub fn code(&self) -> Code {
        Code::ManifestUnreadable
    }

    /// Make a diagnostic for the manifest at `file`.
    pub fn to_diagnostic(&self, file: &str) -> Diagnostic {
        let diagnostic = Diagnostic::new(self.code(), format!("Cannot read the manifest {file}"));
        match self {
            Error::Utf8 { offset } => diagnostic
                .cause(format!("the byte at offset {offset} is not UTF-8"))
                .hint("Run `lake update` to write the manifest again"),
            Error::Json {
                line,
                column,
                message,
                ..
            } => diagnostic
                .detail(format!("{file}:{line}:{column}"))
                .cause(format!("the file is not valid JSON: {message}"))
                .hint("Fix the JSON, or run `lake update` to write the manifest again"),
            Error::Invalid {
                message,
                version: true,
            } => diagnostic.cause(message.clone()).hint(
                "Run `lake update` with the toolchain of the project to write the manifest again",
            ),
            Error::Invalid {
                message,
                version: false,
            } => diagnostic
                .cause(message.clone())
                .hint("Fix the manifest, or run `lake update` to write it again"),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Utf8 { offset } => write!(f, "invalid UTF-8 at offset {offset}"),
            Error::Json {
                offset, message, ..
            } => write!(f, "invalid JSON: offset {offset}: {message}"),
            Error::Invalid { message, .. } => f.write_str(message),
        }
    }
}

impl std::error::Error for Error {}
