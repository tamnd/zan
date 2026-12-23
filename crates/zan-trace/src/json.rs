//! Lean's JSON writers: `Json.pretty`, which Lake uses to write `.trace`
//! files, and `Json.compress`, which Lake uses for the answer of
//! `lake setup-file` and for `--setup` files.
//!
//! The source is `src/Lean/Data/Json/Printer.lean`. Its output is the same
//! in every toolchain from v4.32.0 to v4.38.0-rc2.
//!
//! - Lean keeps the keys of an object in a map sorted by key (`String`
//!   order, which is the order of code points and also of UTF-8 bytes).
//! - `pretty` writes the keys in descending order, because `render` folds
//!   the map into a list with `::`, which reverses it. An array or object
//!   is `Format.bracket` with `"," ++ line` between the items. Each key and
//!   value is `group (key ++ ":" ++ line ++ value)`. The line width is 80.
//! - `compress` writes the keys in ascending order, with no spaces.
//! - Both escape strings in the same way (see [`render_string`]).

use std::fmt::Write as _;

use serde_json::Value;

use crate::format::{Doc, pretty as layout};

/// The line width of `Json.pretty`.
pub const WIDTH: usize = 80;

/// Write `value` as Lean's `Json.pretty` does, with no newline at the end.
///
/// Numbers come out as `serde_json` writes them. This is Lean's form for
/// each integer. A number with a fraction or an exponent can differ, but
/// Lake writes no such number in a trace.
pub fn pretty(value: &Value) -> String {
    layout(&render(value), WIDTH)
}

/// Write `value` as Lean's `Json.compress` does: no spaces, and the keys of
/// each object in ascending order.
///
/// Numbers are as in [`pretty`].
pub fn compress(value: &Value) -> String {
    let mut out = String::new();
    compress_into(&mut out, value);
    out
}

/// Append `value` to `out` as [`compress`] writes it.
pub fn compress_into(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            let _ = write!(out, "{n}");
        }
        Value::String(s) => push_string(out, s),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                compress_into(out, item);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_unstable();
            let mut object = CompactObject::new(out);
            for key in keys {
                object.field(key, &map[key.as_str()]);
            }
            object.finish();
        }
    }
}

/// An object in the form of [`compress`], written one key at a time, with
/// no tree in memory.
///
/// The keys must come in ascending order (Rust's `str` order), as Lean
/// would sort them. A debug build panics on a key that is out of order or
/// that comes twice.
#[derive(Debug)]
pub struct CompactObject<'a> {
    out: &'a mut String,
    first: bool,
    last: String,
}

impl<'a> CompactObject<'a> {
    /// Start an object at the end of `out`.
    pub fn new(out: &'a mut String) -> Self {
        out.push('{');
        CompactObject {
            out,
            first: true,
            last: String::new(),
        }
    }

    /// Add `key` with `value`.
    pub fn field(&mut self, key: &str, value: &Value) {
        self.key(key);
        compress_into(self.out, value);
    }

    /// Add `key` with a value that is already in the form of [`compress`].
    pub fn field_raw(&mut self, key: &str, json: &str) {
        self.key(key);
        self.out.push_str(json);
    }

    /// Add `key` and give the output, so that the caller writes the value.
    /// The caller must write exactly one value in the form of [`compress`].
    pub fn field_with(&mut self, key: &str) -> &mut String {
        self.key(key);
        self.out
    }

    /// End the object.
    pub fn finish(self) {
        self.out.push('}');
    }

    fn key(&mut self, key: &str) {
        if cfg!(debug_assertions) {
            assert!(
                self.first || self.last.as_str() < key,
                "key {key:?} comes after {:?}",
                self.last
            );
            self.last.clear();
            self.last.push_str(key);
        }
        if !self.first {
            self.out.push(',');
        }
        self.first = false;
        push_string(self.out, key);
        self.out.push(':');
    }
}

/// `Json.render`.
fn render(value: &Value) -> Doc {
    match value {
        Value::Null => Doc::Text("null".to_owned()),
        Value::Bool(b) => Doc::Text(b.to_string()),
        Value::Number(n) => Doc::Text(n.to_string()),
        Value::String(s) => Doc::Text(render_string(s)),
        Value::Array(items) => Doc::bracket(
            "[",
            Doc::join_comma_line(items.iter().map(render).collect()),
            "]",
        ),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_unstable_by(|a, b| b.cmp(a));
            let items = keys
                .into_iter()
                .map(|key| {
                    Doc::Group(Box::new(Doc::Concat(vec![
                        Doc::Text(render_string(key)),
                        Doc::Text(":".to_owned()),
                        Doc::Line,
                        render(&map[key.as_str()]),
                    ])))
                })
                .collect();
            Doc::bracket("{", Doc::join_comma_line(items), "}")
        }
    }
}

/// `Json.renderString`: a string in quotes, with Lean's escapes.
///
/// Lean escapes `"`, `\`, newline and carriage return with a backslash, and
/// each other character below U+0020 as `\u00xx` with lowercase hex digits.
/// It writes every other character as it is, `DEL` and non-ASCII included.
///
/// Tab, backspace and form feed are `\u0009`, `\u0008` and `\u000c`, not
/// `\t`, `\b` and `\f`.
pub fn render_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    push_string(&mut out, s);
    out
}

/// Append `s` to `out` as [`render_string`] writes it.
pub fn push_string(out: &mut String, s: &str) {
    out.push('"');
    if !s.bytes().any(|b| b < 0x20 || b == b'"' || b == b'\\') {
        out.push_str(s);
        out.push('"');
        return;
    }
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if u32::from(c) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keys_come_out_in_descending_order() {
        let value = json!({"a": 1, "c": 3, "b": 2});
        assert_eq!(pretty(&value), r#"{"c": 3, "b": 2, "a": 1}"#);
    }

    #[test]
    fn empty_containers() {
        assert_eq!(pretty(&json!({})), "{}");
        assert_eq!(pretty(&json!([])), "[]");
        assert_eq!(pretty(&json!({"a": []})), r#"{"a": []}"#);
    }

    #[test]
    fn a_long_value_breaks_after_the_key() {
        let long = "x".repeat(80);
        let value = json!({ "message": long, "level": "trace" });
        let want = format!("{{\"message\":\n \"{long}\",\n \"level\": \"trace\"}}");
        assert_eq!(pretty(&value), want);
    }

    #[test]
    fn escapes() {
        assert_eq!(render_string("a\"b\\c"), r#""a\"b\\c""#);
        assert_eq!(render_string("\n\r\t\u{1}"), r#""\n\r\u0009\u0001""#);
        assert_eq!(render_string("\u{1f}"), r#""\u001f""#);
        assert_eq!(render_string("é\u{7f}/"), "\"é\u{7f}/\"");
    }

    #[test]
    fn numbers_and_literals() {
        assert_eq!(
            pretty(&json!([
                null,
                true,
                false,
                0,
                -5,
                18_446_744_073_709_551_615_u64
            ])),
            "[null, true, false, 0, -5, 18446744073709551615]"
        );
    }

    #[test]
    fn compress_has_no_spaces_and_ascending_keys() {
        let value = json!({"b": [1, {"y": null, "x": true}], "a": "s", "é": {}, "Z": []});
        assert_eq!(
            compress(&value),
            r#"{"Z":[],"a":"s","b":[1,{"x":true,"y":null}],"é":{}}"#
        );
        assert_eq!(compress(&json!("a\tb")), r#""a\u0009b""#);
    }

    #[test]
    fn a_compact_object_streams_its_keys() {
        let mut out = String::from("x");
        let mut object = CompactObject::new(&mut out);
        object.field("a", &json!(3));
        object.field_raw("b", "[1,2]");
        object.field_with("c").push_str("null");
        object.finish();
        assert_eq!(out, r#"x{"a":3,"b":[1,2],"c":null}"#);
        let mut out = String::new();
        CompactObject::new(&mut out).finish();
        assert_eq!(out, "{}");
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "comes after")]
    fn a_compact_object_checks_the_key_order() {
        let mut out = String::new();
        let mut object = CompactObject::new(&mut out);
        object.field("b", &json!(1));
        object.field("a", &json!(2));
    }
}
