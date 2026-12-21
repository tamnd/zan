//! `Json.pretty`: print a JSON value on lines of a given width, as Lean
//! does.
//!
//! This file is a translation of `Json.render` in
//! `src/Lean/Data/Json/Printer.lean` and of the layout of `Format` in
//! `src/Init/Data/Format/Basic.lean` from Lean 4 (Copyright (c) 2018
//! Sebastian Ullrich, Leonardo de Moura, 2019 Gabriel Ebner, Microsoft
//! Corporation, Apache-2.0). Lake writes its cache output files with
//! `Json.pretty`, so zan must give the same bytes. Only the parts of
//! `Format` that `Json.render` uses are here. The text never holds a line
//! break, because `Json.renderString` escapes it.

use crate::json::{Value, render_string};

/// A document of `Format`.
#[derive(Debug)]
enum Doc {
    /// A space when the group is flat, else a line break.
    Line,
    Text(String),
    /// Add to the indent of the lines in the document.
    Nest(usize, Box<Doc>),
    /// The documents one after the other.
    Concat(Vec<Doc>),
    /// Print the document on one line if it fits.
    Group(Box<Doc>),
}

/// `Format.bracket`.
fn bracket(left: &str, inner: Doc, right: &str) -> Doc {
    Doc::Group(Box::new(Doc::Nest(
        left.chars().count(),
        Box::new(Doc::Concat(vec![
            Doc::Text(left.to_owned()),
            inner,
            Doc::Text(right.to_owned()),
        ])),
    )))
}

/// `Format.joinSep` with `"," ++ Format.line`.
fn join(items: Vec<Doc>) -> Doc {
    let mut out = Vec::with_capacity(items.len() * 3);
    for (index, item) in items.into_iter().enumerate() {
        if index > 0 {
            out.push(Doc::Text(",".to_owned()));
            out.push(Doc::Line);
        }
        out.push(item);
    }
    Doc::Concat(out)
}

/// `Json.render`.
fn doc(value: &Value) -> Doc {
    match value {
        Value::Array(items) => bracket("[", join(items.iter().map(doc).collect()), "]"),
        Value::Object(map) => {
            // The keys come in descending order, as in Lean.
            let pairs = map
                .iter()
                .rev()
                .map(|(key, value)| {
                    let mut text = String::new();
                    render_string(key, &mut text);
                    text.push(':');
                    Doc::Group(Box::new(Doc::Concat(vec![
                        Doc::Text(text),
                        Doc::Line,
                        doc(value),
                    ])))
                })
                .collect();
            bracket("{", join(pairs), "}")
        }
        other => Doc::Text(other.render()),
    }
}

/// The result of `spaceUptoLine`: the width up to the next line break.
#[derive(Debug, Default)]
struct Space {
    /// A line break that is not flat stops the count.
    line: bool,
    width: usize,
}

impl Space {
    fn stopped(&self, budget: usize) -> bool {
        self.line || self.width > budget
    }

    /// Add the width of `doc` until a line break, or until the width is
    /// more than `budget`. This is `spaceUptoLine` with `merge`.
    fn measure(&mut self, doc: &Doc, flat: bool, budget: usize) {
        if self.stopped(budget) {
            return;
        }
        match doc {
            Doc::Line if flat => self.width += 1,
            Doc::Line => self.line = true,
            Doc::Text(text) => self.width += text.chars().count(),
            Doc::Nest(_, inner) => self.measure(inner, flat, budget),
            Doc::Concat(items) => {
                for item in items {
                    self.measure(item, flat, budget);
                }
            }
            Doc::Group(inner) => self.measure(inner, true, budget),
        }
    }
}

/// A document that is waiting to be printed, with its indent.
#[derive(Debug, Clone, Copy)]
struct Item<'a> {
    doc: &'a Doc,
    indent: usize,
}

/// A group that is being printed. The next item is at the end.
#[derive(Debug)]
struct Group<'a> {
    flat: bool,
    items: Vec<Item<'a>>,
}

/// `Format.pretty` with the indent and the column at zero.
fn layout(root: &Doc, width: usize) -> String {
    let mut out = String::new();
    let mut column = 0;
    let mut groups = vec![Group {
        flat: false,
        items: vec![Item {
            doc: root,
            indent: 0,
        }],
    }];
    while let Some(group) = groups.last_mut() {
        let Some(item) = group.items.pop() else {
            groups.pop();
            continue;
        };
        match item.doc {
            Doc::Concat(items) => {
                group.items.extend(items.iter().rev().map(|doc| Item {
                    doc,
                    indent: item.indent,
                }));
            }
            Doc::Nest(n, inner) => group.items.push(Item {
                doc: inner,
                indent: item.indent + n,
            }),
            Doc::Text(text) => {
                out.push_str(text);
                column += text.chars().count();
            }
            Doc::Line if group.flat => {
                out.push(' ');
                column += 1;
            }
            Doc::Line => {
                out.push('\n');
                out.extend(std::iter::repeat_n(' ', item.indent));
                column = item.indent;
            }
            Doc::Group(inner) if group.flat => group.items.push(Item {
                doc: inner,
                indent: item.indent,
            }),
            Doc::Group(inner) => {
                // `pushGroup`: the group is flat if it fits on the line
                // with the rest of the text up to the next line break.
                let budget = width.saturating_sub(column);
                let mut space = Space::default();
                space.measure(inner, true, budget);
                for rest in groups.iter().rev() {
                    for next in rest.items.iter().rev() {
                        space.measure(next.doc, rest.flat, budget);
                    }
                }
                groups.push(Group {
                    flat: space.width <= budget,
                    items: vec![Item {
                        doc: inner,
                        indent: item.indent,
                    }],
                });
            }
        }
    }
    out
}

impl Value {
    /// The value as `Json.pretty` prints it with the line width `width`.
    /// Lean uses the width 80. There is no line break at the end.
    ///
    /// ```
    /// let value = zan_manifest::json::parse(r#"{"b": [1, 2], "a": null}"#).unwrap();
    /// assert_eq!(value.pretty(80), r#"{"b": [1, 2], "a": null}"#);
    /// assert_eq!(value.pretty(14), "{\"b\": [1, 2],\n \"a\": null}");
    /// ```
    pub fn pretty(&self, width: usize) -> String {
        layout(&doc(self), width)
    }
}

#[cfg(test)]
mod tests {
    use crate::json::parse;

    /// A file that Lake wrote in `.lake/cache/outputs`.
    const LAKE_OUTPUT: &str = r#"{"service": null,
 "schemaVersion": "2026-02-25",
 "data":
 {"rs": "ffee2d6bae5b8f68.ir.sig",
  "r": "f39d5d512d6ab986.ir",
  "o":
  ["267c41449060bef5.olean",
   "6b11c0933e3e6b1d.olean.server",
   "cd0fd9ec32e080a6.olean.private"],
  "m": true,
  "i": "5aee8a6f7ee06170.ilean",
  "c": "a89cfe1390aaae25.c"}}"#;

    #[test]
    fn same_bytes_as_lake() {
        let value = parse(LAKE_OUTPUT).unwrap();
        assert_eq!(value.pretty(80), LAKE_OUTPUT);
    }

    #[test]
    fn short_values_stay_on_one_line() {
        for text in [
            "null",
            "[]",
            "{}",
            "\"a\\nb\"",
            "[1, [2, {}], {\"k\": 1.5}]",
        ] {
            assert_eq!(parse(text).unwrap().pretty(80), text);
        }
    }

    #[test]
    fn long_arrays_break_after_each_item() {
        let value = parse("[\"aaaaaaaa\", \"bbbbbbbb\", \"cccccccc\"]").unwrap();
        assert_eq!(
            value.pretty(20),
            "[\"aaaaaaaa\",\n \"bbbbbbbb\",\n \"cccccccc\"]"
        );
    }

    #[test]
    fn a_zero_width_breaks_every_group() {
        let value = parse(r#"{"a": [1], "b": 2}"#).unwrap();
        assert_eq!(value.pretty(0), "{\"b\":\n 2,\n \"a\":\n [1]}");
    }
}
