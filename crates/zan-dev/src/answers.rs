//! The `data` of each command with `--json`, for the reference.

use serde_json::{Value, json};
use zan_cli::data::{ANSWERS, Answer, Field, Kind, OWN_STDOUT};

/// The answers of a command: what `data` can be in its `result` line.
/// `null` if the command writes no such line. The list is empty if `data`
/// is always `null`.
pub(crate) fn answers(command: &str) -> Value {
    if OWN_STDOUT.contains(&command) {
        return Value::Null;
    }
    let own = ANSWERS.iter().filter(|answer| answer.command == command);
    own.map(answer).collect()
}

fn answer(answer: &Answer) -> Value {
    let mut data = kind(answer.data);
    if let Some(all) = data["fields"].as_array_mut() {
        all.extend(answer.more.iter().map(field));
    }
    json!({
        "with": answer.with,
        "null": answer.null,
        "data": data,
        "beside": fields(answer.beside),
    })
}

fn fields(fields: &[Field]) -> Value {
    fields.iter().map(field).collect()
}

fn field(field: &Field) -> Value {
    let mut value = kind(field.kind);
    value["name"] = field.name.into();
    value["null"] = field.null.into();
    value["when"] = field.when.into();
    value["help"] = field.help.into();
    value
}

/// The type in words. If there are objects in it, `fields` has their
/// fields, and `choices` has the possible texts.
fn kind(this: Kind) -> Value {
    let mut inner = this;
    while let Kind::List(of) = inner {
        inner = *of;
    }
    let choices: &[&str] = match inner {
        Kind::Choice(choices) => choices,
        _ => &[],
    };
    let below = match inner {
        Kind::Object(below) => fields(below),
        _ => json!([]),
    };
    json!({ "type": this.to_string(), "choices": choices, "fields": below })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_has_its_fields_and_their_types() {
        let list = answers("toolchain list");
        let toolchains = &list[0]["data"]["fields"][0];
        assert_eq!(toolchains["name"], "toolchains");
        assert_eq!(toolchains["type"], "list of objects");
        assert_eq!(toolchains["fields"][2]["choices"], json!(["zan", "elan"]));
        assert_eq!(toolchains["fields"][3]["when"], "zan measured it");
        // The fields of `cache prune` are in two lists.
        let prune = answers("cache prune");
        let prune = prune[0]["data"]["fields"].as_array().unwrap();
        assert!(prune.iter().any(|field| field["name"] == "objects"));
        assert!(prune.iter().any(|field| field["name"] == "dry_run"));
        assert_eq!(answers("doctor")[0]["data"]["type"], "list of objects");
        assert_eq!(answers("doctor")[0]["beside"][0]["name"], "summary");
        assert_eq!(answers("watch"), json!([]));
        assert_eq!(answers("pool"), Value::Null);
    }
}
