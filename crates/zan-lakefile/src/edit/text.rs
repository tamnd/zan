//! Where the `[[require]]` entries and their keys are in the text, and the
//! changes of bytes that make an edit.
//!
//! The positions come from the spans of `toml_edit`. The text of a table
//! entry is its header line and the lines of its keys. The comment lines
//! directly above the header, with no blank line between, belong to the
//! entry when it is removed. So do the comment lines directly below its
//! last line, when a blank line or the end of the file follows them.

use std::ops::Range;

use toml_edit::{Document, Item, Value};

use super::{EditError, Lit};

/// The keys of the target arrays. A new `[[require]]` goes before the
/// first of them when the file has no `require`.
const TARGETS: [&str; 4] = ["lean_lib", "lean_exe", "input_file", "input_dir"];

/// The text of a `lakefile.toml` and where its `require` entries are.
#[derive(Debug)]
pub(super) struct Doc<'a> {
    /// The text. It ends with a line break.
    pub(super) text: &'a str,
    /// The line break of the file: `\r\n` or `\n`.
    pub(super) le: &'static str,
    /// The length of the byte order mark, 0 or 3.
    pub(super) bom: usize,
    /// The end of each header and each value of a table.
    ends: Vec<usize>,
    /// How the file writes `require`.
    pub(super) form: Form,
}

/// How a file writes `require`.
#[derive(Debug)]
pub(super) enum Form {
    /// There is no `require`. The value is the start of the first target
    /// header, if there is one.
    Absent(Option<usize>),
    /// `[[require]]` tables.
    Tables(Vec<Entry>),
    /// `require = [{...}]`: the span of the array and its tables.
    Inline(Range<usize>, Vec<Entry>),
}

/// A `require` entry.
#[derive(Debug)]
pub(super) struct Entry {
    /// The header `[[require]]`, or the inline table `{...}`.
    pub(super) span: Range<usize>,
    /// The keys with a value, in the order of the text. A dotted key such
    /// as `git.url` gives one leaf for each value.
    pub(super) leaves: Vec<Leaf>,
}

/// A key and its value in an entry.
#[derive(Debug)]
pub(super) struct Leaf {
    /// The first part of the key, such as `git` for `git.url`.
    pub(super) key: String,
    /// True if the key has more than one part.
    pub(super) dotted: bool,
    /// The start of the key. Only inline tables use it.
    pub(super) start: usize,
    /// The value.
    pub(super) value: Range<usize>,
    /// The value if it is a string or a boolean.
    pub(super) lit: Option<Lit>,
}

/// A change of bytes: the bytes of `at` become `text`.
#[derive(Debug, Clone)]
pub(super) struct Splice {
    pub(super) at: Range<usize>,
    pub(super) text: String,
}

impl Splice {
    pub(super) fn insert(at: usize, text: String) -> Splice {
        Splice { at: at..at, text }
    }

    pub(super) fn delete(at: Range<usize>) -> Splice {
        Splice {
            at,
            text: String::new(),
        }
    }
}

/// Read where the `require` entries of `text` are. `text` must end with a
/// line break.
pub(super) fn read(text: &str) -> Result<Doc<'_>, EditError> {
    let doc = Document::parse(text.to_owned()).map_err(|e| EditError::Layout {
        line: line_of(text, e.span().map_or(0, |s| s.start)),
        reason: "the file is not TOML".to_owned(),
    })?;
    let mut ends = Vec::new();
    table_ends(doc.as_table(), &mut ends);
    let layout = |pos: usize, reason: &str| EditError::Layout {
        line: line_of(text, pos),
        reason: reason.to_owned(),
    };
    let form = match doc.get("require") {
        None => Form::Absent(first_target(doc.as_table())),
        Some(Item::ArrayOfTables(array)) => {
            let mut entries = Vec::new();
            for t in array {
                let span = t
                    .span()
                    .ok_or_else(|| layout(0, "a table has no position"))?;
                let mut leaves = Vec::new();
                if let Err(pos) = table_leaves(t, None, &mut leaves) {
                    return Err(layout(
                        pos,
                        "a [[require]] entry has a table header of its own, such as [require.options]",
                    ));
                }
                leaves.sort_by_key(|l| l.value.start);
                entries.push(Entry { span, leaves });
            }
            Form::Tables(entries)
        }
        Some(Item::Value(Value::Array(array))) => {
            let span = array
                .span()
                .ok_or_else(|| layout(0, "the array has no position"))?;
            let mut entries = Vec::new();
            for v in array {
                let Value::InlineTable(t) = v else {
                    return Err(layout(
                        span.start,
                        "`require` has a value that is not a table",
                    ));
                };
                let span = v
                    .span()
                    .ok_or_else(|| layout(0, "a table has no position"))?;
                if text[span.clone()].contains('\n') {
                    return Err(layout(span.start, "an inline table has more than one line"));
                }
                let mut leaves = Vec::new();
                inline_leaves(t, None, &mut leaves);
                leaves.sort_by_key(|l| l.value.start);
                key_starts(text, span.start + 1, &mut leaves);
                entries.push(Entry { span, leaves });
            }
            Form::Inline(span, entries)
        }
        Some(item) => {
            let pos = item.span().map_or(0, |s| s.start);
            return Err(layout(pos, "`require` is not an array of tables"));
        }
    };
    Ok(Doc {
        text,
        le: line_ending(text),
        bom: if text.starts_with('\u{feff}') { 3 } else { 0 },
        ends,
        form,
    })
}

/// The line break of the first line: `\r\n` or `\n`.
pub(super) fn line_ending(text: &str) -> &'static str {
    match text.find('\n') {
        Some(i) if text[..i].ends_with('\r') => "\r\n",
        _ => "\n",
    }
}

/// The line, from 1, of a byte offset.
pub(super) fn line_of(text: &str, pos: usize) -> usize {
    text[..pos.min(text.len())].matches('\n').count() + 1
}

fn lit(v: &Value) -> Option<Lit> {
    match v {
        Value::String(s) => Some(Lit::Str(s.value().clone())),
        Value::Boolean(b) => Some(Lit::Bool(*b.value())),
        _ => None,
    }
}

/// The ends of the headers and values of a table and its tables.
fn table_ends(t: &toml_edit::Table, ends: &mut Vec<usize>) {
    if let Some(span) = t.span() {
        ends.push(span.end);
    }
    for (_, item) in t {
        match item {
            Item::Value(v) => ends.extend(v.span().map(|s| s.end)),
            Item::Table(t) => table_ends(t, ends),
            Item::ArrayOfTables(a) => a.iter().for_each(|t| table_ends(t, ends)),
            Item::None => {}
        }
    }
}

/// The start of the first header of a target array.
fn first_target(root: &toml_edit::Table) -> Option<usize> {
    TARGETS
        .iter()
        .filter_map(|key| match root.get(key) {
            Some(Item::ArrayOfTables(a)) => a.iter().find_map(|t| t.span().map(|s| s.start)),
            _ => None,
        })
        .min()
}

/// The leaves of a table entry. A table with a header of its own gives
/// `Err` with its position.
fn table_leaves(t: &toml_edit::Table, top: Option<&str>, out: &mut Vec<Leaf>) -> Result<(), usize> {
    for (key, item) in t {
        let first = top.unwrap_or(key);
        match item {
            Item::Value(v) => {
                if let Some(value) = v.span() {
                    out.push(Leaf {
                        key: first.to_owned(),
                        dotted: top.is_some(),
                        start: value.start,
                        value,
                        lit: lit(v),
                    });
                }
            }
            Item::Table(sub) if sub.is_dotted() => table_leaves(sub, Some(first), out)?,
            Item::Table(sub) => return Err(sub.span().map_or(0, |s| s.start)),
            Item::ArrayOfTables(a) => return Err(a.span().map_or(0, |s| s.start)),
            Item::None => {}
        }
    }
    Ok(())
}

/// The leaves of an inline table.
fn inline_leaves(t: &toml_edit::InlineTable, top: Option<&str>, out: &mut Vec<Leaf>) {
    for (key, v) in t {
        let first = top.unwrap_or(key);
        match v {
            Value::InlineTable(sub) if sub.is_dotted() => inline_leaves(sub, Some(first), out),
            _ => {
                if let Some(value) = v.span() {
                    out.push(Leaf {
                        key: first.to_owned(),
                        dotted: top.is_some(),
                        start: value.start,
                        value,
                        lit: lit(v),
                    });
                }
            }
        }
    }
}

/// Set the start of the key of each leaf of an inline table. A key starts
/// after the `{` or the `,` before it, and the spaces after that.
fn key_starts(text: &str, open: usize, leaves: &mut [Leaf]) {
    let mut from = open;
    for leaf in leaves {
        let rest = &text[from..];
        let skip = rest.len() - rest.trim_start_matches([' ', '\t', ',']).len();
        leaf.start = from + skip;
        from = leaf.value.end;
    }
}

impl Doc<'_> {
    /// The start of the line of `pos`.
    pub(super) fn line_start(&self, pos: usize) -> usize {
        self.text[..pos].rfind('\n').map_or(0, |i| i + 1)
    }

    /// The end of the line of `pos`, after its line break.
    pub(super) fn line_end(&self, pos: usize) -> usize {
        self.text[pos..]
            .find('\n')
            .map_or(self.text.len(), |i| pos + i + 1)
    }

    /// The end of the last header or value at or before `pos`. A comment
    /// or a blank line cannot start before it.
    fn floor(&self, pos: usize) -> usize {
        self.ends
            .iter()
            .copied()
            .filter(|&e| e <= pos)
            .max()
            .unwrap_or(0)
            .max(self.bom)
    }

    /// The line that ends at `end`, if it starts at or after `floor`.
    fn line_before(&self, end: usize, floor: usize) -> Option<(usize, &str)> {
        if end <= floor || end == 0 {
            return None;
        }
        let start = self.line_start(end - 1);
        (start >= floor).then_some((start, &self.text[start..end]))
    }

    /// The start of the comment lines directly above the line at `start`.
    pub(super) fn comments_above(&self, start: usize) -> usize {
        let floor = self.floor(start);
        let mut start = start;
        while let Some((s, line)) = self.line_before(start, floor) {
            if !line.trim_start().starts_with('#') {
                break;
            }
            start = s;
        }
        start
    }

    /// The start of the blank line that ends at `end`, if there is one.
    pub(super) fn blank_before(&self, end: usize) -> Option<usize> {
        let floor = self.floor(end);
        self.line_before(end, floor)
            .filter(|(_, line)| line.trim().is_empty())
            .map(|(s, _)| s)
    }

    /// The start of the blank lines directly above the line at `start`.
    pub(super) fn blanks_above(&self, start: usize) -> usize {
        let mut start = start;
        while let Some(s) = self.blank_before(start) {
            start = s;
        }
        start
    }

    /// The end of the text of a table entry: the end of the line of its
    /// last value, or of its header.
    pub(super) fn entry_end(&self, entry: &Entry) -> usize {
        let last = entry
            .leaves
            .iter()
            .map(|l| l.value.end)
            .max()
            .unwrap_or(0)
            .max(entry.span.end);
        self.line_end(last)
    }

    /// The end of a table entry with the comment lines directly below its
    /// last line. These comments belong to the entry when a blank line or
    /// the end of the file follows them. When a header follows them
    /// directly, they belong to that header, and the entry ends at
    /// [`Doc::entry_end`].
    pub(super) fn entry_tail(&self, entry: &Entry) -> usize {
        let end = self.entry_end(entry);
        let mut pos = end;
        while pos < self.text.len() {
            let next = self.line_end(pos);
            let line = self.text[pos..next].trim();
            if line.is_empty() {
                return pos;
            }
            if !line.starts_with('#') {
                return end;
            }
            pos = next;
        }
        pos
    }

    /// The spaces before the first key of a table entry.
    pub(super) fn indent(&self, entry: &Entry) -> &str {
        entry.leaves.first().map_or("", |l| {
            let start = self.line_start(l.value.start);
            let line = &self.text[start..l.value.start];
            &line[..line.len() - line.trim_start().len()]
        })
    }
}

/// Apply the splices to the text. Two splices cannot change the same
/// bytes. Insertions at the same place keep their order.
pub(super) fn apply(text: &str, mut splices: Vec<Splice>) -> Result<String, EditError> {
    splices.sort_by_key(|s| (s.at.start, s.at.end));
    let mut out = String::with_capacity(text.len() + 256);
    let mut from = 0;
    for s in splices {
        if s.at.start < from {
            return Err(EditError::Layout {
                line: line_of(text, s.at.start),
                reason: "two changes of the edit touch the same text".to_owned(),
            });
        }
        out.push_str(&text[from..s.at.start]);
        out.push_str(&s.text);
        from = s.at.end;
    }
    out.push_str(&text[from..]);
    Ok(out)
}
