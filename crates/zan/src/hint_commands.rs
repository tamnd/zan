//! A test that the hints, fixes and messages of all crates name only
//! commands that this version of zan runs.
//!
//! The test reads the source files of the workspace. It looks at each
//! `` `zan ...` `` and `$(zan ...)` in code that is not a comment or a test,
//! and finds the longest command path at its start. A name that is not a
//! command, and a path that is not in [`AVAILABLE`](zan_cli::AVAILABLE), fail
//! the test.

use std::fs;
use std::path::{Path, PathBuf};

use zan_cli::AVAILABLE;

/// The command paths of zan, such as `cache get`, and whether each one has
/// subcommands.
fn paths() -> Vec<(String, bool)> {
    let mut paths = Vec::new();
    let command = zan_cli::command();
    for sub in command.get_subcommands() {
        paths.push((sub.get_name().to_owned(), sub.has_subcommands()));
        for leaf in sub.get_subcommands() {
            assert!(
                !leaf.has_subcommands(),
                "the test reads only two levels of commands"
            );
            let path = format!("{} {}", sub.get_name(), leaf.get_name());
            paths.push((path, false));
        }
    }
    paths
}

/// The Rust files under `dir`.
pub(crate) fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The words after each `` `zan `` and `$(zan ` on a line, up to the closing
/// backtick or parenthesis, or the first word that is not a command name,
/// such as an option or a `{placeholder}`.
fn named(line: &str) -> Vec<Vec<&str>> {
    ["`zan ", "$(zan "]
        .iter()
        .flat_map(|start| line.match_indices(start))
        .map(|(at, start)| {
            let rest = &line[at + start.len()..];
            let inner = rest.split(['`', ')']).next().unwrap_or(rest);
            inner
                .split_whitespace()
                .take_while(|word| {
                    !word.starts_with('-')
                        && word.chars().all(|c| c.is_ascii_lowercase() || c == '-')
                })
                .collect()
        })
        .collect()
}

/// The command path that `words` start with: the longest match.
fn command<'a>(words: &[&str], paths: &'a [(String, bool)]) -> Option<&'a (String, bool)> {
    (1..=words.len().min(2)).rev().find_map(|n| {
        let path = words[..n].join(" ");
        paths.iter().find(|(p, _)| *p == path)
    })
}

/// The text to report when `words` do not start with a command that this
/// version runs.
fn unavailable(words: &[&str], paths: &[(String, bool)]) -> Option<String> {
    match command(words, paths) {
        // Only an option or a `{placeholder}` comes after `zan`.
        None => words.first().map(|word| (*word).to_owned()),
        // `zan pack` runs, and so does `zan pack import`.
        Some((path, true)) if AVAILABLE.contains(&path.as_str()) => None,
        Some((_, true)) if words.len() > 1 => Some(words[..2].join(" ")),
        Some((path, false)) if !AVAILABLE.contains(&path.as_str()) => Some(path.clone()),
        Some(_) => None,
    }
}

#[test]
fn the_list_has_only_real_commands() {
    let paths = paths();
    for name in AVAILABLE {
        assert!(
            paths
                .iter()
                .any(|(path, group)| path == name && (!group || *name == "pack")),
            "`{name}` is not a command of zan"
        );
    }
}

#[test]
fn the_scan_finds_commands_in_hints() {
    let paths = paths();
    let line =
        r#".hint("Run `zan sync`, or `zan cache get --force` or `zan toolchain install {name}`")"#;
    let found: Vec<&str> = named(line)
        .iter()
        .filter_map(|words| command(words, &paths))
        .map(|(path, _)| path.as_str())
        .collect();
    assert_eq!(found, ["sync", "cache get", "toolchain install"]);
    assert_eq!(named("`zan --version`"), [Vec::<&str>::new()]);

    let wrong = |line| named(line).iter().find_map(|w| unavailable(w, &paths));
    let lake = r#"`\"$(zan toolchain which lake)\" exe cache get`"#;
    assert_eq!(wrong(lake), None);
    assert_eq!(wrong("`zan toolchain` and `zan {name}`"), None);
    assert_eq!(wrong("$(zan nope lake)").as_deref(), Some("nope"));
    assert_eq!(wrong("`zan cache nope`").as_deref(), Some("cache nope"));
}

#[test]
fn hints_name_only_available_commands() {
    let paths = paths();
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for entry in fs::read_dir(crates).unwrap() {
        let src = entry.unwrap().path().join("src");
        if src.is_dir() {
            sources(&src, &mut files);
        }
    }
    assert!(files.len() > 50, "found only {} files", files.len());
    let mut wrong = Vec::new();
    // This file names a missing command on purpose.
    files.retain(|file| !file.ends_with("hint_commands.rs"));
    for file in &files {
        let text = fs::read_to_string(file).unwrap();
        for (index, line) in text.lines().enumerate() {
            let code = line.trim_start();
            // The tests of a file come at its end.
            if code.starts_with("#[cfg(test)]") {
                break;
            }
            if code.starts_with("//") {
                continue;
            }
            for words in named(line) {
                if let Some(path) = unavailable(&words, &paths) {
                    wrong.push(format!("{}:{}: `zan {path}`", file.display(), index + 1));
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "these lines name commands that are not available yet:\n{}",
        wrong.join("\n")
    );
}
