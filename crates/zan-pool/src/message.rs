//! The messages of the REPL, and what the pool adds to them.
//!
//! The REPL reads one JSON object at a time, and an empty line ends it. The
//! pool also takes an object that is complete at the end of its line. So a
//! file with one request on each line works too.

use std::collections::BTreeMap;
use std::io::{self, BufRead};
use std::time::Duration;

use serde_json::value::RawValue;
use serde_json::{Map, Value, json};

/// Reads the requests of a connection.
#[derive(Debug)]
pub(crate) struct Requests<R> {
    input: R,
}

impl<R: BufRead> Requests<R> {
    pub(crate) fn new(input: R) -> Self {
        Requests { input }
    }

    /// The text of the next request. `None` at the end of the input.
    pub(crate) fn next(&mut self) -> io::Result<Option<Vec<u8>>> {
        let mut text = Vec::new();
        loop {
            let start = text.len();
            let read = self.input.read_until(b'\n', &mut text)?;
            let is_blank = text[start..].trim_ascii().is_empty();
            // The REPL also puts the lines together with nothing between them.
            text.truncate(start + text[start..].trim_ascii_end().len());
            let is_done = read == 0 || is_blank || (start == 0 && is_object(&text));
            if !is_done {
                continue;
            }
            // The REPL skips a request that starts like this.
            let is_comment = text.starts_with(b"#") || text.starts_with(b"--");
            if !text.is_empty() && !is_comment {
                return Ok(Some(text));
            }
            if read == 0 {
                return Ok(None);
            }
            text.clear();
        }
    }
}

fn is_object(text: &[u8]) -> bool {
    text.trim_ascii_start().starts_with(b"{") && serde_json::from_slice::<&RawValue>(text).is_ok()
}

/// A request that the REPL can read.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Request {
    /// The `id`, which the answer gets too.
    pub(crate) id: Option<Value>,
    pub(crate) timeout: Option<Duration>,
    /// The environment that it uses, in the numbers of the connection.
    pub(crate) env: Option<u64>,
    /// The proof state that it uses, in the numbers of the connection.
    pub(crate) proof: Option<u64>,
    /// All other fields. The REPL gets them as they are.
    pub(crate) fields: Map<String, Value>,
}

/// A request that the REPL cannot read. The REPL would stop.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Invalid {
    pub(crate) id: Option<Value>,
    pub(crate) message: String,
    pub(crate) is_json: bool,
}

impl Request {
    pub(crate) fn parse(text: &[u8]) -> Result<Request, Invalid> {
        let value: Value = serde_json::from_slice(text).map_err(|e| Invalid {
            id: None,
            message: format!("Could not parse JSON:\n{e}"),
            is_json: false,
        })?;
        let Value::Object(mut fields) = value else {
            return Err(Invalid {
                id: None,
                message: "Could not parse as a valid JSON command:\nobject expected".to_owned(),
                is_json: true,
            });
        };
        let id = fields.shift_remove("id").filter(|id| !id.is_null());
        read(fields).map_or_else(
            |message| {
                Err(Invalid {
                    id: id.clone(),
                    message: format!("Could not parse as a valid JSON command:\n{message}"),
                    is_json: true,
                })
            },
            |request| {
                Ok(Request {
                    id: id.clone(),
                    ..request
                })
            },
        )
    }

    /// The text field `name`.
    pub(crate) fn text(&self, name: &str) -> Option<&str> {
        self.fields.get(name).and_then(Value::as_str)
    }
}

/// Check the fields as the REPL does.
fn read(mut fields: Map<String, Value>) -> Result<Request, String> {
    // For the REPL, `null` is the same as no field.
    fields.retain(|_, value| !value.is_null());
    let timeout = match fields.shift_remove("timeout") {
        None => None,
        Some(value) => Some(
            value
                .as_f64()
                .and_then(|n| Duration::try_from_secs_f64(n).ok())
                .filter(|time| !time.is_zero())
                .ok_or("timeout: a number of seconds expected")?,
        ),
    };
    let mut number = |name: &str| match fields.shift_remove(name) {
        None => Ok(None),
        Some(value) => match value.as_u64() {
            Some(n) => Ok(Some(n)),
            None => Err(format!("{name}: natural number expected")),
        },
    };
    let env = number("env")?;
    let proof = number("proofState")?;
    for name in ["cmd", "path", "tactic", "pickleTo", "unpickleEnvFrom"]
        .into_iter()
        .chain(["unpickleProofStateFrom", "infotree"])
    {
        if fields.get(name).is_some_and(|value| !value.is_string()) {
            return Err(format!("{name}: String expected"));
        }
    }
    for name in ["allTactics", "rootGoals"] {
        if fields.get(name).is_some_and(|value| !value.is_boolean()) {
            return Err(format!("{name}: Bool expected"));
        }
    }
    let has = |name: &str| fields.contains_key(name);
    let is_known = has("cmd")
        || has("path")
        || has("unpickleEnvFrom")
        || has("unpickleProofStateFrom")
        || (has("tactic") && proof.is_some())
        || (has("pickleTo") && (env.is_some() || proof.is_some()));
    if !is_known {
        return Err("property not found: cmd".to_owned());
    }
    Ok(Request {
        id: None,
        timeout,
        env,
        proof,
        fields,
    })
}

/// An answer of the REPL.
#[derive(Debug, Clone)]
pub(crate) struct Answer {
    fields: BTreeMap<String, Box<RawValue>>,
}

/// The numbers in an answer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Numbers {
    pub(crate) env: Option<u64>,
    /// In the order in which the REPL makes them.
    pub(crate) proofs: Vec<u64>,
}

/// The fields with a list of objects that can have a proof state, in the
/// order in which the REPL makes them.
const LISTS: [&str; 2] = ["sorries", "tactics"];

impl Answer {
    pub(crate) fn parse(text: &[u8]) -> Option<Answer> {
        let fields = serde_json::from_slice(text).ok()?;
        Some(Answer { fields })
    }

    fn value(&self, name: &str) -> Option<Value> {
        serde_json::from_str(self.fields.get(name)?.get()).ok()
    }

    fn set(&mut self, name: &str, value: &Value) {
        if let Ok(raw) = serde_json::value::to_raw_value(value) {
            self.fields.insert(name.to_owned(), raw);
        }
    }

    /// The text of the first error, if the REPL or Lean gave one.
    pub(crate) fn error(&self) -> Option<String> {
        if let Some(Value::String(text)) = self.value("message") {
            return Some(text);
        }
        let messages = self.value("messages")?;
        messages.as_array()?.iter().find_map(|message| {
            (message["severity"] == "error")
                .then(|| message["data"].as_str().unwrap_or_default().to_owned())
        })
    }

    /// Whether Lean said something.
    pub(crate) fn has_messages(&self) -> bool {
        self.fields.contains_key("message") || self.fields.contains_key("messages")
    }

    pub(crate) fn numbers(&self) -> Numbers {
        let mut proofs = Vec::new();
        for name in LISTS {
            let list = self.value(name);
            let items = list.as_ref().and_then(Value::as_array);
            proofs.extend(items.into_iter().flatten().filter_map(proof_of));
        }
        proofs.extend(self.value("proofState").and_then(|n| n.as_u64()));
        Numbers {
            env: self.value("env").and_then(|n| n.as_u64()),
            proofs,
        }
    }

    /// Put other numbers in place of [`Answer::numbers`].
    pub(crate) fn renumber(&mut self, numbers: &Numbers) {
        if let Some(env) = numbers.env {
            self.set("env", &json!(env));
        }
        let mut proofs = numbers.proofs.iter();
        for name in LISTS {
            let Some(mut list) = self.value(name) else {
                continue;
            };
            for item in list.as_array_mut().into_iter().flatten() {
                if proof_of(item).is_some()
                    && let Some(&number) = proofs.next()
                {
                    item["proofState"] = json!(number);
                }
            }
            self.set(name, &list);
        }
        if let Some(&number) = proofs.next() {
            self.set("proofState", &json!(number));
        }
    }

    /// The text for the client.
    pub(crate) fn text(mut self, id: Option<&Value>) -> String {
        if let Some(id) = id {
            self.set("id", id);
        }
        let text = serde_json::to_string(&self.fields).unwrap_or_default();
        // A line end in JSON is never a part of a string.
        end(text.replace('\n', " "), id)
    }
}

fn proof_of(item: &Value) -> Option<u64> {
    item["proofState"].as_u64()
}

/// Why a request has no answer from Lean.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
    /// The client sent something that is wrong.
    Invalid,
    Timeout,
    Memory,
    Crashed,
    /// The pool stops.
    Stopped,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Status::Invalid => "invalid",
            Status::Timeout => "timeout",
            Status::Memory => "memory",
            Status::Crashed => "crashed",
            Status::Stopped => "stopped",
        }
    }
}

/// An answer that is an error of the pool. `message` is the field of the
/// REPL for an error.
pub(crate) fn failure(status: Status, message: &str, id: Option<&Value>) -> String {
    let mut answer = json!({ "message": message, "status": status.name() });
    if let Some(id) = id {
        answer["id"] = id.clone();
    }
    end(answer.to_string(), id)
}

/// A client of the REPL waits for an empty line. A client that sends an
/// `id` reads lines.
fn end(mut text: String, id: Option<&Value>) -> String {
    text.push_str(if id.is_some() { "\n" } else { "\n\n" });
    text
}

/// A command with no `env`: its header, and the rest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Split {
    /// The imports. Commands with the same imports have the same text here.
    pub(crate) header: String,
    /// The command with spaces in place of the header, so that the lines
    /// and columns stay the same. `None` if there is only a header.
    pub(crate) body: Option<String>,
}

/// Split `command` after its imports. `None` if zan must not do that: Lean
/// cannot read the header, or it is not only a list of `import NAME`.
pub(crate) fn split(command: &str) -> Option<Split> {
    let (header, end) = zan_imports::parse_with_end(command).ok()?;
    let (text, rest) = (command.get(..end)?, command.get(end..)?);
    let is_plain =
        |import: &zan_imports::Import| import.is_exported && !import.import_all && !import.is_meta;
    // A file with no `prelude` starts with two imports of `Init`.
    let init = zan_imports::Name::from_strs(["Init"]);
    let [first, second, imports @ ..] = header.imports.as_slice() else {
        return None;
    };
    if header.is_module
        || first.module != init
        || second.module != init
        || !imports.iter().all(is_plain)
    {
        return None;
    }
    let lines: Vec<String> = imports
        .iter()
        .map(|import| format!("import {}", import.module))
        .collect();
    let is_only_imports = text
        .split_ascii_whitespace()
        .eq(lines.iter().flat_map(|line| line.split(' ')));
    let header = if is_only_imports || imports.is_empty() {
        lines.join("\n")
    } else {
        text.trim().to_owned()
    };
    let blank = |c: char| if c == '\n' { '\n' } else { ' ' };
    let body = (!rest.is_empty()).then(|| text.chars().map(blank).chain(rest.chars()).collect());
    Some(Split { header, body })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn requests(text: &str) -> Vec<String> {
        let mut requests = Requests::new(text.as_bytes());
        std::iter::from_fn(|| requests.next().unwrap())
            .map(|text| String::from_utf8(text).unwrap().trim().to_owned())
            .collect()
    }

    #[test]
    fn a_request_ends_at_an_empty_line_or_with_its_line() {
        assert_eq!(requests(""), [""; 0]);
        assert_eq!(
            requests("\n\n{\"a\":1}\n\n{\"b\":2}"),
            ["{\"a\":1}", "{\"b\":2}"]
        );
        assert_eq!(
            requests("{\"a\":1}\n{\"b\":2}\n"),
            ["{\"a\":1}", "{\"b\":2}"]
        );
        assert_eq!(requests("{\"a\":\n1}\r\n\r\n{}\n"), ["{\"a\":1}", "{}"]);
        assert_eq!(requests("# a comment\n\n-- one more\n\n{}\n"), ["{}"]);
        assert_eq!(requests("{\"a\":\n"), ["{\"a\":"]);
        // A line end in a string goes away too.
        assert_eq!(requests("{\"a\":\"x \ny\"}\n"), ["{\"a\":\"xy\"}"]);
    }

    #[test]
    fn a_request_has_the_fields_of_the_repl_and_two_more() {
        let text = br#"{"id":"a","timeout":1.5,"cmd":"x","env":3,"allTactics":true}"#;
        let request = Request::parse(text).unwrap();
        assert_eq!(request.id, Some(json!("a")));
        assert_eq!(request.timeout, Some(Duration::from_millis(1500)));
        assert_eq!((request.env, request.proof), (Some(3), None));
        assert_eq!(
            Value::Object(request.fields),
            json!({"cmd": "x", "allTactics": true})
        );

        let request = Request::parse(br#"{"tactic":"simp","proofState":0}"#).unwrap();
        assert_eq!((request.env, request.proof), (None, Some(0)));
        assert_eq!(request.id, None);
        let request = Request::parse(br#"{"cmd":"x","env":null,"id":null}"#).unwrap();
        assert_eq!((request.env, request.id), (None, None));
    }

    #[test]
    fn a_request_that_stops_the_repl_is_invalid() {
        for text in [
            "{",
            "[]",
            "{}",
            r#"{"tactic":"simp"}"#,
            r#"{"pickleTo":"x"}"#,
            r#"{"cmd":1}"#,
            r#"{"cmd":"x","env":-1}"#,
            r#"{"cmd":"x","env":"0"}"#,
            r#"{"cmd":"x","allTactics":1}"#,
            r#"{"cmd":"x","timeout":0}"#,
            r#"{"cmd":"x","timeout":-1}"#,
        ] {
            assert!(Request::parse(text.as_bytes()).is_err(), "{text}");
        }
        let invalid = Request::parse(br#"{"id":7}"#).unwrap_err();
        assert_eq!(invalid.id, Some(json!(7)));
    }

    #[test]
    fn the_numbers_of_an_answer_change_and_the_rest_stays() {
        let text = br#"{"env": 5, "sorries":
 [{"goal": "a", "proofState": 7}, {"goal": "b", "proofState": null}],
 "tactics": [{"proofState": 8}], "infotree": [{"proofState": 1}]}"#;
        let mut answer = Answer::parse(text).unwrap();
        assert_eq!(
            answer.numbers(),
            Numbers {
                env: Some(5),
                proofs: vec![7, 8]
            }
        );
        answer.renumber(&Numbers {
            env: Some(1),
            proofs: vec![2, 3],
        });
        let text = answer.text(None);
        assert!(
            text.ends_with("}\n\n") && text.lines().count() == 2,
            "{text}"
        );
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            value,
            json!({
                "env": 1,
                "sorries": [{"goal": "a", "proofState": 2}, {"goal": "b", "proofState": null}],
                "tactics": [{"proofState": 3}],
                "infotree": [{"proofState": 1}],
            })
        );
    }

    #[test]
    fn the_proof_state_of_a_tactic_comes_after_its_sorries() {
        let mut answer =
            Answer::parse(br#"{"proofState": 4, "goals": [], "sorries": [{"proofState": 3}]}"#)
                .unwrap();
        assert_eq!(answer.numbers().proofs, [3, 4]);
        answer.renumber(&Numbers {
            env: None,
            proofs: vec![0, 1],
        });
        let value: Value = serde_json::from_str(&answer.text(Some(&json!(9)))).unwrap();
        assert_eq!(
            value,
            json!({"proofState": 1, "goals": [], "sorries": [{"proofState": 0}], "id": 9})
        );
    }

    #[test]
    fn a_very_deep_answer_can_be_read() {
        let deep = format!("{}{}", "[".repeat(5000), "]".repeat(5000));
        let text = format!(r#"{{"env":0,"infotree":{deep}}}"#);
        let answer = Answer::parse(text.as_bytes()).unwrap();
        assert_eq!(answer.numbers().env, Some(0));
        assert!(answer.text(None).contains(&deep));
    }

    #[test]
    fn an_answer_knows_its_errors() {
        let error = |text: &str| Answer::parse(text.as_bytes()).unwrap().error();
        assert_eq!(error(r#"{"env":0}"#), None);
        assert_eq!(error(r#"{"message":"no"}"#).unwrap(), "no");
        let warning = r#"{"messages":[{"severity":"warning","data":"w"}]}"#;
        assert_eq!(error(warning), None);
        let two = r#"{"messages":[{"severity":"info"},{"severity":"error","data":"e"}]}"#;
        assert_eq!(error(two).unwrap(), "e");
    }

    #[test]
    fn a_command_is_split_after_its_imports() {
        let parts = |text: &str| split(text).map(|split| (split.header, split.body));
        let some =
            |header: &str, body: Option<&str>| Some((header.to_owned(), body.map(str::to_owned)));
        assert_eq!(parts("import Mathlib"), some("import Mathlib", None));
        assert_eq!(parts(""), some("", None));
        assert_eq!(parts("def x := 1"), some("", Some("def x := 1")));
        assert_eq!(
            parts("import  A.B\nimport C\n\ndef x := 1"),
            some(
                "import A.B\nimport C",
                Some("           \n        \n\ndef x := 1")
            )
        );
        // A comment before the first command is a part of the header.
        assert_eq!(
            parts("-- ä\ndef x := 1"),
            some("", Some("    \ndef x := 1"))
        );
        assert_eq!(
            parts("import A -- c\ndef x := 1"),
            some("import A -- c", Some("             \ndef x := 1"))
        );
        // Lean gives an error for this, so the text must stay.
        assert_eq!(parts("importA"), some("importA", None));
        for text in [
            "module\nimport A",
            "prelude\nimport A",
            "import",
            "\timport A",
        ] {
            assert_eq!(split(text), None, "{text}");
        }
    }
}
