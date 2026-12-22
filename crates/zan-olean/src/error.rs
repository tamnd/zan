//! Errors from reading an `.olean` file.

use std::fmt;

use zan_errors::{Code, Diagnostic};

use crate::VERSIONS;

/// An `.olean` file that zan cannot read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The file is shorter than the header, or it does not start with
    /// `olean`.
    NotOlean,
    /// The olean version is not 2, 4 or 5.
    UnknownVersion {
        /// The version byte of the file.
        version: u8,
        /// The Lean version in the header, if it is readable.
        lean_version: String,
    },
    /// The data after the header is not a module.
    Malformed {
        /// The byte offset of the problem in the file.
        offset: u64,
        /// What is wrong.
        message: String,
    },
}

impl Error {
    /// The zan error code for this error.
    pub fn code(&self) -> Code {
        Code::OleanMismatch
    }

    /// Make a diagnostic for the `.olean` file at `file`.
    pub fn to_diagnostic(&self, file: &str) -> Diagnostic {
        let diagnostic = Diagnostic::new(self.code(), format!("Cannot read {file}"));
        match self {
            Error::NotOlean => diagnostic
                .cause("the file does not start with an .olean header")
                .hint("Build the module again. If the file came from the Mathlib cache, run `zan cache get --force` to unpack it again"),
            Error::UnknownVersion {
                version,
                lean_version,
            } => {
                let made_by = if lean_version.is_empty() {
                    String::new()
                } else {
                    format!(" from Lean {lean_version}")
                };
                diagnostic
                    .cause(format!(
                        "the file has olean version {version}{made_by}, and zan reads only versions {}",
                        versions()
                    ))
                    .hint("Update zan, or build the module again with the toolchain of the project")
            }
            Error::Malformed { offset, message } => diagnostic
                .cause(format!("the data at byte {offset} is not valid: {message}"))
                .hint("Build the module again. If the file came from the Mathlib cache, run `zan cache get --force` to unpack it again"),
        }
    }
}

/// The known versions, as "2, 4 and 5".
fn versions() -> String {
    let mut text = String::new();
    for (index, version) in VERSIONS.iter().enumerate() {
        if index > 0 {
            text.push_str(if index + 1 == VERSIONS.len() {
                " and "
            } else {
                ", "
            });
        }
        text.push_str(&version.to_string());
    }
    text
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NotOlean => f.write_str("not an .olean file"),
            Error::UnknownVersion { version, .. } => write!(f, "unknown olean version {version}"),
            Error::Malformed { offset, message } => write!(f, "byte {offset}: {message}"),
        }
    }
}

impl std::error::Error for Error {}
