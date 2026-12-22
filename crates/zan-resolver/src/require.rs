//! The `require`s of a package, as Lake reads them from a lakefile.

use std::fmt::{self, Write as _};

use zan_imports::Name;
use zan_version::lake::VerRange;

/// One `require` of a package (Lake's `Dependency`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Require {
    /// The name of the package. Lake uses it for the entry in the manifest
    /// and for the directory in the packages directory. The name in the
    /// lakefile of the package itself does not count.
    pub name: Name,
    /// The scope on Reservoir, for example `leanprover-community`, or the
    /// empty string.
    pub scope: String,
    /// The version that the `require` asks for.
    pub version: InputVer,
    /// Where the package comes from. With no source, Lake looks up the
    /// scope and the name on Reservoir.
    pub source: Option<RequireSource>,
}

impl Require {
    /// The name without escapes, as Lake prints it.
    pub fn pretty_name(&self) -> String {
        self.name.to_string_unescaped()
    }

    /// The scope and the name, for example `leanprover-community/batteries`.
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.scope, self.pretty_name())
    }
}

/// Where a `require` comes from (Lake's `DependencySrc`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequireSource {
    /// A directory, relative to the directory of the package with the
    /// `require`.
    Path {
        /// The directory.
        dir: String,
        /// Copy the directory into the packages directory. Lake of Lean
        /// v4.35.0-rc3 and later reads this; older Lake does not know it.
        copy: bool,
    },
    /// A Git repository.
    Git {
        /// The URL of the repository.
        url: String,
        /// The branch, tag or commit. With none, Lake uses `master` (from
        /// Lean v4.35) or the default branch (before).
        rev: Option<String>,
        /// The directory of the package in the repository.
        sub_dir: Option<String>,
    },
}

/// The version that a `require` asks for (Lake's `InputVer`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputVer {
    /// No version.
    None,
    /// A Git revision: `rev = "..."` in TOML, or `version = "git#..."`.
    Git(String),
    /// A range of versions on Reservoir, for example `^1.0`.
    Ver(VerRange),
    /// The `version` text of a `require` with no source, for Lake before
    /// v4.32.0, when it does not start with `git#`. That Lake keeps the
    /// text and fails only when it fetches the package from Reservoir,
    /// also for a range such as `^1.0`.
    Unsupported(String),
}

impl InputVer {
    /// Read the `version` of a `require` as `InputVer.parse` does: the text
    /// after `git#` is a revision, other text is a version range. The error
    /// is Lake's text. In a TOML lakefile, Lake puts
    /// `invalid dependency version constraint: ` before it.
    ///
    /// ```
    /// use zan_resolver::InputVer;
    ///
    /// assert_eq!(InputVer::parse("git#main"), Ok(InputVer::Git("main".to_owned())));
    /// assert!(matches!(InputVer::parse("^1.0"), Ok(InputVer::Ver(_))));
    /// assert!(InputVer::parse("1.0.0").is_err());
    /// ```
    pub fn parse(text: &str) -> Result<InputVer, String> {
        if let Some(rev) = text.strip_prefix("git#") {
            return Ok(InputVer::Git(rev.to_owned()));
        }
        VerRange::parse(text).map(InputVer::Ver)
    }
}

impl fmt::Display for InputVer {
    /// The text that Lake prints for the version: nothing, `git#REV`, or
    /// the range.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InputVer::None => Ok(()),
            InputVer::Git(rev) => write!(f, "git#{rev}"),
            InputVer::Ver(range) => range.fmt(f),
            InputVer::Unsupported(text) => f.write_str(text),
        }
    }
}

/// A string as Lean's `repr` writes it: in double quotes, with escapes for
/// `"`, `\`, new lines, tabs and other control characters.
pub(crate) fn lean_repr(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if u32::from(c) <= 31 || c == '\x7f' => {
                let _ = write!(out, "\\x{:02x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repr() {
        assert_eq!(lean_repr("v1"), "\"v1\"");
        assert_eq!(lean_repr("a\"b\\c\nd\u{1}"), "\"a\\\"b\\\\c\\nd\\x01\"");
    }

    #[test]
    fn versions() {
        assert_eq!(
            InputVer::parse("git#").unwrap(),
            InputVer::Git(String::new())
        );
        assert_eq!(InputVer::parse("^1.0").unwrap().to_string(), "^1.0");
        assert_eq!(InputVer::parse("git#v1").unwrap().to_string(), "git#v1");
        let e = InputVer::parse("1.0.0").unwrap_err();
        assert!(e.starts_with("invalid version range: bare versions are not supported"));
    }
}
