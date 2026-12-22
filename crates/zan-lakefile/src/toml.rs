//! The TOML values that the decoder reads, with the position that Lake
//! gives each value in its error messages.
//!
//! Lake parses TOML with its own parser (`Lake/Toml`) and keeps a syntax
//! reference for each value. This module gets the same tree from
//! `toml_edit`. The position of a value is where it starts. The position of
//! a table from a header, such as `[[lean_lib]]`, is where the header starts.

use std::ops::Range;

/// A TOML value and the byte offset where Lake says it is.
#[derive(Debug, Clone)]
pub(crate) struct Node {
    /// The byte offset in the file.
    pub(crate) pos: usize,
    /// The value.
    pub(crate) value: Value,
}

/// A TOML value. Lake has no use for the text of floats and dates, so
/// they keep only their kind.
#[derive(Debug, Clone)]
pub(crate) enum Value {
    String(String),
    Integer(i64),
    Float,
    Boolean(bool),
    DateTime,
    Array(Vec<Node>),
    Table(Table),
}

/// A TOML table: the keys in the order of the file.
#[derive(Debug, Clone, Default)]
pub(crate) struct Table {
    pub(crate) items: Vec<(String, Node)>,
    /// The byte offset of each key.
    pub(crate) key_pos: Vec<usize>,
}

impl Table {
    /// The value of `key`.
    pub(crate) fn get(&self, key: &str) -> Option<&Node> {
        self.items.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    /// True if the table has `key`.
    pub(crate) fn contains(&self, key: &str) -> bool {
        self.get(key).is_some()
    }
}

/// The root table of a document.
pub(crate) fn root(doc: &toml_edit::Document<String>) -> Table {
    table(doc.as_table(), 0)
}

fn start(span: Option<Range<usize>>) -> Option<usize> {
    span.map(|s| s.start)
}

fn table(t: &toml_edit::Table, fallback: usize) -> Table {
    let mut out = Table::default();
    for (key, item) in t {
        let key_pos = start(t.key(key).and_then(toml_edit::Key::span)).unwrap_or(fallback);
        if let Some(node) = item_node(item, key_pos) {
            out.items.push((key.to_owned(), node));
            out.key_pos.push(key_pos);
        }
    }
    out
}

fn item_node(item: &toml_edit::Item, key_pos: usize) -> Option<Node> {
    match item {
        toml_edit::Item::None => None,
        toml_edit::Item::Value(v) => Some(value_node(v, key_pos)),
        toml_edit::Item::Table(t) => {
            let pos = start(t.span()).unwrap_or_else(|| first_header(t).unwrap_or(key_pos));
            Some(Node {
                pos,
                value: Value::Table(table(t, pos)),
            })
        }
        toml_edit::Item::ArrayOfTables(a) => {
            let nodes: Vec<Node> = a
                .iter()
                .map(|t| {
                    let pos = start(t.span()).unwrap_or(key_pos);
                    Node {
                        pos,
                        value: Value::Table(table(t, pos)),
                    }
                })
                .collect();
            let pos = nodes.first().map_or(key_pos, |n| n.pos);
            Some(Node {
                pos,
                value: Value::Array(nodes),
            })
        }
    }
}

/// The header of the first table under an implicit table, which is where
/// Lake puts the implicit table.
fn first_header(t: &toml_edit::Table) -> Option<usize> {
    t.iter().find_map(|(_, item)| match item {
        toml_edit::Item::Table(t) => start(t.span()).or_else(|| first_header(t)),
        toml_edit::Item::ArrayOfTables(a) => a.iter().find_map(|t| start(t.span())),
        _ => None,
    })
}

fn value_node(v: &toml_edit::Value, fallback: usize) -> Node {
    let pos = start(v.span()).unwrap_or(fallback);
    let value = match v {
        toml_edit::Value::String(s) => Value::String(s.value().clone()),
        toml_edit::Value::Integer(i) => Value::Integer(*i.value()),
        toml_edit::Value::Float(_) => Value::Float,
        toml_edit::Value::Boolean(b) => Value::Boolean(*b.value()),
        toml_edit::Value::Datetime(_) => Value::DateTime,
        toml_edit::Value::Array(a) => Value::Array(a.iter().map(|v| value_node(v, pos)).collect()),
        toml_edit::Value::InlineTable(t) => {
            let mut out = Table::default();
            for (key, v) in t {
                let key_pos = start(t.key(key).and_then(toml_edit::Key::span)).unwrap_or(pos);
                out.items.push((key.to_owned(), inline_node(v, key_pos)));
                out.key_pos.push(key_pos);
            }
            Value::Table(out)
        }
    };
    Node { pos, value }
}

/// A value in an inline table. A dotted key such as `a.b = 1` in `{...}`
/// makes a table with no span of its own.
fn inline_node(v: &toml_edit::Value, key_pos: usize) -> Node {
    value_node(v, key_pos)
}

/// The line (from 1) and column (from 0, in characters) of a byte offset,
/// as Lean's `FileMap.toPosition` gives them.
pub(crate) fn line_col(text: &str, pos: usize) -> (usize, usize) {
    let pos = pos.min(text.len());
    let before = &text[..pos];
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    let line = before.matches('\n').count() + 1;
    let col = before[line_start..].chars().count();
    (line, col)
}
