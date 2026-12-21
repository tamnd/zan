//! The proxies for the programs of a toolchain: `lean`, `leanc`,
//! `leanchecker`, `leanmake`, `lean-beam` and any other name.
//!
//! A proxy finds the active toolchain, installs it if it is not installed,
//! and runs the program with the same name from the `bin` directory of the
//! toolchain. On Unix, zan replaces itself with the program (`execve`), so
//! the exit status and signals of the program are the result of the proxy.
//! On Windows, zan starts the program, waits, and exits with its exit code.
//!
//! The environment of the program is the same as with elan:
//! `ELAN_TOOLCHAIN` names the toolchain, `LEAN_RECURSION_COUNT` goes up by
//! one, and the directory of the proxies is first on `PATH`.

use std::ffi::{OsStr, OsString};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use zan_cli::args::GlobalArgs;
use zan_errors::Diagnostic;
use zan_output::{Painter, Style};
use zan_toolchain::{Owner, Reason, Settings};
use zan_version::ToolchainName;

use crate::active::{self, Found};
use crate::toolchain::{Context, Installer};
use crate::{Output, override_error};

/// The most proxy calls inside each other. elan uses the same limit
/// (`LEAN_RECURSION_COUNT_MAX`).
const RECURSION_MAX: u32 = 5;

/// Run the program `program` of the active toolchain with the arguments
/// after `args[0]`.
pub(crate) fn run(program: &str, mut args: Vec<OsString>) -> ExitCode {
    let argument = match zan_cli::take_toolchain_override(&mut args) {
        Ok(argument) => argument,
        Err(err) => return override_error(&err),
    };
    let argv0 = args.first().cloned().unwrap_or_default();
    let global = GlobalArgs {
        toolchain: argument,
        offline: flag("ZAN_OFFLINE"),
        ..GlobalArgs::default()
    };
    let result = command(program, &argv0, &global).and_then(|mut command| {
        command.args(args.iter().skip(1));
        exec(command)
    });
    match result {
        Ok(code) => code,
        Err(diagnostic) => Output::new(&global).finish(Err(diagnostic)),
    }
}

/// Make the command for `program`, with its environment.
fn command(program: &str, argv0: &OsStr, global: &GlobalArgs) -> Result<Command, Diagnostic> {
    let cx = Context::new(global)?;
    let settings = Settings::load(&cx.dirs).map_err(|e| e.to_diagnostic())?;
    let found = active::find(&cx, global.toolchain.as_deref(), &settings)?;
    override_notice(&found);

    let dir = match &found.location {
        Some((dir, _)) => dir.clone(),
        None => install(&cx, global, &found)?,
    };
    let name = found.name.to_string();
    let bin = dir.join("bin");
    let proxies = proxy_dir(argv0, &cx.cwd);
    let count = recursion_count();

    let exe = format!("{program}{}", std::env::consts::EXE_SUFFIX);
    let mut target = bin.join(&exe);
    if !target.is_file() {
        // As elan does: use the program on `PATH`, but not the proxy.
        let no_program = || {
            zan_toolchain::Error::NoProgram {
                name: name.clone(),
                program: program.to_owned(),
                dir: bin.clone(),
            }
            .to_diagnostic()
        };
        if count >= RECURSION_MAX {
            return Err(no_program().cause(format!(
                "`LEAN_RECURSION_COUNT` is {count}, so the proxies called each other too many times"
            )));
        }
        target = search_path(&exe, proxies.as_deref()).ok_or_else(no_program)?;
    }

    let mut command = new_command(&target);
    command
        .env("ELAN_TOOLCHAIN", &name)
        .env("ZAN_TOOLCHAIN", &name)
        .env("LEAN_RECURSION_COUNT", (count + 1).to_string());
    if let Some(home) = cx.dirs.elan_home.as_deref().filter(|home| home.is_dir()) {
        command.env("ELAN_HOME", home);
    }
    let mut first = Vec::new();
    first.extend(proxies);
    if cfg!(windows) {
        // Windows finds the DLLs of the toolchain through `PATH`.
        first.push(bin);
    }
    if let Some(path) = prepend_path(first) {
        command.env("PATH", path);
    }
    Ok(command)
}

/// elan's two notes for a toolchain from an override. Scripts look for
/// this text, so it is the same as the text of elan.
fn override_notice(found: &Found) {
    let Reason::Override { dir, owner } = &found.resolution.active.reason else {
        return;
    };
    if std::env::var_os("ELAN_NO_OVERRIDE_NOTICE").is_some()
        || std::env::var_os("ZAN_NO_OVERRIDE_NOTICE").is_some()
    {
        return;
    }
    let remove = match owner {
        Owner::Zan => "zan toolchain pin --override --unset --path",
        Owner::Elan => "elan override unset --path",
    };
    let note = painter().paint(Style::Hint, "note");
    let dir = dir.display();
    let _ = write!(
        io::stderr().lock(),
        "{note}: using toolchain '{}' from override set on '{dir}'\n\
         {note}: to remove: {remove} '{dir}' | to suppress: ELAN_NO_OVERRIDE_NOTICE=1\n",
        found.name,
    );
}

/// Install the active toolchain. Only a release can be installed.
fn install(cx: &Context, global: &GlobalArgs, found: &Found) -> Result<PathBuf, Diagnostic> {
    let ToolchainName::Remote(remote) = &found.name else {
        return Err(zan_toolchain::Error::NotRelease(found.name.to_string()).to_diagnostic());
    };
    let note = painter().paint(Style::Hint, "note");
    let _ = writeln!(
        io::stderr().lock(),
        "{note}: installing {remote}, {}",
        active::why(&found.resolution.active.reason, cx)
    );
    let out = Output::new(global);
    Installer::new(cx, global)?.install(cx, &remote.to_string(), &out)
}

fn painter() -> Painter {
    Painter::new(io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none())
}

/// The directory of the proxy that runs: the directory of `argv[0]`, or
/// the directory on `PATH` that has it.
fn proxy_dir(argv0: &OsStr, cwd: &Path) -> Option<PathBuf> {
    let path = Path::new(argv0);
    if path.components().count() > 1 {
        return path.parent().map(|dir| cwd.join(dir));
    }
    let mut exe = argv0.to_owned();
    if Path::new(&exe).extension().is_none() {
        exe.push(std::env::consts::EXE_SUFFIX);
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .find(|dir| dir.join(&exe).is_file())
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(Path::to_path_buf))
        })
}

/// The first `exe` on `PATH` that is not in the directory of the proxies.
fn search_path(exe: &str, proxies: Option<&Path>) -> Option<PathBuf> {
    let proxies = proxies.and_then(|dir| std::fs::canonicalize(dir).ok());
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| !dir.as_os_str().is_empty())
        .filter(|dir| proxies.is_none() || std::fs::canonicalize(dir).ok() != proxies)
        .map(|dir| dir.join(exe))
        .find(|path| path.is_file())
}

/// `PATH` with `first` before the other directories.
fn prepend_path(first: Vec<PathBuf>) -> Option<OsString> {
    let old = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs = first;
    dirs.extend(std::env::split_paths(&old));
    std::env::join_paths(dirs).ok()
}

/// `LEAN_RECURSION_COUNT`, or 0.
fn recursion_count() -> u32 {
    std::env::var("LEAN_RECURSION_COUNT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

/// `true` if the variable `name` is set to a value that means yes.
fn flag(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| {
        !matches!(
            value.to_str().map(str::to_ascii_lowercase).as_deref(),
            Some("" | "0" | "false" | "no" | "off")
        )
    })
}

/// A command for `target`. On Windows, a program without an extension is a
/// shell script, and `sh` runs it, as with elan.
fn new_command(target: &Path) -> Command {
    if cfg!(windows) && target.extension().is_none() {
        let mut command = Command::new("sh");
        command.arg(target);
        command
    } else {
        Command::new(target)
    }
}

fn run_error(command: &Command, source: io::Error) -> Diagnostic {
    zan_toolchain::Error::Io {
        op: "run",
        path: PathBuf::from(command.get_program()),
        source,
    }
    .to_diagnostic()
}

/// Replace this process with the command. This returns only if the
/// command cannot start.
#[cfg(unix)]
fn exec(mut command: Command) -> Result<ExitCode, Diagnostic> {
    use std::os::unix::process::CommandExt as _;
    let error = command.exec();
    Err(run_error(&command, error))
}

/// Start the command, wait, and exit with its exit code. Ctrl+C goes to
/// all the processes of the console, so zan ignores it and waits for the
/// program to stop.
#[cfg(windows)]
fn exec(mut command: Command) -> Result<ExitCode, Diagnostic> {
    #[allow(unsafe_code, reason = "the console API of Windows has no safe wrapper")]
    // SAFETY: a null handler with `TRUE` only tells Windows to ignore Ctrl+C
    // in this process. The child process does not inherit this setting.
    unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(None, 1);
    }
    let status = command.status().map_err(|e| run_error(&command, e))?;
    std::process::exit(status.code().unwrap_or(1));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn a_path_names_the_directory() {
        let cwd = Path::new("/work");
        assert_eq!(
            proxy_dir(OsStr::new("/a/bin/lean"), cwd),
            Some(PathBuf::from("/a/bin"))
        );
        assert_eq!(
            proxy_dir(OsStr::new("bin/lean"), cwd),
            Some(PathBuf::from("/work/bin"))
        );
    }
}
