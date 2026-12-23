//! Error codes and diagnostics for zan.
//!
//! Every error and warning that zan raises has a [`Code`]. A [`Diagnostic`]
//! holds the code, a one-sentence message, and optional details, causes and
//! hints. This crate does not print anything. The `zan-output` crate renders
//! diagnostics for people and for `--json`.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

mod code;
mod exit;
mod file;

pub use code::{Code, Family, Level, UnknownCode};
pub use exit::Exit;
pub use file::in_use_text;

use std::fmt;

/// The maximum number of hints that a diagnostic can show.
pub const MAX_HINTS: usize = 3;

/// An error or a warning, with the information to explain it.
///
/// The message is one sentence that tells what did not happen. Details list
/// concrete items. Causes go from the outermost cause to the root cause.
/// Each hint is one action that starts with a verb.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    code: Code,
    message: String,
    details: Vec<String>,
    causes: Vec<String>,
    hints: Vec<String>,
    exit: Exit,
}

/// A result with a [`Diagnostic`] as the error.
pub type Result<T, E = Diagnostic> = std::result::Result<T, E>;

impl Diagnostic {
    /// Make a diagnostic with a code and a message.
    pub fn new(code: Code, message: impl Into<String>) -> Self {
        let exit = if matches!(code, Code::Internal) {
            Exit::Internal
        } else {
            Exit::Failure
        };
        Self {
            code,
            message: message.into(),
            details: Vec::new(),
            causes: Vec::new(),
            hints: Vec::new(),
            exit,
        }
    }

    /// Add a detail line, for example a file or a package name.
    #[must_use]
    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.details.push(detail.into());
        self
    }

    /// Add a cause. Add the outermost cause first and the root cause last.
    #[must_use]
    pub fn cause(mut self, cause: impl Into<String>) -> Self {
        self.causes.push(cause.into());
        self
    }

    /// Add the causes of a standard error and its sources, outermost first.
    #[must_use]
    pub fn cause_chain(mut self, error: &(dyn std::error::Error + 'static)) -> Self {
        let mut next = Some(error);
        while let Some(e) = next {
            let text = e.to_string();
            if self.causes.last() != Some(&text) {
                self.causes.push(text);
            }
            next = e.source();
        }
        self
    }

    /// Add a hint. zan keeps the first [`MAX_HINTS`] hints and ignores the others.
    #[must_use]
    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        if self.hints.len() < MAX_HINTS {
            self.hints.push(hint.into());
        }
        self
    }

    /// Set the exit status.
    #[must_use]
    pub fn exit(mut self, exit: Exit) -> Self {
        self.exit = exit;
        self
    }

    /// The code.
    pub fn code(&self) -> Code {
        self.code
    }

    /// The level, from the code.
    pub fn level(&self) -> Level {
        self.code.level()
    }

    /// The message.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The detail lines.
    pub fn details(&self) -> &[String] {
        &self.details
    }

    /// The causes, outermost first.
    pub fn causes(&self) -> &[String] {
        &self.causes
    }

    /// The hints. The first hint is the recommended action.
    pub fn hints(&self) -> &[String] {
        &self.hints
    }

    /// The exit status for this diagnostic when it ends the process.
    pub fn exit_status(&self) -> Exit {
        self.exit
    }
}

impl fmt::Display for Diagnostic {
    /// Write the header line, for example `error[Z0304]: No project found`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}[{}]: {}", self.level(), self.code, self.message)
    }
}

impl std::error::Error for Diagnostic {}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Outer(std::io::Error);

    impl fmt::Display for Outer {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("cannot read lean-toolchain")
        }
    }

    impl std::error::Error for Outer {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn header_has_level_code_and_message() {
        let d = Diagnostic::new(
            Code::NoProject,
            "No project found in this directory or any parent",
        );
        assert_eq!(
            d.to_string(),
            "error[Z0304]: No project found in this directory or any parent"
        );
        let w = Diagnostic::new(Code::LinkFallback, "Using copies");
        assert_eq!(w.to_string(), "warning[Z0510]: Using copies");
    }

    #[test]
    fn hints_stop_at_three() {
        let d = Diagnostic::new(Code::NoProject, "x")
            .hint("a")
            .hint("b")
            .hint("c")
            .hint("d");
        assert_eq!(d.hints(), ["a", "b", "c"]);
    }

    #[test]
    fn cause_chain_walks_sources() {
        let e = Outer(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no such file",
        ));
        let d = Diagnostic::new(Code::ToolchainFileInvalid, "x").cause_chain(&e);
        assert_eq!(d.causes(), ["cannot read lean-toolchain", "no such file"]);
    }

    #[test]
    fn exit_status_follows_the_code() {
        assert_eq!(
            Diagnostic::new(Code::NoProject, "x").exit_status(),
            Exit::Failure
        );
        assert_eq!(
            Diagnostic::new(Code::Internal, "x").exit_status(),
            Exit::Internal
        );
        assert_eq!(
            Diagnostic::new(Code::SetupNeedsBuild, "x")
                .exit(Exit::ImportsOutOfDate)
                .exit_status()
                .code(),
            3
        );
    }
}
