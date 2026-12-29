//! `zan-dev promise`: what a script can count on, one fact on each line.
//!
//! From 1.0 on, a command, an option, a variable, a setting or a field of
//! `--json` stays until 2.0. `promise.txt` has these facts for the last
//! release, and a test compares them with the code. A line that is gone is
//! a breaking change. New lines are fine.
//!
//! Each line is a good thing, such as "is never null", so that a change for
//! the worse always takes a line away. Previews are not in the list, and
//! neither are the help texts and the names of values. The lines `error` and
//! `warning` of `--json` are not in the list either, because they are not
//! part of the data of a command.
//!
//! The pull request that raises the version writes the file again.

use std::fs;

use serde_json::Value;
use zan_errors::Code;

use crate::reference::reference;

/// Write the facts to stdout, or to the file of `--out`.
pub(crate) fn run(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let text = facts(&reference()).join("\n") + "\n";
    match args {
        [] => print!("{text}"),
        [flag, file] if flag == "--out" => fs::write(file, text)?,
        _ => return Err("usage: zan-dev promise [--out FILE]".into()),
    }
    Ok(())
}

/// The facts of a reference, after a line with its version.
fn facts(reference: &Value) -> Vec<String> {
    let mut lines = vec![format!("zan {}", text(&reference["version"]))];
    for option in list(&reference["global"]) {
        option_facts("zan", option, &mut lines);
    }
    for command in list(&reference["commands"]) {
        if !is_preview(&command["about"]) {
            command_facts(command, &mut lines);
        }
    }
    for variable in list(&reference["variables"]) {
        lines.push(format!("variable {}", text(&variable["name"])));
    }
    for setting in list(&reference["settings"]) {
        for (key, place) in [("project", "a project"), ("user", "the user")] {
            if setting[key] == true {
                lines.push(format!("setting {} of {place}", text(&setting["name"])));
            }
        }
    }
    for code in Code::ALL {
        lines.push(format!("code {} {code:?}", code.as_str()));
    }
    lines
}

fn command_facts(command: &Value, lines: &mut Vec<String>) {
    let name = text(&command["name"]);
    lines.push(format!("command {name}"));
    for alias in list(&command["aliases"]) {
        lines.push(format!("command {name}: also {}", text(alias)));
    }
    let arguments = list(&command["arguments"]);
    let options = list(&command["options"]);
    // A new argument that must be there changes this line.
    let needs: Vec<String> = arguments
        .iter()
        .chain(options)
        .filter(|arg| arg["required"] == true)
        .map(last_name)
        .collect();
    let needs = if needs.is_empty() {
        "nothing".to_owned()
    } else {
        needs.join(" ")
    };
    lines.push(format!("command {name}: needs {needs}"));
    for (at, argument) in arguments.iter().enumerate() {
        let what = format!("argument {name} {}", at + 1);
        lines.push(what.clone());
        value_facts(&what, argument, lines);
    }
    for option in options {
        option_facts(name, option, lines);
    }
    // `null` is a command that writes no result line.
    if let Some(answers) = command["answers"].as_array() {
        lines.push(format!("json {name}: a result line"));
        for answer in answers {
            answer_facts(name, answer, lines);
        }
    }
}

fn option_facts(command: &str, option: &Value, lines: &mut Vec<String>) {
    for name in list(&option["names"]) {
        lines.push(format!("option {command} {}", text(name)));
    }
    let what = format!("option {command} {}", last_name(option));
    let takes = !list(&option["values"]).is_empty();
    let value = match (takes, option["value_optional"] == true) {
        (false, _) => "no value",
        (true, false) => "a value",
        (true, true) => "a value or none",
    };
    lines.push(format!("{what}: {value}"));
    value_facts(&what, option, lines);
}

/// The facts about the values of an option or an argument.
fn value_facts(what: &str, arg: &Value, lines: &mut Vec<String>) {
    if arg["many"] == true {
        lines.push(format!("{what}: more than once"));
    }
    if let Some(default) = arg["default"].as_str() {
        lines.push(format!("{what}: \"{default}\" if it is left out"));
    }
    if let Some(env) = arg["env"].as_str() {
        lines.push(format!("{what}: also from {env}"));
    }
    for choice in list(&arg["choices"]) {
        if !is_preview(&choice["help"]) {
            lines.push(format!("{what}: can be \"{}\"", text(&choice["name"])));
        }
    }
}

fn answer_facts(command: &str, answer: &Value, lines: &mut Vec<String>) {
    let what = match answer["with"].as_str() {
        Some(with) => format!("json {command} ({with})"),
        None => format!("json {command}"),
    };
    lines.push(format!("{what}: data is {}", text(&answer["data"]["type"])));
    if answer["null"].is_null() {
        lines.push(format!("{what}: data is never null after a success"));
    }
    field_facts(&what, "data", &answer["data"], lines);
    for field in list(&answer["beside"]) {
        one_field(&what, "", field, lines);
    }
}

/// The facts about the fields and the choices of a value at `at`.
fn field_facts(what: &str, at: &str, value: &Value, lines: &mut Vec<String>) {
    for choice in list(&value["choices"]) {
        lines.push(format!("{what}: {at} can be \"{}\"", text(choice)));
    }
    let item = if text(&value["type"]).starts_with("list") {
        "[]."
    } else {
        "."
    };
    for field in list(&value["fields"]) {
        one_field(what, &format!("{at}{item}"), field, lines);
    }
}

fn one_field(what: &str, before: &str, field: &Value, lines: &mut Vec<String>) {
    let at = format!("{before}{}", text(&field["name"]));
    lines.push(format!("{what}: {at} is {}", text(&field["type"])));
    if field["null"] == false {
        lines.push(format!("{what}: {at} is never null"));
    }
    if field["when"].is_null() {
        lines.push(format!("{what}: {at} is always there"));
    }
    field_facts(what, &at, field, lines);
}

/// The long name of an option, or the name of the value of an argument.
fn last_name(arg: &Value) -> String {
    let names = list(&arg["names"]);
    let name = names.last().or_else(|| list(&arg["values"]).first());
    name.map_or_default(text).to_owned()
}

/// The help says that this is a preview.
fn is_preview(help: &Value) -> bool {
    let help = text(help);
    help.contains("(preview)") || help.contains("This is a preview")
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// The facts of the last release.
    const PROMISE: &str = include_str!("../promise.txt");

    /// Lines of the last release that are gone on purpose, each with the
    /// reason. The changelog must have the change, and after 1.0 only a
    /// change that breaks no script can be here.
    const GONE: &[(&str, &str)] = &[];

    #[test]
    fn a_new_zan_does_what_the_last_release_did() {
        let mut promise = PROMISE.lines();
        assert_eq!(
            promise.next(),
            Some(concat!("zan ", env!("CARGO_PKG_VERSION"))),
            "write the file again: cargo run -p zan-dev -- promise --out crates/zan-dev/promise.txt"
        );
        let now = facts(&reference());
        let gone: Vec<&str> = promise
            .filter(|line| !now.iter().any(|fact| fact == line))
            .collect();
        let known: Vec<&str> = GONE.iter().map(|(line, _)| *line).collect();
        assert_eq!(
            gone, known,
            "these facts of the last release are not true now. This breaks scripts"
        );
    }

    #[test]
    fn a_change_for_the_worse_takes_a_line_away() {
        let zan = |command: Value| facts(&json!({ "version": "1.0.0", "commands": [command] }));
        let field = json!({ "name": "size", "type": "number", "null": false, "when": null });
        let old = json!({
            "name": "size",
            "about": "Show the size",
            "arguments": [{ "names": [], "values": ["DIR"], "required": false, "many": true }],
            "options": [{
                "names": ["-u", "--unit"],
                "values": ["UNIT"],
                "value_optional": true,
                "default": "MiB",
                "choices": [{ "name": "MiB", "help": "" }, { "name": "x", "help": "This is a preview" }],
            }],
            "answers": [{ "with": null, "null": null, "data": { "type": "object", "fields": [field] } }],
        });
        let before = zan(old.clone());
        let gone = |pointer: &str, value: Value| {
            let mut new = old.clone();
            *new.pointer_mut(pointer).unwrap() = value;
            let now = zan(new);
            before
                .iter()
                .filter(|line| !now.contains(line))
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(
            gone("/options/0/names", json!(["--unit"])),
            ["option size -u"]
        );
        assert_eq!(
            gone("/options/0/value_optional", json!(false)),
            ["option size --unit: a value or none"]
        );
        assert_eq!(
            gone("/options/0/default", json!("KiB")),
            ["option size --unit: \"MiB\" if it is left out"]
        );
        assert_eq!(
            gone("/arguments/0/required", json!(true)),
            ["command size: needs nothing"]
        );
        assert_eq!(
            gone("/arguments/0/many", json!(false)),
            ["argument size 1: more than once"]
        );
        let at = "/answers/0/data/fields/0";
        assert_eq!(
            gone(&format!("{at}/null"), json!(true)),
            ["json size: data.size is never null"]
        );
        assert_eq!(
            gone(&format!("{at}/when"), json!("zan knows it")),
            ["json size: data.size is always there"]
        );
        assert_eq!(gone(&format!("{at}/name"), json!("bytes")).len(), 3);
        assert_eq!(gone("/answers", Value::Null).len(), 6);
        // A preview can go away.
        assert_eq!(
            gone("/options/0/choices/1", json!({ "name": "MiB" })),
            Vec::<String>::new()
        );
        assert!(!before.iter().any(|line| line.contains("\"x\"")));
    }
}
