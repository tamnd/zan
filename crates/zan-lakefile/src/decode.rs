//! The decoder steps of `Lake/Toml/Decode.lean`.
//!
//! A step that can fail returns `Err(())` after it records its errors in
//! the [`Ctx`]. Lake collects the errors of all fields and fails the load
//! if there is one or more.
//!
//! Lake v4.19.0 changed how errors combine. Before, each step started with
//! no errors and `ensureDecode` failed only on errors of its own. From
//! v4.19.0 the errors are one list for the whole file, so `ensureDecode`
//! fails if the file has an error anywhere before. From v4.19.0 to
//! v4.36 an array stops at the first element that fails. From v4.37.0
//! all elements are decoded again, in order.

use std::fmt::Write as _;

use crate::lake::LakeVersion;
use crate::lean_name::LeanName;
use crate::toml::{Node, Table, Value};

/// An error at a byte offset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Error {
    pub(crate) pos: usize,
    pub(crate) msg: String,
}

/// The result of a step that can fail. The errors are in the [`Ctx`].
pub(crate) type R<T> = Result<T, ()>;

/// The state of a decode.
#[derive(Debug)]
pub(crate) struct Ctx {
    pub(crate) errs: Vec<Error>,
    pub(crate) lake: LakeVersion,
}

impl Ctx {
    pub(crate) fn new(lake: LakeVersion) -> Ctx {
        Ctx {
            errs: Vec::new(),
            lake,
        }
    }

    /// True if the rules of Lake v4.`minor` or later apply.
    pub(crate) fn at_least(&self, minor: u32) -> bool {
        self.lake.at_least(minor)
    }

    /// True for the generic decoders of Lake v4.19.0 and later.
    pub(crate) fn generic(&self) -> bool {
        self.at_least(19)
    }

    /// True if `mergeErrors` does not run the second step after the first
    /// fails, so arrays and maps stop at the first error (v4.19 to v4.36).
    pub(crate) fn stops(&self) -> bool {
        self.generic() && !self.at_least(37)
    }

    pub(crate) fn log(&mut self, pos: usize, msg: impl Into<String>) {
        self.errs.push(Error {
            pos,
            msg: msg.into(),
        });
    }

    pub(crate) fn fail<T>(&mut self, pos: usize, msg: impl Into<String>) -> R<T> {
        self.log(pos, msg);
        Err(())
    }

    /// `ensureDecode`: run a step that does not fail and fail if there are
    /// errors.
    pub(crate) fn ensure<T>(&mut self, f: impl FnOnce(&mut Ctx) -> T) -> R<T> {
        let start = self.errs.len();
        let value = f(self);
        let failed = if self.generic() {
            !self.errs.is_empty()
        } else {
            self.errs.len() > start
        };
        if failed { Err(()) } else { Ok(value) }
    }

    /// `decodeKeyval`: run a step and put `key {k}: ` before its errors.
    pub(crate) fn keyval<T>(&mut self, key: &str, f: impl FnOnce(&mut Ctx) -> R<T>) -> R<T> {
        let start = self.errs.len();
        let r = f(self);
        for e in &mut self.errs[start..] {
            e.msg = format!("key {}: {}", pp_key(key), e.msg);
        }
        r
    }

    /// `Table.decode`: the value of a key that must be there.
    pub(crate) fn decode<T>(
        &mut self,
        t: &Table,
        key: &str,
        pos: usize,
        f: impl FnOnce(&mut Ctx, &Node) -> R<T>,
    ) -> R<T> {
        match t.get(key) {
            Some(v) => self.keyval(key, |cx| f(cx, v)),
            None => self.fail(pos, format!("missing required key: {}", pp_key(key))),
        }
    }

    /// `Table.decode?`: the value of a key if it is there.
    pub(crate) fn decode_opt<T>(
        &mut self,
        t: &Table,
        key: &str,
        f: impl FnOnce(&mut Ctx, &Node) -> R<T>,
    ) -> R<Option<T>> {
        match t.get(key) {
            Some(v) => self.keyval(key, |cx| f(cx, v)).map(Some),
            None => Ok(None),
        }
    }

    /// `Table.tryDecode`: [`Ctx::decode`], with `None` if it fails.
    pub(crate) fn try_decode<T>(
        &mut self,
        t: &Table,
        key: &str,
        pos: usize,
        f: impl FnOnce(&mut Ctx, &Node) -> R<T>,
    ) -> Option<T> {
        self.decode(t, key, pos, f).ok()
    }

    /// `Table.tryDecode?`: the value of a key if it is there and does not
    /// fail. The errors do not get the key before them.
    pub(crate) fn try_opt<T>(
        &mut self,
        t: &Table,
        key: &str,
        f: impl FnOnce(&mut Ctx, &Node) -> R<T>,
    ) -> Option<T> {
        t.get(key).and_then(|v| f(self, v).ok())
    }

    /// `Table.tryDecodeD`: the value of a key, or `default` if it is not
    /// there or fails. The errors do not get the key before them.
    pub(crate) fn try_or<T>(
        &mut self,
        t: &Table,
        key: &str,
        default: T,
        f: impl FnOnce(&mut Ctx, &Node) -> R<T>,
    ) -> T {
        match t.get(key) {
            Some(v) => f(self, v).unwrap_or(default),
            None => default,
        }
    }

    /// `decodeArray`: decode each element. From Lake v4.19.0 to v4.36 the
    /// first element that fails stops the array. From v4.37.0 all
    /// elements are decoded in order, and the array fails if the file has
    /// an error. Before v4.19.0, all elements are decoded and the errors
    /// of a later element come first.
    pub(crate) fn array<T>(
        &mut self,
        vs: &[Node],
        mut f: impl FnMut(&mut Ctx, &Node) -> R<T>,
    ) -> R<Vec<T>> {
        let mut out = Vec::with_capacity(vs.len());
        if self.stops() {
            for v in vs {
                out.push(f(self, v)?);
            }
            return Ok(out);
        }
        if self.generic() {
            let mut failed = false;
            for v in vs {
                match f(self, v) {
                    Ok(x) => out.push(x),
                    Err(()) => failed = true,
                }
            }
            return if failed || !self.errs.is_empty() {
                Err(())
            } else {
                Ok(out)
            };
        }
        let start = self.errs.len();
        let mut groups = Vec::new();
        let mut failed = false;
        for v in vs {
            let before = self.errs.len();
            match f(self, v) {
                Ok(x) => out.push(x),
                Err(()) => failed = true,
            }
            groups.push(self.errs.split_off(before));
        }
        self.errs.truncate(start);
        for group in groups.into_iter().rev() {
            self.errs.extend(group);
        }
        if failed { Err(()) } else { Ok(out) }
    }

    /// `Value.decodeArray`: an array of values.
    pub(crate) fn array_of<T>(
        &mut self,
        v: &Node,
        f: impl FnMut(&mut Ctx, &Node) -> R<T>,
    ) -> R<Vec<T>> {
        let vs = self.value_array(v)?;
        self.array(vs, f)
    }

    /// `decodeArrayOrSingleton`.
    pub(crate) fn array_or_one<T>(
        &mut self,
        v: &Node,
        mut f: impl FnMut(&mut Ctx, &Node) -> R<T>,
    ) -> R<Vec<T>> {
        match &v.value {
            Value::Array(vs) => self.array(vs, f),
            _ => f(self, v).map(|x| vec![x]),
        }
    }

    pub(crate) fn value_array<'a>(&mut self, v: &'a Node) -> R<&'a [Node]> {
        match &v.value {
            Value::Array(vs) => Ok(vs),
            _ => self.fail(v.pos, "expected array"),
        }
    }

    pub(crate) fn table<'a>(&mut self, v: &'a Node) -> R<&'a Table> {
        match &v.value {
            Value::Table(t) => Ok(t),
            _ => self.fail(v.pos, "expected table"),
        }
    }

    pub(crate) fn string(&mut self, v: &Node) -> R<String> {
        match &v.value {
            Value::String(s) => Ok(s.clone()),
            _ => self.fail(v.pos, "expected string"),
        }
    }

    pub(crate) fn bool(&mut self, v: &Node) -> R<bool> {
        match &v.value {
            Value::Boolean(b) => Ok(*b),
            _ => self.fail(v.pos, "expected boolean"),
        }
    }

    /// `Value.decodeName`: `String.toName`, which must not be anonymous.
    pub(crate) fn name(&mut self, v: &Node) -> R<LeanName> {
        let text = self.string(v)?;
        let name = LeanName::parse(&text);
        if name.is_anonymous() {
            self.fail(v.pos, "expected name")
        } else {
            Ok(name)
        }
    }

    /// A string read with `stringToLegalOrSimpleName`.
    pub(crate) fn legal_name(&mut self, v: &Node) -> R<LeanName> {
        Ok(LeanName::legal_or_simple(&self.string(v)?))
    }

    pub(crate) fn strings(&mut self, v: &Node) -> R<Vec<String>> {
        self.array_of(v, Ctx::string)
    }

    pub(crate) fn names(&mut self, v: &Node) -> R<Vec<LeanName>> {
        self.array_of(v, Ctx::name)
    }

    /// `Table.decodeNameMap` for string values, sorted by key.
    pub(crate) fn string_map(&mut self, v: &Node) -> R<Vec<(String, String)>> {
        let t = self.table(v)?;
        let mut out = Vec::new();
        if self.stops() {
            for (k, v) in &t.items {
                out.push((k.clone(), self.string(v)?));
            }
        } else if self.generic() {
            let mut failed = false;
            for (k, v) in &t.items {
                match self.string(v) {
                    Ok(s) => out.push((k.clone(), s)),
                    Err(()) => failed = true,
                }
            }
            if failed {
                return Err(());
            }
        } else {
            let vs: Vec<Node> = t.items.iter().map(|(_, v)| v.clone()).collect();
            let values = self.array(&vs, Ctx::string)?;
            out = t.items.iter().map(|(k, _)| k.clone()).zip(values).collect();
        }
        out.sort();
        out.dedup_by(|a, b| a.0 == b.0);
        Ok(out)
    }
}

/// `ppKey` of Lake for a key with one part.
pub(crate) fn pp_key(key: &str) -> String {
    if key
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        key.to_owned()
    } else {
        pp_string(key)
    }
}

/// `ppString` of Lake: a TOML basic string.
pub(crate) fn pp_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '\u{8}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(value: Value) -> Node {
        Node { pos: 7, value }
    }

    #[test]
    fn keyval_puts_the_key_before_the_message() {
        let mut cx = Ctx::new(LakeVersion::NEWEST);
        let t = Table {
            items: vec![("name".to_owned(), node(Value::Integer(1)))],
            key_pos: vec![0],
        };
        assert!(cx.decode(&t, "name", 0, Ctx::string).is_err());
        assert!(cx.decode(&t, "dir", 3, Ctx::string).is_err());
        let msgs: Vec<_> = cx.errs.iter().map(|e| (e.pos, e.msg.as_str())).collect();
        assert_eq!(
            msgs,
            [
                (7, "key name: expected string"),
                (3, "missing required key: dir")
            ]
        );
    }

    #[test]
    fn arrays_stop_at_the_first_error_from_lake_4_19_to_4_36() {
        let vs = vec![
            node(Value::Integer(1)),
            node(Value::Boolean(true)),
            node(Value::String("a".to_owned())),
        ];
        let mut new = Ctx::new(LakeVersion::new(19));
        assert!(new.array(&vs, Ctx::string).is_err());
        assert_eq!(new.errs.len(), 1);
        let mut old = Ctx::new(LakeVersion::new(18));
        assert!(old.array(&vs, Ctx::string).is_err());
        assert_eq!(old.errs.len(), 2);
        let mut newest = Ctx::new(LakeVersion::new(37));
        assert!(newest.array(&vs, Ctx::string).is_err());
        assert_eq!(newest.errs.len(), 2);
    }

    #[test]
    fn keys_print_as_lake_prints_them() {
        assert_eq!(pp_key("lean_lib"), "lean_lib");
        assert_eq!(pp_key("a.b"), "\"a.b\"");
    }
}
