//! The guarded editor of `lakefile.lean` (spec 08.5.5), and the `require`
//! line that `zan add` shows for a `lakefile.lean`.
//!
//! The editor changes the revision of one `require`, and only when it can
//! read that `require` completely. It changes only the bytes in the quotes
//! of the revision. In all other cases it gives an error with the text to
//! change by hand. The editor does not run Lean: the caller must load the
//! new file with the probe and compare the requires before it writes the
//! file.
//!
//! The scanner has a known limit. Inside the `{ }` of an interpolated
//! string, it reads strings, but not char literals, raw strings or
//! comments. So a `'"'` there can put it out of step, and then it can see
//! a `require` that is not one. The check with the probe finds the wrong
//! edit, so that check is not optional.

mod lex;

#[cfg(test)]
mod tests;

use std::fmt::{self, Write as _};
use std::ops::Range;

use zan_errors::{Code, Diagnostic};

use crate::edit::{EditError, KeyChange, NewRequire, NewSource, Pin, wanted};
use crate::lake::LakeVersion;
use crate::lean_name::{LeanName, NamePart};
use crate::name::quote;

use lex::{Kind, Token};

/// The result of [`set_lean_require_rev`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeanEdited {
    /// The text of the file after the edit.
    pub text: String,
    /// The line of the revision, from 1.
    pub line: usize,
    /// The change, such as `rev "v4.37.1" → "v4.38.0"`. `before` and
    /// `after` are the same when the revision was already the new one.
    pub change: KeyChange,
}

/// Why the editor did not change a `lakefile.lean`. The caller shows the
/// diagnostic, which tells the user what to change by hand (Z0302).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeanEditError {
    /// The file name for the messages, such as `lakefile.lean`.
    pub file: String,
    /// The package name.
    pub name: String,
    /// The revision that the caller expected in the file.
    pub old: String,
    /// The new revision.
    pub new: String,
    /// The line of the `require`, if the editor found one.
    pub line: Option<usize>,
    /// The text of that line.
    pub text: Option<String>,
    /// Why the editor stopped.
    pub reason: LeanRefusal,
}

/// The reason of a [`LeanEditError`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeanRefusal {
    /// A comment, a string or a `«` name has no end.
    Unreadable {
        /// What has no end, such as `a comment`.
        what: &'static str,
    },
    /// No `require` names the package.
    NotFound,
    /// More than one `require` names the package.
    Several {
        /// The lines of the `require` commands.
        lines: Vec<usize>,
    },
    /// zan cannot read the name of a `require`, so it cannot be sure which
    /// `require` names the package.
    UnknownRequire,
    /// The `require` has a form that the editor does not change, for
    /// example a version range or a `require` after `meta if`.
    Form,
    /// The revision is not a plain string literal: a name, an
    /// interpolated string or another term.
    NotLiteral,
    /// The `require` gives no revision.
    NoRevision {
        /// Where a revision can go.
        place: LeanRevPlace,
    },
    /// The revision in the file is not the one that the caller expected.
    OtherRevision {
        /// The revision in the file.
        found: String,
    },
}

/// Where a revision can go in a `require` that gives none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeanRevPlace {
    /// After the URL of `from git "<url>"`, as `@ "<rev>"`.
    AfterUrl,
    /// After the name of a Reservoir package, as `@ git "<rev>"`.
    AfterName,
    /// Nowhere: the `require` names a directory, which has no revision.
    Directory,
}

impl LeanEditError {
    /// The zan error code: Z0302 `LakefileLean`.
    pub fn code(&self) -> Code {
        Code::LakefileLean
    }

    /// Make a diagnostic with the line and the text to change by hand.
    pub fn to_diagnostic(&self) -> Diagnostic {
        let mut d = Diagnostic::new(self.code(), self.to_string());
        if let (Some(line), Some(text)) = (self.line, &self.text) {
            d = d.detail(format!("{line} | {text}"));
        }
        match self.hint() {
            Some(hint) => d.hint(hint),
            None => d,
        }
    }

    /// The change to make by hand. The line is in the hint only when it
    /// is the line of the `require` of the package.
    fn hint(&self) -> Option<String> {
        let (file, name) = (&self.file, &self.name);
        let (old, new) = (quote(&self.old), quote(&self.new));
        let at = match (&self.reason, self.line) {
            (
                LeanRefusal::OtherRevision { .. }
                | LeanRefusal::Form
                | LeanRefusal::NotLiteral
                | LeanRefusal::NoRevision { .. },
                Some(line),
            ) => format!("{file}:{line}"),
            _ => {
                return Some(format!(
                    "In {file}, change the revision of {name} from {old} to {new}"
                ));
            }
        };
        let hint = match &self.reason {
            LeanRefusal::OtherRevision { found } => {
                format!("In {at}, change {} to {new}", quote(found))
            }
            LeanRefusal::NotLiteral => format!("In {at}, change the revision of {name} to {new}"),
            LeanRefusal::NoRevision {
                place: LeanRevPlace::AfterUrl,
            } => format!("In {at}, add `@ {new}` after the URL"),
            LeanRefusal::NoRevision {
                place: LeanRevPlace::AfterName,
            } => format!("In {at}, add `@ git {new}` after the name"),
            LeanRefusal::NoRevision {
                place: LeanRevPlace::Directory,
            } => return None,
            _ => format!("In {at}, change the revision of {name} from {old} to {new}"),
        };
        Some(hint)
    }
}

impl fmt::Display for LeanEditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (file, name) = (&self.file, &self.name);
        match self.line {
            Some(line) => write!(f, "{file}:{line}: ")?,
            None => write!(f, "{file}: ")?,
        }
        match &self.reason {
            LeanRefusal::Unreadable { what } => write!(f, "{what} has no end"),
            LeanRefusal::NotFound => write!(f, "zan found no `require` of {name}"),
            LeanRefusal::Several { lines } => {
                let lines: Vec<String> = lines.iter().map(ToString::to_string).collect();
                write!(
                    f,
                    "{} `require` commands name {name}, at lines {}",
                    lines.len(),
                    lines.join(", ")
                )
            }
            LeanRefusal::UnknownRequire => write!(
                f,
                "zan cannot read this `require`, so it cannot find the `require` of {name}"
            ),
            LeanRefusal::Form => write!(f, "zan does not edit this form of `require`"),
            LeanRefusal::NotLiteral => {
                write!(f, "the revision of {name} is not a plain string")
            }
            LeanRefusal::NoRevision {
                place: LeanRevPlace::Directory,
            } => write!(
                f,
                "the `require` of {name} names a directory, which has no revision"
            ),
            LeanRefusal::NoRevision { .. } => {
                write!(f, "the `require` of {name} gives no revision")
            }
            LeanRefusal::OtherRevision { found } => write!(
                f,
                "the revision of {name} is {}, not {}",
                quote(found),
                quote(&self.old)
            ),
        }
    }
}

impl std::error::Error for LeanEditError {}

/// One `require` command of a `lakefile.lean`, as [`lean_requires`]
/// reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeanRequire {
    /// The line of the `require` keyword, from 1.
    pub line: usize,
    /// The package name. `None` for a `require` that zan cannot read, such
    /// as one that is not at the start of a line.
    pub name: Option<LeanName>,
    /// The revision, if it is a plain string in a form that
    /// [`set_lean_require_rev`] edits.
    pub rev: Option<String>,
}

/// Each `require` command of a `lakefile.lean`, in the order of the file.
/// Gives `None` if a comment, a string or a `«` name has no end. Then
/// [`set_lean_require_rev`] gives the line where it starts.
///
/// ```
/// use zan_lakefile::lean_requires;
///
/// let text = "require batteries from git \"https://github.com/leanprover-community/batteries\" @ \"v4.37.1\"\nrequire aesop from \"../aesop\"\n";
/// let found = lean_requires(text).unwrap();
/// assert_eq!(found[0].rev.as_deref(), Some("v4.37.1"));
/// assert_eq!(found[1].name.as_ref().unwrap().plain(), "aesop");
/// assert_eq!(found[1].rev, None);
/// ```
pub fn lean_requires(text: &str) -> Option<Vec<LeanRequire>> {
    let tokens = lex::lex(text).ok()?;
    let found = requires(text, &tokens)
        .into_iter()
        .map(|f| LeanRequire {
            line: f.line,
            name: f.name,
            rev: match f.rev {
                Rev::Literal(_, value) => Some(value),
                Rev::NotLiteral | Rev::NoRevision(_) | Rev::Form => None,
            },
        })
        .collect();
    Some(found)
}

/// The names of all `require` commands in the text of a `lakefile.lean`,
/// also of those in a condition, such as after `meta if … then`. A name
/// that zan cannot read is not in the list. Gives `None` if a comment, a
/// string or a `«` name has no end.
///
/// ```
/// use zan_lakefile::lean_require_names;
///
/// let text = "meta if get_config? env = some \"dev\" then\n  require «doc-gen4» from git \"https://github.com/leanprover/doc-gen4\"\n";
/// assert_eq!(lean_require_names(text).unwrap()[0].plain(), "doc-gen4");
/// ```
pub fn lean_require_names(text: &str) -> Option<Vec<LeanName>> {
    let tokens = lex::lex(text).ok()?;
    let is_require = |t: &Token| t.kind == Kind::Ident && text[t.span.clone()] == *"require";
    let names = tokens
        .iter()
        .enumerate()
        .filter(|(_, t)| is_require(t))
        .filter_map(|(i, _)| read_require(text, &tokens[i + 1..]).0)
        .collect();
    Some(names)
}

/// The revision of a `require` as the editor reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Rev {
    /// A plain string: the bytes between the quotes, and the value.
    Literal(Range<usize>, String),
    NotLiteral,
    NoRevision(LeanRevPlace),
    Form,
}

/// A `require` command at the start of a line.
#[derive(Debug)]
struct Found {
    line: usize,
    /// The name, if zan can read it.
    name: Option<LeanName>,
    rev: Rev,
}

/// Change the revision of the `require` of `name` from `old` to `new`
/// (spec 08.5.5).
///
/// Exactly one `require` at column 0 must name the package, in one of
/// these forms, with an optional `with` clause at the end:
///
/// ```lean
/// require batteries from git "https://github.com/leanprover-community/batteries" @ "v4.37.1"
/// require batteries from git "https://github.com/leanprover-community/batteries" @ "v4.37.1" / "sub"
/// require "leanprover-community" / "batteries" @ git "v4.37.1"
/// ```
///
/// The revision must be a plain string equal to `old`. The edit changes
/// only the bytes between its quotes. The caller must check the result
/// with the probe before it writes the file.
///
/// ```
/// use zan_lakefile::set_lean_require_rev;
///
/// let text = "import Lake\nopen Lake DSL\n\nrequire \"leanprover-community\" / \"batteries\" @ git \"v4.37.1\"\n";
/// let edited = set_lean_require_rev("lakefile.lean", text, "batteries", "v4.37.1", "v4.38.0").unwrap();
/// assert!(edited.text.ends_with("@ git \"v4.38.0\"\n"));
/// assert_eq!(edited.change.to_string(), "rev \"v4.37.1\" → \"v4.38.0\"");
///
/// let err = set_lean_require_rev("lakefile.lean", text, "batteries", "main", "v4.38.0").unwrap_err();
/// assert_eq!(err.to_string(), "lakefile.lean:4: the revision of batteries is \"v4.37.1\", not \"main\"");
/// ```
pub fn set_lean_require_rev(
    file: &str,
    text: &str,
    name: &str,
    old: &str,
    new: &str,
) -> Result<LeanEdited, Box<LeanEditError>> {
    let refuse = |line: Option<usize>, reason: LeanRefusal| {
        Box::new(LeanEditError {
            file: file.to_owned(),
            name: name.to_owned(),
            old: old.to_owned(),
            new: new.to_owned(),
            line,
            text: line
                .and_then(|l| text.lines().nth(l - 1))
                .map(|t| t.trim_end().to_owned()),
            reason,
        })
    };
    let tokens = lex::lex(text).map_err(|e| {
        let mut err = refuse(None, LeanRefusal::Unreadable { what: e.what });
        err.line = Some(e.line);
        err
    })?;
    let found = requires(text, &tokens);
    if let Some(f) = found.iter().find(|f| f.name.is_none()) {
        return Err(refuse(Some(f.line), LeanRefusal::UnknownRequire));
    }
    let want = LeanName::legal_or_simple(name);
    let matches: Vec<&Found> = found
        .iter()
        .filter(|f| {
            f.name
                .as_ref()
                .is_some_and(|n| *n == want || n.plain() == name)
        })
        .collect();
    let one = match matches.as_slice() {
        [] => return Err(refuse(None, LeanRefusal::NotFound)),
        [one] => *one,
        several => {
            let lines = several.iter().map(|f| f.line).collect();
            return Err(refuse(None, LeanRefusal::Several { lines }));
        }
    };
    let (inner, value) = match &one.rev {
        Rev::Literal(inner, value) => (inner.clone(), value),
        Rev::NotLiteral => return Err(refuse(Some(one.line), LeanRefusal::NotLiteral)),
        &Rev::NoRevision(place) => {
            return Err(refuse(Some(one.line), LeanRefusal::NoRevision { place }));
        }
        Rev::Form => return Err(refuse(Some(one.line), LeanRefusal::Form)),
    };
    let line = text[..inner.start].matches('\n').count() + 1;
    if value != old {
        let found = value.clone();
        return Err(refuse(Some(line), LeanRefusal::OtherRevision { found }));
    }
    let quoted = quote(new);
    let mut out = String::with_capacity(text.len() + new.len());
    out.push_str(&text[..inner.start]);
    out.push_str(&quoted[1..quoted.len() - 1]);
    out.push_str(&text[inner.end..]);
    Ok(LeanEdited {
        text: out,
        line,
        change: KeyChange {
            key: "rev".to_owned(),
            before: Some(quote(old)),
            after: Some(quoted),
        },
    })
}

/// Each `require` command of the file. A `require` that is not at the
/// start of a line, or that follows `then`, `else` or `do`, has the form
/// [`Rev::Form`], and no name if it is not at the start of a line.
fn requires(text: &str, tokens: &[Token]) -> Vec<Found> {
    let word = |t: &Token, w: &str| t.kind == Kind::Ident && text[t.span.clone()] == *w;
    let mut found = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        if !word(t, "require") {
            continue;
        }
        if !t.col0 {
            found.push(Found {
                line: t.line,
                name: None,
                rev: Rev::Form,
            });
            continue;
        }
        let end = tokens[i + 1..]
            .iter()
            .position(|t| t.col0)
            .map_or(tokens.len(), |n| i + 1 + n);
        let (name, mut rev) = read_require(text, &tokens[i + 1..end]);
        let after_block = i > 0
            && ["then", "else", "do"]
                .iter()
                .any(|w| word(&tokens[i - 1], w));
        if after_block {
            rev = Rev::Form;
        }
        found.push(Found {
            line: t.line,
            name,
            rev,
        });
    }
    found
}

/// The name and the revision of one `require`, from the tokens after the
/// keyword. The syntax is `depSpec` of `Lake/DSL/Syntax.lean` (v4.37.0).
fn read_require(text: &str, cmd: &[Token]) -> (Option<LeanName>, Rev) {
    let tok = |i: usize| cmd.get(i);
    let sym = |i: usize, s: &str| {
        tok(i).is_some_and(|t| t.kind == Kind::Sym && text[t.span.clone()] == *s)
    };
    let word = |i: usize, w: &str| {
        tok(i).is_some_and(|t| t.kind == Kind::Ident && text[t.span.clone()] == *w)
    };
    let is_str = |i: usize| tok(i).is_some_and(|t| matches!(t.kind, Kind::Str(Some(_))));
    let rev_at = |i: usize| match tok(i) {
        Some(Token {
            kind: Kind::Str(Some(value)),
            span,
            ..
        }) => Rev::Literal(span.start + 1..span.end - 1, value.clone()),
        _ => Rev::NotLiteral,
    };

    let mut i = 0;
    if is_str(0) && sym(1, "/") {
        i = 2;
    }
    let name = match tok(i) {
        Some(t) if t.kind == Kind::Ident => {
            Some(LeanName::parse(&text[t.span.clone()])).filter(|n| !n.is_anonymous())
        }
        Some(Token {
            kind: Kind::Str(Some(s)),
            ..
        }) => Some(LeanName::simple(s)),
        _ => None,
    };
    let Some(name) = name else {
        return (None, Rev::Form);
    };
    i += 1;

    let mut version = None;
    if sym(i, "@") {
        if !word(i + 1, "git") {
            return (Some(name), Rev::Form);
        }
        version = Some(rev_at(i + 2));
        if !matches!(version, Some(Rev::Literal(..))) {
            return (Some(name), Rev::NotLiteral);
        }
        i += 3;
    }
    let mut source_rev = None;
    let mut source = false;
    if word(i, "from") {
        source = true;
        i += 1;
        if word(i, "git") {
            if !is_str(i + 1) {
                return (Some(name), Rev::Form);
            }
            i += 2;
            source_rev = Some(Rev::NoRevision(LeanRevPlace::AfterUrl));
            if sym(i, "@") {
                source_rev = Some(rev_at(i + 1));
                if !matches!(source_rev, Some(Rev::Literal(..))) {
                    return (Some(name), Rev::NotLiteral);
                }
                i += 2;
            }
            while sym(i, "/") {
                if !is_str(i + 1) {
                    return (Some(name), Rev::Form);
                }
                i += 2;
            }
        } else {
            while i < cmd.len() && !word(i, "with") {
                i += 1;
            }
        }
    }
    if word(i, "with") {
        i = cmd.len();
    }
    if i != cmd.len() {
        return (Some(name), Rev::Form);
    }
    let rev = match (version, source_rev) {
        (Some(rev), None) if !source => rev,
        (None, Some(rev)) => rev,
        (None, None) if source => Rev::NoRevision(LeanRevPlace::Directory),
        (None, None) => Rev::NoRevision(LeanRevPlace::AfterName),
        (Some(_), _) => Rev::Form,
    };
    (Some(name), rev)
}

/// The `require` line that adds `new` to a `lakefile.lean` of the Lake
/// release `lake`. zan does not add it: `zan add` shows it, and the user
/// adds it (spec 08.2.5).
///
/// The rules are those of [`Lakefile::add_require`](crate::Lakefile::add_require):
/// `copy` needs Lake v4.35.0 or later. The name is a string, as in Lake's
/// documentation.
///
/// ```
/// use zan_lakefile::{LakeVersion, NewRequire, NewSource, Pin, lean_require_line};
///
/// let new = NewRequire {
///     name: "batteries".to_owned(),
///     source: NewSource::Reservoir {
///         scope: "leanprover-community".to_owned(),
///         pin: Pin::Rev("v4.37.1".to_owned()),
///     },
/// };
/// let line = lean_require_line(&new, LakeVersion::new(37)).unwrap();
/// assert_eq!(line, r#"require "leanprover-community" / "batteries" @ git "v4.37.1""#);
/// ```
pub fn lean_require_line(new: &NewRequire, lake: LakeVersion) -> Result<String, EditError> {
    let want = wanted(lake, new, None)?;
    let mut line = String::from("require ");
    let name = match want.name.parts() {
        [NamePart::Str(s)] => quote(s),
        _ => want.name.to_string(),
    };
    match &new.source {
        NewSource::Reservoir { scope, pin } => {
            if !scope.is_empty() {
                let _ = write!(line, "{} / ", quote(scope));
            }
            line.push_str(&name);
            match pin {
                Pin::None => {}
                Pin::Rev(rev) => {
                    let _ = write!(line, " @ git {}", quote(rev));
                }
                Pin::Version(range) => {
                    let _ = write!(line, " @ {}", quote(range));
                }
            }
        }
        NewSource::Git { url, rev, sub_dir } => {
            let _ = write!(line, "{name} from git {}", quote(url));
            if let Some(rev) = rev {
                let _ = write!(line, " @ {}", quote(rev));
            }
            if let Some(dir) = sub_dir {
                let _ = write!(line, " / {}", quote(dir));
            }
        }
        NewSource::Path { dir, copy } => {
            let copy = if *copy { "copy " } else { "" };
            let _ = write!(line, "{name} from {copy}{}", quote(dir));
        }
    }
    Ok(line)
}
