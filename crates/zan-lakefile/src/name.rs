//! Lean names, as Lake makes them from the name of a new package.
//!
//! This is a port of `String.toName` (`Init/Meta/Defs.lean`),
//! `Name.toString` (`Init/Data/ToString/Name.lean`) and the name helpers of
//! `Lake/CLI/Init.lean` and `Lake/Util/Casing.lean` in Lean v4.36.0
//! (Apache-2.0). The character classes of Lean are ASCII only, except for
//! the "letter like" ranges, so this file does not use the Unicode classes
//! of Rust.

use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};

use crate::error::NameError;

/// The names that Lake keeps for itself, compared in lower case.
const RESERVED: [&str; 4] = ["init", "lean", "lake", "main"];

/// Libraries of a project with Mathlib, in Mathlib v4.9.0 to v4.37.1: the
/// ones of Mathlib, and the main one of each package that it needs.
const MATHLIB_LIBRARIES: [&str; 14] = [
    "Mathlib",
    "Archive",
    "Cache",
    "Counterexamples",
    "MathlibTest",
    "Wanted",
    "Batteries",
    "Qq",
    "Aesop",
    "ProofWidgets",
    "ImportGraph",
    "LeanSearchClient",
    "Plausible",
    "Cli",
];

/// The start of an escaped part of a name.
const BEGIN_ESCAPE: char = '\u{ab}';
/// The end of an escaped part of a name.
const END_ESCAPE: char = '\u{bb}';

/// A hierarchical Lean name with string parts only, such as `Foo.Bar`.
///
/// `Display` gives the text that Lean gives for the name. It escapes a part
/// that is not an identifier, for example `«A b»`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Name {
    /// The parts, never empty.
    parts: Vec<String>,
}

impl Name {
    /// The parts of the name, from the root.
    pub fn parts(&self) -> &[String] {
        &self.parts
    }

    /// The name with each part in upper camel case, as Lake makes the name
    /// of the library: `my-pkg` gives `MyPkg` and `foo_bar.baz` gives
    /// `FooBar.Baz`.
    #[must_use]
    pub fn upper_camel_case(&self) -> Name {
        Name {
            parts: self.parts.iter().map(|p| upper_camel_case(p)).collect(),
        }
    }

    /// The name with each part escaped, as Lake writes a library name in
    /// `lakefile.lean`: `«Foo».«Bar»`.
    pub fn escape_all(&self) -> String {
        let parts: Vec<String> = self
            .parts
            .iter()
            .map(|p| format!("{BEGIN_ESCAPE}{p}{END_ESCAPE}"))
            .collect();
        parts.join(".")
    }

    /// The parts joined with `.`, with no escapes.
    pub fn plain(&self) -> String {
        self.parts.join(".")
    }

    /// The name with `-` in place of each `.`, as Lake names the package and
    /// the directory: `foo.bar` gives `foo-bar`.
    pub fn dotless(&self) -> String {
        self.plain().replace('.', "-")
    }

    /// The source file of the module with this name in `dir`:
    /// `Foo.Bar` gives `dir/Foo/Bar.lean`.
    pub fn module_file(&self, dir: &Path) -> PathBuf {
        let mut path = dir.to_path_buf();
        for (i, part) in self.parts.iter().enumerate() {
            if i + 1 == self.parts.len() {
                path.push(format!("{part}.lean"));
            } else {
                path.push(part);
            }
        }
        path
    }

    /// True if Lean writes the name with no escapes, as `Name.toString`
    /// decides it.
    fn escapes(&self) -> bool {
        let last = self.parts.last().map_or("", String::as_str);
        let inaccessible = last.contains('\u{271d}') || last == "_inaccessible";
        let macro_scopes = last == "_hyg";
        let root = self.parts.first().map_or("", String::as_str);
        let pseudo_syntax = (self.parts.len() == 1 && root == "_")
            || root.starts_with('#')
            || root.starts_with('?');
        !inaccessible && !macro_scopes && !pseudo_syntax
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let escape = self.escapes();
        for (i, part) in self.parts.iter().enumerate() {
            if i > 0 {
                f.write_str(".")?;
            }
            match escape_part(part).filter(|_| escape) {
                Some(text) => f.write_str(&text)?,
                None => f.write_str(part)?,
            }
        }
        Ok(())
    }
}

/// The name of a new package, after the checks of Lake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageName {
    name: Name,
}

impl PackageName {
    /// Make the name of a package from the text that the user gives, as
    /// `lake new` and `lake init` do.
    ///
    /// Lake removes the ASCII white space at the two ends, and rejects some
    /// names. Then it reads the text as a Lean name. If the text is not a
    /// Lean name, the name has one part, which is all of the text.
    ///
    /// ```
    /// use zan_lakefile::PackageName;
    ///
    /// let name = PackageName::parse("foo.bar").unwrap();
    /// assert_eq!(name.dotless(), "foo-bar");
    /// assert_eq!(name.root().to_string(), "Foo.Bar");
    /// let name = PackageName::parse("a b").unwrap();
    /// assert_eq!(name.root().to_string(), "«A b»");
    /// assert!(PackageName::parse("Lake").is_err());
    /// ```
    ///
    /// # Errors
    ///
    /// Lake rejects the name, or Lake cannot make a module from it. Lake
    /// stops with a panic for a name with a number part, such as `a.1`, and
    /// writes files outside the directory for a part such as `«..»`. zan
    /// rejects these names.
    pub fn parse(text: &str) -> Result<PackageName, NameError> {
        let text = text.trim_matches(is_whitespace);
        if text.is_empty() || text.chars().all(|c| c == '.') || text.contains(['/', '\\']) {
            return Err(NameError::Illegal(text.to_owned()));
        }
        if RESERVED.contains(&text.to_ascii_lowercase().as_str()) {
            return Err(NameError::Reserved(text.to_owned()));
        }
        let parts = match split_name(text) {
            Some(parts) => parts,
            None => vec![Part::Str(text.to_owned())],
        };
        let mut strings = Vec::with_capacity(parts.len());
        for part in parts {
            match part {
                Part::Str(s) if !s.is_empty() && s != "." && s != ".." => strings.push(s),
                Part::Str(s) | Part::Num(s) => {
                    return Err(NameError::Part {
                        name: text.to_owned(),
                        part: s,
                    });
                }
            }
        }
        Ok(PackageName {
            name: Name { parts: strings },
        })
    }

    /// Check that the name is not the one of a library that a project with
    /// Mathlib has. Lean looks for a module by the first part of its
    /// name, so `Mathlib.Order` would come from the new project. The case
    /// does not count, because some file systems ignore it.
    ///
    /// ```
    /// use zan_lakefile::PackageName;
    ///
    /// assert!(PackageName::parse("Mathlib").unwrap().check_mathlib().is_err());
    /// assert!(PackageName::parse("my_mathlib").unwrap().check_mathlib().is_ok());
    /// ```
    ///
    /// # Errors
    ///
    /// The name is the one of a library of Mathlib or of a package that
    /// Mathlib needs.
    pub fn check_mathlib(&self) -> Result<(), NameError> {
        let root = self.root();
        let first = root.parts().first().map_or("", String::as_str);
        match MATHLIB_LIBRARIES
            .iter()
            .find(|library| library.eq_ignore_ascii_case(first))
        {
            Some(library) => Err(NameError::Mathlib {
                name: self.name.plain(),
                library,
            }),
            None => Ok(()),
        }
    }

    /// The name as a Lean name.
    pub fn name(&self) -> &Name {
        &self.name
    }

    /// The name of the package in the configuration file and in
    /// `README.md`: the name with `-` in place of each `.`.
    pub fn dotless(&self) -> String {
        self.name.dotless()
    }

    /// The name of the library that Lake makes first: the name in upper
    /// camel case.
    pub fn root(&self) -> Name {
        self.name.upper_camel_case()
    }

    /// The name of the executable: the dotless name in ASCII lower case.
    pub fn exe(&self) -> String {
        self.dotless().to_ascii_lowercase()
    }
}

impl fmt::Display for PackageName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.dotless())
    }
}

/// Lean's `String.quote`, which `repr` uses for a string.
///
/// ```
/// assert_eq!(zan_lakefile::quote("a \"b\"\n"), r#""a \"b\"\n""#);
/// ```
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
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

/// A part of a name before the checks: a string or a number.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Part {
    Str(String),
    /// The digits of a number part.
    Num(String),
}

/// `Char.isWhitespace` of Lean: ASCII space, tab, CR and LF.
fn is_whitespace(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n')
}

/// `isLetterLike` of Lean.
fn is_letter_like(c: char) -> bool {
    let v = u32::from(c);
    ((0x3b1..=0x3c9).contains(&v) && v != 0x3bb)
        || ((0x391..=0x3a9).contains(&v) && v != 0x3a0 && v != 0x3a3)
        || (0x3ca..=0x3fb).contains(&v)
        || (0x1f00..=0x1ffe).contains(&v)
        || (0x2100..=0x214f).contains(&v)
        || (0x1d49c..=0x1d59f).contains(&v)
        || ((0xc0..=0xff).contains(&v) && v != 0xd7 && v != 0xf7)
        || (0x100..=0x17f).contains(&v)
}

/// `isSubScriptAlnum` of Lean.
fn is_sub_script_alnum(c: char) -> bool {
    let v = u32::from(c);
    (0x2080..=0x2089).contains(&v)
        || (0x2090..=0x209c).contains(&v)
        || (0x1d62..=0x1d6a).contains(&v)
        || v == 0x2c7c
}

/// `isIdFirst` of Lean.
pub(crate) fn is_id_first(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || is_letter_like(c)
}

/// `isIdRest` of Lean.
pub(crate) fn is_id_rest(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(c, '_' | '\'' | '!' | '?')
        || is_letter_like(c)
        || is_sub_script_alnum(c)
}

/// `String.toName` of Lean: split a name literal at the dots. `None` is the
/// anonymous name, for text that is not a name literal.
pub(crate) fn split_name(text: &str) -> Option<Vec<Part>> {
    let mut parts = Vec::new();
    let mut rest = text;
    loop {
        let first = rest.chars().next()?;
        let len = if first == BEGIN_ESCAPE {
            let end = rest.find(END_ESCAPE)?;
            let inner = &rest[BEGIN_ESCAPE.len_utf8()..end];
            parts.push(Part::Str(inner.to_owned()));
            end + END_ESCAPE.len_utf8()
        } else if is_id_first(first) {
            let len = rest.find(|c| !is_id_rest(c)).unwrap_or(rest.len());
            parts.push(Part::Str(rest[..len].to_owned()));
            len
        } else if first.is_ascii_digit() {
            let len = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            parts.push(Part::Num(rest[..len].to_owned()));
            len
        } else {
            return None;
        };
        rest = &rest[len..];
        if let Some(next) = rest.strip_prefix('.') {
            rest = next;
        } else if rest.is_empty() {
            return Some(parts);
        } else {
            return None;
        }
    }
}

/// `escapePart` of Lean, with `force` false: the part as it is if it is an
/// identifier, else the part in `«»`. `None` if it has `»`.
pub(crate) fn escape_part(part: &str) -> Option<String> {
    let mut chars = part.chars();
    let plain = chars.next().is_some_and(is_id_first) && chars.all(is_id_rest);
    if plain {
        Some(part.to_owned())
    } else if !part.is_empty() && part.contains(END_ESCAPE) {
        None
    } else {
        Some(format!("{BEGIN_ESCAPE}{part}{END_ESCAPE}"))
    }
}

/// `toUpperCamelCaseString` of Lake: split at `_` and `-`, and make the
/// first character of each piece ASCII upper case.
fn upper_camel_case(part: &str) -> String {
    let mut out = String::with_capacity(part.len());
    for piece in part.split(['_', '-']) {
        let mut chars = piece.chars();
        if let Some(first) = chars.next() {
            out.push(first.to_ascii_uppercase());
            out.push_str(chars.as_str());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(text: &str) -> Vec<String> {
        PackageName::parse(text).unwrap().name.parts
    }

    #[test]
    fn a_name_literal_splits_at_dots() {
        assert_eq!(parts("foo.bar.baz"), ["foo", "bar", "baz"]);
        assert_eq!(parts("«a.b».c"), ["a.b", "c"]);
        assert_eq!(parts("x'?!"), ["x'?!"]);
        assert_eq!(parts("αβ"), ["αβ"]);
    }

    #[test]
    fn other_text_is_one_part() {
        assert_eq!(parts("my-pkg"), ["my-pkg"]);
        assert_eq!(parts("a b"), ["a b"]);
        assert_eq!(parts("foo."), ["foo."]);
        assert_eq!(parts("a..b"), ["a..b"]);
        assert_eq!(parts(".a"), [".a"]);
        assert_eq!(parts("«a"), ["«a"]);
        assert_eq!(parts("λ"), ["λ"]);
    }

    #[test]
    fn white_space_at_the_ends_goes() {
        assert_eq!(parts(" \tspaced\r\n"), ["spaced"]);
        // Lean's white space is ASCII only.
        assert_eq!(parts("\u{a0}x"), ["\u{a0}x"]);
    }

    #[test]
    fn lake_rejects_some_names() {
        for text in ["", "  ", ".", "...", "a/b", "a\\b"] {
            assert_eq!(
                PackageName::parse(text),
                Err(NameError::Illegal(text.trim().to_owned()))
            );
        }
        for text in ["init", "Lean", "LAKE", "main"] {
            assert_eq!(
                PackageName::parse(text),
                Err(NameError::Reserved(text.to_owned()))
            );
        }
        // Not reserved: Lake compares the whole name.
        assert!(PackageName::parse("lean.x").is_ok());
    }

    #[test]
    fn a_project_with_mathlib_cannot_have_the_name_of_its_libraries() {
        let check = |text: &str| PackageName::parse(text).unwrap().check_mathlib();
        for (text, library) in [
            ("mathlib", "Mathlib"),
            ("Mathlib", "Mathlib"),
            ("mathlib.extra", "Mathlib"),
            ("mathlib-test", "MathlibTest"),
            ("cache", "Cache"),
            ("archive", "Archive"),
            ("Counterexamples", "Counterexamples"),
            ("wanted", "Wanted"),
            ("import-graph", "ImportGraph"),
            ("proof_widgets", "ProofWidgets"),
            ("cli", "Cli"),
        ] {
            assert_eq!(
                check(text),
                Err(NameError::Mathlib {
                    name: text.to_owned(),
                    library
                })
            );
        }
        for text in ["mathlib4", "mathlib-extra", "extra.mathlib", "client"] {
            assert_eq!(check(text), Ok(()), "{text}");
        }
    }

    #[test]
    fn zan_rejects_parts_that_are_not_modules() {
        for (text, part) in [("a.1", "1"), ("2", "2"), ("«..».x", ".."), ("«»", "")] {
            assert_eq!(
                PackageName::parse(text),
                Err(NameError::Part {
                    name: text.to_owned(),
                    part: part.to_owned()
                })
            );
        }
    }

    #[test]
    fn display_escapes_as_lean_does() {
        let name = |text: &str| PackageName::parse(text).unwrap();
        assert_eq!(name("foo.bar").name().to_string(), "foo.bar");
        assert_eq!(name("a b").name().to_string(), "«a b»");
        assert_eq!(name("«a.b».c").name().to_string(), "«a.b».c");
        assert_eq!(name("my-pkg").name().to_string(), "«my-pkg»");
        // Lean does not escape a part with `»`.
        assert_eq!(name("a»b").name().to_string(), "a»b");
        // Nor a name that looks like syntax of the delaborator.
        assert_eq!(name("#x y").name().to_string(), "#x y");
        assert_eq!(name("x✝ y").name().to_string(), "x✝ y");
    }

    #[test]
    fn upper_camel_case_is_per_part() {
        let root = |text: &str| PackageName::parse(text).unwrap().root();
        assert_eq!(root("my-pkg").to_string(), "MyPkg");
        assert_eq!(root("foo_bar").to_string(), "FooBar");
        assert_eq!(root("fooBar").to_string(), "FooBar");
        assert_eq!(root("foo.bar_baz").to_string(), "Foo.BarBaz");
        assert_eq!(root("a__b-").to_string(), "AB");
        assert_eq!(root("a b").to_string(), "«A b»");
        // Lean's upper case is ASCII only.
        assert_eq!(root("élan").to_string(), "élan");
    }

    #[test]
    fn names_for_files() {
        let name = PackageName::parse("foo.bar.baz").unwrap();
        assert_eq!(name.dotless(), "foo-bar-baz");
        assert_eq!(name.exe(), "foo-bar-baz");
        assert_eq!(name.root().escape_all(), "«Foo».«Bar».«Baz»");
        assert_eq!(
            name.root().module_file(Path::new("d")),
            Path::new("d/Foo/Bar/Baz.lean")
        );
        assert_eq!(PackageName::parse("Foo-Bar").unwrap().exe(), "foo-bar");
    }

    #[test]
    fn quote_is_lean_repr() {
        assert_eq!(quote("hello"), "\"hello\"");
        assert_eq!(quote("«A b»"), "\"«A b»\"");
        assert_eq!(quote("a\\b\t\u{1}\u{7f}"), "\"a\\\\b\\t\\x01\\x7f\"");
        assert_eq!(quote("it's"), "\"it's\"");
    }
}
