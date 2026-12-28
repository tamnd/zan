//! The proxies for the programs of a toolchain: `lean`, `leanc`,
//! `leanchecker`, `leanmake`, `lean-beam` and any other name.
//!
//! A proxy finds the active toolchain, installs it if it is not installed,
//! and runs the program with the same name from the `bin` directory of the
//! toolchain. On Unix, zan replaces itself with the program (`execve`), so
//! the exit status and signals of the program are the result of the proxy.
//! On Windows, zan starts the program, waits, and exits with its exit code.
//!
//! The environment of the program is nearly the same as with elan:
//! `ELAN_TOOLCHAIN` names the toolchain, and `LEAN_RECURSION_COUNT` goes up
//! by one. `PATH` starts with the directory of the proxies, and then the
//! `bin` directory of the toolchain.
//!
//! `lake` is different in two ways. Its cache is in the cache of zan
//! (`LAKE_CACHE_DIR`). And `ELAN` is empty, so when `lake update` changes
//! `lean-toolchain`, Lake stops with exit code 4 and does not start elan.
//! zan then runs the same Lake command again with the new toolchain. So
//! zan waits for `lake` on all systems and does not replace itself.
//!
//! With `ZAN_OFFLINE`, zan does not install the toolchain, and gives Z0101
//! if it is not there. The work that zan does itself, for example
//! `lake exe cache get`, uses no network. All other programs run with no
//! change: zan cannot stop the network use of Lake, Lean and the code of a
//! package.

use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Child;
use std::process::{Command, ExitCode, ExitStatus};
use std::sync::atomic::AtomicBool;
#[cfg(unix)]
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::time::SystemTime;

use zan_cli::OverrideError;
use zan_cli::args::GlobalArgs;
use zan_errors::Diagnostic;
use zan_output::{Painter, Style};
use zan_toolchain::{Owner, Reason, Settings, Source, projects};
use zan_version::ToolchainName;

use crate::active::{self, Found};
use crate::toolchain::{Context, Installer};
use crate::{Output, override_error, usage_error};

/// The most proxy calls inside each other. elan uses the same limit
/// (`LEAN_RECURSION_COUNT_MAX`).
const RECURSION_MAX: u32 = 5;

/// The exit code of Lake when it changed `lean-toolchain` and must start
/// again (`restartCode` in Lake).
pub(crate) const LAKE_RESTART: i32 = 4;

/// Run the program `program` of the active toolchain with the arguments
/// after `args[0]`.
pub(crate) fn run(program: &str, mut args: Vec<OsString>) -> ExitCode {
    let argument = match zan_cli::take_toolchain_override(&mut args) {
        Ok(argument) => argument,
        // As in elan, `lean +` names the toolchain ``, which is not valid
        // unless the current directory is a toolchain.
        Err(OverrideError::Empty) => {
            args.remove(1);
            Some(String::new())
        }
        Err(err) => return usage_error(override_error(&err)),
    };
    let global = GlobalArgs {
        toolchain: argument,
        ..GlobalArgs::from_env()
    };
    let result = if program == "lake" {
        lake(&args, &global)
    } else {
        prepare(program, &args, &global).and_then(|mut prepared| {
            prepared.command.args(args.iter().skip(1));
            exec(prepared.command)
        })
    };
    match result {
        Ok(code) => code,
        Err(diagnostic) => Output::new(&global).finish(Err(diagnostic)),
    }
}

/// Run `lake`. If Lake stops with exit code 4 and the active toolchain is
/// now a different one, run the same command again one time with the new
/// toolchain.
fn lake(args: &[OsString], global: &GlobalArgs) -> Result<ExitCode, Diagnostic> {
    let mut first = prepare("lake", args, global)?;
    let name = first.name.clone();
    for dir in project_dirs(args) {
        crate::shared::refresh(&first.cwd.join(dir), &Output::new(global))?;
    }
    // The build gate can stop `lake build` before Lake or zan changes a
    // file.
    crate::gate::lake(args, &first.cwd, global)?;
    #[cfg(unix)]
    {
        use crate::lake::Fast;
        let fast = crate::lake::fast(args);
        // These read files only, or unpack with new files.
        if !matches!(fast, Some(Fast::Version | Fast::Print | Fast::CacheGet)) {
            for dir in project_dirs(args) {
                keep_tree(&name, &first.cwd.join(dir))?;
            }
        }
        if let Some(fast) = fast {
            return match crate::lake::run(fast, first, args)? {
                crate::lake::Ran::Done(code) => Ok(code),
                crate::lake::Ran::Lake(status) => restart(status, &name, args, global),
            };
        }
    }
    first.command.args(args.iter().skip(1));
    let status = wait(first.command)?;
    restart(status, &name, args, global)
}

/// Each directory that a Lake command can use as its project: `.` and
/// each value of `-d` or `--dir`. `args[0]` is the program.
///
/// Lake takes `-d p`, `-d=p`, `-dp`, `--dir p` and `--dir=p`, and also
/// the one word `"-d p"` or `"--dir p"` (src/lake/Lake/Util/Cli.lean).
/// The list can have more directories than Lake uses, for example when
/// `-d` is the value of `-K` or comes after `--`. This is safe: zan then
/// copies the linked files of a project that this Lake does not touch.
fn project_dirs(args: &[OsString]) -> Vec<PathBuf> {
    let words: Vec<Option<&str>> = args.iter().skip(1).map(|word| word.to_str()).collect();
    let mut dirs = vec![PathBuf::from(".")];
    for (i, word) in words.iter().enumerate() {
        let Some(word) = word else {
            continue;
        };
        let value = if let Some(long) = word.strip_prefix("--") {
            // `--dir=p`, `"--dir p"` or `--dir`, as in `longOption`.
            let (head, after_eq) = match long.split_once('=') {
                Some((head, value)) => (head, Some(value)),
                None => (long, None),
            };
            let (name, value) = match head.split_once(' ') {
                Some((name, value)) => (name, Some(value)),
                None => (head, after_eq),
            };
            if name != "dir" {
                continue;
            }
            value
        } else if let Some(rest) = word.strip_prefix("-d") {
            // `-d`, `-d=p`, `"-d p"` or `-dp`, as in `shortOption`.
            if rest.is_empty() {
                None
            } else if let Some(value) = rest.strip_prefix('=') {
                Some(value)
            } else if rest.starts_with(' ') {
                Some(rest.trim_start())
            } else {
                Some(rest)
            }
        } else {
            continue;
        };
        match value {
            Some(value) => dirs.push(PathBuf::from(value)),
            None => {
                if let Some(Some(next)) = words.get(i + 1) {
                    dirs.push(PathBuf::from(next));
                }
            }
        }
    }
    dirs.dedup();
    dirs
}

/// Before the Lake of the toolchain `name` runs in the project at `root`:
/// if the project links a Mathlib build tree and this Lake is older than
/// v4.29.0-rc1, give the project its own copy of each linked file. Such a
/// Lake writes some build files in place, and as root it would change the
/// tree. If the copy fails, root gets the error and Lake does not run. A
/// user gets a warning, because Lake cannot write into the read-only
/// files of the tree.
#[cfg(unix)]
fn keep_tree(name: &str, root: &Path) -> Result<(), Diagnostic> {
    use zan_cache_mathlib::tree;
    if crate::cache_get::links_safely(name) || !root.join(tree::RECORD).exists() {
        return Ok(());
    }
    let mut err = io::stderr().lock();
    let note = painter().paint(Style::Hint, "note");
    let _ = writeln!(
        err,
        "{note}: the Lake of {name} writes some build files in place, so zan copies the files that {} links from a Mathlib build tree",
        root.display()
    );
    let wait = |pid| {
        let _ = writeln!(
            io::stderr(),
            "Waiting for {} to finish with the build files of {}",
            crate::cache_get::who(pid),
            root.display()
        );
    };
    // unshare frees the lock of the project before it returns, so Lake
    // runs with no lock of zan.
    match tree::unshare(root, wait) {
        Ok(_) => Ok(()),
        Err(e) if crate::cache_get::is_root() => Err(e.to_diagnostic().hint(
            "zan did not run Lake, because as root it could change the files of other projects",
        )),
        Err(e) => {
            let label = painter().paint(Style::Warning, "warning");
            let _ = writeln!(err, "{label}: zan could not copy the linked files: {e}");
            Ok(())
        }
    }
}

/// The end of a run of Lake with the toolchain `name`: if Lake stopped with
/// exit code 4 and the active toolchain changed, run Lake again. The gate
/// of the proxy checks the second run as it checked the first.
fn restart(
    status: ExitStatus,
    name: &str,
    args: &[OsString],
    global: &GlobalArgs,
) -> Result<ExitCode, Diagnostic> {
    if status.code() != Some(LAKE_RESTART) {
        return Ok(exit(status));
    }
    let mut again = prepare("lake", args, global)?;
    let new = again.name.clone();
    if new == name {
        return Ok(exit(status));
    }
    let note = painter().paint(Style::Hint, "note");
    let _ = writeln!(
        io::stderr().lock(),
        "{note}: Lake changed the toolchain from {name} to {new}, so zan runs Lake again"
    );
    // The gate checks the new toolchain and manifest, and loads all again.
    crate::gate::lake(args, &again.cwd, global)?;
    #[cfg(unix)]
    for dir in project_dirs(args) {
        keep_tree(&new, &again.cwd.join(dir))?;
    }
    again.command.args(args.iter().skip(1));
    Ok(exit(wait(again.command)?))
}

/// Run `lake` with `args` in `dir`, wait for it, and give its exit status.
///
/// `toolchain` selects the toolchain as `+toolchain` does. Without it, the
/// toolchain is the active toolchain of `dir`. Lake writes its output to
/// stderr, so stdout has only the output of zan. If Lake changes
/// `lean-toolchain` and stops with exit code 4, zan runs it again with the
/// new toolchain, as the proxy does.
pub(crate) fn lake_in(
    dir: &Path,
    toolchain: Option<&str>,
    args: &[&str],
    global: &GlobalArgs,
) -> Result<ExitStatus, Diagnostic> {
    lake_with_vars_in(dir, toolchain, args, &[], global)
}

/// Run `lake` as [`lake_in`] does, with the environment variables `vars`
/// added.
pub(crate) fn lake_with_vars_in(
    dir: &Path,
    toolchain: Option<&str>,
    args: &[&str],
    vars: &[(&str, &str)],
    global: &GlobalArgs,
) -> Result<ExitStatus, Diagnostic> {
    lake_checked_in(dir, toolchain, args, vars, global, &mut || Ok(()))
}

/// Run `lake` as [`lake_with_vars_in`] does. If Lake changes the toolchain
/// and zan runs it again, `check` runs first, and its error stops zan
/// before the second run.
pub(crate) fn lake_checked_in(
    dir: &Path,
    toolchain: Option<&str>,
    args: &[&str],
    vars: &[(&str, &str)],
    global: &GlobalArgs,
    check: &mut dyn FnMut() -> Result<(), Diagnostic>,
) -> Result<ExitStatus, Diagnostic> {
    run_lake(
        dir,
        toolchain,
        args,
        (vars, global),
        LakeOut::To(|| std::process::Stdio::from(io::stderr())),
        check,
    )
}

/// [`lake_checked_in`], but Lake and the programs that it runs write to
/// the stdout of zan.
pub(crate) fn lake_through_in(
    dir: &Path,
    toolchain: Option<&str>,
    args: &[&str],
    vars: &[(&str, &str)],
    global: &GlobalArgs,
    check: &mut dyn FnMut() -> Result<(), Diagnostic>,
) -> Result<ExitStatus, Diagnostic> {
    run_lake(
        dir,
        toolchain,
        args,
        (vars, global),
        LakeOut::To(std::process::Stdio::inherit),
        check,
    )
}

/// Run `lake` with `args` in `dir` as [`lake_in`] does, but drop what
/// Lake writes to stdout. Its messages on stderr stay.
pub(crate) fn lake_quiet_in(
    dir: &Path,
    toolchain: Option<&str>,
    args: &[&str],
    global: &GlobalArgs,
) -> Result<ExitStatus, Diagnostic> {
    run_lake(
        dir,
        toolchain,
        args,
        (&[], global),
        LakeOut::To(std::process::Stdio::null),
        &mut || Ok(()),
    )
}

/// Run `lake` with `args` in `dir` once, as [`lake_in`] does, and keep
/// all that it writes. zan does not run it again after exit code 4. This
/// runs the real Lake, so the build gate does not check it again.
pub(crate) fn lake_output_in(
    dir: &Path,
    toolchain: Option<&str>,
    args: &[&str],
    vars: &[(&str, &str)],
    global: &GlobalArgs,
) -> Result<std::process::Output, Diagnostic> {
    let global = GlobalArgs {
        toolchain: toolchain.map(str::to_owned),
        directory: Some(dir.to_path_buf()),
        ..global.clone()
    };
    let line = [std::env::args_os().next().unwrap_or_default()];
    let prepared = prepare("lake", &line, &global)?;
    #[cfg(unix)]
    keep_tree(&prepared.name, dir)?;
    let mut command = prepared.command;
    command
        .args(args)
        .envs(vars.iter().copied())
        .envs(global.offline.then_some(("GIT_ALLOW_PROTOCOL", "file")))
        .current_dir(dir)
        .stdin(std::process::Stdio::null());
    command.output().map_err(|e| run_error(&command, e))
}

/// The command that runs `lake` with `args` in `dir`, as [`lake_in`]
/// runs it, but not started. Lake writes its stdout to the stderr of zan
/// and reads no stdin. The caller starts the command and waits for it.
/// zan does not run Lake again after exit code 4.
pub(crate) fn lake_command_in(
    dir: &Path,
    toolchain: Option<&str>,
    args: &[&str],
    vars: &[(&str, &str)],
    global: &GlobalArgs,
) -> Result<Command, Diagnostic> {
    let global = GlobalArgs {
        toolchain: toolchain.map(str::to_owned),
        directory: Some(dir.to_path_buf()),
        ..global.clone()
    };
    let line = [std::env::args_os().next().unwrap_or_default()];
    let prepared = prepare("lake", &line, &global)?;
    #[cfg(unix)]
    keep_tree(&prepared.name, dir)?;
    let mut command = prepared.command;
    command
        .args(args)
        .envs(vars.iter().copied())
        .envs(global.offline.then_some(("GIT_ALLOW_PROTOCOL", "file")))
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(io::stderr()));
    Ok(command)
}

/// The `lake` program that [`lake_checked_in`] runs in `dir`, and the
/// whole environment that it gives the program, with `vars` added. The
/// build engine runs `lean` with this environment, as Lake does.
pub(crate) fn lake_env(
    dir: &Path,
    toolchain: Option<&str>,
    vars: &[(&str, &str)],
    global: &GlobalArgs,
) -> Result<(PathBuf, Vec<(OsString, OsString)>), Diagnostic> {
    let global = GlobalArgs {
        toolchain: toolchain.map(str::to_owned),
        directory: Some(dir.to_path_buf()),
        ..global.clone()
    };
    let line = [std::env::args_os().next().unwrap_or_default()];
    let command = prepare("lake", &line, &global)?.command;
    let set = command
        .get_envs()
        .map(|(k, v)| (k.to_owned(), v.map(OsStr::to_owned)))
        .chain(vars.iter().map(|(k, v)| (k.into(), Some(v.into()))))
        .chain(
            global
                .offline
                .then(|| ("GIT_ALLOW_PROTOCOL".into(), Some("file".into()))),
        );
    let env = crate::engine::env_list(std::env::vars_os(), set);
    Ok((PathBuf::from(command.get_program()), env))
}

/// [`lake_checked_in`], but `on_line` also gets each line of the stdout of
/// Lake when it comes. Lake then writes to a pipe, so it uses no colors and
/// prints one line for each job that it ran, with the time of the job.
pub(crate) fn lake_lines_in(
    dir: &Path,
    toolchain: Option<&str>,
    args: &[&str],
    (vars, global): (&[(&str, &str)], &GlobalArgs),
    on_line: &mut dyn FnMut(&str),
    check: &mut dyn FnMut() -> Result<(), Diagnostic>,
) -> Result<ExitStatus, Diagnostic> {
    run_lake(
        dir,
        toolchain,
        args,
        (vars, global),
        LakeOut::Lines(on_line),
        check,
    )
}

/// Where the stdout of Lake goes.
enum LakeOut<'a> {
    /// To this stream, for each run.
    To(fn() -> std::process::Stdio),
    /// To the stderr of zan, and each line to this function.
    Lines(&'a mut dyn FnMut(&str)),
}

/// The steps of [`lake_in`]. `vars` are added to the environment, and
/// `stdout` says where the stdout of each run goes. `check` runs before a
/// second run.
///
/// zan does not start a Lake command that downloads when it is offline.
/// To be safe, the git of this Lake then can use only a remote on the
/// disk. zan cannot stop the other downloads of Lake and of a lakefile.
fn run_lake(
    dir: &Path,
    toolchain: Option<&str>,
    args: &[&str],
    (vars, global): (&[(&str, &str)], &GlobalArgs),
    mut stdout: LakeOut<'_>,
    check: &mut dyn FnMut() -> Result<(), Diagnostic>,
) -> Result<ExitStatus, Diagnostic> {
    let global = GlobalArgs {
        toolchain: toolchain.map(str::to_owned),
        directory: Some(dir.to_path_buf()),
        ..global.clone()
    };
    let offline = global.offline;
    // `prepare` finds the proxies from `argv[0]`.
    let line = [std::env::args_os().next().unwrap_or_default()];
    let mut start = |prepared: Prepared| {
        #[cfg(unix)]
        keep_tree(&prepared.name, dir)?;
        let mut command = prepared.command;
        command
            .args(args)
            .envs(vars.iter().copied())
            .envs(offline.then_some(("GIT_ALLOW_PROTOCOL", "file")))
            .current_dir(dir);
        let status = match &mut stdout {
            LakeOut::To(stdio) => {
                command.stdout(stdio());
                wait(command)
            }
            LakeOut::Lines(on_line) => {
                command.stdout(std::process::Stdio::piped());
                wait_with(command, |child| copy_lines(child, on_line))
            }
        };
        // zan goes on after Lake, so Ctrl+C must stop it again.
        restore_interrupt();
        status
    };
    let first = prepare("lake", &line, &global)?;
    let name = first.name.clone();
    let status = start(first)?;
    if status.code() != Some(LAKE_RESTART) {
        return Ok(status);
    }
    let again = prepare("lake", &line, &global)?;
    if again.name == name {
        return Ok(status);
    }
    let note = painter().paint(Style::Hint, "note");
    let _ = writeln!(
        io::stderr().lock(),
        "{note}: Lake changed the toolchain from {name} to {}, so zan runs Lake again",
        again.name
    );
    check()?;
    start(again)
}

/// A program of the active toolchain, ready to run.
#[derive(Debug)]
#[cfg_attr(
    not(unix),
    allow(
        dead_code,
        reason = "only the fast paths of `lake` read the directories"
    )
)]
pub(crate) struct Prepared {
    /// The program with its environment, without arguments.
    pub(crate) command: Command,
    /// The name of the toolchain.
    pub(crate) name: String,
    /// The directory of the toolchain.
    pub(crate) dir: PathBuf,
    /// The cache directory of zan.
    pub(crate) cache: PathBuf,
    /// The current directory.
    pub(crate) cwd: PathBuf,
    /// The directory of the proxies, if zan found it.
    pub(crate) proxies: Option<PathBuf>,
}

/// The project directory, if a `lean-toolchain` file chose the toolchain.
/// For a toolchain of elan, zan adds the project to the known projects of
/// elan, as elan does.
fn project_of(cx: &Context, found: &Found) -> Option<PathBuf> {
    let Reason::ToolchainFile(file) = &found.resolution.active.reason else {
        return None;
    };
    let project = file.parent()?;
    if let Some((_, Source::Elan)) = &found.location {
        zan_toolchain::elan::add_known_project(&cx.dirs, project);
    }
    Some(project.to_path_buf())
}

/// Record in `$ZAN_HOME` that `project` used `toolchain`, so that
/// `zan gc` keeps its data. This is fast and never fails.
fn note_use(cx: &Context, project: Option<&Path>, toolchain: &str) {
    if let (Some(project), Some(home)) = (project, &cx.home) {
        let used = projects::Use {
            project,
            toolchain,
            now: SystemTime::now(),
        };
        projects::note_use(home, used);
    }
}

/// Record a use of `toolchain` by the project of `dir`, for the commands
/// that make or change a project. As for a proxy, the project is the
/// nearest directory with a `lean-toolchain` file: with no such file there
/// is nothing to record. The toolchain need not be installed.
pub(crate) fn note_project(cx: &Context, dir: &Path, toolchain: &str) {
    let dir = zan_toolchain::canonical_dir(dir);
    let project = dir
        .ancestors()
        .find(|dir| dir.join("lean-toolchain").is_file());
    note_use(cx, project, toolchain);
}

/// Make the command for `program`, with its environment. `args` is the
/// command line of the proxy: the proxy looks at it, but does not add it.
pub(crate) fn prepare(
    program: &str,
    args: &[OsString],
    global: &GlobalArgs,
) -> Result<Prepared, Diagnostic> {
    let argv0 = args.first().map_or(OsStr::new(""), OsString::as_os_str);
    let cx = Context::new(global)?;
    let settings = Settings::load(&cx.dirs).map_err(|e| e.to_diagnostic())?;
    let mut found = active::find(&cx, global.toolchain.as_deref(), &settings)?;
    override_notice(&found);
    offline_note(&found);
    let project = project_of(&cx, &found);

    let exe = format!("{program}{}", std::env::consts::EXE_SUFFIX);
    let mut count = recursion_count();
    // When the toolchain has no such program, elan runs its proxy again
    // with `ELAN_TOOLCHAIN` set to the name of the toolchain. The name can
    // then mean another toolchain. For example, elan reads an override
    // `stable` as a linked toolchain, but `ELAN_TOOLCHAIN=stable` is the
    // channel. zan does the same steps here, with no new process. When a
    // step finds the same toolchain, zan stops and looks on `PATH`.
    while count < RECURSION_MAX && lacks(&found, &exe) {
        let name = found.name.to_string();
        let again = active::find_with(&cx, None, None, Some(&name), &settings)?;
        if again.name == found.name {
            break;
        }
        offline_note(&again);
        count += 1;
        found = again;
    }

    let dir = toolchain_dir(&cx, global, &found)?;
    zan_toolchain::mark_used(&cx.dirs, &dir);
    let name = found.name.to_string();
    note_use(&cx, project.as_deref(), &name);
    let bin = dir.join("bin");
    let proxies = proxy_dir(argv0, &cx.cwd);

    let mut target = bin.join(&exe);
    if let Ok(meta) = std::fs::metadata(&target)
        && meta.is_file()
    {
        repair(&cx.dirs, &dir, &target, &meta);
    } else {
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
        target = search_path(&exe, proxies.as_deref(), cx.dirs.elan_home.as_deref())
            .ok_or_else(no_program)?;
    }

    let mut command = new_command(&target);
    command
        .env("ELAN_TOOLCHAIN", &name)
        .env("ZAN_TOOLCHAIN", &name)
        .env("LEAN_RECURSION_COUNT", (count + 1).to_string());
    if let Some(home) = cx.dirs.elan_home.as_deref().filter(|home| home.is_dir()) {
        command.env("ELAN_HOME", home);
    }
    match program {
        "lake" => {
            command.env("LAKE_CACHE_DIR", lake_cache_dir(&cx.dirs.cache));
            // `lake exe cache` and `zan cache get` share the Mathlib cache.
            if crate::cache_get::user_cache_dir().is_none() {
                command.env(
                    "MATHLIB_CACHE_DIR",
                    crate::cache_get::cache_dir(&cx.dirs.cache),
                );
            }
            // Without elan, Lake stops with exit code 4 when it changes
            // `lean-toolchain`, and zan runs it again.
            command.env("ELAN", "");
        }
        "lean" if std::env::var_os("LAKE").is_none() && args.iter().any(|a| a == "--server") => {
            // The language server runs `lake setup-file` through `LAKE`, so
            // it uses the proxy, and the cache of zan.
            let lake = proxies
                .as_deref()
                .map(|dir| dir.join(format!("lake{}", std::env::consts::EXE_SUFFIX)))
                .filter(|lake| lake.is_file());
            if let Some(lake) = lake {
                command.env("LAKE", lake);
            }
        }
        _ => {}
    }
    // The proxies come first, so that a program that runs `lean +v4.x`
    // gets that toolchain, as with elan. With no proxy of that name, the
    // program finds `lean` and `lake` in the toolchain: the post-update
    // hook of Mathlib v4.30.0 runs `lean --print-prefix` to find `leantar`.
    // Windows also finds the DLLs of the toolchain here.
    let mut first: Vec<PathBuf> = proxies.iter().cloned().collect();
    first.push(bin);
    if let Some(path) = prepend_path(first) {
        command.env("PATH", path);
    }
    Ok(Prepared {
        command,
        name,
        dir,
        cache: cx.dirs.cache.clone(),
        cwd: cx.cwd.clone(),
        proxies,
    })
}

/// On macOS, replace the hard links that an older zan made for the
/// programs and libraries of the toolchain `dir`, before the proxy runs
/// `target` (see [`zan_toolchain::repair_links`]). The repair starts only
/// if `target` has more than one name, so the usual run costs no more
/// system calls. The repair writes nothing to the terminal, and its errors
/// do not stop the command.
fn repair(dirs: &zan_toolchain::Dirs, dir: &Path, target: &Path, meta: &std::fs::Metadata) {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.nlink() > 1 {
            zan_toolchain::repair_links(dirs, dir, target);
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (dirs, dir, target, meta);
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

/// True if the toolchain is not there, or has no program `exe`, and is not
/// a release that zan can install.
fn lacks(found: &Found, exe: &str) -> bool {
    match &found.location {
        Some((dir, _)) => !dir.join("bin").join(exe).is_file(),
        None => matches!(found.name, ToolchainName::Local(_)),
    }
}

/// The note for a channel that an offline zan resolved to the newest
/// installed toolchain.
fn offline_note(found: &Found) {
    if !found.from_installed {
        return;
    }
    let note = painter().paint(Style::Hint, "note");
    let _ = writeln!(
        io::stderr().lock(),
        "{note}: {}",
        active::offline_note(&found.name)
    );
}

/// The `LAKE_CACHE_DIR` of the `lake` that zan starts: the value of the
/// environment if it is set, else the Lake directory in the cache of zan
/// (`cache`). An empty value turns the system cache off, so zan keeps it.
/// `zan plan` uses the same value.
pub(crate) fn lake_cache_dir(cache: &Path) -> OsString {
    std::env::var_os("LAKE_CACHE_DIR").unwrap_or_else(|| cache.join(zan_store::LAKE).into())
}

/// The directory of the toolchain `found`. zan installs it if it is
/// missing.
pub(crate) fn toolchain_dir(
    cx: &Context,
    global: &GlobalArgs,
    found: &Found,
) -> Result<PathBuf, Diagnostic> {
    Ok(
        match (&found.location, &found.name, cx.dirs.elan_toolchains()) {
            (Some((dir, _)), _, _) => dir.clone(),
            // elan never installs a local toolchain. It looks for the
            // program in `~/.elan/toolchains/<name>/bin`, which can be a
            // broken link.
            (None, ToolchainName::Local(local), Some(toolchains)) => toolchains.join(local),
            (None, _, _) => install(cx, global, found, &AtomicBool::new(false))?,
        },
    )
}

/// Install the active toolchain. Only a release can be installed. An
/// offline zan gives Z0101 before it says that it installs something, and
/// before it looks in the catalogue. So a release that the catalogue does
/// not know gives the same error. The install stops when `stop` becomes
/// true.
pub(crate) fn install(
    cx: &Context,
    global: &GlobalArgs,
    found: &Found,
    stop: &AtomicBool,
) -> Result<PathBuf, Diagnostic> {
    let ToolchainName::Remote(remote) = &found.name else {
        return Err(zan_toolchain::not_found(&cx.dirs, &found.name).to_diagnostic());
    };
    if cx.offline {
        return Err(active::offline_error(cx, remote).to_diagnostic());
    }
    let note = painter().paint(Style::Hint, "note");
    let _ = writeln!(
        io::stderr().lock(),
        "{note}: installing {remote}, {}",
        active::why(&found.resolution.active.reason, cx)
    );
    let installer = Installer::new(cx, global)?;
    let out = Output::new(global);
    installer.install_until(cx, &remote.to_string(), stop, &out)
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
/// After `zan self install --as-elan` the home of elan has proxies of zan
/// too, so zan does not start a zan there.
fn search_path(exe: &str, proxies: Option<&Path>, elan: Option<&Path>) -> Option<PathBuf> {
    let real = |dir: &Path| std::fs::canonicalize(dir).ok();
    let proxies = proxies.and_then(real);
    let elan = elan.and_then(|home| real(&home.join("bin")));
    let taken = |path: &Path| {
        elan.is_some() && path.parent().and_then(real) == elan && zan_self::is_zan_binary(path)
    };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| !dir.as_os_str().is_empty())
        .filter(|dir| proxies.is_none() || real(dir) != proxies)
        .map(|dir| dir.join(exe))
        .find(|path| path.is_file() && !taken(path))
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

pub(crate) fn run_error(command: &Command, source: io::Error) -> Diagnostic {
    zan_toolchain::Error::Io {
        op: "run",
        path: PathBuf::from(command.get_program()),
        source,
    }
    .to_diagnostic()
}

/// Install the active toolchain if it is missing, as each `lake` of zan
/// does. A command that reads the lakefiles before it runs Lake needs it.
pub(crate) fn install_active(global: &GlobalArgs) -> Result<(), Diagnostic> {
    let cx = Context::new(global)?;
    let settings = Settings::load(&cx.dirs).map_err(|e| e.to_diagnostic())?;
    let found = active::find(&cx, global.toolchain.as_deref(), &settings)?;
    toolchain_dir(&cx, global, &found).map(|_| ())
}

/// Replace this process with the command. This returns only if the
/// command cannot start.
#[cfg(unix)]
pub(crate) fn exec(mut command: Command) -> Result<ExitCode, Diagnostic> {
    use std::os::unix::process::CommandExt as _;
    let error = command.exec();
    Err(run_error(&command, error))
}

/// Start the command, wait, and exit with its exit code.
#[cfg(windows)]
pub(crate) fn exec(command: Command) -> Result<ExitCode, Diagnostic> {
    Ok(exit(wait(command)?))
}

/// Start the command and wait for it, see [`wait_with`].
pub(crate) fn wait(command: Command) -> Result<ExitStatus, Diagnostic> {
    wait_with(command, |_| {})
}

/// Copy the stdout of `child`, which is a pipe, to the stderr of zan, and
/// give each line to `on_line` when it comes.
fn copy_lines(child: &mut std::process::Child, on_line: &mut dyn FnMut(&str)) {
    let Some(pipe) = child.stdout.take() else {
        return;
    };
    let mut lines = io::BufReader::new(pipe);
    let mut line = Vec::new();
    while lines.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
        on_line(String::from_utf8_lossy(&line).trim_end());
        // With no stderr left, Lake still builds to the end.
        let _ = io::stderr().lock().write_all(&line);
        line.clear();
    }
}

/// Start the command, call `run` with the process, and wait for its end.
/// Ctrl+C goes to all the processes of the console, so zan ignores it and
/// waits for the program to stop.
#[cfg(windows)]
fn wait_with(
    mut command: Command,
    run: impl FnOnce(&mut std::process::Child),
) -> Result<ExitStatus, Diagnostic> {
    #[allow(unsafe_code, reason = "the console API of Windows has no safe wrapper")]
    // SAFETY: a null handler with `TRUE` only tells Windows to ignore Ctrl+C
    // in this process. The child process does not inherit this setting.
    unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(None, 1);
    }
    let mut child = command.spawn().map_err(|e| run_error(&command, e))?;
    run(&mut child);
    child.wait().map_err(|e| run_error(&command, e))
}

/// Let Ctrl+C stop zan again after [`wait`].
#[cfg(windows)]
pub(crate) fn restore_interrupt() {
    #[allow(unsafe_code, reason = "the console API of Windows has no safe wrapper")]
    // SAFETY: a null handler with `FALSE` gives back the default handling
    // of Ctrl+C in this process.
    unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(None, 0);
    }
}

/// Exit with the exit code of the program. An [`ExitCode`] has only 8 bits,
/// so for a larger code this stops zan at once.
#[cfg(windows)]
pub(crate) fn exit(status: ExitStatus) -> ExitCode {
    let code = status.code().unwrap_or(1);
    match u8::try_from(code) {
        Ok(code) => ExitCode::from(code),
        Err(_) => std::process::exit(code),
    }
}

/// Stop zan at once as the program stopped: with its exit code.
#[cfg(windows)]
pub(crate) fn stop_like(status: ExitStatus) -> ! {
    std::process::exit(status.code().unwrap_or(1));
}

/// Start the command, call `run` with the process, and wait for its end.
/// Ctrl+C and Ctrl+\ go to all the processes of the terminal, so zan
/// catches them and waits for the program to stop. The program gets the
/// default handlers. When zan was started with a signal ignored, as `nohup`
/// does, zan and the program keep it ignored. A signal that came before
/// the program started goes to the program (see `pass_on`).
#[cfg(unix)]
fn wait_with(mut command: Command, run: impl FnOnce(&mut Child)) -> Result<ExitStatus, Diagnostic> {
    CAUGHT.store(0, Ordering::Relaxed);
    let catch = note as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for (signal, before) in SIGNALS.into_iter().zip(&BEFORE) {
        #[allow(unsafe_code, reason = "libc has no safe wrapper for signal")]
        // SAFETY: the handler does one atomic operation with no lock, which
        // is safe in a signal. A new program does not keep a handler, so the
        // child gets the default. An ignored signal stays ignored in the
        // child.
        let old = unsafe { libc::signal(signal, catch) };
        if old == libc::SIG_IGN {
            #[allow(unsafe_code, reason = "libc has no safe wrapper for signal")]
            // SAFETY: this sets one signal back to ignored.
            unsafe {
                libc::signal(signal, libc::SIG_IGN);
            }
        }
        // A second `wait` before `restore_interrupt` finds the handler of
        // the first one, which is not the handler to give back.
        if old != catch && old != libc::SIG_ERR {
            before.store(old, Ordering::Relaxed);
        }
    }
    let mut child = command.spawn().map_err(|e| run_error(&command, e))?;
    pass_on(&mut child).map_err(|e| run_error(&command, e))?;
    run(&mut child);
    child.wait().map_err(|e| run_error(&command, e))
}

/// `child` has just started. A signal that came before it existed did not
/// reach it, so zan sends it to the child, once. A signal that comes later
/// reaches the child through its process group, and zan does not send it
/// again: a program with its own handler can take a second Ctrl+C as "stop
/// at once".
#[cfg(unix)]
fn pass_on(child: &mut Child) -> io::Result<()> {
    let signal = CAUGHT.swap(0, Ordering::Relaxed);
    if signal != 0 {
        // zan sends nothing to a child that has ended.
        if child.try_wait()?.is_some() {
            return Ok(());
        }
        if let Ok(pid) = libc::pid_t::try_from(child.id()) {
            #[allow(unsafe_code, reason = "libc has no safe wrapper for kill")]
            // SAFETY: `kill` only sends a signal. zan has not yet waited for
            // the child, so the pid is still the child's, also if it has
            // just ended.
            unsafe {
                libc::kill(pid, signal);
            }
        }
    }
    Ok(())
}

/// Give Ctrl+C and Ctrl+\ back the handlers that they had before
/// [`wait`], so that they stop zan again, but not when zan was started
/// with them ignored.
#[cfg(unix)]
pub(crate) fn restore_interrupt() {
    for (signal, before) in SIGNALS.into_iter().zip(&BEFORE) {
        #[allow(unsafe_code, reason = "libc has no safe wrapper for signal")]
        // SAFETY: the handler is one that this process had before `wait`:
        // the default, ignore, or a function of this program.
        unsafe {
            libc::signal(signal, before.load(Ordering::Relaxed));
        }
    }
}

/// The signals that [`wait`] catches.
#[cfg(unix)]
const SIGNALS: [libc::c_int; 2] = [libc::SIGINT, libc::SIGQUIT];

/// The handlers of [`SIGNALS`] from before [`wait`].
#[cfg(unix)]
static BEFORE: [AtomicUsize; 2] = [const { AtomicUsize::new(libc::SIG_DFL) }; 2];

/// The first signal of [`SIGNALS`] since [`wait`] began, or 0.
#[cfg(unix)]
static CAUGHT: AtomicI32 = AtomicI32::new(0);

/// The handler of [`wait`]. It only notes the first signal in [`CAUGHT`].
#[cfg(unix)]
extern "C" fn note(signal: libc::c_int) {
    let _ = CAUGHT.compare_exchange(0, signal, Ordering::Relaxed, Ordering::Relaxed);
}

/// Exit with the exit code of the program. If a signal stopped the
/// program, stop zan with the same signal.
#[cfg(unix)]
pub(crate) fn exit(status: ExitStatus) -> ExitCode {
    use std::os::unix::process::ExitStatusExt as _;
    if let Some(signal) = status.signal() {
        #[allow(unsafe_code, reason = "libc has no safe wrapper for signal and raise")]
        // SAFETY: these calls change only the handler of one signal of this
        // process, and send that signal to this process.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
        return ExitCode::from(u8::try_from(128 + signal).unwrap_or(1));
    }
    status.code().map_or(ExitCode::FAILURE, |code| {
        ExitCode::from(u8::try_from(code).unwrap_or(1))
    })
}

/// Stop zan at once as the program stopped: with the same signal, or
/// else with its exit code. A signal that zan ignores gives the exit code
/// of the shell, 128 and the signal.
#[cfg(unix)]
pub(crate) fn stop_like(status: ExitStatus) -> ! {
    use std::os::unix::process::ExitStatusExt as _;
    if let Some(signal) = status.signal() {
        let _ = exit(status);
        std::process::exit(128 + signal);
    }
    std::process::exit(status.code().unwrap_or(1));
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    // `CAUGHT` holds a signal as if it came after the handler was in place
    // but before the spawn. The child gets it once. With no signal, the
    // child ends as it would. The two cases share `CAUGHT`, so they are in
    // one test. The test uses SIGTERM, because a shell can start the tests
    // with SIGINT ignored, and the child would keep it ignored.
    #[test]
    fn a_signal_before_the_spawn_reaches_the_child_once() {
        use std::os::unix::process::ExitStatusExt as _;
        CAUGHT.store(libc::SIGTERM, Ordering::Relaxed);
        let mut child = Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap_or_else(|e| panic!("{e}"));
        pass_on(&mut child).unwrap_or_else(|e| panic!("{e}"));
        let status = child.wait().unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(status.signal(), Some(libc::SIGTERM));
        assert_eq!(CAUGHT.load(Ordering::Relaxed), 0);
        let mut child = Command::new("sh")
            .args(["-c", "exit 3"])
            .spawn()
            .unwrap_or_else(|e| panic!("{e}"));
        pass_on(&mut child).unwrap_or_else(|e| panic!("{e}"));
        let status = child.wait().unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(status.code(), Some(3));
    }

    #[test]
    fn each_form_of_dir_names_a_project() {
        let dirs = |words: &[&str]| -> Vec<PathBuf> {
            let args: Vec<OsString> = std::iter::once("lake")
                .chain(words.iter().copied())
                .map(OsString::from)
                .collect();
            project_dirs(&args)
        };
        let cwd_and = |dir: &str| vec![PathBuf::from("."), PathBuf::from(dir)];
        assert_eq!(dirs(&["build"]), vec![PathBuf::from(".")]);
        assert_eq!(dirs(&["-d", "p", "build", "-K"]), cwd_and("p"));
        assert_eq!(dirs(&["build", "-d=p"]), cwd_and("p"));
        assert_eq!(dirs(&["build", "-dp"]), cwd_and("p"));
        assert_eq!(dirs(&["build", "-d  p"]), cwd_and("p"));
        assert_eq!(dirs(&["--dir", "p", "build"]), cwd_and("p"));
        assert_eq!(dirs(&["build", "--dir=p"]), cwd_and("p"));
        assert_eq!(dirs(&["build", "--dir=a=b"]), cwd_and("a=b"));
        assert_eq!(dirs(&["build", "--dir p"]), cwd_and("p"));
        assert_eq!(dirs(&["build", "--dir p=q"]), cwd_and("p"));
        // `-Rd` is `-R` with the value `d`, and `--dirx` is no option.
        assert_eq!(dirs(&["-Rd", "p", "--dirx", "q"]), vec![PathBuf::from(".")]);
        // More directories than Lake uses: the value of `-K`, after `--`.
        assert_eq!(
            dirs(&["-K", "-d", "p", "env", "--", "x", "-d", "q"]),
            vec![PathBuf::from("."), PathBuf::from("p"), PathBuf::from("q")]
        );
        assert_eq!(dirs(&["build", "-d"]), vec![PathBuf::from(".")]);
    }

    #[test]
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
