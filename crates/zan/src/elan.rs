//! The `elan` proxy: the commands of elan that editors run.
//!
//! vscode-lean4 runs `elan --version`, `elan dump-state` and
//! `elan toolchain gc --json`, and reads the output. zan writes the same
//! output as elan 4.5.0, from the toolchains and the settings of zan and
//! elan. `elan which` maps to `zan toolchain which`. For the other commands
//! of elan, the proxy writes an error with the zan command to use.

use std::ffi::OsString;
use std::io::{self, Write};
use std::process::ExitCode;

use zan_cli::args::GlobalArgs;
use zan_errors::{Diagnostic, Exit};
use zan_output::Style;
use zan_toolchain::elan::{ELAN_COMPAT_VERSION, Gc, StateDump};
use zan_toolchain::{Request, Settings};

use crate::toolchain::Context;
use crate::{Output, VERSION, active, usage_error};

const HELP: &str = "\
zan's elan proxy

zan runs a small set of elan commands, with the output of elan 4.5.0.

Usage: elan <COMMAND>

Commands:
  dump-state [--no-net]    Write the state of the toolchains as JSON
  toolchain gc --json      Write the used and unused toolchains as JSON
  which <COMMAND>          Write the path of a program in the active toolchain

Options:
  -h, --help       Write this help
  -V, --version    Write the version of elan that zan copies

Run `zan --help` for the commands of zan.
";

/// Run `elan` with the arguments `args`. `args[0]` is the program name.
pub(crate) fn run(args: &[OsString]) -> ExitCode {
    let mut words = Vec::new();
    for arg in args.iter().skip(1) {
        let Some(word) = arg.to_str() else {
            return usage_error("an argument is not valid UTF-8");
        };
        // elan's `--verbose` changes only the log on stderr.
        if words.is_empty() && (word == "-v" || word == "--verbose") {
            continue;
        }
        words.push(word);
    }
    match words.as_slice() {
        [] => {
            let _ = io::stderr().lock().write_all(HELP.as_bytes());
            Exit::Usage.into()
        }
        ["-V" | "--version", ..] => {
            write_out(&format!("elan {ELAN_COMPAT_VERSION} (zan {VERSION})\n"))
        }
        ["-h" | "--help" | "help", ..] => write_out(HELP),
        ["dump-state", rest @ ..] => {
            if let Some(flag) = rest.iter().find(|w| **w != "--no-net") {
                return unexpected("dump-state", flag);
            }
            dump_state(!rest.is_empty())
        }
        ["toolchain", "gc", rest @ ..] => {
            if let Some(flag) = rest.iter().find(|w| !matches!(**w, "--json" | "--delete")) {
                return unexpected("toolchain gc", flag);
            }
            if rest.contains(&"--delete") || !rest.contains(&"--json") {
                return not_handled(
                    "toolchain gc",
                    "run `elan toolchain gc --json` to see the unused toolchains, \
                     then `zan toolchain uninstall <toolchain>`",
                );
            }
            gc()
        }
        ["which", tool] if !tool.starts_with('-') => {
            let global = GlobalArgs::default();
            let out = Output::new(&global);
            out.finish(active::which(tool, &global, &out))
        }
        ["which", ..] => usage_error("`elan which` takes one program name"),
        [command, rest @ ..] => match hint(command, rest) {
            Some(hint) => {
                let path = match (*command, rest.first()) {
                    ("toolchain" | "override" | "self", Some(sub)) => format!("{command} {sub}"),
                    _ => (*command).to_owned(),
                };
                not_handled(&path, &hint)
            }
            None => usage_error(&format!(
                "`{command}` is not an elan command. Run `elan --help` for the commands"
            )),
        },
    }
}

/// The zan command for an elan command that the proxy does not run, or
/// `None` if `command` is not an elan command.
fn hint(command: &str, rest: &[&str]) -> Option<String> {
    let zan = |c: &str| format!("run `zan {c}` instead");
    let hint = match (command, rest.first().copied()) {
        ("show", _) => zan("toolchain show"),
        ("default", _) => zan("toolchain default <toolchain>"),
        ("override", Some("unset" | "remove")) => zan("toolchain pin --override --unset"),
        ("override", _) => zan("toolchain pin --override <toolchain>"),
        ("install", _) | ("toolchain", Some("install")) => zan("toolchain install <toolchain>"),
        ("uninstall", _) | ("toolchain", Some("uninstall" | "remove")) => {
            zan("toolchain uninstall <toolchain>")
        }
        ("toolchain", Some("list")) => zan("toolchain list"),
        ("run" | "self" | "completions" | "toolchain", _) => {
            "run `zan --help` for the commands of zan".to_owned()
        }
        _ => return None,
    };
    Some(hint)
}

/// `elan dump-state`: the state as pretty JSON, with no newline at the end.
fn dump_state(no_net: bool) -> ExitCode {
    json_command(|cx, request, settings| {
        StateDump::new(request, &cx.dirs, settings, cx.catalogue(), no_net).map(|d| d.to_text())
    })
}

/// `elan toolchain gc --json`: the used and unused toolchains.
fn gc() -> ExitCode {
    json_command(|cx, request, settings| {
        Gc::new(request, &cx.dirs, settings, cx.catalogue()).map(|gc| gc.to_text())
    })
}

/// Load the settings, make the text with `make` and write it to stdout.
fn json_command(
    make: impl FnOnce(&Context, &Request<'_>, &Settings) -> Result<String, zan_toolchain::Error>,
) -> ExitCode {
    let global = GlobalArgs::default();
    let out = Output::new(&global);
    let text = (|| -> Result<String, Diagnostic> {
        let cx = Context::new(&global)?;
        let settings = Settings::load(&cx.dirs).map_err(|e| e.to_diagnostic())?;
        let zan_toolchain = std::env::var("ZAN_TOOLCHAIN").ok();
        let elan_toolchain = std::env::var("ELAN_TOOLCHAIN").ok();
        let request = Request {
            argument: None,
            zan_toolchain: zan_toolchain.as_deref(),
            elan_toolchain: elan_toolchain.as_deref(),
            cwd: &cx.cwd,
        };
        make(&cx, &request, &settings).map_err(|e| e.to_diagnostic())
    })();
    match text {
        Ok(text) => write_out(&text),
        Err(diagnostic) => out.finish(Err(diagnostic)),
    }
}

fn write_out(text: &str) -> ExitCode {
    let mut stdout = io::stdout().lock();
    match stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.flush())
    {
        Ok(()) => Exit::Success.into(),
        Err(_) => Exit::Failure.into(),
    }
}

fn unexpected(command: &str, flag: &str) -> ExitCode {
    usage_error(&format!(
        "`elan {command}` in zan's elan proxy does not take `{flag}`"
    ))
}

/// Write an error for an elan command that the proxy does not run.
fn not_handled(command: &str, hint: &str) -> ExitCode {
    let global = GlobalArgs::default();
    let out = Output::new(&global);
    let label = out.painter.paint(Style::Error, "error");
    let hint_label = out.painter.paint(Style::Hint, "hint");
    let hint = out.painter.paint_code_spans(hint);
    let _ = writeln!(
        io::stderr().lock(),
        "{label}: zan's elan proxy does not run `elan {command}`\n{hint_label}: {hint}"
    );
    Exit::Failure.into()
}
