//! A small token scanner for `lakefile.lean`. It knows only what the
//! editor needs to find the `require` commands safely: comments, strings,
//! interpolated strings, raw strings, char literals and identifiers. The
//! rules come from `Lean/Parser/Basic.lean` of Lean v4.37.0 (Apache-2.0).

use std::ops::Range;

use crate::name::{is_id_first, is_id_rest};

/// The kind of a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Kind {
    /// An identifier such as `batteries`, `«doc-gen4»` or `Lake.DSL`.
    Ident,
    /// A string literal `"…"`. The value is `None` if the literal has an
    /// escape that the scanner does not decode.
    Str(Option<String>),
    /// A raw string `r"…"` or `r#"…"#`.
    Raw,
    /// An interpolated string such as `s!"…"`.
    Interp,
    /// A char literal such as `'a'`.
    Char,
    /// A number.
    Num,
    /// One other character.
    Sym,
}

/// One token of the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Token {
    pub(super) kind: Kind,
    /// The bytes of the token in the file.
    pub(super) span: Range<usize>,
    /// The line of the first byte, from 1.
    pub(super) line: usize,
    /// True if the token is the first text of its line, in column 0.
    pub(super) col0: bool,
}

/// Text that the scanner cannot read: a comment or a string with no end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LexError {
    /// The line where the comment or the string starts.
    pub(super) line: usize,
    /// What has no end.
    pub(super) what: &'static str,
}

struct Lexer<'a> {
    text: &'a str,
    pos: usize,
    /// The first byte of each line.
    lines: Vec<usize>,
    tokens: Vec<Token>,
}

/// An escape after a `\` in a string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Escape {
    /// An escape that gives this char.
    Char(char),
    /// A string gap: a line break and the white space after it, which
    /// add no text.
    Gap,
    /// An escape that the scanner does not decode.
    Unknown,
}

/// The tokens of `text`. Comments and white space give no tokens.
pub(super) fn lex(text: &str) -> Result<Vec<Token>, LexError> {
    let bom = if text.starts_with('\u{feff}') { 3 } else { 0 };
    let lines = std::iter::once(bom)
        .chain(text.match_indices('\n').map(|(i, _)| i + 1))
        .collect();
    let mut lx = Lexer {
        text,
        pos: bom,
        lines,
        tokens: Vec::new(),
    };
    while let Some(c) = lx.peek() {
        let start = lx.pos;
        if c.is_whitespace() {
            lx.bump();
        } else if lx.rest().starts_with("--") {
            lx.pos = lx.text[start..]
                .find('\n')
                .map_or(lx.text.len(), |i| start + i);
        } else if lx.rest().starts_with("/-") {
            lx.block_comment()?;
        } else if c == '"' {
            let value = lx.string()?;
            lx.push(Kind::Str(value), start);
        } else if c == '\'' && lx.char_literal() {
            lx.push(Kind::Char, start);
        } else if is_id_first(c) || c == '«' {
            lx.ident()?;
            let word = &text[start..lx.pos];
            if word == "r" && matches!(lx.peek(), Some('"' | '#')) && lx.raw_string()? {
                lx.push(Kind::Raw, start);
            } else if word.ends_with('!') && lx.peek() == Some('"') {
                lx.interpolated()?;
                lx.push(Kind::Interp, start);
            } else {
                lx.push(Kind::Ident, start);
            }
        } else if c.is_ascii_digit() {
            while lx
                .peek()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                lx.bump();
            }
            lx.push(Kind::Num, start);
        } else {
            lx.bump();
            lx.push(Kind::Sym, start);
        }
    }
    Ok(lx.tokens)
}

impl Lexer<'_> {
    fn rest(&self) -> &str {
        &self.text[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    /// The line of byte `pos`, from 1.
    fn line_at(&self, pos: usize) -> usize {
        self.lines.partition_point(|&s| s <= pos)
    }

    fn push(&mut self, kind: Kind, start: usize) {
        let line = self.line_at(start);
        self.tokens.push(Token {
            kind,
            span: start..self.pos,
            line,
            col0: start == self.lines[line - 1],
        });
    }

    fn error(&self, start: usize, what: &'static str) -> LexError {
        LexError {
            line: self.line_at(start),
            what,
        }
    }

    /// A nested block comment `/- … -/`, doc comments too.
    fn block_comment(&mut self) -> Result<(), LexError> {
        let start = self.pos;
        self.pos += 2;
        let mut depth = 1;
        while depth > 0 {
            if self.rest().starts_with("-/") {
                self.pos += 2;
                depth -= 1;
            } else if self.rest().starts_with("/-") {
                self.pos += 2;
                depth += 1;
            } else if self.bump().is_none() {
                return Err(self.error(start, "a comment"));
            }
        }
        Ok(())
    }

    /// A string literal from its `"`. Gives the value if each escape is
    /// one that the scanner knows.
    fn string(&mut self) -> Result<Option<String>, LexError> {
        let start = self.pos;
        self.bump();
        let mut value = Some(String::new());
        loop {
            match self.bump() {
                None => return Err(self.error(start, "a string")),
                Some('"') => return Ok(value),
                Some('\\') => match self.escape() {
                    Escape::Char(c) => {
                        if let Some(v) = value.as_mut() {
                            v.push(c);
                        }
                    }
                    Escape::Gap => {}
                    Escape::Unknown => value = None,
                },
                Some(c) => {
                    if let Some(v) = value.as_mut() {
                        v.push(c);
                    }
                }
            }
        }
    }

    /// The escape after a `\`.
    fn escape(&mut self) -> Escape {
        let Some(c) = self.bump() else {
            return Escape::Unknown;
        };
        let hex = |lx: &mut Self, n: usize| -> Option<char> {
            let digits = lx.rest().get(..n)?;
            let u = u32::from_str_radix(digits, 16).ok()?;
            lx.pos += n;
            char::from_u32(u)
        };
        match c {
            '\\' | '"' | '\'' => Escape::Char(c),
            'n' => Escape::Char('\n'),
            't' => Escape::Char('\t'),
            'r' => Escape::Char('\r'),
            'x' => hex(self, 2).map_or(Escape::Unknown, Escape::Char),
            'u' => hex(self, 4).map_or(Escape::Unknown, Escape::Char),
            '\n' | '\r' => {
                while self.peek().is_some_and(char::is_whitespace) {
                    self.bump();
                }
                Escape::Gap
            }
            _ => Escape::Unknown,
        }
    }

    /// A char literal from its `'`, if one starts here. A `'` that does
    /// not start one gives a symbol token.
    fn char_literal(&mut self) -> bool {
        let start = self.pos;
        self.bump();
        let ok = match self.bump() {
            Some('\\') => matches!(self.escape(), Escape::Char(_)),
            Some(c) => c != '\'',
            None => false,
        };
        if ok && self.peek() == Some('\'') {
            self.bump();
            true
        } else {
            self.pos = start;
            false
        }
    }

    /// An identifier with its dotted parts. A part may be `«…»`.
    fn ident(&mut self) -> Result<(), LexError> {
        loop {
            if self.peek() == Some('«') {
                let start = self.pos;
                match self.rest().find('»') {
                    Some(i) => self.pos += i + '»'.len_utf8(),
                    None => return Err(self.error(start, "a `«` name")),
                }
            } else {
                self.bump();
                while self.peek().is_some_and(is_id_rest) {
                    self.bump();
                }
            }
            let mut next = self.rest().chars();
            let dot = next.next() == Some('.');
            if !(dot && next.next().is_some_and(|c| is_id_first(c) || c == '«')) {
                return Ok(());
            }
            self.bump();
        }
    }

    /// A raw string after its `r`: `"…"` or `#"…"#` with any count of
    /// `#`. Gives false, and reads nothing, if `#` does not start one.
    fn raw_string(&mut self) -> Result<bool, LexError> {
        let start = self.pos;
        let hashes = self.rest().len() - self.rest().trim_start_matches('#').len();
        if !self.rest()[hashes..].starts_with('"') {
            return Ok(false);
        }
        self.pos += hashes + 1;
        let end = format!("\"{}", "#".repeat(hashes));
        match self.rest().find(&end) {
            Some(i) => {
                self.pos += i + end.len();
                Ok(true)
            }
            None => Err(self.error(start, "a raw string")),
        }
    }

    /// An interpolated string from its `"`. The terms in `{ }` can have
    /// strings and other braces.
    fn interpolated(&mut self) -> Result<(), LexError> {
        let start = self.pos;
        self.bump();
        let mut depth = 0usize;
        loop {
            match self.bump() {
                None => return Err(self.error(start, "an interpolated string")),
                Some('\\') if depth == 0 => {
                    self.bump();
                }
                Some('"') if depth == 0 => return Ok(()),
                Some('"') => {
                    self.pos -= 1;
                    self.string()?;
                }
                Some('{') => depth += 1,
                Some('}') if depth > 0 => depth -= 1,
                Some(_) => {}
            }
        }
    }
}
