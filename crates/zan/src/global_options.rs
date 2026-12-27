//! A test that each global option has an effect, or is in the list of the
//! options that zan refuses.
//!
//! clap accepts an option that no code reads, and says nothing. So each
//! field of [`GlobalArgs`](zan_cli::GlobalArgs) must be in [`HAS_EFFECT`]
//! or in [`NOT_AVAILABLE`], and the test looks for the code that reads it.

use std::fs;
use std::path::{Path, PathBuf};

use zan_cli::NOT_AVAILABLE;

/// The fields that some command reads.
const HAS_EFFECT: &[&str] = &[
    "quiet",
    "verbose",
    "color",
    "no_progress",
    "json",
    "offline",
    "locked",
    "frozen",
    "directory",
    "project",
    "toolchain",
    "cache_dir",
    "link_mode",
    "jobs",
    "mem",
    "mirror",
    "native_tls",
    "cert",
];

/// `code` reads `field` of the global options: all code has them in a
/// variable `global`, or in `self` in `zan-cli`.
fn reads(code: &str, field: &str) -> bool {
    ["global", "self"].iter().any(|owner| {
        let read = format!("{owner}.{field}");
        code.match_indices(&read).any(|(at, _)| {
            !code[at + read.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        })
    })
}

/// The code of zan that gets the global options, with no comments and no
/// tests.
fn code() -> String {
    let zan = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cli = zan.parent().unwrap().join("zan-cli/src");
    let mut files: Vec<PathBuf> = vec![cli.join("args.rs"), cli.join("settings.rs")];
    crate::hint_commands::sources(&zan.join("src"), &mut files);
    let mut code = String::new();
    for file in files {
        let text = fs::read_to_string(file).unwrap();
        // The tests of a file come at its end.
        for line in text.lines().take_while(|line| *line != "#[cfg(test)]") {
            if !line.trim_start().starts_with("//") {
                code.push_str(line);
                code.push('\n');
            }
        }
    }
    code
}

#[test]
fn each_global_option_has_a_decision() {
    let command = zan_cli::command();
    let fields: Vec<&str> = command
        .get_arguments()
        .map(|arg| arg.get_id().as_str())
        .collect();
    for field in &fields {
        assert!(
            HAS_EFFECT.contains(field) != NOT_AVAILABLE.contains(field),
            "put the global option `{field}` in HAS_EFFECT or in NOT_AVAILABLE, not in both"
        );
    }
    assert_eq!(fields.len(), HAS_EFFECT.len() + NOT_AVAILABLE.len());
}

#[test]
fn the_decisions_agree_with_the_code() {
    let code = code();
    for field in HAS_EFFECT {
        assert!(
            reads(&code, field),
            "no code reads the global option `{field}`: put it in NOT_AVAILABLE"
        );
    }
    for field in NOT_AVAILABLE {
        assert!(
            !reads(&code, field),
            "code reads the global option `{field}`: take it out of NOT_AVAILABLE"
        );
    }
}
