//! Versions and version ranges, as Lake parses them.
//!
//! This is a port of `StdVer.parse`, `VerRange.parse` and `InputVer.parse`
//! of `Lake/Util/Version.lean` and `Lake/Config/Dependency.lean` in Lean
//! v4.36.0 (Apache-2.0). The error messages are the messages of Lake.
//!
//! One difference: Lean numbers have no limit, and here a version part
//! must fit in a `u64`. A larger part gives the error for a part that is
//! not a number.

use std::fmt;

/// A version as Lake writes it: `1.2.3` or `1.2.3-rc1`.
///
/// ```
/// use zan_lakefile::StdVer;
///
/// let v = StdVer::parse("4.36.0-rc1").unwrap();
/// assert_eq!((v.major, v.minor, v.patch), (4, 36, 0));
/// assert_eq!(v.suffix, "rc1");
/// assert_eq!(v.to_string(), "4.36.0-rc1");
/// assert_eq!(
///     StdVer::parse("4.36").unwrap_err(),
///     "invalid version core: incorrect number of components: got 2, expected 3"
/// );
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct StdVer {
    /// The major version.
    pub major: u64,
    /// The minor version.
    pub minor: u64,
    /// The patch version.
    pub patch: u64,
    /// The text after `-`, or empty.
    pub suffix: String,
}

impl StdVer {
    /// Parse a version with the rules of Lake. The error is the message of
    /// Lake.
    pub fn parse(text: &str) -> Result<StdVer, String> {
        let mut p = Parser::new(text);
        let (major, minor, patch) = p.core()?;
        let suffix = p.suffix()?.unwrap_or_default();
        p.end()?;
        Ok(StdVer {
            major,
            minor,
            patch,
            suffix,
        })
    }
}

impl fmt::Display for StdVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.suffix.is_empty() {
            write!(f, "-{}", self.suffix)?;
        }
        Ok(())
    }
}

/// The operator of a version comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompareOp {
    /// `<`
    Lt,
    /// `<=` or `≤`
    Le,
    /// `>`
    Gt,
    /// `>=` or `≥`
    Ge,
    /// `=`
    Eq,
    /// `!=` or `≠`
    Ne,
}

/// One comparison of a version range, such as `>=1.2.0`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Comparator {
    /// The operator.
    pub op: CompareOp,
    /// The version to compare with.
    pub ver: StdVer,
    /// True if versions with a suffix also match, as for `<2.0.0-`.
    pub include_suffixes: bool,
}

/// A version range, such as `^1.2` or `>=1.0.0, <2.0.0 || 3.x`.
///
/// `Display` gives the text as it was written, as Lake does.
///
/// ```
/// use zan_lakefile::VerRange;
///
/// let r = VerRange::parse("^0.2").unwrap();
/// assert_eq!(r.to_string(), "^0.2");
/// assert_eq!(r.clauses.len(), 1);
/// assert_eq!(r.clauses[0][1].ver.to_string(), "0.3.0");
/// assert!(VerRange::parse("1.2.3").unwrap_err().starts_with("invalid version range: bare versions"));
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct VerRange {
    /// The text of the range.
    pub text: String,
    /// The clauses joined by `||`. Each clause is a list of comparisons
    /// that must all match.
    pub clauses: Vec<Vec<Comparator>>,
}

impl VerRange {
    /// Parse a version range with the rules of Lake. The error is the
    /// message of Lake.
    pub fn parse(text: &str) -> Result<VerRange, String> {
        let mut p = Parser::new(text);
        let clauses = p.range()?;
        p.end()?;
        Ok(VerRange {
            text: text.to_owned(),
            clauses,
        })
    }
}

impl fmt::Display for VerRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

/// The version that a `[[require]]` asks for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum InputVer {
    /// No version.
    None,
    /// A git revision, from `rev = "..."` or `version = "git#..."`.
    Git(String),
    /// A version range, from `version = "..."`.
    Range(VerRange),
}

impl InputVer {
    /// Parse the `version` of a `[[require]]`: `git#rev` or a range. The
    /// error is the message of Lake, without the words that the decoder
    /// puts before it.
    pub fn parse(text: &str) -> Result<InputVer, String> {
        match text.strip_prefix("git#") {
            Some(rev) => Ok(InputVer::Git(rev.to_owned())),
            None => VerRange::parse(text).map(InputVer::Range),
        }
    }
}

/// A part of a wildcard version: absent, a wildcard or a number.
#[derive(Clone, Copy)]
enum Part {
    None,
    Wild,
    Nat(u64),
}

/// A parser over the text, as the `EStateM` parsers of Lake.
struct Parser<'a> {
    text: &'a str,
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Parser<'a> {
        Parser { text, pos: 0 }
    }

    fn rest(&self) -> &'a str {
        &self.text[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn at_end(&self) -> bool {
        self.pos == self.text.len()
    }

    /// `runVerParse`: the parse must use all the text.
    fn end(&self) -> Result<(), String> {
        if self.at_end() {
            Ok(())
        } else {
            Err(format!(
                "unexpected characters at end of version: {}",
                self.rest()
            ))
        }
    }

    /// `parseVerComponents`: parts of ASCII letters, digits and `*`,
    /// split at `.`. The last part can be empty.
    fn components(&mut self) -> Vec<&'a str> {
        let mut parts = Vec::new();
        let mut start = self.pos;
        loop {
            match self.peek() {
                Some('.') => {
                    parts.push(&self.text[start..self.pos]);
                    self.pos += 1;
                    start = self.pos;
                }
                Some(c) if c.is_ascii_alphanumeric() || c == '*' => self.pos += 1,
                _ => {
                    parts.push(&self.text[start..self.pos]);
                    return parts;
                }
            }
        }
    }

    /// `SemVerCore.parseM`.
    fn core(&mut self) -> Result<(u64, u64, u64), String> {
        let parts = self.components();
        let core = if let [major, minor, patch] = parts[..] {
            nat("major", major)
                .and_then(|major| Ok((major, nat("minor", minor)?, nat("patch", patch)?)))
        } else {
            Err(format!(
                "incorrect number of components: got {}, expected 3",
                parts.len()
            ))
        };
        core.map_err(|e| format!("invalid version core: {e}"))
    }

    /// `parseSpecialDescr?`: the text after `-` up to white space.
    fn suffix_opt(&mut self) -> Option<String> {
        if self.peek() != Some('-') {
            return None;
        }
        self.pos += 1;
        let len = self.rest().find(is_whitespace).unwrap_or(self.rest().len());
        let suffix = self.rest()[..len].to_owned();
        self.pos += len;
        Some(suffix)
    }

    /// `parseSpecialDescr`: an empty suffix after `-` is an error.
    fn suffix(&mut self) -> Result<Option<String>, String> {
        match self.suffix_opt() {
            Some(s) if s.is_empty() => Err("invalid version: '-' suffix cannot be empty".into()),
            other => Ok(other),
        }
    }

    /// `ComparatorOp.parseM`: the longest operator at the position.
    fn op(&mut self) -> Result<CompareOp, String> {
        const OPS: [(&str, CompareOp); 9] = [
            ("<=", CompareOp::Le),
            (">=", CompareOp::Ge),
            ("!=", CompareOp::Ne),
            ("<", CompareOp::Lt),
            ("\u{2264}", CompareOp::Le),
            (">", CompareOp::Gt),
            ("\u{2265}", CompareOp::Ge),
            ("=", CompareOp::Eq),
            ("\u{2260}", CompareOp::Ne),
        ];
        for (token, op) in OPS {
            if self.rest().starts_with(token) {
                self.pos += token.len();
                return Ok(op);
            }
        }
        Err("expected comparison operator".into())
    }

    /// `VerComparator.parseM`.
    fn comparator(&mut self) -> Result<Comparator, String> {
        let start = self.pos;
        let op = self.op()?;
        if self.at_end() {
            return Err(format!(
                "invalid comparison: expected version after `{}`",
                &self.text[start..]
            ));
        }
        let (major, minor, patch) = self.core()?;
        let mut ver = StdVer {
            major,
            minor,
            patch,
            suffix: String::new(),
        };
        let include_suffixes = match self.suffix_opt() {
            Some(s) if s.is_empty() => true,
            Some(s) => {
                ver.suffix = s;
                false
            }
            None => false,
        };
        Ok(Comparator {
            op,
            ver,
            include_suffixes,
        })
    }

    /// `VerRange.parseM`.
    fn range(&mut self) -> Result<Vec<Vec<Comparator>>, String> {
        let mut ors = Vec::new();
        let mut group = Vec::new();
        let mut needs_range = true;
        loop {
            let Some(c) = self.peek() else {
                if needs_range || group.is_empty() {
                    return Err("expected version range".into());
                }
                ors.push(group);
                return Ok(ors);
            };
            if c.is_ascii_alphanumeric() || c == '*' {
                self.wild(&mut group)?;
                needs_range = false;
            } else if c == '^' || c == '~' {
                self.pos += 1;
                if self.at_end() {
                    let what = if c == '^' { "caret" } else { "tilde" };
                    return Err(format!(
                        "invalid {what} range: expected version after `{c}`"
                    ));
                }
                if c == '^' {
                    self.caret(&mut group)?;
                } else {
                    self.tilde(&mut group)?;
                }
                needs_range = false;
            } else if is_whitespace(c) {
                self.pos += c.len_utf8();
            } else if c == ',' {
                if needs_range {
                    return Err("expected version range".into());
                }
                self.pos += 1;
                needs_range = true;
            } else if c == '|' {
                self.pos += 1;
                if self.peek() != Some('|') {
                    return Err("expected '|' after first '|'".into());
                }
                if group.is_empty() {
                    return Err("expected version range".into());
                }
                self.pos += 1;
                ors.push(std::mem::take(&mut group));
                needs_range = true;
            } else {
                group.push(self.comparator()?);
                needs_range = false;
            }
        }
    }

    /// `parseWild`: `1.x`, `1.2.*`, `*` and the errors for bare versions.
    fn wild(&mut self, group: &mut Vec<Comparator>) -> Result<(), String> {
        let parts = self.components();
        let major = wild_part("major", parts.first().copied())?;
        let minor = wild_part("minor", parts.get(1).copied())?;
        let patch = wild_part("patch", parts.get(2).copied())?;
        if self.peek() == Some('-') {
            return Err("invalid wildcard range: wildcard versions do not support suffixes".into());
        }
        if parts.len() > 3 {
            return Err(format!(
                "invalid wildcard range: incorrect number of components: got {}, expected 1-3",
                parts.len()
            ));
        }
        match (major, minor, patch) {
            (Part::Nat(major), Part::Nat(minor), Part::Wild) => {
                push_range(
                    group,
                    (major, minor, 0),
                    (major, inc(minor), 0),
                    String::new(),
                );
            }
            (Part::Wild, _, Part::Nat(_)) | (_, Part::Wild, Part::Nat(_)) => {
                return Err(
                    "invalid patch version: components after a wildcard must be wildcards".into(),
                );
            }
            (Part::Wild, Part::Nat(_), _) => {
                return Err(
                    "invalid minor version: components after a wildcard must be wildcards".into(),
                );
            }
            (Part::Nat(major), Part::Wild, _) => {
                push_range(group, (major, 0, 0), (inc(major), 0, 0), String::new());
            }
            (Part::Nat(_), _, _) => {
                return Err("invalid version range: bare versions are not supported; \
                     if you want to pin a specific version, use '=' before the full version; \
                     otherwise, use '\u{2265}' to support it and future versions"
                    .into());
            }
            _ => group.push(Comparator {
                op: CompareOp::Ge,
                ver: StdVer::default(),
                include_suffixes: false,
            }),
        }
        Ok(())
    }

    /// `parseCaret`, after the `^`.
    fn caret(&mut self, group: &mut Vec<Comparator>) -> Result<(), String> {
        let parts = self.components();
        let suffix = self.suffix()?.unwrap_or_default();
        match parts[..] {
            [major] => {
                let major = nat("major", major)?;
                push_range(group, (major, 0, 0), (inc(major), 0, 0), suffix);
            }
            [major, minor] => {
                let major = nat("major", major)?;
                let minor = nat("minor", minor)?;
                let max = if major == 0 {
                    (0, inc(minor), 0)
                } else {
                    (inc(major), 0, 0)
                };
                push_range(group, (major, minor, 0), max, suffix);
            }
            [major, minor, patch] => {
                let major = nat("major", major)?;
                let minor = nat("minor", minor)?;
                let patch = nat("patch", patch)?;
                let max = match (major, minor) {
                    (0, 0) if patch == 0 && suffix.is_empty() => {
                        return Err(
                            "invalid caret range: `^0.0.0` is degenerate; use `=0.0.0` instead"
                                .into(),
                        );
                    }
                    (0, 0) => (0, 0, inc(patch)),
                    (0, _) => (0, inc(minor), 0),
                    _ => (inc(major), 0, 0),
                };
                push_range(group, (major, minor, patch), max, suffix);
            }
            _ => {
                return Err(format!(
                    "invalid caret range: incorrect number of components: got {}, expected 1-3",
                    parts.len()
                ));
            }
        }
        Ok(())
    }

    /// `parseTilde`, after the `~`.
    fn tilde(&mut self, group: &mut Vec<Comparator>) -> Result<(), String> {
        let parts = self.components();
        let suffix = self.suffix()?.unwrap_or_default();
        match parts[..] {
            [major] => {
                let major = nat("major", major)?;
                push_range(group, (major, 0, 0), (inc(major), 0, 0), suffix);
            }
            [major, minor] => {
                let major = nat("major", major)?;
                let minor = nat("minor", minor)?;
                push_range(group, (major, minor, 0), (major, inc(minor), 0), suffix);
            }
            [major, minor, patch] => {
                let major = nat("major", major)?;
                let minor = nat("minor", minor)?;
                let patch = nat("patch", patch)?;
                push_range(group, (major, minor, patch), (major, inc(minor), 0), suffix);
            }
            _ => {
                return Err(format!(
                    "invalid tilde range: incorrect number of components: got {}, expected 1-3",
                    parts.len()
                ));
            }
        }
        Ok(())
    }
}

/// `Char.isWhitespace` of Lean.
fn is_whitespace(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n')
}

/// `parseVerNat`: a part that must be a number.
fn nat(what: &str, part: &str) -> Result<u64, String> {
    to_nat(part).ok_or_else(|| format!("invalid {what} version: expected numeral, got '{part}'"))
}

/// `String.toNat?` of Lean, for numbers that fit in a `u64`.
fn to_nat(part: &str) -> Option<u64> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    part.parse().ok()
}

/// The next number. Lean numbers have no limit; here the largest stays.
fn inc(n: u64) -> u64 {
    n.saturating_add(1)
}

/// `parseVerComponent`: a part of a wildcard version.
fn wild_part(what: &str, part: Option<&str>) -> Result<Part, String> {
    let Some(part) = part else {
        return Ok(Part::None);
    };
    if matches!(part, "x" | "X" | "*") {
        return Ok(Part::Wild);
    }
    to_nat(part).map(Part::Nat).ok_or_else(|| {
        format!("invalid {what} version: expected numeral or wildcard, got '{part}'")
    })
}

/// `appendRange`: `>=min-suffix` and `<max-` (any suffix).
fn push_range(
    group: &mut Vec<Comparator>,
    min: (u64, u64, u64),
    max: (u64, u64, u64),
    suffix: String,
) {
    group.push(Comparator {
        op: CompareOp::Ge,
        ver: StdVer {
            major: min.0,
            minor: min.1,
            patch: min.2,
            suffix,
        },
        include_suffixes: false,
    });
    group.push(Comparator {
        op: CompareOp::Lt,
        ver: StdVer {
            major: max.0,
            minor: max.1,
            patch: max.2,
            suffix: String::new(),
        },
        include_suffixes: true,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(range: &str) -> String {
        let r = VerRange::parse(range).unwrap();
        let clauses: Vec<String> = r
            .clauses
            .iter()
            .map(|group| {
                let parts: Vec<String> = group
                    .iter()
                    .map(|c| {
                        let op = match c.op {
                            CompareOp::Lt => "<",
                            CompareOp::Le => "<=",
                            CompareOp::Gt => ">",
                            CompareOp::Ge => ">=",
                            CompareOp::Eq => "=",
                            CompareOp::Ne => "!=",
                        };
                        let dash = if c.include_suffixes { "-" } else { "" };
                        format!("{op}{}{dash}", c.ver)
                    })
                    .collect();
                parts.join(", ")
            })
            .collect();
        clauses.join(" || ")
    }

    #[test]
    fn std_ver_errors_are_those_of_lake() {
        for (text, err) in [
            (
                "1.2",
                "invalid version core: incorrect number of components: got 2, expected 3",
            ),
            (
                "",
                "invalid version core: incorrect number of components: got 1, expected 3",
            ),
            (
                "1.x.0",
                "invalid version core: invalid minor version: expected numeral, got 'x'",
            ),
            ("1.2.3-", "invalid version: '-' suffix cannot be empty"),
            ("1.2.3 ", "unexpected characters at end of version:  "),
            ("1.2.3-a b", "unexpected characters at end of version:  b"),
            (
                "v1.2.3",
                "invalid version core: invalid major version: expected numeral, got 'v1'",
            ),
        ] {
            assert_eq!(StdVer::parse(text).unwrap_err(), err, "{text:?}");
        }
        assert_eq!(StdVer::parse("01.2.3").unwrap().to_string(), "1.2.3");
    }

    #[test]
    fn ranges_expand_as_in_lake() {
        for (text, clauses) in [
            ("^1.2.3", ">=1.2.3, <2.0.0-"),
            ("^0.2.3", ">=0.2.3, <0.3.0-"),
            ("^0.0.3", ">=0.0.3, <0.0.4-"),
            ("^0.0.0-rc1", ">=0.0.0-rc1, <0.0.1-"),
            ("^0.2", ">=0.2.0, <0.3.0-"),
            ("^1", ">=1.0.0, <2.0.0-"),
            ("~1.2.3", ">=1.2.3, <1.3.0-"),
            ("~1", ">=1.0.0, <2.0.0-"),
            ("1.x", ">=1.0.0, <2.0.0-"),
            ("1.2.*", ">=1.2.0, <1.3.0-"),
            ("*", ">=0.0.0"),
            ("x.x.x", ">=0.0.0"),
            (">=1.0.0, <2.0.0", ">=1.0.0, <2.0.0"),
            ("\u{2265}1.0.0 || =3.0.0-rc1", ">=1.0.0 || =3.0.0-rc1"),
            ("<2.0.0-", "<2.0.0-"),
            (" ^1 ", ">=1.0.0, <2.0.0-"),
        ] {
            assert_eq!(show(text), clauses, "{text:?}");
        }
    }

    #[test]
    fn range_errors_are_those_of_lake() {
        for (text, err) in [
            ("", "expected version range"),
            ("^", "invalid caret range: expected version after `^`"),
            ("~", "invalid tilde range: expected version after `~`"),
            (
                "^0.0.0",
                "invalid caret range: `^0.0.0` is degenerate; use `=0.0.0` instead",
            ),
            (
                "^1.2.3.4",
                "invalid caret range: incorrect number of components: got 4, expected 1-3",
            ),
            (">=", "invalid comparison: expected version after `>=`"),
            ("@1.0.0", "expected comparison operator"),
            ("^1,", "expected version range"),
            (", ^1", "expected version range"),
            ("^1 | ^2", "expected '|' after first '|'"),
            ("|| ^2", "expected version range"),
            (
                "x.1",
                "invalid minor version: components after a wildcard must be wildcards",
            ),
            (
                "1.x.1",
                "invalid patch version: components after a wildcard must be wildcards",
            ),
            (
                "1.x-rc",
                "invalid wildcard range: wildcard versions do not support suffixes",
            ),
            (
                "1.2.3.x",
                "invalid wildcard range: incorrect number of components: got 4, expected 1-3",
            ),
            (
                "beta",
                "invalid major version: expected numeral or wildcard, got 'beta'",
            ),
            (
                ">=1.0",
                "invalid version core: incorrect number of components: got 2, expected 3",
            ),
            (
                "^1.2 extra",
                "invalid major version: expected numeral or wildcard, got 'extra'",
            ),
        ] {
            assert_eq!(VerRange::parse(text).unwrap_err(), err, "{text:?}");
        }
        assert!(
            VerRange::parse("1.2.3")
                .unwrap_err()
                .contains("bare versions")
        );
    }

    #[test]
    fn input_versions() {
        assert_eq!(
            InputVer::parse("git#main"),
            Ok(InputVer::Git("main".into()))
        );
        assert_eq!(InputVer::parse("git#"), Ok(InputVer::Git(String::new())));
        assert!(matches!(InputVer::parse("^1"), Ok(InputVer::Range(_))));
        assert!(InputVer::parse("main").is_err());
    }
}
