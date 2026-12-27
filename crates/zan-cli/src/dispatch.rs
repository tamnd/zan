//! Dispatch on the program name and the `+toolchain` argument.
//!
//! zan installs one binary under many names (hard links). The file stem of
//! `argv[0]` selects the behaviour, before clap runs, so that the proxies do
//! not pay for argument parsing.

use std::ffi::{OsStr, OsString};
use std::path::Path;

use clap::{Arg, CommandFactory as _};

use crate::args::Cli;

/// The behaviour that the program name selects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Personality {
    /// The zan CLI.
    Zan,
    /// `zanx <tool>`, the same as `zan tool run <tool> --`.
    Zanx,
    /// The `lake` proxy.
    Lake,
    /// The elan-compatible CLI.
    Elan,
    /// A proxy for a program in the toolchain, for example `lean`.
    Proxy(String),
}

impl Personality {
    /// Selects the behaviour from `argv[0]`.
    ///
    /// The file stem is used, so `lean.exe` and `/usr/bin/lean` are both
    /// `lean`. A stem that starts with `zan` (for example `zan-dev`) is the
    /// zan CLI, so that a renamed development build still works.
    ///
    /// A stem that starts with `.zan-new-` is the zan CLI too. `zan self
    /// update` writes the new binary as `.zan-new-<pid>` and runs it with
    /// `--version` before it replaces the old binary. zan 0.0.3 does this,
    /// so the release that it installs must answer to that name.
    pub fn from_argv0(argv0: &OsStr) -> Self {
        let Some(stem) = Path::new(argv0).file_stem().and_then(OsStr::to_str) else {
            return Self::Zan;
        };
        let stem = if cfg!(windows) {
            stem.to_ascii_lowercase()
        } else {
            stem.to_owned()
        };
        match stem.as_str() {
            "zanx" => Self::Zanx,
            "lake" => Self::Lake,
            "elan" => Self::Elan,
            "" => Self::Zan,
            s if s.starts_with("zan") || s.starts_with(".zan-new-") => Self::Zan,
            _ => Self::Proxy(stem),
        }
    }
}

/// An error in a `+toolchain` argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverrideError {
    /// The argument is only `+`.
    Empty,
    /// The argument is not valid UTF-8.
    NotUtf8,
}

/// Removes a `+<toolchain>` argument from the first position after the
/// program name and returns the toolchain name. This is the elan rule: only
/// the first argument can be an override.
pub fn take_toolchain_override(args: &mut Vec<OsString>) -> Result<Option<String>, OverrideError> {
    let Some(first) = args.get(1) else {
        return Ok(None);
    };
    let Some(text) = first.to_str() else {
        return if first.as_encoded_bytes().first() == Some(&b'+') {
            Err(OverrideError::NotUtf8)
        } else {
            Ok(None)
        };
    };
    let Some(name) = text.strip_prefix('+') else {
        return Ok(None);
    };
    if name.is_empty() {
        return Err(OverrideError::Empty);
    }
    let name = name.to_owned();
    args.remove(1);
    Ok(Some(name))
}

/// Rewrites `zanx [options] <tool> [args]` as
/// `zan tool run [options] <tool> -- [args]`, and `zanx +<toolchain> <tool>`
/// as `zan +<toolchain> tool run <tool> --`.
pub fn zanx_to_zan(args: Vec<OsString>) -> Vec<OsString> {
    let mut iter = args.into_iter().skip(1).peekable();
    let mut out: Vec<OsString> = vec!["zan".into()];
    out.extend(iter.next_if(|arg| arg.as_encoded_bytes().first() == Some(&b'+')));
    out.extend(["tool".into(), "run".into()]);
    let mut options = None;
    while let Some(option) = iter.next_if(|arg| arg.as_encoded_bytes().first() == Some(&b'-')) {
        if option == "--" {
            break;
        }
        let value = takes_next(options.get_or_insert_with(tool_run_options), &option);
        out.push(option);
        if value {
            out.extend(iter.next());
        }
    }
    if let Some(tool) = iter.next() {
        out.push(tool);
        out.push("--".into());
        out.extend(iter);
    }
    out
}

/// The options of `zan tool run`, with the options for all commands.
fn tool_run_options() -> Vec<Arg> {
    let mut zan = Cli::command();
    zan.build();
    zan.find_subcommand("tool")
        .and_then(|tool| tool.find_subcommand("run"))
        .map_or_default(|run| run.get_arguments().cloned().collect())
}

/// Whether the value of `option` is the next word: `--exe NAME` or `-C DIR`,
/// but not `--exe=NAME` or `-CDIR`.
fn takes_next(options: &[Arg], option: &OsStr) -> bool {
    let Some(text) = option.to_str() else {
        return false;
    };
    let takes = |arg: &Arg| arg.get_action().takes_values();
    if let Some(long) = text.strip_prefix("--") {
        return options
            .iter()
            .any(|o| o.get_long() == Some(long) && takes(o));
    }
    let mut letters = text.chars().skip(1);
    while let Some(letter) = letters.next() {
        if options
            .iter()
            .any(|o| o.get_short() == Some(letter) && takes(o))
        {
            return letters.next().is_none();
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Personality {
        Personality::from_argv0(OsStr::new(s))
    }

    fn args(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    #[test]
    fn names() {
        assert_eq!(p("zan"), Personality::Zan);
        assert_eq!(p("/home/a/.local/bin/zan"), Personality::Zan);
        assert_eq!(p("zan-dev"), Personality::Zan);
        assert_eq!(p("zanx"), Personality::Zanx);
        assert_eq!(p("lake"), Personality::Lake);
        assert_eq!(p("elan"), Personality::Elan);
        assert_eq!(p("lean"), Personality::Proxy("lean".into()));
        assert_eq!(p("lean.exe"), Personality::Proxy("lean".into()));
        assert_eq!(
            p("/x/leanchecker"),
            Personality::Proxy("leanchecker".into())
        );
        assert_eq!(p(""), Personality::Zan);
    }

    #[test]
    fn the_new_binary_of_an_update_is_zan() {
        assert_eq!(p("/home/a/.local/bin/.zan-new-4242"), Personality::Zan);
        assert_eq!(p(".zan-new-4242.exe"), Personality::Zan);
        assert_eq!(p(".lean"), Personality::Proxy(".lean".into()));
        assert_eq!(p(".zan-old-1"), Personality::Proxy(".zan-old-1".into()));
    }

    #[test]
    fn toolchain_override() {
        let mut a = args(&["lean", "+v4.21.0", "--version"]);
        assert_eq!(take_toolchain_override(&mut a), Ok(Some("v4.21.0".into())));
        assert_eq!(a, args(&["lean", "--version"]));

        let mut a = args(&["lean", "--version", "+v4.21.0"]);
        assert_eq!(take_toolchain_override(&mut a), Ok(None));
        assert_eq!(a.len(), 3);

        let mut a = args(&["lean", "+"]);
        assert_eq!(take_toolchain_override(&mut a), Err(OverrideError::Empty));

        let mut a = args(&["lean"]);
        assert_eq!(take_toolchain_override(&mut a), Ok(None));
    }

    #[test]
    fn zanx() {
        assert_eq!(
            zanx_to_zan(args(&["zanx", "repl", "-x", "--y"])),
            args(&["zan", "tool", "run", "repl", "--", "-x", "--y"])
        );
        assert_eq!(
            zanx_to_zan(args(&["zanx", "+v4.36.0", "repl", "+x"])),
            args(&["zan", "+v4.36.0", "tool", "run", "repl", "--", "+x"])
        );
        assert_eq!(zanx_to_zan(args(&["zanx"])), args(&["zan", "tool", "run"]));
    }

    #[test]
    fn zanx_with_options_before_the_tool() {
        for (given, options) in [
            (&["--yes"][..], &["--yes"][..]),
            (&["-y", "--exe", "x"], &["-y", "--exe", "x"]),
            (&["--exe=x"], &["--exe=x"]),
            (&["--offline", "-C", "dir"], &["--offline", "-C", "dir"]),
            (&["-Cdir"], &["-Cdir"]),
            (&["-qyC", "dir"], &["-qyC", "dir"]),
            (&["--color", "never", "-q"], &["--color", "never", "-q"]),
            (&["--exe", "-x", "--"], &["--exe", "-x"]),
            (&["--no-such-option"], &["--no-such-option"]),
        ] {
            assert_eq!(
                zanx_to_zan(args(&[&["zanx"], given, &["a/b", "-x", "--yes"]].concat())),
                args(
                    &[
                        &["zan", "tool", "run"],
                        options,
                        &["a/b", "--", "-x", "--yes"]
                    ]
                    .concat()
                )
            );
        }
        for only in ["--help", "--version", "-h"] {
            assert_eq!(
                zanx_to_zan(args(&["zanx", only])),
                args(&["zan", "tool", "run", only])
            );
        }
    }
}
