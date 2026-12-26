//! Lean names as Lake keeps them for packages, targets and options.
//!
//! The rules are those of `Name.toString`, `Name.toStringWithSep` and
//! `stringToLegalOrSimpleName` (`Lake/Util/Name.lean`) in Lean v4.36.0
//! (Apache-2.0).

use std::fmt;

use crate::name::{Part, escape_part, split_name};

/// A part of a [`LeanName`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NamePart {
    /// A string part.
    Str(String),
    /// A number part, as decimal digits with no zeros before them.
    Num(String),
}

/// A Lean name with string and number parts, such as `Foo.Bar` or `a.1`.
/// The anonymous name has no parts.
///
/// `Display` gives `Name.toString` of Lean, which escapes a part that is
/// not an identifier: `«my-lib»`. [`LeanName::plain`] gives the text with
/// no escapes.
///
/// ```
/// use zan_lakefile::LeanName;
///
/// let name = LeanName::legal_or_simple("my-lib");
/// assert_eq!(name.to_string(), "«my-lib»");
/// assert_eq!(name.plain(), "my-lib");
/// assert_eq!(LeanName::legal_or_simple("Foo.Bar").parts().len(), 2);
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct LeanName {
    parts: Vec<NamePart>,
}

impl LeanName {
    /// `String.toName` of Lean. Text that is not a name literal gives the
    /// anonymous name.
    pub fn parse(text: &str) -> LeanName {
        let parts = split_name(text).unwrap_or_default();
        LeanName {
            parts: parts
                .into_iter()
                .map(|part| match part {
                    Part::Str(s) => NamePart::Str(s),
                    Part::Num(digits) => {
                        let digits = digits.trim_start_matches('0');
                        NamePart::Num(if digits.is_empty() { "0" } else { digits }.to_owned())
                    }
                })
                .collect(),
        }
    }

    /// A name with one string part, `Name.mkSimple` of Lean.
    pub fn simple(text: &str) -> LeanName {
        LeanName {
            parts: vec![NamePart::Str(text.to_owned())],
        }
    }

    /// `stringToLegalOrSimpleName` of Lake: the name literal, or else a name
    /// with the text as its one part. This is how Lake reads the name of a
    /// package, a target or a `[[require]]`.
    pub fn legal_or_simple(text: &str) -> LeanName {
        let name = LeanName::parse(text);
        if name.is_anonymous() {
            LeanName::simple(text)
        } else {
            name
        }
    }

    /// The name with these parts, from the root.
    pub fn from_parts(parts: Vec<NamePart>) -> LeanName {
        LeanName { parts }
    }

    /// The parts, from the root.
    pub fn parts(&self) -> &[NamePart] {
        &self.parts
    }

    /// True for the name with no parts.
    pub fn is_anonymous(&self) -> bool {
        self.parts.is_empty()
    }

    /// This name followed by the parts of `other`, `Name.append` of Lean.
    #[must_use]
    pub fn join(&self, other: &LeanName) -> LeanName {
        let mut parts = self.parts.clone();
        parts.extend(other.parts.iter().cloned());
        LeanName { parts }
    }

    /// The name with the first part removed, `Name.eraseHead` of Lean.
    #[must_use]
    pub fn erase_head(&self) -> LeanName {
        LeanName {
            parts: self.parts.iter().skip(1).cloned().collect(),
        }
    }

    /// The parts joined with `.` and no escapes, `Name.toString (escape :=
    /// false)` of Lean.
    pub fn plain(&self) -> String {
        self.with_sep(".")
    }

    /// The parts joined with `sep` and no escapes,
    /// `Name.toStringWithSep sep false` of Lean.
    pub fn with_sep(&self, sep: &str) -> String {
        let mut out = String::new();
        for (i, part) in self.parts.iter().enumerate() {
            if i > 0 {
                out.push_str(sep);
            }
            match part {
                NamePart::Str(s) | NamePart::Num(s) => out.push_str(s),
            }
        }
        out
    }

    /// True if `Name.toString` escapes the parts of this name.
    fn escapes(&self) -> bool {
        let last = match self.parts.last() {
            Some(NamePart::Str(s)) => s.as_str(),
            _ => "",
        };
        let inaccessible = last.contains('\u{271d}') || last == "_inaccessible";
        let macro_scopes = last == "_hyg";
        let pseudo_syntax = match self.parts.first() {
            Some(NamePart::Str(root)) => {
                (self.parts.len() == 1 && root == "_")
                    || root.starts_with('#')
                    || root.starts_with('?')
            }
            _ => false,
        };
        !inaccessible && !macro_scopes && !pseudo_syntax
    }
}

impl fmt::Display for LeanName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.parts.is_empty() {
            return f.write_str("[anonymous]");
        }
        let escape = self.escapes();
        for (i, part) in self.parts.iter().enumerate() {
            if i > 0 {
                f.write_str(".")?;
            }
            match part {
                NamePart::Num(n) => f.write_str(n)?,
                NamePart::Str(s) => match escape_part(s).filter(|_| escape) {
                    Some(text) => f.write_str(&text)?,
                    None => f.write_str(s)?,
                },
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_escapes_and_plain_does_not() {
        let n = LeanName::legal_or_simple("Foo.«bar baz».1");
        assert_eq!(n.parts().len(), 3);
        assert_eq!(n.to_string(), "Foo.«bar baz».1");
        assert_eq!(n.plain(), "Foo.bar baz.1");
        assert_eq!(n.with_sep("-"), "Foo-bar baz-1");
        assert_eq!(LeanName::legal_or_simple("a b").to_string(), "«a b»");
        assert_eq!(LeanName::legal_or_simple("").to_string(), "«»");
        assert_eq!(LeanName::parse("x.007").to_string(), "x.7");
        assert!(LeanName::parse("a-b").is_anonymous());
    }
}
