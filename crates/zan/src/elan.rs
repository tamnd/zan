//! The `elan` proxy: the commands of elan that editors and people run.
//!
//! vscode-lean4 runs `elan --version`, `elan dump-state` and
//! `elan toolchain gc --json`, and reads the output. zan writes the same
//! output as elan 4.5.0, from the toolchains and the settings of zan and
//! elan. `elan show`, `elan toolchain list`, `elan default` and
//! `elan override` also give the output of elan 4.5.0. `elan default` and
//! `elan override` change elan's `settings.toml` as elan does: the user
//! asked elan to change it. `elan which` maps to `zan toolchain which`. For
//! the other commands of elan, the proxy writes an error with the zan
//! command to use.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use zan_cli::args::GlobalArgs;
use zan_errors::{Diagnostic, Exit};
use zan_output::Style;
use zan_toolchain::elan::settings::{ElanSettings, override_key};
use zan_toolchain::elan::{ELAN_COMPAT_VERSION, Gc, Net, StateDump};
use zan_toolchain::{Request, Settings};

use crate::toolchain::Context;
use crate::{Output, VERSION, active, usage_error};

const HELP: &str = "\
zan's elan proxy

zan runs a small set of elan commands, with the output of elan 4.5.0.

Usage: elan <COMMAND>

Commands:
  show                     Write the installed and the active toolchains
  default <TOOLCHAIN>      Set the default toolchain in elan's settings
  toolchain list           Write the installed toolchains
  toolchain gc --json      Write the used and unused toolchains as JSON
  override list            Write the directory overrides of elan
  override set <TOOLCHAIN> Set the override for the current directory
  override unset           Remove the override for the current directory
  dump-state [--no-net]    Write the state of the toolchains as JSON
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
        ["show"] => command(|cx, request, settings| {
            zan_toolchain::elan::show(request, &cx.dirs, settings, cx.catalogue())
                .map(Reply::text)
                .map_err(|e| e.to_diagnostic())
        }),
        ["show", flag, ..] => unexpected("show", flag),
        ["default", name] if !name.starts_with('-') => {
            command(|cx, _, settings| set_default(cx, settings, name))
        }
        ["default", ..] => usage_error("`elan default` takes one toolchain name"),
        ["toolchain", "list"] => command(|cx, _, _| {
            zan_toolchain::elan::toolchain_list(&cx.dirs)
                .map(Reply::text)
                .map_err(|e| e.to_diagnostic())
        }),
        ["toolchain", "list", flag, ..] => unexpected("toolchain list", flag),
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
        ["override", "list"] => command(|cx, _, _| list_overrides(cx)),
        ["override", "list", flag, ..] => unexpected("override list", flag),
        ["override", "set" | "add", name] if !name.starts_with('-') => {
            command(|cx, _, settings| set_override(cx, settings, name))
        }
        ["override", "set" | "add", ..] => {
            usage_error("`elan override set` takes one toolchain name")
        }
        ["override", "unset" | "remove", rest @ ..] => match unset_args(rest) {
            Ok(args) => command(|cx, _, _| unset_override(cx, &args)),
            Err(code) => code,
        },
        ["override", ..] => {
            usage_error("`elan override` takes `list`, `set <toolchain>` or `unset`")
        }
        ["which", tool] if !tool.starts_with('-') => {
            let global = GlobalArgs::from_env();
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
        ("install", _) | ("toolchain", Some("install")) => zan("toolchain install <toolchain>"),
        ("uninstall", _) | ("toolchain", Some("uninstall" | "remove")) => {
            zan("toolchain uninstall <toolchain>")
        }
        ("run" | "self" | "completions" | "toolchain", _) => {
            "run `zan --help` for the commands of zan".to_owned()
        }
        _ => return None,
    };
    Some(hint)
}

/// `elan dump-state`: the state as pretty JSON, with no newline at the end.
fn dump_state(no_net: bool) -> ExitCode {
    command(|cx, request, settings| {
        let net = Net {
            no_net,
            offline: cx.offline,
        };
        StateDump::new(request, &cx.dirs, settings, cx.catalogue(), net)
            .map(|d| Reply::text(d.to_text()))
            .map_err(|e| e.to_diagnostic())
    })
}

/// `elan toolchain gc --json`: the used and unused toolchains.
fn gc() -> ExitCode {
    command(|cx, request, settings| {
        Gc::new(request, &cx.dirs, settings, cx.catalogue(), cx.offline)
            .map(|gc| Reply::text(gc.to_text()))
            .map_err(|e| e.to_diagnostic())
    })
}

/// What a command writes: the text for stdout, then the `info:` lines and
/// the `warning:` lines for stderr.
#[derive(Debug, Default)]
struct Reply {
    stdout: String,
    info: Vec<String>,
    warnings: Vec<String>,
}

impl Reply {
    fn text(stdout: String) -> Self {
        Self {
            stdout,
            ..Self::default()
        }
    }
}

/// Load the settings, run `make` and write its reply.
fn command(
    make: impl FnOnce(&Context, &Request<'_>, &Settings) -> Result<Reply, Diagnostic>,
) -> ExitCode {
    let global = GlobalArgs::from_env();
    let out = Output::new(&global);
    let reply = (|| -> Result<Reply, Diagnostic> {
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
        make(&cx, &request, &settings)
    })();
    let reply = match reply {
        Ok(reply) => reply,
        Err(diagnostic) => return out.finish(Err(diagnostic)),
    };
    let code = write_out(&reply.stdout);
    let mut stderr = io::stderr().lock();
    // elan writes `info: ` in bold on a terminal.
    let info = out.painter.paint(Style::Bold, "info:");
    for line in &reply.info {
        let _ = writeln!(stderr, "{info} {line}");
    }
    let warning = out.painter.paint(Style::Warning, "warning");
    for line in &reply.warnings {
        let line = out.painter.paint_code_spans(line);
        let _ = writeln!(stderr, "{warning}: {line}");
    }
    code
}

/// The path of elan's `settings.toml`.
fn settings_path(cx: &Context) -> Result<PathBuf, Diagnostic> {
    cx.dirs
        .elan_settings()
        .ok_or_else(|| zan_toolchain::Error::NoHome("ELAN_HOME").to_diagnostic())
}

/// `elan default <toolchain>`. As elan does, the proxy checks the name, and
/// writes it as the user gave it. It does not install the toolchain: elan
/// installs it on first use, and zan does too.
fn set_default(cx: &Context, settings: &Settings, name: &str) -> Result<Reply, Diagnostic> {
    zan_toolchain::parse_in(name, &cx.cwd, &cx.dirs).map_err(|e| e.to_diagnostic())?;
    let path = settings_path(cx)?;
    let mut file = ElanSettings::read_or_create(&path).map_err(|e| e.to_diagnostic())?;
    file.default_toolchain = Some(name.to_owned());
    file.write(&path).map_err(|e| e.to_diagnostic())?;
    let mut reply = Reply::default();
    reply
        .info
        .push(format!("default toolchain set to '{name}'"));
    if let Some(zan) = &settings.zan_default {
        reply.warnings.push(format!(
            "the default toolchain of zan, `{zan}`, comes first. \
             Run `zan toolchain default none` to use the default of elan"
        ));
    }
    Ok(reply)
}

/// `elan override set <toolchain>`. As elan does, the proxy resolves a
/// channel and writes the release. It does not install the toolchain.
fn set_override(cx: &Context, settings: &Settings, name: &str) -> Result<Reply, Diagnostic> {
    let resolved = zan_toolchain::elan::lookup(name, &cx.cwd, &cx.dirs, cx.catalogue())
        .map_err(|e| e.to_diagnostic())?
        .to_string();
    let path = settings_path(cx)?;
    let mut file = ElanSettings::read_or_create(&path).map_err(|e| e.to_diagnostic())?;
    file.add_override(&cx.cwd, &resolved);
    file.write(&path).map_err(|e| e.to_diagnostic())?;
    let mut reply = Reply::default();
    reply.info.push(format!(
        "override toolchain for '{}' set to '{resolved}'",
        cx.cwd.display()
    ));
    if let Some(zan) = settings.zan_overrides.get(&override_key(&cx.cwd)) {
        reply.warnings.push(format!(
            "the override of zan for this directory, `{zan}`, comes first. \
             Run `zan toolchain pin --override --unset` to use the override of elan"
        ));
    }
    Ok(reply)
}

/// The arguments of `elan override unset`.
#[derive(Debug, Default)]
struct UnsetArgs {
    path: Option<String>,
    nonexistent: bool,
}

fn unset_args(rest: &[&str]) -> Result<UnsetArgs, ExitCode> {
    let mut args = UnsetArgs::default();
    let mut words = rest.iter();
    while let Some(word) = words.next() {
        match *word {
            "--nonexistent" => args.nonexistent = true,
            "--path" => match words.next() {
                Some(path) => args.path = Some((*path).to_owned()),
                None => return Err(usage_error("`--path` takes a directory")),
            },
            word => match word.strip_prefix("--path=") {
                Some(path) => args.path = Some(path.to_owned()),
                None => return Err(unexpected("override unset", word)),
            },
        }
    }
    Ok(args)
}

/// `elan override unset`: remove the override of the current directory,
/// of `--path`, or of each directory that does not exist.
fn unset_override(cx: &Context, args: &UnsetArgs) -> Result<Reply, Diagnostic> {
    let path = settings_path(cx)?;
    let mut file = ElanSettings::read_or_create(&path).map_err(|e| e.to_diagnostic())?;
    let mut reply = Reply::default();
    let dirs: Vec<String> = if args.nonexistent {
        let list: Vec<String> = file
            .overrides
            .keys()
            .filter(|k| !Path::new(k).is_dir())
            .cloned()
            .collect();
        if list.is_empty() {
            reply.info.push("no nonexistent paths detected".to_owned());
        }
        list
    } else if let Some(dir) = &args.path {
        vec![dir.clone()]
    } else {
        vec![cx.cwd.display().to_string()]
    };
    for dir in dirs {
        let removed = file.remove_override(Path::new(&dir));
        // elan writes the file after each change, also if nothing changed.
        file.write(&path).map_err(|e| e.to_diagnostic())?;
        if removed {
            reply
                .info
                .push(format!("override toolchain for '{dir}' removed"));
        } else {
            reply
                .info
                .push(format!("no override toolchain for '{dir}'"));
            if args.path.is_none() && !args.nonexistent {
                reply.info.push(
                    "you may use `--path <path>` option to remove override toolchain \
                     for a specific path"
                        .to_owned(),
                );
            }
        }
    }
    Ok(reply)
}

/// `elan override list`: the overrides of elan, as elan writes them.
fn list_overrides(cx: &Context) -> Result<Reply, Diagnostic> {
    let path = settings_path(cx)?;
    let file = ElanSettings::read_or_create(&path).map_err(|e| e.to_diagnostic())?;
    let mut reply = Reply::default();
    if file.overrides.is_empty() {
        reply.stdout.push_str("no overrides\n");
        return Ok(reply);
    }
    let mut any_missing = false;
    for (dir, name) in &file.overrides {
        let exists = Path::new(dir).is_dir();
        any_missing |= !exists;
        let shown = dir.strip_prefix(r"\\?\").unwrap_or(dir);
        let shown = if exists {
            shown.to_owned()
        } else {
            format!("{shown} (not a directory)")
        };
        // elan pads the name to 20 too, but its toolchain type ignores
        // the width, so no padding shows.
        let _ = writeln!(reply.stdout, "{shown:<40}\t{name}");
    }
    if any_missing {
        reply.stdout.push('\n');
        reply.info.push(
            "you may remove overrides for non-existent directories with\n\
             `elan override unset --nonexistent`"
                .to_owned(),
        );
    }
    Ok(reply)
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
    let global = GlobalArgs::from_env();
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
