//! Lean names.
//!
//! The parser and the printer are translations of `String.toName` and
//! `Name.toString` in `Init/Meta/Defs.lean` from Lean 4 (Copyright (c)
//! Microsoft Corporation, Apache-2.0).

use std::fmt;

use crate::chars::{ID_BEGIN_ESCAPE, ID_END_ESCAPE, is_id_first, is_id_rest};

/// One part of a Lean name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Part {
    /// A string part, without the `«` and `»` of an escape.
    Str(String),
    /// A number part. Lean allows any natural number. zan keeps the digits
    /// without leading zeros, so that the part can have any size.
    Num(String),
}

/// A hierarchical Lean name, such as `Mathlib.Data.Nat.Basic`.
///
/// The name with no parts is the anonymous name. Lean prints it as
/// `[anonymous]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Name {
    parts: Vec<Part>,
}

impl Name {
    /// The anonymous name.
    pub const fn anonymous() -> Self {
        Name { parts: Vec::new() }
    }

    /// Make a name from its parts.
    pub fn from_parts(parts: Vec<Part>) -> Self {
        Name { parts }
    }

    /// Make a name from string parts.
    ///
    /// ```
    /// let name = zan_imports::Name::from_strs(["Mathlib", "Init"]);
    /// assert_eq!(name.to_string(), "Mathlib.Init");
    /// ```
    pub fn from_strs<I, S>(parts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Name {
            parts: parts.into_iter().map(|s| Part::Str(s.into())).collect(),
        }
    }

    /// The parts of the name, from the root.
    pub fn parts(&self) -> &[Part] {
        &self.parts
    }

    /// Whether this is the anonymous name.
    pub fn is_anonymous(&self) -> bool {
        self.parts.is_empty()
    }

    /// Add a part at the end.
    pub fn push(&mut self, part: Part) {
        self.parts.push(part);
    }

    /// Parse a name as `String.toName` of Lean does.
    ///
    /// The parts are separated by `.`. A part is an identifier, a number, or
    /// any text between `«` and `»`. The result is the anonymous name if the
    /// text is not a name, as in Lean.
    ///
    /// ```
    /// use zan_imports::{Name, Part};
    /// let name = Name::parse("a.«b.c».01");
    /// assert_eq!(name.parts(), [
    ///     Part::Str("a".into()),
    ///     Part::Str("b.c".into()),
    ///     Part::Num("1".into()),
    /// ]);
    /// assert!(Name::parse("doc-gen4").is_anonymous());
    /// ```
    pub fn parse(text: &str) -> Name {
        Name {
            parts: split_name_literal(text).unwrap_or_default(),
        }
    }

    /// Parse a name as the JSON decoder of Lean does: `[anonymous]` is the
    /// anonymous name, and other text must be a name.
    pub fn from_json_str(text: &str) -> Option<Name> {
        if text == "[anonymous]" {
            return Some(Name::anonymous());
        }
        let name = Name::parse(text);
        (!name.is_anonymous()).then_some(name)
    }

    /// The name without escapes, as `Name.toString (escape := false)` gives.
    /// Lake uses this form for the directory of a package.
    pub fn to_string_unescaped(&self) -> String {
        self.render(false)
    }

    fn render(&self, escape: bool) -> String {
        if self.parts.is_empty() {
            return "[anonymous]".to_owned();
        }
        let escape = escape
            && !self.is_inaccessible_user_name()
            && !self.has_macro_scopes()
            && !self.maybe_pseudo_syntax();
        let mut out = String::new();
        for (i, part) in self.parts.iter().enumerate() {
            if i > 0 {
                out.push('.');
            }
            match part {
                Part::Str(s) if escape => match escape_part(s) {
                    Some(escaped) => out.push_str(&escaped),
                    None => out.push_str(s),
                },
                Part::Str(s) | Part::Num(s) => out.push_str(s),
            }
        }
        out
    }

    /// `Name.isInaccessibleUserName`: the last string part has `✝` or is
    /// `_inaccessible`.
    fn is_inaccessible_user_name(&self) -> bool {
        self.last_str()
            .is_some_and(|s| s.contains('✝') || s == "_inaccessible")
    }

    /// `Name.hasMacroScopes`: the last string part is `_hyg`.
    fn has_macro_scopes(&self) -> bool {
        self.last_str() == Some("_hyg")
    }

    /// The last string part, after the number parts at the end.
    fn last_str(&self) -> Option<&str> {
        self.parts.iter().rev().find_map(|part| match part {
            Part::Str(s) => Some(s.as_str()),
            Part::Num(_) => None,
        })
    }

    /// Names that the delaborator makes, such as `_`, `#0` and `?u`.
    fn maybe_pseudo_syntax(&self) -> bool {
        match self.parts.as_slice() {
            [Part::Str(s)] if s == "_" => true,
            [Part::Str(root), ..] => root.starts_with('#') || root.starts_with('?'),
            _ => false,
        }
    }
}

impl fmt::Display for Name {
    /// Print the name as `Name.toString` of Lean does. Parts that are not
    /// identifiers get `«` and `»`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.render(true))
    }
}

/// `escapePart` with `force := false`: the part as it is if it is an
/// identifier, the part in `«»` otherwise, and `None` if the part has `»`.
fn escape_part(s: &str) -> Option<String> {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) if is_id_first(first) && chars.all(is_id_rest) => Some(s.to_owned()),
        _ if s.contains(ID_END_ESCAPE) => None,
        _ => Some(format!("{ID_BEGIN_ESCAPE}{s}{ID_END_ESCAPE}")),
    }
}

/// `splitNameLitAux` and the conversion of `Substring.toName`. `None` means
/// that the text is not a name literal.
fn split_name_literal(text: &str) -> Option<Vec<Part>> {
    let mut parts = Vec::new();
    let mut rest = text;
    loop {
        let first = rest.chars().next()?;
        let len = if first == ID_BEGIN_ESCAPE {
            let end = rest.find(ID_END_ESCAPE)?;
            let inner = &rest[ID_BEGIN_ESCAPE.len_utf8()..end];
            parts.push(Part::Str(inner.to_owned()));
            end + ID_END_ESCAPE.len_utf8()
        } else if is_id_first(first) {
            let len = rest.find(|c| !is_id_rest(c)).unwrap_or(rest.len());
            parts.push(Part::Str(rest[..len].to_owned()));
            len
        } else if first.is_ascii_digit() {
            let len = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            let digits = rest[..len].trim_start_matches('0');
            parts.push(Part::Num(
                if digits.is_empty() { "0" } else { digits }.to_owned(),
            ));
            len
        } else {
            return None;
        };
        rest = &rest[len..];
        if rest.is_empty() {
            return Some(parts);
        }
        rest = rest.strip_prefix('.')?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(text: &str) -> Vec<Part> {
        Name::parse(text).parts
    }

    fn s(text: &str) -> Part {
        Part::Str(text.to_owned())
    }

    fn n(text: &str) -> Part {
        Part::Num(text.to_owned())
    }

    #[test]
    fn parse_like_lean() {
        assert_eq!(parts("a.b.3"), [s("a"), s("b"), n("3")]);
        assert_eq!(parts("a.«b.c».d"), [s("a"), s("b.c"), s("d")]);
        assert_eq!(parts("«»"), [s("")]);
        assert_eq!(parts("a.01.b"), [s("a"), n("1"), s("b")]);
        assert_eq!(parts("3.a"), [n("3"), s("a")]);
        assert_eq!(parts("a!.b?'"), [s("a!"), s("b?'")]);
        assert_eq!(parts("αβ.x₁"), [s("αβ"), s("x₁")]);
        assert_eq!(parts("a.00"), [s("a"), n("0")]);
        for bad in [
            "", "a..b", "a.", ".a", "doc-gen4", "λx", "«a", "a b", "a.«b»c",
        ] {
            assert!(Name::parse(bad).is_anonymous(), "{bad}");
        }
    }

    #[test]
    fn json_names() {
        assert_eq!(Name::from_json_str("[anonymous]"), Some(Name::anonymous()));
        assert_eq!(Name::from_json_str("x-y"), None);
        assert_eq!(
            Name::from_json_str("«doc-gen4»").unwrap().parts,
            [s("doc-gen4")]
        );
    }

    #[test]
    fn print_like_lean() {
        let cases = [
            ("a.b.3", "a.b.3"),
            ("a.«b.c».d", "a.«b.c».d"),
            ("«»", "«»"),
            ("«doc-gen4»", "«doc-gen4»"),
            ("«a b».«c»", "«a b».c"),
            ("a._hyg.3", "a._hyg.3"),
            ("«a b»._hyg", "a b._hyg"),
            ("«#x».«y z»", "#x.y z"),
        ];
        for (text, printed) in cases {
            assert_eq!(Name::parse(text).to_string(), printed, "{text}");
        }
        assert_eq!(Name::anonymous().to_string(), "[anonymous]");
        assert_eq!(Name::from_strs(["a»b"]).to_string(), "a»b");
        assert_eq!(Name::parse("«doc-gen4»").to_string_unescaped(), "doc-gen4");
    }
}
