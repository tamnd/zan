//! A port of the parts of Lean's `Std.Format` that `Json.pretty` uses.
//!
//! Lean's layout is Wadler's "prettier printer" with groups that break all
//! their lines or none of them. `Json.render` only makes text, `line`,
//! `nest`, concatenation and groups with `allOrNone` behaviour, so this port
//! has only those. The text never holds a newline, because JSON strings
//! escape it. Lean's `Format.pretty` measures widths in characters (Unicode
//! scalar values), not in bytes, and this port does the same.
//!
//! The source is `src/Init/Data/Format/Basic.lean`. It has the same code in
//! every toolchain from v4.32.0 to v4.38.0-rc2.

/// A document to lay out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Doc {
    /// `Format.nil`.
    Nil,
    /// `Format.line`: a space, or a newline when its group breaks.
    Line,
    /// `Format.text` with no newline in it.
    Text(String),
    /// `Format.nest`: more indentation for the lines in the document.
    Nest(usize, Box<Doc>),
    /// A run of `Format.append`.
    Concat(Vec<Doc>),
    /// `Format.group` with `FlattenBehavior.allOrNone`.
    Group(Box<Doc>),
}

impl Doc {
    /// `Format.bracket l f r`: `group (nest l.length (l ++ f ++ r))`.
    pub(crate) fn bracket(left: &str, inner: Doc, right: &str) -> Doc {
        let indent = left.chars().count();
        Doc::Group(Box::new(Doc::Nest(
            indent,
            Box::new(Doc::Concat(vec![
                Doc::Text(left.to_owned()),
                inner,
                Doc::Text(right.to_owned()),
            ])),
        )))
    }

    /// `Format.joinSep xs ("," ++ line)`.
    pub(crate) fn join_comma_line(items: Vec<Doc>) -> Doc {
        let mut out = Vec::with_capacity(items.len() * 3);
        for (i, item) in items.into_iter().enumerate() {
            if i > 0 {
                out.push(Doc::Text(",".to_owned()));
                out.push(Doc::Line);
            }
            out.push(item);
        }
        match out.len() {
            0 => Doc::Nil,
            1 => out.pop().unwrap_or(Doc::Nil),
            _ => Doc::Concat(out),
        }
    }
}

/// `SpaceResult`: the width up to the next line break, or more than the
/// space left.
#[derive(Debug, Clone, Copy, Default)]
struct Space {
    found_line: bool,
    space: usize,
}

/// `merge`: the space of `first`, then of `rest` if `first` still fits and
/// has no line break.
fn merge(w: usize, first: Space, rest: impl FnOnce(usize) -> Space) -> Space {
    if first.space > w || first.found_line {
        return first;
    }
    let second = rest(w - first.space);
    Space {
        found_line: second.found_line,
        space: first.space + second.space,
    }
}

/// `spaceUptoLine`.
fn space_upto_line(doc: &Doc, flatten: bool, w: usize) -> Space {
    match doc {
        Doc::Nil => Space::default(),
        Doc::Line => {
            if flatten {
                Space {
                    found_line: false,
                    space: 1,
                }
            } else {
                Space {
                    found_line: true,
                    space: 0,
                }
            }
        }
        Doc::Text(s) => Space {
            found_line: false,
            space: s.chars().count(),
        },
        Doc::Nest(_, inner) => space_upto_line(inner, flatten, w),
        Doc::Concat(items) => space_upto_items(items.iter(), flatten, w),
        Doc::Group(inner) => space_upto_line(inner, true, w),
    }
}

fn space_upto_items<'a>(
    mut items: impl Iterator<Item = &'a Doc>,
    flatten: bool,
    w: usize,
) -> Space {
    let Some(first) = items.next() else {
        return Space::default();
    };
    merge(w, space_upto_line(first, flatten, w), |w| {
        space_upto_items(items, flatten, w)
    })
}

/// A `WorkItem`: a document and its indentation.
#[derive(Debug, Clone, Copy)]
struct Item<'a> {
    doc: &'a Doc,
    indent: usize,
}

/// A `WorkGroup`. `flatten` is `None` for the outer level, where Lean has
/// `FlattenAllowability.disallow`, and `Some(fits)` in a group.
#[derive(Debug)]
struct Group<'a> {
    flatten: Option<bool>,
    /// The items in reverse order: the next item is the last one.
    items: Vec<Item<'a>>,
}

impl Group<'_> {
    fn should_flatten(&self) -> bool {
        self.flatten == Some(true)
    }
}

/// `spaceUptoLine'`: the space of the groups on the stack, from the top.
fn space_upto_groups(groups: &[Group<'_>], w: usize) -> Space {
    let mut rest = groups.iter().rev().flat_map(|g| {
        let flatten = g.should_flatten();
        g.items.iter().rev().map(move |item| (item.doc, flatten))
    });
    space_upto_work(&mut rest, w)
}

fn space_upto_work(items: &mut dyn Iterator<Item = (&Doc, bool)>, w: usize) -> Space {
    let Some((doc, flatten)) = items.next() else {
        return Space::default();
    };
    merge(w, space_upto_line(doc, flatten, w), |w| {
        space_upto_work(items, w)
    })
}

/// The state of `Format.pretty`: the output and the column.
struct Out {
    text: String,
    column: usize,
}

impl Out {
    fn push(&mut self, s: &str) {
        self.text.push_str(s);
        self.column += s.chars().count();
    }

    fn newline(&mut self, indent: usize) {
        self.text.push('\n');
        self.text.extend(std::iter::repeat_n(' ', indent));
        self.column = indent;
    }
}

/// `pushGroup`: push a group, flat if it and the text after it up to the
/// next line break fit in the rest of the line.
fn push_group<'a>(stack: &mut Vec<Group<'a>>, item: Item<'a>, width: usize, column: usize) {
    let left = width.saturating_sub(column);
    let group = Group {
        flatten: Some(true),
        items: vec![item],
    };
    let own = space_upto_groups(std::slice::from_ref(&group), left);
    let all = merge(left, own, |w| space_upto_groups(stack, w));
    stack.push(Group {
        flatten: Some(all.space <= left),
        items: group.items,
    });
}

/// `Format.pretty doc width`, with the default indentation and column 0.
pub(crate) fn pretty(doc: &Doc, width: usize) -> String {
    let mut out = Out {
        text: String::new(),
        column: 0,
    };
    let mut stack = vec![Group {
        flatten: None,
        items: vec![Item { doc, indent: 0 }],
    }];
    while let Some(group) = stack.last_mut() {
        let Some(item) = group.items.pop() else {
            stack.pop();
            continue;
        };
        match item.doc {
            Doc::Nil => {}
            Doc::Text(s) => out.push(s),
            Doc::Concat(items) => {
                let indent = item.indent;
                group
                    .items
                    .extend(items.iter().rev().map(|doc| Item { doc, indent }));
            }
            Doc::Nest(n, inner) => group.items.push(Item {
                doc: inner,
                indent: item.indent + n,
            }),
            Doc::Line => {
                if group.should_flatten() {
                    out.push(" ");
                } else {
                    out.newline(item.indent);
                }
            }
            Doc::Group(inner) => {
                let inner = Item {
                    doc: inner,
                    indent: item.indent,
                };
                if group.should_flatten() {
                    group.items.push(inner);
                } else {
                    push_group(&mut stack, inner, width, out.column);
                }
            }
        }
    }
    out.text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> Doc {
        Doc::Text(s.to_owned())
    }

    fn list(items: &[&str]) -> Doc {
        Doc::bracket(
            "[",
            Doc::join_comma_line(items.iter().map(|s| text(s)).collect()),
            "]",
        )
    }

    #[test]
    fn a_short_list_stays_on_one_line() {
        assert_eq!(pretty(&list(&["1", "2", "3"]), 80), "[1, 2, 3]");
        assert_eq!(pretty(&list(&[]), 80), "[]");
    }

    #[test]
    fn a_long_list_breaks_each_line() {
        assert_eq!(
            pretty(&list(&["aaaa", "bbbb", "cccc"]), 10),
            "[aaaa,\n bbbb,\n cccc]"
        );
    }

    #[test]
    fn the_text_after_a_group_counts() {
        // At width 9 the inner list fits in the 8 columns left, but not
        // with the "]" of the outer list after it.
        let inner = list(&["aa", "bb"]);
        let outer = Doc::bracket("[", Doc::join_comma_line(vec![text("x"), inner]), "]");
        assert_eq!(pretty(&outer, 12), "[x,\n [aa, bb]]");
        assert_eq!(pretty(&outer, 10), "[x,\n [aa, bb]]");
        assert_eq!(pretty(&outer, 9), "[x,\n [aa,\n  bb]]");
    }

    #[test]
    fn width_counts_characters_not_bytes() {
        let doc = list(&["\"αβγδ\"", "\"x\""]);
        // 13 characters, 17 bytes.
        assert_eq!(pretty(&doc, 13), "[\"αβγδ\", \"x\"]");
    }
}
