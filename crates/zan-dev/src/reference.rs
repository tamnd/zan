//! `zan-dev reference`: the commands, options and settings of zan as JSON.
//!
//! The website makes its reference pages from this output, so a page says
//! what `--help` says. The tests below make sure that each command and
//! each option has a text, and that the reference has each variable that
//! the code of zan reads.

use std::fs;

use clap::{Arg, ArgAction, Command};
use serde_json::{Value, json};
use zan_cli::AVAILABLE;
use zan_toolchain::{KEYS, ZanToml};

use crate::answers::answers;
use crate::variables::VARIABLES;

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
pub(crate) fn reference() -> Value {
    let mut zan = zan_cli::command();
    zan.build();
    let global: Vec<Value> = shown(&zan).map(option).collect();
    let mut commands = Vec::new();
    add(&zan, "", &mut commands);
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "global": global,
        "commands": commands,
        "variables": variables(&zan),
        "settings": settings(),
    })
}

/// The variables of zan, by name: those of the global options, and those
/// of [`VARIABLES`].
fn variables(zan: &Command) -> Vec<Value> {
    let mut all: Vec<Value> = shown(zan)
        .filter_map(|arg| {
            let takes = arg.get_action().takes_values();
            let value = arg.get_value_names().filter(|_| takes);
            Some(json!({
                "name": arg.get_env()?.to_string_lossy(),
                "value": value.map_or("1", |names| names[0].as_str()),
                "option": arg.get_long().map(|long| format!("--{long}")),
                "help": arg.get_help().map(ToString::to_string),
            }))
        })
        .collect();
    all.extend(VARIABLES.iter().map(|variable| {
        json!({
            "name": variable.name,
            "value": variable.value,
            "option": variable.option,
            "help": variable.help,
        })
    }));
    all.sort_by_key(|variable| variable["name"].to_string());
    all
}

/// The keys of `zan.toml`.
fn settings() -> Vec<Value> {
    KEYS.iter()
        .map(|key| {
            json!({
                "name": key.name,
                "example": key.example,
                "project": key.files.contains(&ZanToml::Project),
                "user": key.files.contains(&ZanToml::User),
                "help": key.help,
            })
        })
        .collect()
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
        "answers": answers(name),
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
    let many = matches!(arg.get_action(), ArgAction::Append | ArgAction::Count)
        || takes && arg.get_num_args().is_some_and(|n| n.max_values() > 1);
    let help = arg.get_long_help().or_else(|| arg.get_help());
    json!({
        "names": names,
        "values": values.unwrap_or_default(),
        "value_optional": takes && arg.get_num_args().is_some_and(|n| n.min_values() == 0),
        "many": many,
        "required": arg.is_required_set(),
        "choices": choices,
        "default": defaults.first(),
        "env": arg.get_env().map(|name| name.to_string_lossy()),
        "help": help.map(ToString::to_string),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::variables::INTERNAL;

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

    /// The names `ZAN_…` in a string of the code of zan.
    fn names_in_the_code() -> BTreeSet<String> {
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let mut dirs: Vec<PathBuf> = fs::read_dir(crates)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| !path.ends_with("zan-dev"))
            .map(|path| path.join("src"))
            .filter(|path| path.is_dir())
            .collect();
        let mut names = BTreeSet::new();
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let text = fs::read_to_string(&path).unwrap();
                    names.extend(
                        text.split('"')
                            .filter(|word| word.len() > 4 && word.starts_with("ZAN_"))
                            .filter(|word| {
                                word.bytes().all(|b| b == b'_' || b.is_ascii_uppercase())
                            })
                            .map(str::to_owned),
                    );
                }
            }
        }
        names
    }

    #[test]
    fn the_reference_has_each_variable_of_the_code() {
        let reference = reference();
        let listed: Vec<&str> = reference["variables"]
            .as_array()
            .unwrap()
            .iter()
            .map(|variable| {
                let help = text(&variable["help"]);
                assert!(!help.is_empty(), "{variable}");
                text(&variable["name"])
            })
            .chain(INTERNAL.iter().map(|(name, _)| *name))
            .collect();
        let once: BTreeSet<String> = listed.iter().map(|name| (*name).to_owned()).collect();
        assert_eq!(once.len(), listed.len(), "a variable is there twice");
        assert_eq!(
            once,
            names_in_the_code(),
            "put a new variable in VARIABLES or, if it is not for users, in INTERNAL"
        );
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
