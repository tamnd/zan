//! A JSON reader that accepts and rejects the same files as Lean.
//!
//! This file is a translation of `src/Lean/Data/Json/Parser.lean`, of
//! `JsonNumber.toString` in `src/Lean/Data/Json/Basic.lean` and of the string
//! escapes in `src/Lean/Data/Json/Printer.lean` from Lean 4 (Copyright (c)
//! 2019 Gabriel Ebner, 2022 Microsoft Corporation, Apache-2.0). Lake reads
//! `lake-manifest.json` with this parser, so zan must give the same values
//! and the same errors. Some differences from RFC 8259 that Lean has and zan
//! keeps:
//!
//! - A key that occurs two times in an object is an error.
//! - A lone surrogate in a `\u` escape becomes U+FFFD.
//! - A byte order mark is an error.
//! - A number keeps all its digits, so `1.0` and `1` are different values.
//!
//! Other parts of zan read and write Lake files with the same rules, so
//! this module is public. For example, the Lake cache code reads cache
//! maps with [`parse`] and writes output files with [`Value::pretty`].
//!
//! ```
//! use zan_manifest::json::{self, Value};
//!
//! let value = json::parse(r#"{"a": [1, 2.50]}"#).unwrap();
//! let Value::Object(map) = &value else { panic!() };
//! assert!(matches!(&map["a"], Value::Array(items) if items.len() == 2));
//! assert_eq!(value.render(), r#"{"a": [1, 2.5]}"#);
//! assert!(json::parse("[1,]").is_err());
//! ```

use std::collections::BTreeMap;
use std::fmt::Write as _;

/// The deepest nesting of arrays and objects that zan reads. Lean has no
/// limit other than its stack; this limit keeps zan from a stack overflow.
const MAX_DEPTH: usize = 512;

/// The largest positive exponent, as in Lean.
const MAX_EXPONENT: u64 = 100_000;

/// A JSON value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    /// `null`.
    Null,
    /// `true` or `false`.
    Bool(bool),
    /// A number with all its digits.
    Number(Number),
    /// A string.
    String(String),
    /// An array.
    Array(Vec<Value>),
    /// An object. The keys are in ascending order, as in Lean's `TreeMap`.
    Object(BTreeMap<String, Value>),
}

/// A JSON number as Lean keeps it: `mantissa * 10^-exponent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Number {
    /// The mantissa is below zero. Zero is never negative.
    negative: bool,
    /// The decimal digits of the absolute value of the mantissa, with no
    /// leading zeros. Zero is `"0"`.
    digits: String,
    /// The number of decimal places. It saturates at `u64::MAX`.
    exponent: u64,
}

impl Number {
    fn new(negative: bool, digits: &str, exponent: u64) -> Self {
        let digits = digits.trim_start_matches('0');
        if digits.is_empty() {
            Number {
                negative: false,
                digits: "0".to_owned(),
                exponent,
            }
        } else {
            Number {
                negative,
                digits: digits.to_owned(),
                exponent,
            }
        }
    }

    /// The value as a natural number, if it is one, as the pattern
    /// `(n : Nat)` of Lean matches it. The value saturates at `u64::MAX`.
    pub(crate) fn as_nat(&self) -> Option<u64> {
        (!self.negative && self.exponent == 0).then(|| saturating_nat(&self.digits))
    }

    /// Whether the value is a natural number: not below zero and with no
    /// decimal places. `2^64` is a natural number, but `1.0` is not.
    pub fn is_nat(&self) -> bool {
        !self.negative && self.exponent == 0
    }

    /// The value as a `u64`, if it is a natural number that fits. This is
    /// the test that Lake uses to read a hash from a number: `1.0`, `-1`
    /// and `2^64` give `None`.
    pub fn as_u64(&self) -> Option<u64> {
        if self.negative || self.exponent != 0 {
            return None;
        }
        self.digits.parse().ok()
    }

    /// `shiftl`: multiply by `10^n`.
    fn shift_left(&mut self, n: u64) {
        let zeros = n.saturating_sub(self.exponent);
        if self.digits != "0" {
            // `zeros` is at most `MAX_EXPONENT`.
            self.digits.extend(std::iter::repeat_n(
                '0',
                usize::try_from(zeros).unwrap_or(0),
            ));
        }
        self.exponent = self.exponent.saturating_sub(n);
    }

    /// `JsonNumber.toString`.
    pub(crate) fn render(&self, out: &mut String) {
        if self.negative {
            out.push('-');
        }
        // Lean before v4.37.0 writes `0.e-20` for `0e-30`, which is not JSON.
        if self.exponent == 0 || self.digits == "0" {
            out.push_str(&self.digits);
            return;
        }
        let digits = self.digits.len() as u128;
        let e = u128::from(self.exponent);
        // `exp` is `9 + countDigits m - e` when that is below zero, else 0.
        let (exp, k) = if 9 + digits < e {
            (e - 9 - digits, 9 + digits)
        } else {
            (0, e)
        };
        // `k` is at most `9 + digits`, so it fits in a `usize`.
        let k = usize::try_from(k).unwrap_or(usize::MAX);
        let m = self.digits.as_bytes();
        let (left, rest) = if m.len() > k {
            m.split_at(m.len() - k)
        } else {
            (&b"0"[..], m)
        };
        let left = std::str::from_utf8(left).unwrap_or("0");
        let rest = std::str::from_utf8(rest).unwrap_or("");
        let rest_is_zero = rest.bytes().all(|b| b == b'0');
        if rest_is_zero && exp == 0 {
            out.push_str(left);
            return;
        }
        // `(10^k + m % 10^k).repr.drop 1`: the remainder padded to `k`
        // digits, then without the zeros at the end.
        let mut right = "0".repeat(k - rest.len());
        right.push_str(rest);
        let right = right.trim_end_matches('0');
        let _ = write!(out, "{left}.{right}");
        if exp != 0 {
            let _ = write!(out, "e-{exp}");
        }
    }
}

impl From<u64> for Number {
    fn from(n: u64) -> Self {
        Number::new(false, &n.to_string(), 0)
    }
}

impl std::fmt::Display for Number {
    /// The number as Lean prints it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut out = String::new();
        self.render(&mut out);
        f.write_str(&out)
    }
}

/// A decimal number of any size, as a `u64` that saturates.
pub(crate) fn saturating_nat(digits: &str) -> u64 {
    digits.bytes().fold(0u64, |n, b| {
        n.saturating_mul(10).saturating_add(u64::from(b - b'0'))
    })
}

impl Value {
    /// The value as `Json.pretty` prints it when it fits on one line, which
    /// is how Lean puts a value in an error message.
    pub fn render(&self) -> String {
        let mut out = String::new();
        self.render_into(&mut out);
        out
    }

    fn render_into(&self, out: &mut String) {
        match self {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Number(n) => n.render(out),
            Value::String(s) => render_string(s, out),
            Value::Array(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    item.render_into(out);
                }
                out.push(']');
            }
            Value::Object(map) => {
                // `Json.render` gives the keys in descending order.
                out.push('{');
                for (index, (key, value)) in map.iter().rev().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    render_string(key, out);
                    out.push_str(": ");
                    value.render_into(out);
                }
                out.push('}');
            }
        }
    }
}

/// `Json.renderString`.
pub(crate) fn render_string(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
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

/// An error from the JSON reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxError {
    /// The byte offset, as Lean gives it.
    pub offset: usize,
    /// The message of Lean.
    pub message: String,
}

impl std::fmt::Display for SyntaxError {
    /// The text that Lean gives, for example `offset 4: unexpected end of input`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "offset {}: {}", self.offset, self.message)
    }
}

impl std::error::Error for SyntaxError {}

type Result<T> = std::result::Result<T, SyntaxError>;

/// `Json.parse`: read one JSON value. Space is allowed before and after it.
///
/// # Errors
///
/// The text is not JSON as Lean reads it. The error has the offset and the
/// message that Lean gives.
pub fn parse(input: &str) -> Result<Value> {
    let mut p = Parser {
        input,
        pos: 0,
        depth: 0,
    };
    p.ws();
    let value = p.any_core()?;
    if p.pos < input.len() {
        return Err(p.error("expected end of input"));
    }
    Ok(value)
}

struct Parser<'a> {
    input: &'a str,
    pos: usize,
    depth: usize,
}

impl Parser<'_> {
    fn error(&self, message: impl Into<String>) -> SyntaxError {
        SyntaxError {
            offset: self.pos,
            message: message.into(),
        }
    }

    fn eof(&self) -> SyntaxError {
        self.error("unexpected end of input")
    }

    fn at_end(&self) -> bool {
        self.pos >= self.input.len()
    }

    /// `peek!`.
    fn peek(&self) -> Result<char> {
        self.input[self.pos..]
            .chars()
            .next()
            .ok_or_else(|| self.eof())
    }

    /// `any`.
    fn next(&mut self) -> Result<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Ok(c)
    }

    /// `ws`: Lean skips only these four characters.
    fn ws(&mut self) {
        let rest = &self.input.as_bytes()[self.pos..];
        self.pos += rest
            .iter()
            .take_while(|b| matches!(b, b'\t' | b'\n' | b'\r' | b' '))
            .count();
    }

    /// `lookahead`.
    fn lookahead(&self, p: impl Fn(char) -> bool, desc: &str) -> Result<()> {
        if p(self.peek()?) {
            Ok(())
        } else {
            Err(self.error(format!("expected {desc}")))
        }
    }

    /// `skipString`.
    fn literal(&mut self, word: &str) -> Result<()> {
        if self.input[self.pos..].starts_with(word) {
            self.pos += word.len();
            Ok(())
        } else {
            Err(self.error(format!("expected: {word}")))
        }
    }

    fn hex_char(&mut self) -> Result<u32> {
        let c = self.next()?;
        c.to_digit(16)
            .ok_or_else(|| self.error("invalid hex character"))
    }

    /// `finishSurrogatePair`. On failure the caller goes back.
    fn finish_surrogate_pair(&mut self, high: u32) -> Option<char> {
        if self.next().ok()? != '\\' || self.next().ok()? != 'u' {
            return None;
        }
        if !matches!(self.next().ok()?, 'd' | 'D') {
            return None;
        }
        let u2 = self.hex_char().ok()?;
        let u3 = self.hex_char().ok()?;
        let u4 = self.hex_char().ok()?;
        let low = (u2 << 8) | (u3 << 4) | u4;
        if low < 0xC00 {
            return None;
        }
        char::from_u32((((high & 0x3FF) << 10) | (low & 0x3FF)) + 0x10000)
    }

    /// `escapedChar`.
    fn escaped_char(&mut self) -> Result<char> {
        Ok(match self.next()? {
            '\\' => '\\',
            '"' => '"',
            '/' => '/',
            'b' => '\u{8}',
            'f' => '\u{c}',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'u' => {
                let mut val = 0;
                for _ in 0..4 {
                    val = (val << 4) | self.hex_char()?;
                }
                if (0xD800..0xDC00).contains(&val) {
                    let start = self.pos;
                    self.finish_surrogate_pair(val).unwrap_or_else(|| {
                        self.pos = start;
                        '\u{FFFD}'
                    })
                } else {
                    char::from_u32(val).unwrap_or('\u{FFFD}')
                }
            }
            _ => return Err(self.error("illegal \\u escape")),
        })
    }

    /// `str`, after the opening quote.
    fn string(&mut self) -> Result<String> {
        let mut out = String::new();
        loop {
            let c = self.peek()?;
            if c == '"' {
                self.pos += 1;
                return Ok(out);
            }
            self.pos += c.len_utf8();
            if c == '\\' {
                out.push(self.escaped_char()?);
            } else if u32::from(c) >= 0x20 {
                out.push(c);
            } else {
                return Err(self.error("unexpected character in string"));
            }
        }
    }

    /// The ASCII digits from the current position.
    fn digits(&mut self) -> &str {
        let start = self.pos;
        let rest = &self.input.as_bytes()[start..];
        self.pos += rest.iter().take_while(|b| b.is_ascii_digit()).count();
        &self.input[start..self.pos]
    }

    /// `num`.
    fn number(&mut self) -> Result<Number> {
        let negative = self.peek()? == '-';
        if negative {
            self.pos += 1;
        }
        let mut digits = if self.peek()? == '0' {
            self.pos += 1;
            "0".to_owned()
        } else {
            self.lookahead(|c| c.is_ascii_digit() && c != '0', "1-9")?;
            self.digits().to_owned()
        };
        let mut exponent = 0;
        if !self.at_end() && self.peek()? == '.' {
            self.pos += 1;
            self.lookahead(|c| c.is_ascii_digit(), "digit")?;
            let decimals = self.digits();
            digits.push_str(decimals);
            exponent = decimals.len() as u64;
        }
        let mut number = Number::new(negative, &digits, exponent);
        if !self.at_end() && matches!(self.peek()?, 'e' | 'E') {
            self.pos += 1;
            let c = self.peek()?;
            if c == '-' {
                self.pos += 1;
                self.lookahead(|c| c.is_ascii_digit(), "0-9")?;
                let n = saturating_nat(self.digits());
                number.exponent = number.exponent.saturating_add(n);
            } else {
                if c == '+' {
                    self.pos += 1;
                }
                self.lookahead(|c| c.is_ascii_digit(), "0-9")?;
                let n = saturating_nat(self.digits());
                if n > MAX_EXPONENT {
                    return Err(self.error("exponent too large"));
                }
                number.shift_left(n);
            }
        }
        Ok(number)
    }

    fn enter(&mut self) -> Result<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(self.error(format!(
                "arrays and objects are nested more than {MAX_DEPTH} deep"
            )));
        }
        Ok(())
    }

    /// `arrayCore`.
    fn array(&mut self) -> Result<Vec<Value>> {
        let mut items = Vec::new();
        loop {
            items.push(self.any_core()?);
            match self.next()? {
                ']' => {
                    self.ws();
                    return Ok(items);
                }
                ',' => self.ws(),
                _ => return Err(self.error("unexpected character in array")),
            }
        }
    }

    /// `objectCore`.
    fn object(&mut self) -> Result<BTreeMap<String, Value>> {
        let mut map = BTreeMap::new();
        loop {
            self.lookahead(|c| c == '"', "\"")?;
            self.pos += 1;
            let key = self.string()?;
            self.ws();
            if map.contains_key(&key) {
                let mut quoted = String::new();
                render_string(&key, &mut quoted);
                return Err(self.error(format!("duplicate object key {quoted}")));
            }
            self.lookahead(|c| c == ':', ":")?;
            self.pos += 1;
            self.ws();
            let value = self.any_core()?;
            map.insert(key, value);
            match self.next()? {
                '}' => {
                    self.ws();
                    return Ok(map);
                }
                ',' => self.ws(),
                _ => return Err(self.error("unexpected character in object")),
            }
        }
    }

    /// `anyCore`.
    fn any_core(&mut self) -> Result<Value> {
        let c = self.peek()?;
        let value = match c {
            '[' | '{' => {
                self.enter()?;
                self.pos += 1;
                self.ws();
                let close = if c == '[' { ']' } else { '}' };
                let value = if self.peek()? == close {
                    self.pos += 1;
                    self.ws();
                    if c == '[' {
                        Value::Array(Vec::new())
                    } else {
                        Value::Object(BTreeMap::new())
                    }
                } else if c == '[' {
                    Value::Array(self.array()?)
                } else {
                    Value::Object(self.object()?)
                };
                self.depth -= 1;
                return Ok(value);
            }
            '"' => {
                self.pos += 1;
                Value::String(self.string()?)
            }
            'f' => {
                self.literal("false")?;
                Value::Bool(false)
            }
            't' => {
                self.literal("true")?;
                Value::Bool(true)
            }
            'n' => {
                self.literal("null")?;
                Value::Null
            }
            '-' | '0'..='9' => Value::Number(self.number()?),
            _ => return Err(self.error("unexpected input")),
        };
        self.ws();
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn num(text: &str) -> String {
        match parse(text).unwrap() {
            Value::Number(n) => {
                let mut out = String::new();
                n.render(&mut out);
                out
            }
            other => panic!("not a number: {other:?}"),
        }
    }

    fn err(text: &str) -> String {
        let e = parse(text).unwrap_err();
        format!("offset {}: {}", e.offset, e.message)
    }

    #[test]
    fn numbers_like_lean() {
        assert_eq!(num("7"), "7");
        assert_eq!(num("-0"), "0");
        assert_eq!(num("7.0"), "7");
        assert_eq!(num("7.50"), "7.5");
        assert_eq!(num("-7.25"), "-7.25");
        assert_eq!(num("5e2"), "500");
        assert_eq!(num("5.5e1"), "55");
        assert_eq!(num("5e-1"), "0.5");
        assert_eq!(num("1e-20"), "0.0000000001e-10");
        assert_eq!(
            num("123456789012345678901234567890"),
            "123456789012345678901234567890"
        );
        assert_eq!(parse("5e0").unwrap(), parse("5").unwrap());
        assert_ne!(parse("5.0").unwrap(), parse("5").unwrap());
    }

    #[test]
    fn errors_like_lean() {
        assert_eq!(err(""), "offset 0: unexpected end of input");
        assert_eq!(err("\u{feff}{}"), "offset 0: unexpected input");
        assert_eq!(err("[1,]"), "offset 3: unexpected input");
        assert_eq!(err("{\"a\":1,}"), "offset 7: expected \"");
        assert_eq!(
            err("{\"a\":1,\"a\":2}"),
            "offset 10: duplicate object key \"a\""
        );
        assert_eq!(err("\"\\x\""), "offset 3: illegal \\u escape");
        assert_eq!(err("\"a\tb\""), "offset 3: unexpected character in string");
        // A cut `true`. The literal is split for the spell checker.
        assert_eq!(err(concat!("tr", "u")), "offset 0: expected: true");
        assert_eq!(err("{} x"), "offset 3: expected end of input");
        assert_eq!(err("01"), "offset 1: expected end of input");
        assert_eq!(err("-"), "offset 1: unexpected end of input");
        assert_eq!(err("-a"), "offset 1: expected 1-9");
        assert_eq!(err("1."), "offset 2: unexpected end of input");
        assert_eq!(err("1.e"), "offset 2: expected digit");
        assert_eq!(err("1e+x"), "offset 3: expected 0-9");
        assert_eq!(err("1e100001"), "offset 8: exponent too large");
        assert_eq!(err("[1 2]"), "offset 4: unexpected character in array");
        assert_eq!(err("{\"a\" 1}"), "offset 5: expected :");
    }

    #[test]
    fn surrogates_like_lean() {
        let s = |text: &str| match parse(text).unwrap() {
            Value::String(s) => s,
            other => panic!("not a string: {other:?}"),
        };
        assert_eq!(s(r#""\ud83d\ude00""#), "😀");
        assert_eq!(s(r#""\ud83dx""#), "\u{FFFD}x");
        assert_eq!(s(r#""\ude00""#), "\u{FFFD}");
        assert_eq!(s(r#""\ud83d\u0041""#), "\u{FFFD}A");
        assert_eq!(s(r#""\u00C9\/""#), "É/");
    }

    #[test]
    fn render_like_lean() {
        let v = parse(r#"{"a": [1, true, null], "b": {"c": "d\n"}, "e": 2.50}"#).unwrap();
        assert_eq!(
            v.render(),
            r#"{"e": 2.5, "b": {"c": "d\n"}, "a": [1, true, null]}"#
        );
        assert_eq!(
            parse("\"\\u0001\u{7f}\"").unwrap().render(),
            "\"\\u0001\u{7f}\""
        );
    }

    #[test]
    fn numbers_that_are_written_can_be_read() {
        for (text, wanted) in [
            ("4.0", "4"),
            ("0.0", "0"),
            ("-0.0", "0"),
            ("0e-30", "0"),
            ("0.000e-99999", "0"),
            ("1e-30", "0.0000000001e-20"),
            ("-1.50e-2", "-0.015"),
            ("1.5e3", "1500"),
        ] {
            let written = parse(text).unwrap().render();
            assert_eq!(written, wanted, "{text}");
            assert_eq!(parse(&written).unwrap().render(), wanted, "{text}");
        }
    }

    #[test]
    fn deep_nesting() {
        let ok = format!("{}{}", "[".repeat(MAX_DEPTH), "]".repeat(MAX_DEPTH));
        assert!(parse(&ok).is_ok());
        let deep = format!("{}{}", "[".repeat(MAX_DEPTH + 1), "]".repeat(MAX_DEPTH + 1));
        assert!(parse(&deep).is_err());
    }
}
