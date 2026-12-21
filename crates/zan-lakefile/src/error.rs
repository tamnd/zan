//! The error for a package name that cannot be used.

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
        }
    }
}

impl std::error::Error for NameError {}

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
