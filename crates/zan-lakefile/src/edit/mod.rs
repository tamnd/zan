//! Edits of the `require` entries of a `lakefile.toml`: what `zan add`,
//! `zan remove` and `zan upgrade` change (spec 08.2.5).
//!
//! An edit changes only the bytes of the entry that it changes. The other
//! bytes stay the same: comments, blank lines, CRLF line breaks, no line
//! break at the end, dotted keys. After the edit, the new text is parsed
//! again with the same Lake release. If Lake would read a change other
//! than the wanted one, the edit gives an error and no text.

mod text;

#[cfg(test)]
mod tests;

use std::fmt::{self, Write as _};

use zan_errors::{Code, Diagnostic};

use crate::lake::LakeVersion;
use crate::lakefile::Lakefile;
use crate::lean_name::LeanName;
use crate::model::{Require, RequireVersion, Source};
use crate::ver::InputVer;

use text::{Doc, Entry, Form, Splice};

/// The keys of a `[[require]]` in the order that zan writes them.
const ORDER: [&str; 9] = [
    "name", "scope", "rev", "version", "git", "subDir", "path", "copy", "options",
];

/// The keys that give the source of a package.
const SOURCE_KEYS: [&str; 5] = ["git", "subDir", "path", "copy", "source"];

/// A `require` entry to add, or the new values of one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRequire {
    /// The package name as the user gives it, such as `batteries`.
    pub name: String,
    /// Where the package comes from.
    pub source: NewSource,
}

/// Where a required package comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewSource {
    /// A package on Reservoir: `scope`, and `rev` or `version`. Lake reads
    /// this from v4.10.0.
    Reservoir {
        /// The owner on Reservoir, such as `leanprover-community`.
        scope: String,
        /// The revision or the version range.
        pin: Pin,
    },
    /// A git repository: `git`, `rev` and `subDir`.
    Git {
        /// The URL.
        url: String,
        /// The revision.
        rev: Option<String>,
        /// The directory of the package in the repository.
        sub_dir: Option<String>,
    },
    /// A directory: `path`, and `copy = true` if `copy` is set (Lake
    /// v4.35.0 and later).
    Path {
        /// The directory.
        dir: String,
        /// Copy the directory.
        copy: bool,
    },
}

/// The revision or the version of a Reservoir package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pin {
    /// No revision and no version.
    None,
    /// `rev`: a tag, a branch or a commit.
    Rev(String),
    /// `version`: a version range such as `^1.2`. From Lake v4.32.0 the
    /// range must be one that Lake can parse.
    Version(String),
}

/// The result of an edit.
#[derive(Debug, Clone)]
pub struct Edited {
    /// The file after the edit.
    pub file: Lakefile,
    /// What changed.
    pub change: Change,
}

/// What an edit changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// A new entry is at the end of the `require` entries.
    Added,
    /// The entry is removed.
    Removed,
    /// The entry was there, and these keys changed.
    Updated(Vec<KeyChange>),
    /// The entry was there with the wanted values. The text is the same.
    Unchanged,
}

/// A key of an entry that an edit changed.
///
/// `Display` gives the key and the TOML text of the values, such as
/// `rev "v4.36.0" → "v4.37.1"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyChange {
    /// The key, such as `rev`.
    pub key: String,
    /// The TOML text of the value before, if there was one.
    pub before: Option<String>,
    /// The TOML text of the value after, if there is one.
    pub after: Option<String>,
}

impl fmt::Display for KeyChange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let none = "(none)";
        let before = self.before.as_deref().unwrap_or(none);
        let after = self.after.as_deref().unwrap_or(none);
        write!(f, "{} {before} → {after}", self.key)
    }
}

/// An edit that zan does not make. The file stays as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditError {
    /// No entry has the name.
    NotFound {
        /// The name.
        name: String,
    },
    /// More than one entry has the name, so zan does not know which one
    /// to change.
    Duplicate {
        /// The name.
        name: String,
        /// The number of entries with the name.
        count: usize,
    },
    /// The Lake release of the project cannot read the entry.
    Unsupported {
        /// The name of the package.
        name: String,
        /// Why.
        reason: String,
    },
    /// The file writes the entries in a way that zan does not edit.
    Layout {
        /// The line, from 1.
        line: usize,
        /// Why.
        reason: String,
    },
    /// After the edit, Lake would read more changes than the wanted one.
    /// This is a bug of zan.
    Check {
        /// What is different.
        reason: String,
    },
}

impl EditError {
    /// The zan error code for this error.
    pub fn code(&self) -> Code {
        match self {
            EditError::NotFound { .. } => Code::UnknownPackage,
            _ => Code::LakefileEdit,
        }
    }

    /// Make a diagnostic for this error.
    pub fn to_diagnostic(&self) -> Diagnostic {
        let d = Diagnostic::new(self.code(), self.to_string());
        match self {
            EditError::NotFound { .. } => {
                d.hint("The names of the [[require]] entries are in lakefile.toml")
            }
            EditError::Duplicate { .. } => {
                d.hint("Remove the entries that you do not use, then try again")
            }
            EditError::Unsupported { .. } => d.hint(
                "Change lean-toolchain to a newer Lean release, or give another source",
            ),
            EditError::Layout { .. } => d.hint("Make the change in lakefile.toml yourself"),
            EditError::Check { .. } => d.hint(
                "Make the change in lakefile.toml yourself, and report this at https://github.com/tamnd/zan/issues",
            ),
        }
    }
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EditError::NotFound { name } => {
                write!(f, "lakefile.toml has no [[require]] with the name `{name}`")
            }
            EditError::Duplicate { name, count } => write!(
                f,
                "lakefile.toml has {count} [[require]] entries with the name `{name}`"
            ),
            EditError::Unsupported { name, reason } => {
                write!(f, "zan cannot write the [[require]] `{name}`: {reason}")
            }
            EditError::Layout { line, reason } => write!(
                f,
                "zan cannot edit the [[require]] entries of lakefile.toml: line {line}: {reason}"
            ),
            EditError::Check { reason } => write!(
                f,
                "the edit of lakefile.toml would change more than the [[require]] entry: {reason}"
            ),
        }
    }
}

impl std::error::Error for EditError {}

/// A string or a boolean value of a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Lit {
    Str(String),
    Bool(bool),
}

impl Lit {
    /// The TOML text. A string uses single quotes if `like` does and the
    /// string can be written in them.
    fn render(&self, like: Option<&str>) -> String {
        match self {
            Lit::Bool(b) => b.to_string(),
            Lit::Str(s) => {
                let literal = like.is_some_and(|l| l.starts_with('\'') && !l.starts_with("'''"));
                if literal && !s.contains('\'') && !s.chars().any(char::is_control) {
                    format!("'{s}'")
                } else {
                    quote(s)
                }
            }
        }
    }
}

/// A TOML basic string.
fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04X}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The value that each key of `ORDER` must have for a source. `None`
/// means the key must not be there. Keys that are not in the list keep
/// their value.
fn wanted_keys(source: &NewSource, keep_source: bool) -> Vec<(&'static str, Option<Lit>)> {
    let s = |v: &str| Some(Lit::Str(v.to_owned()));
    let opt = |v: Option<&String>| v.map(|v| Lit::Str(v.clone()));
    let mut keys = match source {
        NewSource::Reservoir { scope, pin } => vec![
            ("scope", s(scope)),
            ("rev", if let Pin::Rev(r) = pin { s(r) } else { None }),
            (
                "version",
                if let Pin::Version(v) = pin {
                    s(v)
                } else {
                    None
                },
            ),
            ("git", None),
            ("subDir", None),
            ("path", None),
            ("copy", None),
            ("source", None),
        ],
        NewSource::Git { url, rev, sub_dir } => vec![
            ("rev", opt(rev.as_ref())),
            ("version", None),
            ("git", s(url)),
            ("subDir", opt(sub_dir.as_ref())),
            ("path", None),
            ("copy", None),
            ("source", None),
        ],
        NewSource::Path { dir, copy } => vec![
            ("rev", None),
            ("version", None),
            ("git", None),
            ("subDir", None),
            ("path", s(dir)),
            ("copy", copy.then_some(Lit::Bool(true))),
            ("source", None),
        ],
    };
    if keep_source {
        keys.retain(|(k, _)| !SOURCE_KEYS.contains(k));
    }
    keys
}

/// The name of a package as Lake reads it from `name`.
fn lake_name(lake: LakeVersion, text: &str) -> Option<LeanName> {
    if lake.at_least(10) {
        Some(LeanName::legal_or_simple(text))
    } else {
        Some(LeanName::parse(text)).filter(|n| !n.is_anonymous())
    }
}

/// The `Require` that Lake must read after the edit. `base` is the entry
/// before the edit, if there is one: it keeps its name, its options and,
/// for a source that is not Reservoir, its scope.
pub(crate) fn wanted(
    lake: LakeVersion,
    new: &NewRequire,
    base: Option<&Require>,
) -> Result<Require, EditError> {
    let unsupported = |reason: String| EditError::Unsupported {
        name: new.name.clone(),
        reason,
    };
    let name = match base {
        Some(r) => r.name.clone(),
        None => lake_name(lake, &new.name)
            .ok_or_else(|| unsupported("Lake before v4.10.0 needs a Lean name".to_owned()))?,
    };
    let v32 = lake.at_least(32);
    let none = if v32 {
        RequireVersion::Input(InputVer::None)
    } else {
        RequireVersion::None
    };
    let base_scope = base.map_or_else(String::new, |r| r.scope.clone());
    let (scope, version, source) = match &new.source {
        NewSource::Reservoir { scope, pin } => {
            if !lake.at_least(10) {
                return Err(unsupported(
                    "Lake before v4.10.0 cannot get a package from Reservoir; give a git URL"
                        .to_owned(),
                ));
            }
            let version = match pin {
                Pin::None => none,
                Pin::Rev(r) if v32 => RequireVersion::Input(InputVer::Git(r.clone())),
                Pin::Rev(r) => RequireVersion::Text(format!("git#{r}")),
                Pin::Version(v) if v32 => {
                    RequireVersion::Input(InputVer::parse(v).map_err(|e| {
                        unsupported(format!("Lake cannot read the version `{v}`: {e}"))
                    })?)
                }
                Pin::Version(v) => RequireVersion::Text(v.clone()),
            };
            (scope.clone(), version, None)
        }
        NewSource::Git { url, rev, sub_dir } => {
            let version = match rev {
                Some(r) if v32 => RequireVersion::Input(InputVer::Git(r.clone())),
                _ => none,
            };
            let source = Source::Git {
                url: url.clone(),
                rev: rev.clone(),
                sub_dir: sub_dir.clone(),
            };
            (base_scope, version, Some(source))
        }
        NewSource::Path { dir, copy } => {
            if *copy && !lake.at_least(35) {
                return Err(unsupported(
                    "Lake before v4.35.0 cannot copy a directory".to_owned(),
                ));
            }
            let source = Source::Path {
                dir: dir.clone(),
                copy: *copy,
            };
            (base_scope, none, Some(source))
        }
    };
    Ok(Require {
        name,
        scope,
        version,
        source,
        options: base.map_or_else(Vec::new, |r| r.options.clone()),
    })
}

/// True if the keys of the source can stay as they are: the source is
/// the same, but for a revision that the outer `rev` gives.
fn keep_source(lake: LakeVersion, entry: &Entry, now: &Require, want: &Require) -> bool {
    let has = |key: &str| entry.leaves.iter().any(|l| l.key == key);
    let git_string = entry
        .leaves
        .iter()
        .any(|l| l.key == "git" && !l.dotted && matches!(l.lit, Some(Lit::Str(_))));
    let rev_outside = has("git") && !has("source") && (lake.at_least(10) || git_string);
    match (&now.source, &want.source) {
        (
            Some(Source::Git { url, sub_dir, .. }),
            Some(Source::Git {
                url: url2,
                sub_dir: sub2,
                ..
            }),
        ) if rev_outside => url == url2 && sub_dir == sub2,
        (a, b) => a == b,
    }
}

/// The changes of keys that give an entry the wanted values, and what they
/// change.
fn plan(
    doc: &Doc<'_>,
    entry: &Entry,
    wanted: &[(&'static str, Option<Lit>)],
) -> (Vec<(&'static str, Option<Lit>)>, Vec<KeyChange>) {
    let mut changes = Vec::new();
    let mut report = Vec::new();
    for (key, want) in wanted {
        let leaves: Vec<_> = entry.leaves.iter().filter(|l| l.key == *key).collect();
        let same = match (leaves.as_slice(), want) {
            ([], None) => true,
            ([leaf], Some(w)) => !leaf.dotted && leaf.lit.as_ref() == Some(w),
            _ => false,
        };
        if same {
            continue;
        }
        let before = (!leaves.is_empty()).then(|| {
            leaves
                .iter()
                .map(|l| &doc.text[l.value.clone()])
                .collect::<Vec<_>>()
                .join(", ")
        });
        let like = leaves.first().map(|l| &doc.text[l.value.clone()]);
        report.push(KeyChange {
            key: (*key).to_owned(),
            before,
            after: want.as_ref().map(|w| w.render(like)),
        });
        changes.push((*key, want.clone()));
    }
    (changes, report)
}

/// The position in `ORDER`, or the end for another key.
fn rank(key: &str) -> usize {
    ORDER.iter().position(|k| *k == key).unwrap_or(ORDER.len())
}

/// The splices that change the keys of a table entry.
fn edit_table(
    doc: &Doc<'_>,
    entry: &Entry,
    changes: &[(&'static str, Option<Lit>)],
) -> Vec<Splice> {
    let indent = doc.indent(entry).to_owned();
    let removed = |key: &str| changes.iter().any(|(k, w)| *k == key && w.is_none());
    let mut out = Vec::new();
    for (key, want) in changes {
        let leaves: Vec<_> = entry.leaves.iter().filter(|l| l.key == *key).collect();
        if let (Some(w), [leaf]) = (want, leaves.as_slice())
            && !leaf.dotted
        {
            let like = &doc.text[leaf.value.clone()];
            out.push(Splice {
                at: leaf.value.clone(),
                text: w.render(Some(like)),
            });
            continue;
        }
        let mut lines: Vec<_> = leaves
            .iter()
            .map(|l| doc.line_start(l.value.start)..doc.line_end(l.value.end))
            .collect();
        lines.dedup_by_key(|r| r.start);
        let Some(w) = want else {
            out.extend(lines.into_iter().map(Splice::delete));
            continue;
        };
        let line = format!("{indent}{key} = {}{}", w.render(None), doc.le);
        let at = match lines.first() {
            Some(first) => first.start,
            None => entry
                .leaves
                .iter()
                .filter(|l| rank(&l.key) < rank(key) && !removed(&l.key))
                .map(|l| doc.line_end(l.value.end))
                .max()
                .unwrap_or_else(|| doc.line_end(entry.span.end)),
        };
        out.push(Splice::insert(at, line));
        out.extend(lines.into_iter().map(Splice::delete));
    }
    out
}

/// The new text of an inline table entry.
fn edit_inline(doc: &Doc<'_>, entry: &Entry, changes: &[(&'static str, Option<Lit>)]) -> Splice {
    let text = doc.text;
    let mut items: Vec<(String, String)> = entry
        .leaves
        .iter()
        .map(|l| (l.key.clone(), text[l.start..l.value.end].to_owned()))
        .collect();
    for (key, want) in changes {
        let leaves: Vec<_> = entry.leaves.iter().filter(|l| l.key == *key).collect();
        let first = items.iter().position(|(k, _)| k == key);
        let new = want.as_ref().map(|w| match leaves.as_slice() {
            [leaf] if !leaf.dotted => {
                let like = &text[leaf.value.clone()];
                format!(
                    "{}{}",
                    &text[leaf.start..leaf.value.start],
                    w.render(Some(like))
                )
            }
            _ => format!("{key} = {}", w.render(None)),
        });
        items.retain(|(k, _)| k != key);
        let Some(new) = new else { continue };
        let at = first.unwrap_or_else(|| {
            items
                .iter()
                .rposition(|(k, _)| rank(k) < rank(key))
                .map_or(0, |i| i + 1)
        });
        items.insert(at.min(items.len()), ((*key).to_owned(), new));
    }
    let leaves = &entry.leaves;
    let open = leaves.first().map_or(entry.span.start + 1, |l| l.start);
    let close = leaves.last().map_or(open, |l| l.value.end);
    let sep = match leaves.as_slice() {
        [a, b, ..] => &text[a.value.end..b.start],
        _ => ", ",
    };
    let body: Vec<&str> = items.iter().map(|(_, t)| t.as_str()).collect();
    Splice {
        at: entry.span.clone(),
        text: format!(
            "{}{}{}",
            &text[entry.span.start..open],
            body.join(sep),
            &text[close..entry.span.end]
        ),
    }
}

/// The text of a new entry as a table, with a line break at the end.
fn new_table(doc: &Doc<'_>, indent: &str, keys: &[(&'static str, Lit)]) -> String {
    let mut out = format!("[[require]]{}", doc.le);
    for (key, value) in keys {
        let _ = write!(out, "{indent}{key} = {}{}", value.render(None), doc.le);
    }
    out
}

/// The text of a new entry as an inline table.
fn new_inline(keys: &[(&'static str, Lit)], spaced: bool) -> String {
    let body: Vec<String> = keys
        .iter()
        .map(|(k, v)| format!("{k} = {}", v.render(None)))
        .collect();
    if spaced {
        format!("{{ {} }}", body.join(", "))
    } else {
        format!("{{{}}}", body.join(", "))
    }
}

/// The splices that add an entry with these keys.
fn add_splices(doc: &Doc<'_>, keys: &[(&'static str, Lit)]) -> Vec<Splice> {
    let text = doc.text;
    match &doc.form {
        Form::Inline(array, entries) => {
            let Some(last) = entries.last() else {
                return vec![Splice::insert(array.start + 1, new_inline(keys, true))];
            };
            let spaced = text[last.span.start + 1..].starts_with(' ');
            let gap_start = match entries.len() {
                1 => array.start + 1,
                n => entries[n - 2].span.end,
            };
            // The new table goes on a line of its own if the last one is on
            // a line of its own, with the same spaces before it.
            let gap = &text[gap_start..last.span.start];
            let sep = gap.rfind('\n').map_or_else(
                || " ".to_owned(),
                |i| format!("{}{}", doc.le, &gap[i + 1..]),
            );
            vec![Splice::insert(
                last.span.end,
                format!(",{sep}{}", new_inline(keys, spaced)),
            )]
        }
        Form::Tables(entries) => {
            let end = entries.last().map_or(0, |e| doc.entry_end(e));
            let last = entries.last().map_or(0, |e| doc.entry_tail(e));
            let table = new_table(doc, entries.last().map_or("", |e| doc.indent(e)), keys);
            // Comments below the last entry stay with it, so a blank line
            // must come after them.
            let spaced = entries.len() < 2
                || last > end
                || entries.windows(2).any(|w| {
                    let start = doc.comments_above(doc.line_start(w[1].span.start));
                    doc.blank_before(start).is_some()
                });
            let sep = if spaced { doc.le } else { "" };
            vec![Splice::insert(last, format!("{sep}{table}"))]
        }
        Form::Absent(target) => {
            let at = match target {
                Some(t) => doc.blanks_above(doc.comments_above(doc.line_start(*t))),
                None => doc.blanks_above(text.len()),
            };
            let table = new_table(doc, "", keys);
            if at <= doc.bom {
                vec![Splice::insert(at, format!("{table}{}", doc.le))]
            } else {
                vec![Splice::insert(at, format!("{}{table}", doc.le))]
            }
        }
    }
}

/// The splices that remove the entry at `index`.
fn remove_splices(doc: &Doc<'_>, index: usize) -> Vec<Splice> {
    let text = doc.text;
    match &doc.form {
        Form::Inline(_, entries) => {
            let e = &entries[index];
            let at = if index + 1 < entries.len() {
                e.span.start..entries[index + 1].span.start
            } else if index > 0 {
                entries[index - 1].span.end..e.span.end
            } else {
                // The only table: a comma after it goes too.
                let rest = &text[e.span.end..];
                let trimmed = rest.trim_start_matches([' ', '\t']);
                if trimmed.starts_with(',') {
                    e.span.start..e.span.end + rest.len() - trimmed.len() + 1
                } else {
                    e.span.clone()
                }
            };
            vec![Splice::delete(at)]
        }
        Form::Tables(entries) => {
            let e = &entries[index];
            let start = doc.comments_above(doc.line_start(e.span.start));
            let end = doc.entry_tail(e);
            if let Some(blank) = doc.blank_before(start) {
                vec![Splice::delete(blank..end)]
            } else if start <= doc.bom && text[end..].starts_with(doc.le) {
                vec![Splice::delete(start..end + doc.le.len())]
            } else {
                vec![Splice::delete(start..end)]
            }
        }
        Form::Absent(_) => Vec::new(),
    }
}

/// The entries of a document.
fn entries<'d>(doc: &'d Doc<'_>) -> &'d [Entry] {
    match &doc.form {
        Form::Tables(e) | Form::Inline(_, e) => e,
        Form::Absent(_) => &[],
    }
}

impl Lakefile {
    /// Add a `require` entry, as `zan add` does. If an entry has the name
    /// already, its keys change to the new values, and
    /// [`Change::Updated`] says which.
    ///
    /// A new entry comes after the last `[[require]]`. If there is none,
    /// it comes before the first target, or else at the end. The keys are
    /// in the order `name`, `scope`, `rev` or `version`, `git`, `subDir`,
    /// `path`, `copy`.
    ///
    /// ```
    /// use zan_lakefile::{Change, LakeVersion, Lakefile, NewRequire, NewSource, Pin};
    ///
    /// let text = "name = \"fermat\"\n\n[[lean_lib]]\nname = \"Fermat\"\n";
    /// let file = Lakefile::parse("lakefile.toml", text, LakeVersion::new(37)).unwrap();
    /// let new = NewRequire {
    ///     name: "batteries".to_owned(),
    ///     source: NewSource::Reservoir {
    ///         scope: "leanprover-community".to_owned(),
    ///         pin: Pin::Rev("v4.37.0".to_owned()),
    ///     },
    /// };
    /// let edited = file.add_require(&new).unwrap();
    /// assert_eq!(edited.change, Change::Added);
    /// assert_eq!(
    ///     edited.file.to_string(),
    ///     "name = \"fermat\"\n\n[[require]]\nname = \"batteries\"\nscope = \"leanprover-community\"\nrev = \"v4.37.0\"\n\n[[lean_lib]]\nname = \"Fermat\"\n"
    /// );
    /// ```
    ///
    /// # Errors
    ///
    /// [`EditError::Unsupported`] if the Lake release cannot read the
    /// entry, such as a Reservoir package before Lake v4.10.0. Other
    /// variants of [`EditError`] if zan cannot make the edit.
    pub fn add_require(&self, new: &NewRequire) -> Result<Edited, EditError> {
        match self.find_require(&new.name) {
            Ok(_) => self.update_require(new),
            Err(EditError::NotFound { .. }) => self.add_new(new),
            Err(e) => Err(e),
        }
    }

    /// Change the source, the revision or the version of the entry with
    /// the name `new.name`. Keys that `new` does not give, such as
    /// `options`, stay as they are.
    ///
    /// # Errors
    ///
    /// [`EditError::NotFound`] if no entry has the name, and the errors of
    /// [`Lakefile::add_require`].
    pub fn update_require(&self, new: &NewRequire) -> Result<Edited, EditError> {
        let index = self.find_require(&new.name)?;
        let now = &self.config.requires[index];
        let want = wanted(self.lake, new, Some(now))?;
        self.edit(
            |doc| {
                let entry = &entries(doc)[index];
                let keep = keep_source(self.lake, entry, now, &want);
                let (changes, report) = plan(doc, entry, &wanted_keys(&new.source, keep));
                if changes.is_empty() {
                    return Ok((Vec::new(), Change::Unchanged));
                }
                let splices = match doc.form {
                    Form::Inline(..) => vec![edit_inline(doc, entry, &changes)],
                    _ => edit_table(doc, entry, &changes),
                };
                Ok((splices, Change::Updated(report)))
            },
            |requires| {
                requires[index] = want.clone();
            },
        )
    }

    /// Set the `rev` of the entry with the name `name`, as `zan upgrade`
    /// does. A Reservoir package gets `rev` in place of `version`. A git
    /// package keeps its URL.
    ///
    /// # Errors
    ///
    /// [`EditError::Unsupported`] for a package from a directory, and the
    /// errors of [`Lakefile::update_require`].
    pub fn set_require_rev(&self, name: &str, rev: &str) -> Result<Edited, EditError> {
        let index = self.find_require(name)?;
        let now = &self.config.requires[index];
        let source = match &now.source {
            None => NewSource::Reservoir {
                scope: now.scope.clone(),
                pin: Pin::Rev(rev.to_owned()),
            },
            Some(Source::Git { url, sub_dir, .. }) => NewSource::Git {
                url: url.clone(),
                rev: Some(rev.to_owned()),
                sub_dir: sub_dir.clone(),
            },
            Some(Source::Path { .. }) => {
                return Err(EditError::Unsupported {
                    name: name.to_owned(),
                    reason: "a package from a directory has no revision".to_owned(),
                });
            }
        };
        self.update_require(&NewRequire {
            name: name.to_owned(),
            source,
        })
    }

    /// Set the `version` of the Reservoir package with the name `name`.
    /// The entry loses its `rev`.
    ///
    /// # Errors
    ///
    /// [`EditError::Unsupported`] for a package from git or a directory,
    /// and the errors of [`Lakefile::update_require`].
    pub fn set_require_version(&self, name: &str, range: &str) -> Result<Edited, EditError> {
        let index = self.find_require(name)?;
        let now = &self.config.requires[index];
        if now.source.is_some() {
            return Err(EditError::Unsupported {
                name: name.to_owned(),
                reason: "only a package from Reservoir has a version range".to_owned(),
            });
        }
        self.update_require(&NewRequire {
            name: name.to_owned(),
            source: NewSource::Reservoir {
                scope: now.scope.clone(),
                pin: Pin::Version(range.to_owned()),
            },
        })
    }

    /// Remove the entry with the name `name`, as `zan remove` does. The
    /// comment lines directly above a `[[require]]` header go too.
    ///
    /// ```
    /// use zan_lakefile::{LakeVersion, Lakefile};
    ///
    /// let text = "name = \"a\"\n\n# Needed for the tactics.\n[[require]]\nname = \"batteries\"\nscope = \"leanprover-community\"\n";
    /// let file = Lakefile::parse("lakefile.toml", text, LakeVersion::new(37)).unwrap();
    /// let edited = file.remove_require("batteries").unwrap();
    /// assert_eq!(edited.file.to_string(), "name = \"a\"\n");
    /// ```
    ///
    /// # Errors
    ///
    /// [`EditError::NotFound`] if no entry has the name, and the other
    /// variants of [`EditError`] if zan cannot make the edit.
    pub fn remove_require(&self, name: &str) -> Result<Edited, EditError> {
        let index = self.find_require(name)?;
        self.edit(
            |doc| Ok((remove_splices(doc, index), Change::Removed)),
            |requires| {
                requires.remove(index);
            },
        )
    }

    /// The line of each `require` entry, from 1, in the order of
    /// [`crate::Config::requires`]: the line of the `[[require]]` header, or of the
    /// `{` of an inline table. `None` if zan cannot find the entries in
    /// the text.
    ///
    /// ```
    /// use zan_lakefile::{LakeVersion, Lakefile};
    ///
    /// let text = "name = \"a\"\n\n[[require]]\nname = \"batteries\"\n\n[[require]]\nname = \"Qq\"\n";
    /// let file = Lakefile::parse("lakefile.toml", text, LakeVersion::new(37)).unwrap();
    /// assert_eq!(file.require_lines(), Some(vec![3, 6]));
    /// ```
    pub fn require_lines(&self) -> Option<Vec<usize>> {
        let mut work = self.text.clone();
        if !work.ends_with('\n') {
            work.push_str(text::line_ending(&self.text));
        }
        let doc = text::read(&work).ok()?;
        let entries = entries(&doc);
        if entries.len() != self.config.requires.len() {
            return None;
        }
        let line = |pos: usize| work[..pos].bytes().filter(|&b| b == b'\n').count() + 1;
        Some(entries.iter().map(|e| line(e.span.start)).collect())
    }

    /// The index of the only entry with the name.
    fn find_require(&self, name: &str) -> Result<usize, EditError> {
        let found: Vec<usize> = lake_name(self.lake, name).map_or_else(Vec::new, |n| {
            (0..self.config.requires.len())
                .filter(|&i| self.config.requires[i].name == n)
                .collect()
        });
        match found.as_slice() {
            [] => Err(EditError::NotFound {
                name: name.to_owned(),
            }),
            [i] => Ok(*i),
            _ => Err(EditError::Duplicate {
                name: name.to_owned(),
                count: found.len(),
            }),
        }
    }

    fn add_new(&self, new: &NewRequire) -> Result<Edited, EditError> {
        let want = wanted(self.lake, new, None)?;
        let mut keys = vec![("name", Lit::Str(new.name.clone()))];
        keys.extend(
            wanted_keys(&new.source, false)
                .into_iter()
                .filter_map(|(k, v)| v.map(|v| (k, v))),
        );
        keys.sort_by_key(|(k, _)| rank(k));
        self.edit(
            |doc| Ok((add_splices(doc, &keys), Change::Added)),
            |requires| requires.push(want.clone()),
        )
    }

    /// Make an edit and check it. `make` gives the splices for the text;
    /// `expect` changes the old `require` entries into the ones that Lake
    /// must read after the edit.
    fn edit(
        &self,
        make: impl FnOnce(&Doc<'_>) -> Result<(Vec<Splice>, Change), EditError>,
        expect: impl FnOnce(&mut Vec<Require>),
    ) -> Result<Edited, EditError> {
        // With a line break at the end, each line of the file ends the same
        // way. The line break goes away again after the edit.
        let le = text::line_ending(&self.text);
        let added = !self.text.ends_with('\n');
        let mut work = self.text.clone();
        if added {
            work.push_str(le);
        }
        let doc = text::read(&work)?;
        let (splices, change) = make(&doc)?;
        if change == Change::Unchanged {
            return Ok(Edited {
                file: self.clone(),
                change,
            });
        }
        let mut new = text::apply(&work, splices)?;
        if added {
            if !new.ends_with(le) {
                return Err(EditError::Check {
                    reason: "the end of the file changed".to_owned(),
                });
            }
            new.truncate(new.len() - le.len());
        }
        let mut requires = self.config.requires.clone();
        expect(&mut requires);
        let file = self.check(&new, &requires)?;
        Ok(Edited { file, change })
    }

    /// Parse the new text with the same Lake release, and check that Lake
    /// reads `requires` and the same other values as before.
    fn check(&self, text: &str, requires: &[Require]) -> Result<Lakefile, EditError> {
        let file = Lakefile::parse(&self.file, text, self.lake).map_err(|e| EditError::Check {
            reason: e.to_string(),
        })?;
        let (a, b) = (&self.config, &file.config);
        if a.name != b.name
            || a.package != b.package
            || a.targets != b.targets
            || a.default_targets != b.default_targets
            || a.cache_services != b.cache_services
        {
            return Err(EditError::Check {
                reason: "Lake would read other values outside the [[require]] entries".to_owned(),
            });
        }
        if b.requires != requires {
            return Err(EditError::Check {
                reason: "Lake would read other [[require]] entries than the wanted ones".to_owned(),
            });
        }
        Ok(file)
    }
}
