//! The errors of this crate: a package name that cannot be used, and a
//! `lakefile.toml` that Lake cannot load.

use std::fmt;

use zan_errors::{Code, Diagnostic};

/// A package name that Lake rejects, or that zan rejects because Lake
/// cannot make a module from it.
///
/// `Display` gives the message of Lake where Lake has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameError {
    /// The name is empty, has only dots, or has `/` or `\`.
    Illegal(String),
    /// The name is `init`, `lean`, `lake` or `main`, in any case.
    Reserved(String),
    /// A part of the name is a number, or cannot be a file name.
    Part {
        /// The name.
        name: String,
        /// The part.
        part: String,
    },
    /// The project needs Mathlib, and the name is the one of a library of
    /// Mathlib or of a package that Mathlib needs.
    Mathlib {
        /// The name.
        name: String,
        /// The library with that name.
        library: &'static str,
    },
}

impl NameError {
    /// The zan error code for this error.
    pub fn code(&self) -> Code {
        Code::PackageNameInvalid
    }

    /// Make a diagnostic for this error.
    pub fn to_diagnostic(&self) -> Diagnostic {
        let (name, cause) = match self {
            NameError::Illegal(name) => (
                name,
                "a package name cannot be empty or only dots, and cannot have `/` or `\\`"
                    .to_owned(),
            ),
            NameError::Reserved(name) => (
                name,
                "Lake keeps the names `init`, `lean`, `lake` and `main` for itself, in any case"
                    .to_owned(),
            ),
            NameError::Part { name, part } if part.bytes().all(|b| b.is_ascii_digit()) => (
                name,
                format!("the part `{part}` is a number, and a module name cannot have it"),
            ),
            NameError::Part { name, part } => (
                name,
                format!("the part `{part}` is not a file name, so it cannot be a module name"),
            ),
            NameError::Mathlib { name, library } => (
                name,
                format!(
                    "a project with Mathlib also has the library `{library}`, and Lean cannot tell the modules of the two apart"
                ),
            ),
        };
        Diagnostic::new(
            self.code(),
            format!("The package name `{name}` is not valid"),
        )
        .cause(cause)
        .hint("Use a name such as `my_project`")
    }
}

impl fmt::Display for NameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NameError::Illegal(name) => write!(f, "illegal package name '{name}'"),
            NameError::Reserved(_) => f.write_str("reserved package name"),
            NameError::Part { name, part } => {
                write!(f, "package name '{name}' has the part '{part}'")
            }
            NameError::Mathlib { name, library } => write!(
                f,
                "package name '{name}' is the name of the library '{library}'"
            ),
        }
    }
}

impl std::error::Error for NameError {}

/// A `lakefile.toml` that Lake cannot load.
///
/// `Display` gives one line for each error, as Lake writes them after
/// `error: `: the file, the line (from 1), the column (from 0) and the
/// message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LakefileError {
    /// The text is not TOML. The message is the one of `toml_edit`, not
    /// the one of Lake.
    Syntax {
        /// The name of the file.
        file: String,
        /// The line, from 1.
        line: usize,
        /// The column in characters, from 0.
        column: usize,
        /// The message.
        message: String,
    },
    /// The text is TOML, but Lake cannot decode it. The errors are the
    /// errors of Lake, in the order of Lake.
    Decode {
        /// The name of the file.
        file: String,
        /// The errors.
        errors: Vec<DecodeError>,
    },
}

/// An error of Lake in a `lakefile.toml`, such as
/// `key srcDir: expected string`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeError {
    /// The line, from 1.
    pub line: usize,
    /// The column in characters, from 0.
    pub column: usize,
    /// The message of Lake.
    pub message: String,
}

impl LakefileError {
    /// The zan error code for this error.
    pub fn code(&self) -> Code {
        Code::LakefileInvalid
    }

    /// Make a diagnostic for this error. Each error of Lake is a detail.
    pub fn to_diagnostic(&self) -> Diagnostic {
        let mut d = match self {
            LakefileError::Syntax { file, .. } => {
                Diagnostic::new(self.code(), format!("`{file}` is not valid TOML"))
            }
            LakefileError::Decode { file, errors } => {
                let n = errors.len();
                let what = if n == 1 { "error" } else { "errors" };
                Diagnostic::new(
                    self.code(),
                    format!("Lake cannot load `{file}`: {n} {what}"),
                )
            }
        };
        for line in self.to_string().lines() {
            d = d.detail(line);
        }
        d
    }
}

impl fmt::Display for LakefileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LakefileError::Syntax {
                file,
                line,
                column,
                message,
            } => write!(f, "{file}:{line}:{column}: {message}"),
            LakefileError::Decode { file, errors } => {
                for (i, e) in errors.iter().enumerate() {
                    if i > 0 {
                        f.write_str("\n")?;
                    }
                    write!(f, "{file}:{}:{}: {}", e.line, e.column, e.message)?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for LakefileError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_the_messages_of_lake() {
        assert_eq!(
            NameError::Illegal("a/b".into()).to_string(),
            "illegal package name 'a/b'"
        );
        assert_eq!(
            NameError::Reserved("lean".into()).to_string(),
            "reserved package name"
        );
    }

    #[test]
    fn the_diagnostic_names_the_part() {
        let part = |part: &str| NameError::Part {
            name: "a.x".into(),
            part: part.into(),
        };
        let d = part("1").to_diagnostic();
        assert_eq!(d.code(), Code::PackageNameInvalid);
        assert_eq!(d.message(), "The package name `a.x` is not valid");
        assert!(d.causes()[0].contains("is a number"));
        assert!(part("..").to_diagnostic().causes()[0].contains("not a file name"));
        assert_eq!(d.hints().len(), 1);
    }
}
