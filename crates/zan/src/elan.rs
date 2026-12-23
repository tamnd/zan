//! The `elan` proxy: the commands of elan that editors and people run.
//!
//! vscode-lean4 runs `elan --version`, `elan dump-state` and
//! `elan toolchain gc --json`, and reads the output. zan writes the same
//! output as elan 4.5.0, from the toolchains and the settings of zan and
//! elan. `elan show`, `elan toolchain list`, `elan default` and
//! `elan override` also give the output of elan 4.5.0. `elan default` and
//! `elan override` change elan's `settings.toml` as elan does: the user
//! asked elan to change it. `elan which` maps to `zan toolchain which`.
//!
//! vscode-lean4 also runs `elan toolchain install`, `elan toolchain
//! uninstall`, `elan self update` and `elan self uninstall -y`, and looks at
//! the exit code and stderr. The first two install into the store of zan and
//! remove from it. `elan self update` updates zan. `elan self uninstall`
//! always fails: the extension has a menu entry that uninstalls elan, and
//! it must not remove zan. For the other commands of elan, the proxy writes
//! an error with the zan command to use.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::SystemTime;

use zan_cli::args::GlobalArgs;
use zan_errors::{Code, Diagnostic, Exit};
use zan_output::Style;
use zan_toolchain::elan::settings::{ElanSettings, override_key};
use zan_toolchain::elan::{ELAN_COMPAT_VERSION, Gc, Net, StateDump};
use zan_toolchain::{Error, GcRequest, Reason, Request, Settings, projects};

use crate::toolchain::Context;
use crate::{Output, VERSION, active, proxy, selfcmd, toolchain, usage_error};

const HELP: &str = "\
zan's elan proxy

zan runs the elan commands that editors use, with the output of elan 4.5.0.

Usage: elan <COMMAND>

Commands:
  show                              Write the installed and the active toolchains
  default <TOOLCHAIN>               Set the default toolchain in elan's settings
  toolchain list                    Write the installed toolchains
  toolchain install <TOOLCHAIN>...  Install toolchains into the store of zan
  toolchain uninstall <TOOLCHAIN>...
                                    Remove toolchains from the store of zan
  toolchain gc [--json]             Show the used and unused toolchains
  override list                     Write the directory overrides of elan
  override set <TOOLCHAIN>          Set the override for the current directory
  override unset                    Remove the override for the current directory
  dump-state [--no-net]             Write the state of the toolchains as JSON
  which <COMMAND>                   Write the path of a program in the active toolchain
  self update                       Update zan

Options:
  -h, --help       Write this help
  -V, --version    Write the version of elan that zan copies

Run `zan --help` for the commands of zan.
";

/// The error of `elan self uninstall`. vscode-lean4 shows it to the user.
const SELF_UNINSTALL: &str =
    "this is zan's elan-compatible CLI; to remove zan run: zan self uninstall";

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
            zan_toolchain::elan::show(
                request,
                &cx.dirs,
                settings,
                cx.channels(&|origin| cx.channel_file(origin)),
            )
            .map(|text| {
                note_project(cx, request, settings);
                Reply::text(text)
            })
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
        ["install", names @ ..] | ["toolchain", "install", names @ ..] => {
            toolchains("install", names, install)
        }
        ["uninstall", names @ ..] | ["toolchain", "uninstall" | "remove", names @ ..] => {
            toolchains("uninstall", names, uninstall)
        }
        ["toolchain", "gc", rest @ ..] => gc(rest),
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
        ["self", "update"] => {
            let global = GlobalArgs::from_env();
            let out = Output::new(&global);
            out.finish(selfcmd::update(None, false, &global, &out))
        }
        ["self", "update", flag, ..] => unexpected("self update", flag),
        ["self", "uninstall", ..] => {
            Output::new(&GlobalArgs::from_env()).error(SELF_UNINSTALL, Exit::Failure)
        }
        [command, rest @ ..] => match hint(command) {
            Some(hint) => {
                let path = match (*command, rest.first()) {
                    ("toolchain" | "override" | "self", Some(sub)) => format!("{command} {sub}"),
                    _ => (*command).to_owned(),
                };
                not_handled(&path, hint)
            }
            None => usage_error(&format!(
                "`{command}` is not an elan command. Run `elan --help` for the commands"
            )),
        },
    }
}

/// The zan command for an elan command that the proxy does not run, or
/// `None` if `command` is not an elan command.
fn hint(command: &str) -> Option<&'static str> {
    matches!(command, "run" | "self" | "completions" | "toolchain")
        .then_some("run `zan --help` for the commands of zan")
}

/// Check the names after `elan toolchain install` or `uninstall`, then run
/// `run`.
fn toolchains(
    command: &str,
    names: &[&str],
    run: fn(&[&str], &Context, &GlobalArgs, &Output) -> ExitCode,
) -> ExitCode {
    if let Some(flag) = names.iter().find(|n| n.starts_with('-')) {
        return unexpected(&format!("toolchain {command}"), flag);
    }
    if names.is_empty() {
        return usage_error(&format!(
            "`elan toolchain {command}` takes one or more toolchain names"
        ));
    }
    let global = GlobalArgs::from_env();
    let out = Output::new(&global);
    match Context::new(&global) {
        Ok(cx) => run(names, &cx, &global, &out),
        Err(e) => out.finish(Err(e)),
    }
}

/// `elan toolchain install`: install each toolchain that is not installed.
/// A toolchain of elan is installed too, because zan uses it. As with elan,
/// it is not an error if a toolchain is installed.
fn install(names: &[&str], cx: &Context, global: &GlobalArgs, out: &Output) -> ExitCode {
    let mut missing = Vec::new();
    for name in names {
        let found = zan_toolchain::elan::lookup(
            name,
            &cx.cwd,
            &cx.dirs,
            cx.channels(&|origin| cx.channel_file(origin)),
        )
        .ok()
        .filter(|found| zan_toolchain::locate(&cx.dirs, found).is_some());
        match found {
            Some(found) => info(out, &format!("toolchain '{found}' is already installed")),
            None => missing.push((*name).to_owned()),
        }
    }
    if missing.is_empty() {
        return Exit::Success.into();
    }
    out.finish(toolchain::install(&missing, global, out))
}

/// `elan toolchain uninstall`: remove each toolchain from the store of zan.
/// An error for one toolchain does not stop the others, because the user
/// selects a list in vscode-lean4. As with elan, it is not an error if a
/// toolchain is not installed. zan does not remove the toolchains of elan.
fn uninstall(names: &[&str], cx: &Context, _: &GlobalArgs, out: &Output) -> ExitCode {
    let store = match toolchain::open_store(&cx.dirs) {
        Ok(store) => store,
        Err(e) => return out.finish(Err(e)),
    };
    let mut code = Exit::Success.into();
    for name in names {
        let error = match toolchain::uninstall_one(&store, cx, name, out) {
            Ok(()) => continue,
            Err(Error::NotInstalled { name, elan: None }) => {
                info(out, &format!("toolchain '{name}' is not installed"));
                continue;
            }
            Err(Error::NotInstalled {
                name,
                elan: Some(dir),
            }) => owned_by_elan(cx, &name, &dir),
            Err(e) => e.to_diagnostic(),
        };
        code = out.finish(Err(error));
    }
    code
}

/// The error for a toolchain of elan. This program is `elan`, so the hint
/// must not say to run `elan`: it names elan by its path, or the directory
/// of the toolchain if elan is not there.
fn owned_by_elan(cx: &Context, name: &str, dir: &Path) -> Diagnostic {
    let elan = cx.dirs.elan_home.as_ref().and_then(|home| {
        let elan = home
            .join("bin")
            .join(format!("elan{}", std::env::consts::EXE_SUFFIX));
        (elan.is_file() && !zan_self::is_zan_binary(&elan))
            .then_some(elan)
            .or_else(|| zan_self::original_elan(home))
    });
    let hint = match elan {
        Some(elan) => format!("Run `{} toolchain uninstall {name}`", elan.display()),
        None => format!("Remove the directory `{}`", dir.display()),
    };
    Diagnostic::new(
        Code::UnknownToolchain,
        format!("zan did not install `{name}`"),
    )
    .cause("elan installed this toolchain, and zan does not remove the toolchains of elan")
    .hint(hint)
}

/// `elan dump-state`: the state as pretty JSON, with no newline at the end.
fn dump_state(no_net: bool) -> ExitCode {
    command(|cx, request, settings| {
        let net = Net {
            no_net,
            offline: cx.offline,
        };
        StateDump::new(
            request,
            &cx.dirs,
            settings,
            cx.channels(&|origin| cx.channel_file(origin)),
            net,
        )
        .map(|d| {
            note_project(cx, request, settings);
            Reply::text(d.to_text())
        })
        .map_err(|e| e.to_diagnostic())
    })
}

/// `elan toolchain gc [--json]`: the used and unused toolchains.
fn gc(args: &[&str]) -> ExitCode {
    if let Some(flag) = args.iter().find(|w| !matches!(**w, "--json" | "--delete")) {
        return unexpected("toolchain gc", flag);
    }
    if args.contains(&"--delete") {
        return not_handled(
            "toolchain gc --delete",
            "run `elan toolchain gc` to see the unused toolchains, \
             then `elan toolchain uninstall <toolchain>`",
        );
    }
    let json = args.contains(&"--json");
    command(|cx, request, settings| {
        // If zan cannot read its record, this is an error, because no
        // toolchain is unused for sure then.
        let recorded = match &cx.home {
            Some(home) => projects::load(
                home,
                GcRequest::days(zan_toolchain::KEEP_DAYS),
                SystemTime::now(),
            )
            .map_err(|e| e.to_diagnostic())?,
            None => Vec::new(),
        };
        Gc::new(
            request,
            &cx.dirs,
            settings,
            &recorded,
            cx.channels(&|origin| cx.channel_file(origin)),
            cx.offline,
        )
        .map(|gc| Reply::text(if json { gc.to_text() } else { gc.to_list() }))
        .map_err(|e| e.to_diagnostic())
    })
}

/// Put the project of the current directory in the record of zan, as elan
/// puts it in `known-projects` for the same commands. This never fails.
fn note_project(cx: &Context, request: &Request<'_>, settings: &Settings) {
    let Ok(resolution) = zan_toolchain::active(request, &cx.dirs, settings) else {
        return;
    };
    let Reason::ToolchainFile(file) = &resolution.active.reason else {
        return;
    };
    // Only the network knows the release of `<origin>:lean-toolchain`.
    // `lake` and `lean` record it when they run it.
    let name = zan_toolchain::elan::without_network(
        &cx.dirs,
        &resolution.active.name,
        cx.channels(&|origin| Err(cx.no_channel_file(origin))),
    );
    if let (Some(project), Ok(Some(name))) = (file.parent(), name) {
        proxy::note_project(cx, project, &name);
    }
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
    for line in &reply.info {
        info(&out, line);
    }
    let mut stderr = io::stderr().lock();
    let warning = out.painter.paint(Style::Warning, "warning");
    for line in &reply.warnings {
        let line = out.painter.paint_code_spans(line);
        let _ = writeln!(stderr, "{warning}: {line}");
    }
    code
}

/// Write an `info:` line to stderr. elan writes `info:` in bold on a
/// terminal.
fn info(out: &Output, line: &str) {
    let label = out.painter.paint(Style::Bold, "info:");
    let _ = writeln!(io::stderr().lock(), "{label} {line}");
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
    let resolved = zan_toolchain::elan::lookup(
        name,
        &cx.cwd,
        &cx.dirs,
        cx.channels(&|origin| cx.channel_file(origin)),
    )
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
