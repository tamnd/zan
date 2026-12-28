//! `zan-dev reference`: the commands and options of zan as JSON.
//!
//! The website makes its reference page from this output, so the page says
//! what `--help` says. The test below makes sure that each command and
//! each option has a text.

use std::fs;

use clap::{Arg, ArgAction, Command};
use serde_json::{Value, json};
use zan_cli::AVAILABLE;

/// Write the reference to stdout, or to the file of `--out`.
pub(crate) fn run(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let text = format!("{:#}\n", reference());
    match args {
        [] => print!("{text}"),
        [flag, file] if flag == "--out" => fs::write(file, text)?,
        _ => return Err("usage: zan-dev reference [--out FILE]".into()),
    }
    Ok(())
}

/// All commands that this version runs, in the order of the help.
fn reference() -> Value {
    let mut zan = zan_cli::command();
    zan.build();
    let global: Vec<Value> = shown(&zan).map(option).collect();
    let mut commands = Vec::new();
    add(&zan, "", &mut commands);
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "global": global,
        "commands": commands,
    })
}

/// Add the commands below `parent`. `path` is the name of `parent`, with a
/// space at the end, and empty for zan itself.
fn add(parent: &Command, path: &str, commands: &mut Vec<Value>) {
    for command in parent.get_subcommands() {
        let name = format!("{path}{}", command.get_name());
        if AVAILABLE.contains(&name.as_str()) {
            commands.push(describe(command, &name));
        }
        add(command, &format!("{name} "), commands);
    }
}

fn describe(command: &Command, name: &str) -> Value {
    let own = || shown(command).filter(|arg| !arg.is_global_set());
    let usage = command.clone().render_usage().to_string();
    let help = command.get_long_about().or_else(|| command.get_about());
    json!({
        "name": name,
        "aliases": command.get_visible_aliases().collect::<Vec<_>>(),
        "usage": usage.trim_start_matches("Usage:").trim(),
        "about": command.get_about().map(ToString::to_string),
        "help": help.map(ToString::to_string),
        "arguments": own().filter(|arg| arg.is_positional()).map(option).collect::<Vec<_>>(),
        "options": own().filter(|arg| !arg.is_positional()).map(option).collect::<Vec<_>>(),
    })
}

/// The options that `--help` shows, without `--help` and `--version`.
fn shown(command: &Command) -> impl Iterator<Item = &Arg> {
    command.get_arguments().filter(|arg| {
        !arg.is_hide_set()
            && !matches!(
                arg.get_action(),
                ArgAction::Help | ArgAction::HelpShort | ArgAction::HelpLong | ArgAction::Version
            )
    })
}

fn option(arg: &Arg) -> Value {
    let mut names = Vec::new();
    names.extend(arg.get_short().map(|short| format!("-{short}")));
    names.extend(arg.get_long().map(|long| format!("--{long}")));
    let takes = arg.get_action().takes_values();
    let values = arg
        .get_value_names()
        .filter(|_| takes)
        .map(|names| names.iter().map(ToString::to_string).collect::<Vec<_>>());
    let choices: Vec<Value> = arg
        .get_possible_values()
        .iter()
        .filter(|value| takes && !value.is_hide_set())
        .map(|value| {
            json!({
                "name": value.get_name(),
                "help": value.get_help().map(ToString::to_string),
            })
        })
        .collect();
    let defaults: Vec<_> = arg
        .get_default_values()
        .iter()
        .filter(|_| takes && !arg.is_hide_default_value_set())
        .map(|value| value.to_string_lossy())
        .collect();
    let help = arg.get_long_help().or_else(|| arg.get_help());
    json!({
        "names": names,
        "values": values.unwrap_or_default(),
        "value_optional": takes && arg.get_num_args().is_some_and(|n| n.min_values() == 0),
        "required": arg.is_required_set(),
        "choices": choices,
        "default": defaults.first(),
        "env": arg.get_env().map(|name| name.to_string_lossy()),
        "help": help.map(ToString::to_string),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: &Value) -> &str {
        value.as_str().unwrap_or_default()
    }

    #[test]
    fn each_available_command_is_in_the_reference() {
        let reference = reference();
        let mut names: Vec<&str> = reference["commands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|command| text(&command["name"]))
            .collect();
        let mut available: Vec<&str> = AVAILABLE
            .iter()
            .copied()
            .filter(|name| *name != "help")
            .collect();
        names.retain(|name| *name != "help");
        names.sort_unstable();
        available.sort_unstable();
        assert_eq!(names, available);
    }

    #[test]
    fn each_command_and_option_has_a_text() {
        let reference = reference();
        let mut missing = Vec::new();
        let mut look = |command: &str, options: &Value| {
            for option in options.as_array().unwrap() {
                if text(&option["help"]).is_empty() {
                    missing.push(format!(
                        "{command} {} {}",
                        option["names"], option["values"]
                    ));
                }
            }
        };
        look("zan", &reference["global"]);
        for command in reference["commands"].as_array().unwrap() {
            let name = text(&command["name"]);
            look(name, &command["options"]);
            look(name, &command["arguments"]);
            assert!(!text(&command["about"]).is_empty(), "{name}");
            assert!(text(&command["usage"]).starts_with("zan "), "{command}");
        }
        assert_eq!(missing, Vec::<String>::new());
    }

    #[test]
    fn an_option_has_its_names_and_its_variable() {
        let reference = reference();
        let global = reference["global"].as_array().unwrap();
        let find = |name: &str| {
            global.iter().find(|option| {
                option["names"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|n| n == name)
            })
        };
        let offline = find("--offline").unwrap();
        assert_eq!(offline["env"], "ZAN_OFFLINE");
        assert_eq!(offline["values"], json!([]));
        assert_eq!(offline["choices"], json!([]));
        assert_eq!(find("-C").unwrap()["values"], json!(["DIR"]));
        assert_eq!(find("-C").unwrap()["value_optional"], false);
        let new = &reference["commands"][0];
        assert_eq!(new["name"], "new");
        let options = new["options"].as_array().unwrap();
        let mathlib = options.iter().find(|o| o["names"] == json!(["--mathlib"]));
        assert_eq!(mathlib.unwrap()["value_optional"], true);
        // It has no effect in this version.
        assert_eq!(find("--preview"), None);
    }
}
