//! The versions of Lake: `StdVer`, `ToolchainVer` and `VerRange`.
//!
//! zan uses these types only where Lake makes the same decision, so that
//! the files both tools write are the same: the toolchain step of an update
//! and the `version` ranges of a `require`. For its own choices zan uses
//! [`crate::LeanRelease`].
//!
//! This is a translation of `Lake/Util/Version.lean` and
//! `Lake/Util/Date.lean` (Copyright (c) 2024 Mac Malone, Apache-2.0). The
//! file is the same in each Lake from v4.32 to v4.38. The orders here are
//! Lake's orders, so that a choice that changes `lake-manifest.json` or
//! `lean-toolchain` is the choice of Lake. For example, two release
//! candidates compare as strings, so `rc10` comes before `rc2`.

use std::cmp::Ordering;
use std::fmt;

/// Parse a natural number as `String.toNat?` of Lean does: ASCII digits,
/// with one `_` between two digits as a separator.
///
/// Lean numbers have no upper limit. A number above [`u64::MAX`] gives
/// `None` here.
fn to_nat(s: &str) -> Option<u64> {
    let mut last_digit = false;
    let mut n: u64 = 0;
    for c in s.chars() {
        if c == '_' {
            if !last_digit {
                return None;
            }
            last_digit = false;
        } else {
            let d = c.to_digit(10)?;
            n = n.checked_mul(10)?.checked_add(u64::from(d))?;
            last_digit = true;
        }
    }
    last_digit.then_some(n)
}

/// `Char.isWhitespace` of Lean.
fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n')
}

/// A parser over a string, with the position as its state, as the
/// `EStateM String s.Pos` parsers of Lake.
struct Parser<'a> {
    s: &'a str,
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(s: &'a str) -> Self {
        Parser { s, pos: 0 }
    }

    fn rest(&self) -> &'a str {
        &self.s[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn at_end(&self) -> bool {
        self.pos == self.s.len()
    }

    fn bump(&mut self, c: char) {
        self.pos += c.len_utf8();
    }

    /// `parseVerComponents`: parts made of ASCII letters, digits and `*`,
    /// split by `.`. The first other character ends the list.
    fn components(&mut self) -> Vec<&'a str> {
        let mut parts = Vec::new();
        let mut start = self.pos;
        loop {
            match self.peek() {
                Some('.') => {
                    parts.push(&self.s[start..self.pos]);
                    self.bump('.');
                    start = self.pos;
                }
                Some(c) if c.is_ascii_alphanumeric() || c == '*' => self.bump(c),
                _ => {
                    parts.push(&self.s[start..self.pos]);
                    return parts;
                }
            }
        }
    }

    /// `parseSpecialDescr?`: a `-` and the text up to the next space.
    fn special_descr_opt(&mut self) -> Option<&'a str> {
        if self.peek() != Some('-') {
            return None;
        }
        self.bump('-');
        let start = self.pos;
        while let Some(c) = self.peek() {
            if is_space(c) {
                break;
            }
            self.bump(c);
        }
        Some(&self.s[start..self.pos])
    }

    /// `parseSpecialDescr`: an empty suffix after `-` is an error.
    fn special_descr(&mut self) -> Result<&'a str, String> {
        match self.special_descr_opt() {
            None => Ok(""),
            Some("") => Err("invalid version: '-' suffix cannot be empty".to_owned()),
            Some(d) => Ok(d),
        }
    }

    /// `runVerParse`: the parser must use all of the text.
    fn finish<T>(&self, value: T) -> Result<T, String> {
        if self.at_end() {
            Ok(value)
        } else {
            Err(format!(
                "unexpected characters at end of version: {}",
                self.rest()
            ))
        }
    }
}

fn ver_nat(what: &str, s: &str) -> Result<u64, String> {
    to_nat(s).ok_or_else(|| format!("invalid {what} version: expected numeral, got '{s}'"))
}

/// The major, minor and patch numbers of a version (`SemVerCore`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SemVerCore {
    /// The major number.
    pub major: u64,
    /// The minor number.
    pub minor: u64,
    /// The patch number.
    pub patch: u64,
}

impl SemVerCore {
    fn parse_in(p: &mut Parser<'_>) -> Result<SemVerCore, String> {
        let inner = |p: &mut Parser<'_>| {
            let cs = p.components();
            if cs.len() != 3 {
                return Err(format!(
                    "incorrect number of components: got {}, expected 3",
                    cs.len()
                ));
            }
            Ok(SemVerCore {
                major: ver_nat("major", cs[0])?,
                minor: ver_nat("minor", cs[1])?,
                patch: ver_nat("patch", cs[2])?,
            })
        };
        inner(p).map_err(|e| format!("invalid version core: {e}"))
    }
}

impl fmt::Display for SemVerCore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// A Lean-style version: `major.minor.patch` with an optional `-` suffix
/// (`StdVer`).
///
/// A version with no suffix is greater than the same version with a
/// suffix. Two suffixes compare as strings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct StdVer {
    /// The major, minor and patch numbers.
    pub core: SemVerCore,
    /// The text after the `-`, or the empty string.
    pub special: String,
}

impl StdVer {
    /// Parse a version, for example `4.38.0-rc2`.
    pub fn parse(s: &str) -> Result<StdVer, String> {
        let mut p = Parser::new(s);
        let v = StdVer::parse_in(&mut p)?;
        p.finish(v)
    }

    fn parse_in(p: &mut Parser<'_>) -> Result<StdVer, String> {
        let core = SemVerCore::parse_in(p)?;
        let special = p.special_descr()?.to_owned();
        Ok(StdVer { core, special })
    }

    /// Compare two versions in zan's order: the order of
    /// [`crate::LeanRelease`], where `rc10` comes after `rc2`. Lake compares suffixes as text, so
    /// for Lake `4.40.0-rc10 < 4.40.0-rc2`. Text after the number counts
    /// last: `rc2 < rc2-patch1 < rc10`. Other suffixes, for example
    /// `beta`, compare as text.
    ///
    /// ```
    /// use std::cmp::Ordering;
    /// use zan_version::lake::StdVer;
    ///
    /// let rc2 = StdVer::parse("4.40.0-rc2").unwrap();
    /// let rc10 = StdVer::parse("4.40.0-rc10").unwrap();
    /// assert_eq!(rc10.cmp(&rc2), Ordering::Less);
    /// assert_eq!(rc10.zan_cmp(&rc2), Ordering::Greater);
    /// ```
    pub fn zan_cmp(&self, other: &StdVer) -> Ordering {
        if self.special.is_empty() || other.special.is_empty() {
            return self.cmp(other);
        }
        self.core
            .cmp(&other.core)
            .then_with(|| suffix_key(&self.special).cmp(&suffix_key(&other.special)))
            .then_with(|| self.special.cmp(&other.special))
    }

    fn of_core(core: SemVerCore) -> StdVer {
        StdVer {
            core,
            special: String::new(),
        }
    }
}

/// The parts of a suffix in the order in which they count: `rc` or `m`, the
/// length and the digits of its number, and the text after it. All other
/// suffixes are only text.
///
/// All suffixes need the same kind of key. With one rule for `rc2` and
/// `rc10` and another one for `rc1x`, the order can go in a circle.
fn suffix_key(suffix: &str) -> (&str, usize, &str, &str) {
    for kind in ["rc", "m"] {
        if let Some(rest) = suffix.strip_prefix(kind)
            && rest.starts_with(|c: char| c.is_ascii_digit())
        {
            let rest = rest.trim_start_matches('0');
            let end = rest.find(|c: char| !c.is_ascii_digit());
            let (number, text) = rest.split_at(end.unwrap_or(rest.len()));
            // The number zero has no digits here, but it has a length.
            return (kind, number.len() + 1, number, text);
        }
    }
    (suffix, 0, "", "")
}

impl Ord for StdVer {
    fn cmp(&self, other: &Self) -> Ordering {
        self.core.cmp(&other.core).then_with(|| {
            match (self.special.is_empty(), other.special.is_empty()) {
                (true, true) => Ordering::Equal,
                (false, true) => Ordering::Less,
                (true, false) => Ordering::Greater,
                (false, false) => self.special.cmp(&other.special),
            }
        })
    }
}

impl PartialOrd for StdVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for StdVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.special.is_empty() {
            self.core.fmt(f)
        } else {
            write!(f, "{}-{}", self.core, self.special)
        }
    }
}

/// A calendar date of a nightly toolchain (`Date`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Date {
    /// The year.
    pub year: u64,
    /// The month, from 1 to 12.
    pub month: u64,
    /// The day, from 1.
    pub day: u64,
}

impl Date {
    /// Parse `YYYY-MM-DD` as `Date.ofString?` does. The numbers can have
    /// any number of digits, and the day must exist in the month.
    pub fn parse(s: &str) -> Option<Date> {
        let mut parts = s.split('-');
        let (y, m, d) = (parts.next()?, parts.next()?, parts.next()?);
        if parts.next().is_some() {
            return None;
        }
        let (year, month, day) = (to_nat(y)?, to_nat(m)?, to_nat(d)?);
        if !(1..=12).contains(&month) || day < 1 || day > max_day(year, month) {
            return None;
        }
        Some(Date { year, month, day })
    }
}

fn max_day(y: u64, m: u64) -> u64 {
    let leap = y.is_multiple_of(4) && (!y.is_multiple_of(100) || y.is_multiple_of(400));
    if m == 2 {
        if leap { 29 } else { 28 }
    } else if m <= 7 {
        30 + (m % 2)
    } else {
        31 - (m % 2)
    }
}

impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

const DEFAULT_ORIGIN: &str = "leanprover/lean4";
const PR_ORIGIN: &str = "leanprover/lean4-pr-releases";

/// A toolchain, as Lake reads it from `lean-toolchain` (`ToolchainVer`).
///
/// Lake orders two releases, or two nightlies. Other pairs have no order:
/// `a <= b` and `b <= a` are both false, unless the two are the same pull
/// request or the same other name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ToolchainVer {
    /// A release or a release candidate, for example `v4.38.0-rc2`.
    Release(StdVer),
    /// A nightly, with the `-revK` number if it has one.
    Nightly {
        /// The date of the nightly.
        date: Date,
        /// The `K` of a `-revK` suffix.
        rev: Option<u64>,
    },
    /// A build of a pull request.
    Pr(u64),
    /// Any other toolchain name, kept as it is.
    Other(String),
}

impl ToolchainVer {
    /// Read a toolchain name as `ToolchainVer.ofString` does. This never
    /// fails: a name that Lake does not know is [`ToolchainVer::Other`].
    pub fn parse(ver: &str) -> ToolchainVer {
        let (origin, tag) = match ver.find(':') {
            Some(i) => (&ver[..i], &ver[i + 1..]),
            None => ("", ver),
        };
        let no_origin = origin.is_empty();
        if let Some(rest) = tag.strip_prefix('v') {
            if let Ok(v) = StdVer::parse(rest)
                && (no_origin || origin == DEFAULT_ORIGIN)
            {
                return ToolchainVer::Release(v);
            }
        } else if let Some(rest) = tag.strip_prefix("nightly-") {
            if let Some(nightly) = nightly(rest)
                && (no_origin
                    || origin
                        .strip_prefix(DEFAULT_ORIGIN)
                        .is_some_and(|s| s.is_empty() || s == "-nightly"))
            {
                return nightly;
            }
        } else if let Some(n) = tag.strip_prefix("pr-release-") {
            if let Some(n) = to_nat(n)
                && (no_origin || origin == PR_ORIGIN)
            {
                return ToolchainVer::Pr(n);
            }
        } else if let Ok(v) = StdVer::parse(ver)
            && (no_origin || origin == DEFAULT_ORIGIN)
        {
            // Lake parses the whole name here, origin and all, so this
            // branch only matches a name with no `:`.
            return ToolchainVer::Release(v);
        }
        ToolchainVer::Other(ver.to_owned())
    }

    /// Read the text of a `lean-toolchain` file, as `ToolchainVer.ofFile?`
    /// does: without the ASCII white space at the start and the end.
    pub fn from_file(text: &str) -> ToolchainVer {
        ToolchainVer::parse(text.trim_ascii())
    }

    /// `a < b` in Lake's order.
    pub fn lt(&self, other: &ToolchainVer) -> bool {
        match (self, other) {
            (ToolchainVer::Release(a), ToolchainVer::Release(b)) => a < b,
            (
                ToolchainVer::Nightly { date: d1, rev: r1 },
                ToolchainVer::Nightly { date: d2, rev: r2 },
            ) => d1 < d2 || (d1 == d2 && r1.unwrap_or(0) < r2.unwrap_or(0)),
            _ => false,
        }
    }

    /// `a < b` in zan's order: as [`ToolchainVer::lt`], but two releases
    /// compare with [`StdVer::zan_cmp`].
    pub fn zan_lt(&self, other: &ToolchainVer) -> bool {
        match (self, other) {
            (ToolchainVer::Release(a), ToolchainVer::Release(b)) => a.zan_cmp(b).is_lt(),
            _ => self.lt(other),
        }
    }

    /// `a <= b` in zan's order: as [`ToolchainVer::le`], but two releases
    /// compare with [`StdVer::zan_cmp`].
    pub fn zan_le(&self, other: &ToolchainVer) -> bool {
        match (self, other) {
            (ToolchainVer::Release(a), ToolchainVer::Release(b)) => a.zan_cmp(b).is_le(),
            _ => self.le(other),
        }
    }

    /// `a <= b` in Lake's order.
    pub fn le(&self, other: &ToolchainVer) -> bool {
        match (self, other) {
            (ToolchainVer::Release(a), ToolchainVer::Release(b)) => a <= b,
            (
                ToolchainVer::Nightly { date: d1, rev: r1 },
                ToolchainVer::Nightly { date: d2, rev: r2 },
            ) => d1 < d2 || (d1 == d2 && r1.unwrap_or(0) <= r2.unwrap_or(0)),
            (ToolchainVer::Pr(a), ToolchainVer::Pr(b)) => a == b,
            (ToolchainVer::Other(a), ToolchainVer::Other(b)) => a == b,
            _ => false,
        }
    }
}

fn nightly(rest: &str) -> Option<ToolchainVer> {
    // A date has exactly 10 characters. After it can only come `-revK`.
    let split = rest.char_indices().nth(10).map_or(rest.len(), |(i, _)| i);
    let date = Date::parse(&rest[..split])?;
    let suffix = &rest[split..];
    if suffix.is_empty() {
        return Some(ToolchainVer::Nightly { date, rev: None });
    }
    let rev = to_nat(suffix.strip_prefix("-rev")?)?;
    Some(ToolchainVer::Nightly {
        date,
        rev: Some(rev),
    })
}

impl fmt::Display for ToolchainVer {
    /// The normal form that Lake writes to `lean-toolchain`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ToolchainVer::Release(v) => write!(f, "{DEFAULT_ORIGIN}:v{v}"),
            ToolchainVer::Nightly { date, rev } => {
                write!(f, "{DEFAULT_ORIGIN}:nightly-{date}")?;
                match rev {
                    Some(r) => write!(f, "-rev{r}"),
                    None => Ok(()),
                }
            }
            ToolchainVer::Pr(n) => write!(f, "{PR_ORIGIN}:pr-release-{n}"),
            ToolchainVer::Other(v) => f.write_str(v),
        }
    }
}

/// A comparison operator of a version range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComparatorOp {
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

impl ComparatorOp {
    /// The longest operator at the start of the text, and its length.
    fn prefix(s: &str) -> Option<(ComparatorOp, usize)> {
        const OPS: [(&str, ComparatorOp); 9] = [
            ("<=", ComparatorOp::Le),
            (">=", ComparatorOp::Ge),
            ("!=", ComparatorOp::Ne),
            ("<", ComparatorOp::Lt),
            ("≤", ComparatorOp::Le),
            (">", ComparatorOp::Gt),
            ("≥", ComparatorOp::Ge),
            ("=", ComparatorOp::Eq),
            ("≠", ComparatorOp::Ne),
        ];
        OPS.iter()
            .find(|(tk, _)| s.starts_with(tk))
            .map(|(tk, op)| (*op, tk.len()))
    }

    /// Whether the operator holds when the version compares to the bound
    /// as `ord`.
    fn holds(self, ord: Ordering) -> bool {
        match self {
            ComparatorOp::Lt => ord.is_lt(),
            ComparatorOp::Le => ord.is_le(),
            ComparatorOp::Gt => ord.is_gt(),
            ComparatorOp::Ge => ord.is_ge(),
            ComparatorOp::Eq => ord.is_eq(),
            ComparatorOp::Ne => ord.is_ne(),
        }
    }
}

impl fmt::Display for ComparatorOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ComparatorOp::Lt => "<",
            ComparatorOp::Le => "≤",
            ComparatorOp::Gt => ">",
            ComparatorOp::Ge => "≥",
            ComparatorOp::Eq => "=",
            ComparatorOp::Ne => "≠",
        })
    }
}

/// One comparison of a version range, for example `>=1.2.0`
/// (`VerComparator`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerComparator {
    /// The version to compare with.
    pub ver: StdVer,
    /// The operator.
    pub op: ComparatorOp,
    /// Whether versions with a suffix match too. A comparator written with
    /// an empty suffix, such as `>=1.0.0-`, sets this.
    pub include_suffixes: bool,
}

impl VerComparator {
    fn wild() -> VerComparator {
        VerComparator {
            ver: StdVer::default(),
            op: ComparatorOp::Ge,
            include_suffixes: false,
        }
    }

    fn parse_in(p: &mut Parser<'_>) -> Result<VerComparator, String> {
        let start = p.pos;
        let Some((op, len)) = ComparatorOp::prefix(p.rest()) else {
            return Err("expected comparison operator".to_owned());
        };
        p.pos += len;
        if p.at_end() {
            return Err(format!(
                "invalid comparison: expected version after `{}`",
                &p.s[start..]
            ));
        }
        let core = SemVerCore::parse_in(p)?;
        Ok(match p.special_descr_opt() {
            Some("") => VerComparator {
                ver: StdVer::of_core(core),
                op,
                include_suffixes: true,
            },
            Some(d) => VerComparator {
                ver: StdVer {
                    core,
                    special: d.to_owned(),
                },
                op,
                include_suffixes: false,
            },
            None => VerComparator {
                ver: StdVer::of_core(core),
                op,
                include_suffixes: false,
            },
        })
    }

    /// Whether a version passes this comparison (`VerComparator.test`).
    ///
    /// A version with a suffix passes a comparator with no suffix only if
    /// the comparator includes suffixes. Against a comparator with a
    /// suffix, it must have the same core, and the suffixes compare as
    /// strings.
    pub fn test(&self, ver: &StdVer) -> bool {
        self.test_by(ver, StdVer::cmp)
    }

    /// [`VerComparator::test`] with zan's order of versions
    /// ([`StdVer::zan_cmp`]) in place of Lake's.
    pub fn test_zan(&self, ver: &StdVer) -> bool {
        self.test_by(ver, StdVer::zan_cmp)
    }

    fn test_by(&self, ver: &StdVer, cmp: fn(&StdVer, &StdVer) -> Ordering) -> bool {
        if self.include_suffixes || ver.special.is_empty() {
            return self.op.holds(cmp(ver, &self.ver));
        }
        if self.ver.special.is_empty() {
            return false;
        }
        // Same core, so only the suffixes decide.
        self.ver.core == ver.core && self.op.holds(cmp(ver, &self.ver))
    }
}

impl fmt::Display for VerComparator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", self.op, self.ver)?;
        if self.include_suffixes {
            f.write_str("-")?;
        }
        Ok(())
    }
}

/// A version range, for example `^1.2 || >=2.0.0, <3.0.0` (`VerRange`).
///
/// The range is a list of clauses joined by `||`. Each clause is a list
/// of comparators joined by `,`. A bare version such as `1.2.0` is not a
/// range: Lake asks for `=1.2.0`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerRange {
    text: String,
    clauses: Vec<Vec<VerComparator>>,
}

impl VerRange {
    /// Parse a range as `VerRange.parse` does. The error is Lake's text.
    pub fn parse(s: &str) -> Result<VerRange, String> {
        let mut p = Parser::new(s);
        let clauses = parse_range(&mut p)?;
        p.finish(VerRange {
            text: s.to_owned(),
            clauses,
        })
    }

    /// The clauses: the range matches when all comparators of one clause
    /// match.
    pub fn clauses(&self) -> &[Vec<VerComparator>] {
        &self.clauses
    }

    /// Whether a version is in the range (`VerRange.test`).
    pub fn test(&self, ver: &StdVer) -> bool {
        self.clauses
            .iter()
            .any(|c| c.iter().all(|cmp| cmp.test(ver)))
    }

    /// [`VerRange::test`] with zan's order of versions
    /// ([`StdVer::zan_cmp`]) in place of Lake's.
    pub fn test_zan(&self, ver: &StdVer) -> bool {
        self.clauses
            .iter()
            .any(|c| c.iter().all(|cmp| cmp.test_zan(ver)))
    }
}

impl fmt::Display for VerRange {
    /// The text the range was parsed from, as Lake prints it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

fn parse_range(p: &mut Parser<'_>) -> Result<Vec<Vec<VerComparator>>, String> {
    let mut needs_range = true;
    let mut clauses = Vec::new();
    let mut clause: Vec<VerComparator> = Vec::new();
    loop {
        let Some(c) = p.peek() else {
            if needs_range || clause.is_empty() {
                return Err("expected version range".to_owned());
            }
            clauses.push(clause);
            return Ok(clauses);
        };
        if c.is_ascii_alphanumeric() || c == '*' {
            parse_wild(p, &mut clause)?;
            needs_range = false;
        } else if c == '^' || c == '~' {
            p.bump(c);
            if p.at_end() {
                let kind = if c == '^' { "caret" } else { "tilde" };
                return Err(format!(
                    "invalid {kind} range: expected version after `{c}`"
                ));
            }
            if c == '^' {
                parse_caret(p, &mut clause)?;
            } else {
                parse_tilde(p, &mut clause)?;
            }
            needs_range = false;
        } else if is_space(c) {
            p.bump(c);
        } else if c == ',' {
            if needs_range {
                return Err("expected version range".to_owned());
            }
            p.bump(c);
            needs_range = true;
        } else if c == '|' {
            p.bump(c);
            match p.peek() {
                Some('|') => {
                    if clause.is_empty() {
                        return Err("expected version range".to_owned());
                    }
                    p.bump('|');
                    clauses.push(std::mem::take(&mut clause));
                    needs_range = true;
                }
                _ => return Err("expected '|' after first '|'".to_owned()),
            }
        } else {
            clause.push(VerComparator::parse_in(p)?);
            needs_range = false;
        }
    }
}

fn append_range(clause: &mut Vec<VerComparator>, min: SemVerCore, max: SemVerCore, special: &str) {
    clause.push(VerComparator {
        ver: StdVer {
            core: min,
            special: special.to_owned(),
        },
        op: ComparatorOp::Ge,
        include_suffixes: false,
    });
    clause.push(VerComparator {
        ver: StdVer::of_core(max),
        op: ComparatorOp::Lt,
        include_suffixes: true,
    });
}

#[derive(Clone, Copy)]
enum Component {
    None,
    Wild,
    Nat(u64),
}

fn component(what: &str, s: Option<&&str>) -> Result<Component, String> {
    let Some(s) = s else {
        return Ok(Component::None);
    };
    if matches!(*s, "x" | "X" | "*") {
        return Ok(Component::Wild);
    }
    to_nat(s)
        .map(Component::Nat)
        .ok_or_else(|| format!("invalid {what} version: expected numeral or wildcard, got '{s}'"))
}

fn core(major: u64, minor: u64, patch: u64) -> SemVerCore {
    SemVerCore {
        major,
        minor,
        patch,
    }
}

fn parse_wild(p: &mut Parser<'_>, clause: &mut Vec<VerComparator>) -> Result<(), String> {
    use Component::{Nat, Wild};

    let cs = p.components();
    let major = component("major", cs.first())?;
    let minor = component("minor", cs.get(1))?;
    let patch = component("patch", cs.get(2))?;
    if p.peek() == Some('-') {
        return Err("invalid wildcard range: wildcard versions do not support suffixes".to_owned());
    }
    if cs.len() > 3 {
        return Err(format!(
            "invalid wildcard range: incorrect number of components: got {}, expected 1-3",
            cs.len()
        ));
    }
    match (major, minor, patch) {
        (Nat(ma), Nat(mi), Wild) => append_range(clause, core(ma, mi, 0), core(ma, mi + 1, 0), ""),
        (Wild, _, Nat(_)) | (_, Wild, Nat(_)) => {
            return Err(
                "invalid patch version: components after a wildcard must be wildcards".to_owned(),
            );
        }
        (Wild, Nat(_), _) => {
            return Err(
                "invalid minor version: components after a wildcard must be wildcards".to_owned(),
            );
        }
        (Nat(ma), Wild, _) => append_range(clause, core(ma, 0, 0), core(ma + 1, 0, 0), ""),
        (Nat(_), _, _) => {
            return Err("invalid version range: bare versions are not supported; \
                if you want to pin a specific version, use '=' before the full version; \
                otherwise, use '≥' to support it and future versions"
                .to_owned());
        }
        _ => clause.push(VerComparator::wild()),
    }
    Ok(())
}

fn parse_caret(p: &mut Parser<'_>, clause: &mut Vec<VerComparator>) -> Result<(), String> {
    let cs = p.components();
    let special = p.special_descr()?;
    match cs.len() {
        1 => {
            let ma = ver_nat("major", cs[0])?;
            append_range(clause, core(ma, 0, 0), core(ma + 1, 0, 0), special);
        }
        2 => {
            let ma = ver_nat("major", cs[0])?;
            let mi = ver_nat("minor", cs[1])?;
            let max = if ma == 0 {
                core(0, mi + 1, 0)
            } else {
                core(ma + 1, 0, 0)
            };
            append_range(clause, core(ma, mi, 0), max, special);
        }
        3 => {
            let ma = ver_nat("major", cs[0])?;
            let mi = ver_nat("minor", cs[1])?;
            let pa = ver_nat("patch", cs[2])?;
            let max = if ma != 0 {
                core(ma + 1, 0, 0)
            } else if mi != 0 {
                core(0, mi + 1, 0)
            } else if pa == 0 && special.is_empty() {
                return Err(
                    "invalid caret range: `^0.0.0` is degenerate; use `=0.0.0` instead".to_owned(),
                );
            } else {
                core(0, 0, pa + 1)
            };
            append_range(clause, core(ma, mi, pa), max, special);
        }
        n => {
            return Err(format!(
                "invalid caret range: incorrect number of components: got {n}, expected 1-3"
            ));
        }
    }
    Ok(())
}

fn parse_tilde(p: &mut Parser<'_>, clause: &mut Vec<VerComparator>) -> Result<(), String> {
    let cs = p.components();
    let special = p.special_descr()?;
    match cs.len() {
        1 => {
            let ma = ver_nat("major", cs[0])?;
            append_range(clause, core(ma, 0, 0), core(ma + 1, 0, 0), special);
        }
        2 | 3 => {
            let ma = ver_nat("major", cs[0])?;
            let mi = ver_nat("minor", cs[1])?;
            let pa = if cs.len() == 3 {
                ver_nat("patch", cs[2])?
            } else {
                0
            };
            append_range(clause, core(ma, mi, pa), core(ma, mi + 1, 0), special);
        }
        n => {
            return Err(format!(
                "invalid tilde range: incorrect number of components: got {n}, expected 1-3"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> StdVer {
        StdVer::parse(s).unwrap()
    }

    fn range(s: &str) -> VerRange {
        VerRange::parse(s).unwrap()
    }

    #[test]
    fn std_ver_order_is_lake_order() {
        assert!(v("4.38.0-rc2") < v("4.38.0"));
        assert!(v("4.37.1") < v("4.38.0-rc1"));
        // Suffixes compare as strings, so rc10 comes before rc2.
        assert!(v("4.40.0-rc10") < v("4.40.0-rc2"));
        // A component has only letters, digits and `*`, so `_` ends it.
        assert!(StdVer::parse("1_0.0.0").is_err());
        assert_eq!(v("4.38.0-rc2").to_string(), "4.38.0-rc2");
    }

    #[test]
    fn std_ver_errors() {
        assert_eq!(
            StdVer::parse("1.2").unwrap_err(),
            "invalid version core: incorrect number of components: got 2, expected 3"
        );
        assert_eq!(
            StdVer::parse("1.2.0-").unwrap_err(),
            "invalid version: '-' suffix cannot be empty"
        );
        assert_eq!(
            StdVer::parse("1.2.0 x").unwrap_err(),
            "unexpected characters at end of version:  x"
        );
        assert_eq!(
            StdVer::parse("1.a.0").unwrap_err(),
            "invalid version core: invalid minor version: expected numeral, got 'a'"
        );
    }

    #[test]
    fn toolchain_names() {
        let t = ToolchainVer::parse;
        assert_eq!(
            t("leanprover/lean4:v4.37.1"),
            ToolchainVer::Release(v("4.37.1"))
        );
        assert_eq!(t("v4.37.1"), ToolchainVer::Release(v("4.37.1")));
        assert_eq!(t("4.37.1"), ToolchainVer::Release(v("4.37.1")));
        assert_eq!(
            t("leanprover/lean4:4.37.1"),
            ToolchainVer::Other("leanprover/lean4:4.37.1".into())
        );
        assert_eq!(
            t("other/lean4:v4.37.1"),
            ToolchainVer::Other("other/lean4:v4.37.1".into())
        );
        let date = Date::parse("2026-01-02").unwrap();
        assert_eq!(
            t("leanprover/lean4-nightly:nightly-2026-01-02"),
            ToolchainVer::Nightly { date, rev: None }
        );
        assert_eq!(
            t("nightly-2026-01-02-rev3"),
            ToolchainVer::Nightly { date, rev: Some(3) }
        );
        assert_eq!(
            t("nightly-2026-01-02x"),
            ToolchainVer::Other("nightly-2026-01-02x".into())
        );
        assert_eq!(
            t("nightly-2026-02-30"),
            ToolchainVer::Other("nightly-2026-02-30".into())
        );
        assert_eq!(
            t("leanprover/lean4-pr-releases:pr-release-123"),
            ToolchainVer::Pr(123)
        );
        assert_eq!(
            t("leanprover/lean4:nightly-2026-01-02-rev3").to_string(),
            "leanprover/lean4:nightly-2026-01-02-rev3"
        );
        assert_eq!(t("v4.9.0").to_string(), "leanprover/lean4:v4.9.0");
        assert_eq!(
            t("pr-release-7").to_string(),
            "leanprover/lean4-pr-releases:pr-release-7"
        );
        assert_eq!(
            ToolchainVer::from_file(" leanprover/lean4:v4.1.0\n"),
            ToolchainVer::Release(v("4.1.0"))
        );
    }

    #[test]
    fn toolchain_order() {
        let t = ToolchainVer::parse;
        assert!(t("v4.37.1").lt(&t("v4.38.0-rc1")));
        assert!(t("nightly-2026-01-02").lt(&t("nightly-2026-01-02-rev1")));
        assert!(t("nightly-2026-01-02-rev0").le(&t("nightly-2026-01-02")));
        assert!(!t("v4.37.1").le(&t("nightly-2026-01-02")));
        assert!(!t("nightly-2026-01-02").le(&t("v4.37.1")));
        assert!(t("pr-release-1").le(&t("pr-release-1")));
        assert!(!t("pr-release-1").lt(&t("pr-release-2")));
        assert!(t("x").le(&t("x")));
    }

    #[test]
    fn ranges() {
        assert!(range("^1.2").test(&v("1.9.0")));
        assert!(!range("^1.2").test(&v("2.0.0")));
        assert!(!range("^1.2").test(&v("1.3.0-rc1")));
        assert!(range("^0.2.3").test(&v("0.2.9")));
        assert!(!range("^0.2.3").test(&v("0.3.0")));
        assert!(range("~1.2.3").test(&v("1.2.9")));
        assert!(!range("~1.2.3").test(&v("1.3.0")));
        assert!(range("1.x").test(&v("1.5.0")));
        assert!(range("1.2.*").test(&v("1.2.7")));
        assert!(range("*").test(&v("0.0.0")));
        assert!(!range("*").test(&v("1.0.0-rc1")));
        // An empty suffix lets suffixed versions in, but `1.0.0-rc1` is
        // still below `1.0.0`.
        assert!(!range(">=1.0.0-").test(&v("1.0.0-rc1")));
        assert!(range(">=1.0.0-").test(&v("1.1.0-rc1")));
        assert!(!range(">=1.0.0").test(&v("1.1.0-rc1")));
        assert!(range("≥1.0.0, <2.0.0 || =3.0.0").test(&v("3.0.0")));
        assert!(!range(">=1.0.0, <2.0.0 || =3.0.0").test(&v("2.5.0")));
        assert!(range("=1.0.0-rc2").test(&v("1.0.0-rc2")));
        assert!(range(">=1.0.0-rc2").test(&v("1.0.0-rc3")));
        assert!(!range(">=1.0.0-rc2").test(&v("1.0.1-rc3")));
        assert!(range("!=1.0.0").test(&v("1.0.1")));
        assert_eq!(range(" ^1.2 ").to_string(), " ^1.2 ");
    }

    #[test]
    fn range_errors() {
        let e = |s: &str| VerRange::parse(s).unwrap_err();
        assert!(e("1.2.0").starts_with("invalid version range: bare versions are not supported"));
        assert_eq!(e(""), "expected version range");
        assert_eq!(e("^1, "), "expected version range");
        assert_eq!(e("^1 |"), "expected '|' after first '|'");
        assert_eq!(e("^"), "invalid caret range: expected version after `^`");
        assert_eq!(
            e("^0.0.0"),
            "invalid caret range: `^0.0.0` is degenerate; use `=0.0.0` instead"
        );
        assert_eq!(e(">="), "invalid comparison: expected version after `>=`");
        assert_eq!(
            e(">=3.0"),
            "invalid version core: incorrect number of components: got 2, expected 3"
        );
        assert_eq!(
            e("1.x-rc1"),
            "invalid wildcard range: wildcard versions do not support suffixes"
        );
        assert_eq!(
            e("v1"),
            "invalid major version: expected numeral or wildcard, got 'v1'"
        );
        assert_eq!(e("@1"), "expected comparison operator");
    }

    #[test]
    fn zan_order_has_no_circles() {
        let suffixes = [
            "beta10",
            "beta2",
            "m1",
            "m5",
            "m10",
            "nightly",
            "rc",
            "rc0",
            "rc00",
            "rc02",
            "rc2",
            "rc2-patch1",
            "rc10",
            "rc10x",
            "rc70000",
            "rc99999999999999999999",
            "rcx",
        ];
        let versions: Vec<StdVer> = suffixes
            .iter()
            .map(|suffix| StdVer::parse(&format!("4.0.0-{suffix}")).unwrap())
            .chain([StdVer::parse("4.0.0").unwrap()])
            .collect();
        for (i, a) in versions.iter().enumerate() {
            for (j, b) in versions.iter().enumerate() {
                assert_eq!(a.zan_cmp(b), i.cmp(&j), "{a} and {b}");
            }
        }
    }

    #[test]
    fn zan_order() {
        let v = |s: &str| StdVer::parse(s).unwrap();
        assert!(v("4.40.0-rc10").zan_cmp(&v("4.40.0-rc2")).is_gt());
        assert!(v("4.40.0-rc10").zan_cmp(&v("4.40.0")).is_lt());
        assert!(v("4.40.0-m5").zan_cmp(&v("4.40.0-rc1")).is_lt());
        // Not Lean releases.
        assert!(v("1.0.0-beta10").zan_cmp(&v("1.0.0-beta2")).is_lt());
        assert!(v("70000.0.0-rc10").zan_cmp(&v("70000.0.0-rc2")).is_gt());

        let range = VerRange::parse(">=4.40.0-rc2").unwrap();
        assert!(!range.test(&v("4.40.0-rc10")));
        assert!(range.test_zan(&v("4.40.0-rc10")));
        let range = VerRange::parse("<4.40.0-rc10").unwrap();
        assert!(!range.test(&v("4.40.0-rc2")));
        assert!(range.test_zan(&v("4.40.0-rc2")));
        let range = VerRange::parse(">=4.40.0-").unwrap();
        assert_eq!(
            range.test(&v("4.40.0-rc10")),
            range.test_zan(&v("4.40.0-rc10"))
        );

        let t = |s: &str| ToolchainVer::parse(s);
        let (rc2, rc10) = (t("v4.40.0-rc2"), t("v4.40.0-rc10"));
        assert!(rc10.lt(&rc2) && !rc10.zan_lt(&rc2));
        assert!(rc2.zan_lt(&rc10) && rc2.zan_le(&rc10) && !rc2.le(&rc10));
        let n = t("nightly-2026-12-01");
        assert!(!n.zan_le(&rc2) && n.zan_le(&n));
    }
}
