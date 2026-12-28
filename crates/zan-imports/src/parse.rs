//! The import header parser.
//!
//! This file is a translation of `src/Lean/Elab/ParseImportsFast.lean` and
//! of `FileMap.toPosition` in `src/Lean/Data/Position.lean` from Lean 4
//! (Copyright (c) 2022 Microsoft Corporation, Apache-2.0). Lake finds the
//! imports of a module with this parser, so zan must give the same imports
//! and the same errors. The structure of the code follows the Lean code, so
//! that a change in Lean is easy to find here.

use std::fmt;

use crate::chars::{
    ID_BEGIN_ESCAPE, ID_END_ESCAPE, is_alphanum, is_id_first, is_id_rest, is_whitespace,
};
use crate::name::{Name, Part};

/// One `import` command.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Import {
    /// The imported module.
    pub module: Name,
    /// `import all`: the module also gives its private data.
    pub import_all: bool,
    /// The import is visible to modules that import this module.
    pub is_exported: bool,
    /// `meta import`: the import also gives the code of the module.
    pub is_meta: bool,
}

impl Import {
    /// An import with the defaults of Lean: exported, not `all` and not
    /// `meta`.
    pub fn new(module: Name) -> Self {
        Import {
            module,
            import_all: false,
            is_exported: true,
            is_meta: false,
        }
    }
}

/// The header of a Lean module: its imports, and whether it starts with
/// `module`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Header {
    /// The imports in the order of the file. A file without `prelude` starts
    /// with two implicit imports of `Init`.
    pub imports: Vec<Import>,
    /// The file starts with `module`.
    pub is_module: bool,
}

/// An error in an import header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    /// The byte offset of the error. It can be after the end of the input.
    pub offset: usize,
    /// The line of the error, from 1.
    pub line: usize,
    /// The column of the error in characters, from 0.
    pub column: usize,
    /// The message of Lean.
    pub message: String,
}

impl fmt::Display for ParseError {
    /// The error as `file:line:column: message` without the file name.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.line, self.column, self.message)
    }
}

impl std::error::Error for ParseError {}

/// Parse the import header of a Lean source file, as `Lean.parseImports'`
/// does.
///
/// ```
/// let header = zan_imports::parse("import Mathlib.Init\n\ndef x := 1").unwrap();
/// let modules: Vec<String> = header.imports.iter().map(|i| i.module.to_string()).collect();
/// assert_eq!(modules, ["Init", "Init", "Mathlib.Init"]);
/// assert!(!header.is_module);
/// ```
pub fn parse(input: &str) -> Result<Header, ParseError> {
    parse_with_end(input).map(|(header, _)| header)
}

/// Parse the import header as [`parse`] does, and give the byte offset of
/// the first command after it. Spaces and comments before this command
/// belong to the header.
///
/// ```
/// let text = "import Mathlib -- all of it\n\ndef x := 1";
/// let (_, end) = zan_imports::parse_with_end(text).unwrap();
/// assert_eq!(&text[end..], "def x := 1");
/// ```
pub fn parse_with_end(input: &str) -> Result<(Header, usize), ParseError> {
    let p = Parser { input };
    let s = p.whitespace(State::default());
    let s = p.main(s);
    match s.error {
        None => Ok((
            Header {
                imports: s.imports,
                is_module: s.is_module,
            },
            s.pos,
        )),
        Some(message) => {
            let (line, column) = position(input, s.pos);
            Err(ParseError {
                offset: s.pos,
                line,
                column,
                message,
            })
        }
    }
}

/// The parser state. The fields are the fields of the `State` of
/// `ParseImportsFast`, so the flags stay separate booleans.
#[derive(Debug, Default)]
#[allow(clippy::struct_excessive_bools)]
struct State {
    imports: Vec<Import>,
    pos: usize,
    bad_modifier: bool,
    error: Option<String>,
    is_module: bool,
    is_meta: bool,
    is_exported: bool,
    import_all: bool,
}

impl State {
    fn with_pos(mut self, pos: usize) -> Self {
        self.pos = pos;
        self
    }

    fn mk_error(mut self, message: impl Into<String>) -> Self {
        self.error = Some(message.into());
        self
    }

    fn mk_eoi_error(self) -> Self {
        self.mk_error("unexpected end of input")
    }

    fn clear_error(mut self) -> Self {
        self.error = None;
        self.bad_modifier = false;
        self
    }

    fn push_import(mut self, import: Import) -> Self {
        self.imports.push(import);
        self
    }

    fn has_error(&self) -> bool {
        self.error.is_some()
    }
}

/// What a keyword does when it matches or does not match.
#[derive(Debug, Clone, Copy)]
enum Then {
    Skip,
    IsModule(bool),
    ImplicitInit,
    Exported,
    Meta,
    ImportAll,
    Expected(&'static str),
}

struct Parser<'a> {
    input: &'a str,
}

impl Parser<'_> {
    /// `String.Pos.Raw.atEnd`.
    fn at_end(&self, pos: usize) -> bool {
        pos >= self.input.len()
    }

    /// `String.Pos.Raw.get`: the character at `pos`, or `A` (the default
    /// character of Lean) at the end.
    fn get(&self, pos: usize) -> char {
        self.input
            .get(pos..)
            .and_then(|rest| rest.chars().next())
            .unwrap_or('A')
    }

    /// `String.Pos.Raw.next`.
    fn next(&self, pos: usize) -> usize {
        pos + self.get(pos).len_utf8()
    }

    fn finish_comment_block(&self, mut nesting: usize, mut s: State) -> State {
        loop {
            let i = s.pos;
            if self.at_end(i) {
                return s.mk_error("unterminated comment");
            }
            let curr = self.get(i);
            let i = self.next(i);
            if curr == '-' {
                if self.at_end(i) {
                    return s.mk_error("unterminated comment");
                }
                if self.get(i) == '/' {
                    if nesting == 1 {
                        return s.with_pos(self.next(i));
                    }
                    nesting -= 1;
                    s = s.with_pos(self.next(i));
                } else {
                    s = s.with_pos(i);
                }
            } else if curr == '/' {
                if self.at_end(i) {
                    return s.mk_error("unterminated comment");
                }
                if self.get(i) == '-' {
                    nesting += 1;
                    s = s.with_pos(self.next(i));
                } else {
                    s = s.with_pos(i);
                }
            } else {
                s = s.with_pos(i);
            }
        }
    }

    fn take_until(&self, p: impl Fn(char) -> bool, mut s: State) -> State {
        while !self.at_end(s.pos) && !p(self.get(s.pos)) {
            s.pos = self.next(s.pos);
        }
        s
    }

    fn whitespace(&self, mut s: State) -> State {
        loop {
            let i = s.pos;
            if self.at_end(i) {
                return s;
            }
            let curr = self.get(i);
            if curr == '\t' {
                return s
                    .mk_error("tabs are not allowed; please configure your editor to expand them");
            } else if is_whitespace(curr) {
                s = s.with_pos(self.next(i));
            } else if curr == '-' {
                let i = self.next(i);
                if self.get(i) != '-' {
                    return s;
                }
                s = self.take_until(|c| c == '\n', s.with_pos(self.next(i)));
            } else if curr == '/' {
                let i = self.next(i);
                if self.get(i) != '-' {
                    return s;
                }
                let i = self.next(i);
                let curr = self.get(i);
                if curr == '-' || curr == '!' {
                    // `/--` and `/-!` start doc comments, which are tokens.
                    return s;
                }
                s = self.finish_comment_block(1, s.with_pos(self.next(i)));
                if s.has_error() {
                    return s;
                }
            } else {
                return s;
            }
        }
    }

    fn keyword_core(&self, keyword: &str, failure: Then, success: Then, s: State) -> State {
        let matches = self
            .input
            .get(s.pos..)
            .is_some_and(|rest| rest.starts_with(keyword));
        if matches {
            let pos = s.pos + keyword.len();
            let s = self.whitespace(s.with_pos(pos));
            Self::apply(success, s)
        } else {
            Self::apply(failure, s)
        }
    }

    fn apply(then: Then, mut s: State) -> State {
        match then {
            Then::Skip => s,
            Then::IsModule(is_module) => {
                s.is_module = is_module;
                s.is_exported = !is_module;
                s
            }
            Then::ImplicitInit => {
                let init = Name::from_strs(["Init"]);
                s.push_import(Import::new(init.clone()))
                    .push_import(Import {
                        is_meta: true,
                        ..Import::new(init)
                    })
            }
            Then::Exported | Then::Meta | Then::ImportAll if !s.is_module => {
                s.bad_modifier = true;
                s
            }
            Then::Exported => {
                s.is_exported = true;
                s
            }
            Then::Meta => {
                s.is_meta = true;
                s
            }
            Then::ImportAll => {
                s.import_all = true;
                s
            }
            Then::Expected(keyword) => s.mk_error(format!("`{keyword}` expected")),
        }
    }

    /// `isIdCont`: a `.` follows, and then the start of another part.
    fn is_id_cont(&self, s: &State) -> bool {
        if self.get(s.pos) != '.' {
            return false;
        }
        let i = self.next(s.pos);
        if self.at_end(i) {
            return false;
        }
        let curr = self.get(i);
        is_id_first(curr) || curr == ID_BEGIN_ESCAPE
    }

    fn module_ident(&self, mut s: State) -> State {
        let mut module = Name::anonymous();
        loop {
            let i = s.pos;
            if self.at_end(i) {
                return s.mk_eoi_error();
            }
            let curr = self.get(i);
            if curr == ID_BEGIN_ESCAPE {
                let start = self.next(i);
                s = self.take_until(|c| c == ID_END_ESCAPE, s.with_pos(start));
                if self.at_end(s.pos) {
                    return s.mk_error("unterminated identifier escape");
                }
                let stop = s.pos;
                s.pos = self.next(s.pos);
                module.push(Part::Str(self.input[start..stop].to_owned()));
            } else if is_id_first(curr) {
                let start = i;
                s = self.take_until(|c| !is_id_rest_fast(c), s.with_pos(self.next(i)));
                module.push(Part::Str(self.input[start..s.pos].to_owned()));
            } else {
                return s.mk_error("expected identifier");
            }
            if self.is_id_cont(&s) {
                s.pos = self.next(s.pos);
            } else {
                return self.finalize(module, s);
            }
        }
    }

    fn finalize(&self, module: Name, s: State) -> State {
        let import = Import {
            module,
            import_all: s.import_all,
            is_exported: s.is_exported,
            is_meta: s.is_meta,
        };
        let mut s = self.whitespace(s.push_import(import));
        s.is_meta = false;
        s.import_all = false;
        s.is_exported = !s.is_module;
        s
    }

    /// One import: `atomic(public? meta? "import") >> all? >> moduleIdent`.
    fn import(&self, s: State) -> State {
        let pos = s.pos;
        let s = self.keyword_core("public", Then::Skip, Then::Exported, s);
        let s = if s.has_error() {
            s
        } else {
            self.keyword_core("meta", Then::Skip, Then::Meta, s)
        };
        let s = if s.has_error() {
            s
        } else {
            self.keyword_core("import", Then::Expected("import"), Then::Skip, s)
        };
        if s.has_error() {
            return s.with_pos(pos);
        }
        let s = self.keyword_core("all", Then::Skip, Then::ImportAll, s);
        if s.has_error() {
            return s;
        }
        self.module_ident(s)
    }

    fn many_imports(&self, mut s: State) -> State {
        loop {
            let pos = s.pos;
            s = self.import(s);
            if s.has_error() {
                return if s.pos == pos { s.clear_error() } else { s };
            }
            if s.bad_modifier {
                s.pos = pos;
                s.bad_modifier = false;
                return s.mk_error("cannot use 'public', 'meta', or 'all' without 'module'");
            }
        }
    }

    fn main(&self, s: State) -> State {
        let s = self.keyword_core("module", Then::IsModule(false), Then::IsModule(true), s);
        if s.has_error() {
            return s;
        }
        let s = self.keyword_core("prelude", Then::ImplicitInit, Then::Skip, s);
        if s.has_error() {
            return s;
        }
        self.many_imports(s)
    }
}

/// `isIdRestFast`.
fn is_id_rest_fast(c: char) -> bool {
    is_alphanum(c) || (c != '.' && c != '\n' && c != ' ' && is_id_rest(c))
}

/// `FileMap.toPosition`: the line (from 1) and the column in characters
/// (from 0) of a byte offset.
fn position(input: &str, pos: usize) -> (usize, usize) {
    let mut starts = vec![0];
    for (i, c) in input.char_indices() {
        if c == '\n' {
            starts.push(i + 1);
        }
    }
    starts.push(input.len());
    let last = starts.len() - 1;
    if pos > starts[last] {
        return (last, pos - starts[last]);
    }
    let (mut b, mut e) = (0, last);
    loop {
        if e == b + 1 {
            let column = input[starts[b]..pos.min(input.len())].chars().count();
            return (b + 1, column);
        }
        let m = usize::midpoint(b, e);
        match pos.cmp(&starts[m]) {
            std::cmp::Ordering::Equal => return (m + 1, 0),
            std::cmp::Ordering::Greater => b = m,
            std::cmp::Ordering::Less => e = m,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn modules(input: &str) -> Vec<(String, bool, bool, bool)> {
        let header = parse(input).unwrap();
        header
            .imports
            .into_iter()
            .map(|i| (i.module.to_string(), i.import_all, i.is_exported, i.is_meta))
            .collect()
    }

    fn error(input: &str) -> String {
        parse(input).unwrap_err().to_string()
    }

    #[test]
    fn implicit_init() {
        assert_eq!(
            modules(""),
            [
                ("Init".into(), false, true, false),
                ("Init".into(), false, true, true)
            ]
        );
        assert_eq!(modules("prelude"), []);
        assert_eq!(
            modules("prelude\nimport A.B"),
            [("A.B".into(), false, true, false)]
        );
    }

    #[test]
    fn module_files() {
        let input = "module\n\nprelude\npublic import A\nimport B\nmeta import C\npublic meta import all D\nimport all E";
        assert_eq!(
            modules(input),
            [
                ("A".into(), false, true, false),
                ("B".into(), false, false, false),
                ("C".into(), false, false, true),
                ("D".into(), true, true, true),
                ("E".into(), true, false, false),
            ]
        );
        assert!(parse(input).unwrap().is_module);
    }

    #[test]
    fn comments_and_escapes() {
        let input = "/- a /- nested -/ comment -/\n-- line\nimport «A-B».C -- x\nimport D.«e.f»\n/-- doc -/ def";
        assert_eq!(
            modules(input).into_iter().map(|m| m.0).collect::<Vec<_>>(),
            ["Init", "Init", "«A-B».C", "D.«e.f»"]
        );
    }

    #[test]
    fn errors_like_lean() {
        assert_eq!(
            error("import A\npublic import B"),
            "2:0: cannot use 'public', 'meta', or 'all' without 'module'"
        );
        assert_eq!(error("import"), "1:6: unexpected end of input");
        assert_eq!(error("import 1"), "1:7: expected identifier");
        assert_eq!(error("import «A"), "1:9: unterminated identifier escape");
        // Checked with `lean --deps-json` of v4.36.0. The character after
        // `/-` is skipped, so `/-` at the end gives an offset after the end.
        assert_eq!(error("/- x"), "1:4: unterminated comment");
        assert_eq!(error("/-"), "1:1: unterminated comment");
        assert_eq!(
            error("\timport A"),
            "1:0: tabs are not allowed; please configure your editor to expand them"
        );
        assert_eq!(
            error("import A\t"),
            "1:8: tabs are not allowed; please configure your editor to expand them"
        );
    }

    #[test]
    fn stops_at_the_first_command() {
        assert_eq!(modules("import A\ndef x := 1\nimport B").len(), 3);
        // A tab after a keyword ends the header, as in Lean.
        assert_eq!(modules("import A\nimport\tB").len(), 3);
        // Keywords match a prefix, as in Lean.
        assert_eq!(modules("important").last().unwrap().0, "ant");
    }

    #[test]
    fn positions() {
        assert_eq!(position("ab\ncd", 0), (1, 0));
        assert_eq!(position("ab\ncd", 3), (2, 0));
        assert_eq!(position("ab\ncd", 4), (2, 1));
        assert_eq!(position("ab\ncd", 5), (2, 2));
        assert_eq!(position("ab\ncd", 7), (2, 2));
        assert_eq!(position("αβ\n", 2), (1, 1));
    }
}
