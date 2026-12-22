//! The keys that Lake does not read.
//!
//! Lake ignores a key that it does not know and gives no message. zan
//! finds these keys so that it can warn about them (Z0314). It looks at the
//! root table, the target tables, the `[[require]]` tables and the
//! `[[cache_service]]` tables.

use std::fmt;

use zan_errors::{Code, Diagnostic};

use crate::decode::Ctx;
use crate::field::{self, CACHE_RESERVOIR, CACHE_S3, Field, OLD_TEST_RUNNER};
use crate::lakefile::{PACKAGE_GROUPS, target_groups};
use crate::model::TargetKind;
use crate::toml::{self, Table, Value};

/// A key that Lake does not read, so it has no effect.
///
/// ```
/// use zan_lakefile::{LakeVersion, Lakefile};
///
/// let text = "name = \"a\"\n\n[[require]]\nname = \"b\"\nrevision = \"main\"\n";
/// let file = Lakefile::parse("lakefile.toml", text, LakeVersion::NEWEST).unwrap();
/// let key = &file.unknown_keys()[0];
/// assert_eq!((key.table, key.key.as_str(), key.line), ("require", "revision", 5));
/// assert_eq!(key.suggestion.as_deref(), Some("rev"));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownKey {
    /// The table of the key: `""` for the root table, else `lean_lib`,
    /// `lean_exe`, `input_file`, `input_dir`, `require` or
    /// `cache_service`.
    pub table: &'static str,
    /// The key.
    pub key: String,
    /// The line, from 1.
    pub line: usize,
    /// The column in characters, from 0, as Lake gives columns.
    pub column: usize,
    /// A key of the table with a spelling near this one.
    pub suggestion: Option<String>,
    /// The minor version of the first Lake release that reads the key,
    /// if a later release than the one of the decode reads it.
    pub since: Option<u32>,
}

impl UnknownKey {
    /// The zan code for this warning.
    pub fn code(&self) -> Code {
        Code::UnknownKey
    }

    /// Make a diagnostic for this key in the file `file`.
    pub fn to_diagnostic(&self, file: &str) -> Diagnostic {
        let place = if self.table.is_empty() {
            "at the top level".to_owned()
        } else {
            format!("in [[{}]]", self.table)
        };
        let mut d = Diagnostic::new(
            self.code(),
            format!("Lake ignores the key `{}` {place}", self.key),
        )
        .detail(format!("{file}:{}:{}", self.line, self.column));
        if let Some(since) = self.since {
            d = d.cause(format!(
                "Lake reads `{}` from v4.{since}.0, and the Lake of this toolchain is older",
                self.key
            ));
        }
        if let Some(s) = &self.suggestion {
            d = d.hint(format!("Did you mean `{s}`?"));
        }
        d
    }
}

impl fmt::Display for UnknownKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}: unknown key `{}`",
            self.line, self.column, self.key
        )?;
        if !self.table.is_empty() {
            write!(f, " in [[{}]]", self.table)?;
        }
        Ok(())
    }
}

/// Keys that are not fields, and the minor version that added them.
const ROOT: &[(&str, u32)] = &[
    ("name", 8),
    ("defaultTargets", 8),
    ("require", 8),
    ("lean_lib", 8),
    ("lean_exe", 8),
    ("input_file", 19),
    ("input_dir", 19),
    ("cache_service", 37),
];

const TARGET: &[(&str, u32)] = &[("name", 8)];

const REQUIRE: &[(&str, u32)] = &[
    ("name", 8),
    ("path", 8),
    ("git", 8),
    ("rev", 8),
    ("subDir", 8),
    ("source", 8),
    ("options", 8),
    ("scope", 10),
    ("version", 10),
    ("copy", 35),
];

const CACHE: &[(&str, u32)] = &[("name", 37), ("type", 37), ("kind", 37)];

/// The keys of the file that the Lake release of `cx` does not read.
pub(crate) fn find(cx: &Ctx, root: &Table, text: &str) -> Vec<UnknownKey> {
    let mut out = Vec::new();
    let mut groups: Vec<&[Field]> = PACKAGE_GROUPS.to_vec();
    groups.push(OLD_TEST_RUNNER);
    check(cx, "", root, ROOT, &groups, text, &mut out);
    for kind in TargetKind::ALL {
        if kind != TargetKind::LeanLib && kind != TargetKind::LeanExe && !cx.generic() {
            continue;
        }
        for t in tables(root, kind.key()) {
            check(
                cx,
                kind.key(),
                t,
                TARGET,
                target_groups(kind),
                text,
                &mut out,
            );
        }
    }
    for t in tables(root, "require") {
        check(cx, "require", t, REQUIRE, &[], text, &mut out);
    }
    if cx.at_least(37) {
        for t in tables(root, "cache_service") {
            let groups: &[&[Field]] = &[CACHE_RESERVOIR, CACHE_S3];
            check(cx, "cache_service", t, CACHE, groups, text, &mut out);
        }
    }
    out
}

fn tables<'a>(root: &'a Table, key: &str) -> Vec<&'a Table> {
    match root.get(key).map(|n| &n.value) {
        Some(Value::Array(vs)) => vs
            .iter()
            .filter_map(|v| match &v.value {
                Value::Table(t) => Some(t),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn check(
    cx: &Ctx,
    table: &'static str,
    t: &Table,
    extra: &[(&str, u32)],
    groups: &[&[Field]],
    text: &str,
    out: &mut Vec<UnknownKey>,
) {
    let active = field::active(cx, groups);
    let mut names: Vec<&str> = extra
        .iter()
        .filter(|(_, since)| cx.at_least(*since))
        .map(|(k, _)| *k)
        .collect();
    names.extend(active.iter().map(|f| f.name));
    for ((key, _), &pos) in t.items.iter().zip(&t.key_pos) {
        if names.contains(&key.as_str()) || field::known(cx, &active, key) {
            continue;
        }
        let since = extra
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, since)| *since)
            .chain(
                groups
                    .iter()
                    .flat_map(|g| g.iter())
                    .filter(|f| f.name == key || f.aliases.contains(&key.as_str()))
                    .map(|f| f.since.max(if f.name == key { 0 } else { 19 })),
            )
            .filter(|since| !cx.at_least(*since))
            .min();
        let (line, column) = toml::line_col(text, pos);
        out.push(UnknownKey {
            table,
            key: key.clone(),
            line,
            column,
            suggestion: confusion(table, key)
                .map(str::to_owned)
                .or_else(|| suggest(key, &names)),
            since,
        });
    }
}

/// Keys of other tools that people write in a `[[require]]`.
fn confusion(table: &str, key: &str) -> Option<&'static str> {
    match (table, key) {
        ("require", "branch" | "tag" | "revision" | "commit") => Some("rev"),
        ("require", "url") => Some("git"),
        _ => None,
    }
}

/// The name in `names` that is nearest to `key`, for a "did you mean"
/// hint. It must be at most 2 edits away, or at most a third of the
/// length of `key`.
///
/// ```
/// assert_eq!(zan_lakefile::nearest("batterie", &["aesop", "batteries"]).as_deref(), Some("batteries"));
/// assert_eq!(zan_lakefile::nearest("mathlib", &["aesop"]), None);
/// ```
pub fn nearest(key: &str, names: &[&str]) -> Option<String> {
    suggest(key, names)
}

/// The nearest name, if it is at most 2 edits away or at most a third of
/// the length of the key.
fn suggest(key: &str, names: &[&str]) -> Option<String> {
    let limit = 2.max(key.chars().count() / 3);
    names
        .iter()
        .map(|n| (distance(key, n), *n))
        .filter(|(d, _)| *d <= limit)
        .min_by_key(|(d, _)| *d)
        .map(|(_, n)| n.to_owned())
}

/// The optimal string alignment distance: insertions, deletions,
/// substitutions and swaps of two next characters.
fn distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut d = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1)
                .min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(d[i - 2][j - 2] + 1);
            }
            d[i][j] = best;
        }
    }
    d[a.len()][b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn near_keys_are_suggested() {
        let names = ["rev", "subDir", "supportInterpreter", "srcDir"];
        assert_eq!(
            suggest("supportInterpretr", &names).as_deref(),
            Some("supportInterpreter")
        );
        assert_eq!(suggest("src_dir", &names).as_deref(), Some("srcDir"));
        assert_eq!(suggest("revision", &names), None);
        assert_eq!(distance("ab", "ba"), 1);
    }
}
