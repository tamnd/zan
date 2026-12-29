//! The `data` of each command with `--json`: the names, the types and the
//! meaning of its fields.
//!
//! With `--json`, the last line of a command is the `result` line, and its
//! `data` is the answer of the command. The reference on the website comes
//! from [`ANSWERS`]. In a debug build, zan stops if a `result` line is not
//! as [`ANSWERS`] says, so the tests of a command also test this file.

mod answers;

use std::fmt;

use serde_json::{Map, Value};

pub use answers::{ANSWERS, NO_DATA, OWN_STDOUT};

/// The type of a field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `true` or `false`.
    Bool,
    /// A whole number that is not negative.
    Count,
    Text,
    /// One of these texts.
    Choice(&'static [&'static str]),
    Object(&'static [Field]),
    List(&'static Kind),
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Kind::Bool => f.write_str("true or false"),
            Kind::Count => f.write_str("number"),
            Kind::Text | Kind::Choice(_) => f.write_str("text"),
            Kind::Object(_) => f.write_str("object"),
            Kind::List(Kind::Object(_)) => f.write_str("list of objects"),
            Kind::List(_) => f.write_str("list of texts"),
        }
    }
}

/// One field of an object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Field {
    pub name: &'static str,
    pub kind: Kind,
    /// The value can be `null`. The help says what this means.
    pub null: bool,
    /// When the field is there. `None` is always.
    pub when: Option<&'static str>,
    pub help: &'static str,
}

const fn field(name: &'static str, kind: Kind, help: &'static str) -> Field {
    Field {
        name,
        kind,
        null: false,
        when: None,
        help,
    }
}

impl Field {
    const fn or_null(mut self) -> Self {
        self.null = true;
        self
    }

    const fn when(mut self, when: &'static str) -> Self {
        self.when = Some(when);
        self
    }
}

/// The `data` of one command, or of one command with an option.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Answer {
    /// The name of the command, as in [`AVAILABLE`](crate::AVAILABLE).
    pub command: &'static str,
    /// When the data is as this answer says, if this is not always so: an
    /// option, or words that go after "for".
    pub with: Option<&'static str>,
    /// The type of `data`: an object or a list.
    pub data: Kind,
    /// More fields of `data`, if other answers have the ones of `data` too.
    pub more: &'static [Field],
    /// The fields of the `result` line next to `data`.
    pub beside: &'static [Field],
    /// When `data` is `null` although the command succeeded: words that go
    /// after "if".
    pub null: Option<&'static str>,
}

const fn answer(command: &'static str, fields: &'static [Field]) -> Answer {
    Answer {
        command,
        with: None,
        data: Kind::Object(fields),
        more: &[],
        beside: &[],
        null: None,
    }
}

impl Answer {
    const fn with(mut self, with: &'static str) -> Self {
        self.with = Some(with);
        self
    }

    const fn more(mut self, more: &'static [Field]) -> Self {
        self.more = more;
        self
    }

    const fn beside(mut self, beside: &'static [Field]) -> Self {
        self.beside = beside;
        self
    }

    const fn null(mut self, when: &'static str) -> Self {
        self.null = Some(when);
        self
    }

    fn faults(&self, line: &Map<String, Value>) -> Vec<String> {
        let mut faults = Vec::new();
        match (self.data, &line["data"]) {
            (Kind::Object(fields), Value::Object(data)) => {
                object(data, &[fields, self.more], "data", &mut faults);
            }
            (kind, data) => value(data, kind, "data", &mut faults),
        }
        let mut beside = line.clone();
        beside.retain(|name, _| !COMMON.contains(&name.as_str()));
        object(&beside, &[self.beside], "result", &mut faults);
        faults
    }
}

/// The fields of each `result` line.
const COMMON: [&str; 4] = ["ok", "exit_code", "elapsed_ms", "data"];

/// What is wrong with `line`, the fields of the `result` line of
/// `command`. Nothing if it is as [`ANSWERS`] says.
///
/// If the command has more than one answer, the faults are those of the
/// answer that is nearest to `line`.
#[must_use]
pub fn faults(command: &str, line: &Map<String, Value>) -> Vec<String> {
    let absent = COMMON.iter().filter(|name| !line.contains_key(**name));
    let absent: Vec<String> = absent
        .map(|name| format!("`result` has no `{name}`"))
        .collect();
    if !absent.is_empty() {
        return absent;
    }
    let answers = || ANSWERS.iter().filter(|a| a.command == command);
    if line["data"].is_null() {
        let fine = line["ok"] == false
            || answers().next().is_none()
            || answers().any(|answer| answer.null.is_some());
        return if fine {
            Vec::new()
        } else {
            vec!["the command succeeded, and `data` is null".to_owned()]
        };
    }
    answers()
        .map(|answer| answer.faults(line))
        .min_by_key(Vec::len)
        .unwrap_or_else(|| vec!["the command has no answer, and `data` is not null".to_owned()])
}

/// Compare the fields of an object with `lists`, all its fields.
fn object(
    found: &Map<String, Value>,
    lists: &[&'static [Field]],
    at: &str,
    faults: &mut Vec<String>,
) {
    let fields = || lists.iter().copied().flatten();
    for field in fields() {
        let at = format!("{at}.{}", field.name);
        match found.get(field.name) {
            None if field.when.is_none() => faults.push(format!("{at} is not there")),
            None => {}
            Some(Value::Null) if field.null => {}
            Some(found) => value(found, field.kind, &at, faults),
        }
    }
    let new = found
        .keys()
        .filter(|name| !fields().any(|f| f.name == name.as_str()));
    faults.extend(new.map(|name| format!("{at}.{name} is not in the table")));
}

fn value(found: &Value, kind: Kind, at: &str, faults: &mut Vec<String>) {
    let right = match (kind, found) {
        (Kind::Object(fields), Value::Object(found)) => {
            object(found, &[fields], at, faults);
            true
        }
        (Kind::List(kind), Value::Array(found)) => {
            for (i, found) in found.iter().enumerate() {
                value(found, *kind, &format!("{at}[{i}]"), faults);
            }
            true
        }
        (Kind::Choice(known), Value::String(found)) => known.contains(&found.as_str()),
        (Kind::Bool, Value::Bool(_)) | (Kind::Text, Value::String(_)) => true,
        (Kind::Count, found) => found.is_u64(),
        _ => false,
    };
    if !right {
        faults.push(format!("{at} is {found}, not {kind:?}"));
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::AVAILABLE;

    fn check(command: &str, line: &Value) -> Vec<String> {
        faults(command, line.as_object().unwrap())
    }

    fn result(ok: bool, data: &Value) -> Value {
        json!({"ok": ok, "exit_code": i32::from(!ok), "elapsed_ms": 1, "data": data})
    }

    #[test]
    fn each_command_has_an_answer_or_a_reason() {
        for command in AVAILABLE {
            let places = [
                ANSWERS.iter().any(|a| a.command == *command),
                OWN_STDOUT.contains(command),
                NO_DATA.contains(command),
            ];
            let places = places.iter().filter(|there| **there).count();
            assert_eq!(places, 1, "{command}");
        }
        let named = ANSWERS.iter().map(|a| a.command);
        for command in named
            .chain(OWN_STDOUT.iter().copied())
            .chain(NO_DATA.iter().copied())
        {
            assert!(AVAILABLE.contains(&command), "{command}");
        }
    }

    /// Lowercase words with `joint` between them.
    fn words(name: &str, joint: char) -> bool {
        name.split(joint).all(|word| {
            let mut chars = word.chars();
            chars.next().is_some_and(|c| c.is_ascii_lowercase())
                && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        })
    }

    /// Two answers of a command need a text that tells them apart, and
    /// each field has a help text and is there once. All commands name
    /// things in the same way: `snake_case` for a field, words with `-` for
    /// a value, and `name` for the name of a package in a list of packages.
    #[test]
    fn the_table_is_complete() {
        fn look(at: &str, lists: &[&[Field]]) {
            let mut names = Vec::new();
            for field in lists.iter().copied().flatten() {
                let at = format!("{at}.{}", field.name);
                assert!(words(field.name, '_'), "{at}");
                if field.name == "packages"
                    && let Kind::List(Kind::Object(item)) = field.kind
                {
                    assert_eq!(item[0].name, "name", "{at}");
                }
                assert!(!names.contains(&field.name), "{at} is there twice");
                names.push(field.name);
                assert!(field.help.ends_with('.'), "{at}");
                inside(&at, field.kind);
            }
        }
        fn inside(at: &str, kind: Kind) {
            match kind {
                Kind::Object(fields) => look(at, &[fields]),
                Kind::List(kind) => inside(at, *kind),
                Kind::Choice(choices) => {
                    assert!(choices.len() > 1, "{at}");
                    assert!(choices.iter().all(|c| words(c, '-')), "{at}: {choices:?}");
                }
                _ => {}
            }
        }
        for answer in ANSWERS {
            let same = ANSWERS.iter().filter(|a| a.command == answer.command);
            let same: Vec<_> = same.map(|a| a.with).collect();
            let this = same.iter().filter(|with| **with == answer.with);
            assert_eq!(this.count(), 1, "{}", answer.command);
            match answer.data {
                Kind::Object(fields) => look(answer.command, &[fields, answer.more]),
                kind => inside(answer.command, kind),
            }
            look(answer.command, &[answer.beside]);
        }
    }

    #[test]
    fn a_right_line_has_no_fault() {
        let data = json!({"builder": "lake", "built": null, "up_to_date": null, "failed": null});
        assert_eq!(check("build", &result(true, &data)), Vec::<String>::new());
        assert_eq!(
            check("build", &result(false, &Value::Null)),
            Vec::<String>::new()
        );
        assert_eq!(
            check("watch", &result(true, &Value::Null)),
            Vec::<String>::new()
        );
        assert_eq!(
            check("gc", &result(true, &Value::Null)),
            Vec::<String>::new()
        );
        assert_eq!(
            check("", &result(false, &Value::Null)),
            Vec::<String>::new()
        );
        let list = result(true, &json!({"written": ["lake-manifest.json"]}));
        assert_eq!(check("lock", &list), Vec::<String>::new());
    }

    #[test]
    fn a_wrong_line_has_its_faults() {
        let data = json!({"builder": "make", "built": -1, "up_to_date": null, "new": 1});
        assert_eq!(
            check("build", &result(true, &data)),
            [
                "data.builder is \"make\", not Choice([\"zan\", \"lake\"])",
                "data.built is -1, not Count",
                "data.failed is not there",
                "data.new is not in the table",
            ]
        );
        assert_eq!(check("build", &result(true, &Value::Null)).len(), 1);
        assert_eq!(check("watch", &result(true, &json!({}))).len(), 1);
        assert_eq!(
            check("lock", &result(true, &json!({"written": [1]}))),
            ["data.written[0] is 1, not Text"]
        );
        let mut line = result(true, &json!({"path": "/a"}));
        line["summary"] = json!({});
        assert_eq!(
            check("cache dir", &line),
            ["result.summary is not in the table"]
        );
        assert_eq!(
            check("cache dir", &json!({"ok": true})),
            [
                "`result` has no `exit_code`",
                "`result` has no `elapsed_ms`",
                "`result` has no `data`",
            ]
        );
    }
}
