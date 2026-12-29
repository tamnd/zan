//! The `zan` binary.
//!
//! The binary selects its behaviour from the program name (`argv[0]`). Then
//! it parses the arguments, reads the environment one time and runs the
//! command.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

use std::ffi::OsString;
use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;
use std::sync::{Mutex, MutexGuard, PoisonError};

mod active;
mod build;
mod cache;
mod cache_get;
mod cache_put;
mod cache_stage;
mod checkout;
mod clock;
#[cfg(zan_crate_list)]
mod crate_list;
mod deps;
mod disk;
mod doctor;
mod drivers;
mod elan;
mod engine;
mod executables;
mod explain;
mod export;
mod gate;
mod gc_data;
mod graph;
#[cfg(unix)]
mod lake;
mod leantar;
mod lint;
mod lock;
mod maintain;
mod mirror;
mod net;
mod noop;
mod objects;
mod outdated;
mod pack;
mod pack_import;
mod pinned;
mod plan;
mod pool;
mod project;
mod proxy;
mod publish;
mod run;
mod screen;
mod selfcmd;
#[cfg(unix)]
mod serve;
#[cfg(unix)]
mod setup;
mod shared;
mod sync;
mod timings;
mod tool;
mod toolchain;
mod update;
mod vendor;
mod watch;
mod why_rebuild;

use serde_json::Value;
use zan_cli::args::{
    CacheCommand, Command, ElanCommand, ExportCommand, GlobalArgs, SelfCommand, ToolCommand,
    ToolchainCommand,
};
use zan_cli::{AVAILABLE, Cli, OverrideError, Personality};
use zan_errors::{Diagnostic, Exit};
use zan_output::{Environment, Event, Mode, Painter, Printer, Style};

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The type of the last event of each command.
const RESULT: &str = "result";
const PLAN_URL: &str = "https://github.com/tamnd/zan/issues/1";

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().collect();
    let argv0 = args.first().cloned().unwrap_or_default();
    #[cfg(unix)]
    if args.get(1).is_some_and(|arg| arg == lake::RECORD) {
        return lake::record_and_run(&args);
    }
    match Personality::from_argv0(&argv0) {
        Personality::Zan => run_zan(args),
        Personality::Zanx => run_zan(zan_cli::zanx_to_zan(args)),
        Personality::Lake => proxy::run("lake", args),
        Personality::Elan => elan::run(&args),
        Personality::Proxy(name) => proxy::run(&name, args),
    }
}

fn run_zan(mut args: Vec<OsString>) -> ExitCode {
    // The fast path: no clap and no environment for `zan --version`.
    if args.len() == 2 && (args[1] == "--version" || args[1] == "-V") {
        let _ = writeln!(io::stdout().lock(), "zan {VERSION}");
        return ExitCode::SUCCESS;
    }

    // An update on Windows leaves the old binary as `zan.exe.old-<pid>`,
    // because Windows does not delete a running executable.
    #[cfg(windows)]
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        zan_self::cleanup_old(dir);
    }

    let json = asks_json(&args);
    let toolchain = match zan_cli::take_toolchain_override(&mut args) {
        Ok(toolchain) => toolchain,
        Err(err) => {
            let message = override_error(&err);
            return if json {
                json_usage_error(message)
            } else {
                usage_error(message)
            };
        }
    };

    let mut cli = match zan_cli::parse(args) {
        Ok(cli) => cli,
        Err(err) if json && err.use_stderr() => {
            let text = err.to_string();
            return json_usage_error(text.strip_prefix("error: ").unwrap_or(&text).trim_end());
        }
        Err(err) => {
            let _ = err.print();
            return ExitCode::from(u8::try_from(err.exit_code()).unwrap_or(2));
        }
    };
    if toolchain.is_some() {
        cli.global.toolchain = toolchain;
    }

    let out = Output::new(&cli.global);
    let path = cli.command.path();
    let code = run_command(cli, &out);
    if zan_cli::data::OWN_STDOUT.contains(&path.as_str()) {
        code
    } else {
        out.end(&path, code)
    }
}

/// Run the command that the user gave.
fn run_command(cli: Cli, out: &Output) -> ExitCode {
    let path = cli.command.path();
    if !AVAILABLE.contains(&path.as_str()) {
        return not_available(&path, out);
    }
    if let Some(option) = &cli.unavailable.option {
        return out.error(&missing(option), Exit::Usage);
    }
    // The script or the help stays the only output.
    if !matches!(
        cli.command,
        Command::GenerateShellCompletion(_) | Command::Help(_)
    ) {
        warn_variables(&cli.unavailable.variables, out);
    }
    match cli.command {
        Command::GenerateShellCompletion(args) => {
            // A closed pipe, as in `| head`, is not an error of zan.
            let _ = zan_cli::write_completions(args.shell, &mut io::stdout().lock());
            Exit::Success.into()
        }
        Command::Help(args) => match zan_cli::help_text(&args.topic) {
            Ok(text) => {
                let _ = io::stdout().lock().write_all(text.as_bytes());
                Exit::Success.into()
            }
            Err(err) => out.error(&err.to_string(), Exit::Usage),
        },
        Command::Toolchain(command) => toolchain_command(command, &cli.global, out),
        Command::Cache(command) => cache_command(command, &cli.global, out),
        Command::Gc(args) => out.finish(maintain::gc(&args, &cli.global, out)),
        Command::Zan(SelfCommand::Update { version, dry_run }) => out.finish(selfcmd::update(
            version.as_deref(),
            dry_run,
            &cli.global,
            out,
        )),
        Command::Zan(SelfCommand::Install { as_elan }) => {
            out.finish(selfcmd::install(as_elan, out))
        }
        Command::Elan(ElanCommand::Restore) => out.finish(selfcmd::restore_elan(out)),
        Command::Zan(SelfCommand::Uninstall { purge, yes }) => {
            selfcmd::uninstall(purge, yes, &cli.global, out)
        }
        Command::New(args) => project::new(&args, &cli.global, out),
        Command::Init(args) => project::init(&args, &cli.global, out),
        Command::Doctor(args) => doctor::run(&args, &cli.global, out),
        Command::Update(args) => update::run(&args, &cli.global, out),
        Command::Add(args) => deps::run_add(&args, &cli.global, out),
        Command::Remove(args) => deps::run_remove(&args, &cli.global, out),
        Command::Upgrade(args) => deps::run_upgrade(&args, &cli.global, out),
        Command::Tree(args) => graph::run_tree(&args, &cli.global, out),
        Command::Why(args) => graph::run_why(&args, &cli.global, out),
        Command::Outdated => outdated::run(&cli.global, out),
        Command::Lock(args) => lock::run(&args, &cli.global, out),
        Command::Sync(args) => sync::run(&args, &cli.global, out),
        Command::Plan(args) => plan::run(&args, &cli.global, out),
        Command::Build(args) => build::run(&args, &cli.global, out),
        Command::Run(args) => run::run(&args, &cli.global, out),
        Command::Test(args) => drivers::run_test(&args, &cli.global, out),
        Command::Lint(args) => lint::run(lint::Tool::Lint, &args, &cli.global, out),
        Command::Check(args) => lint::run(lint::Tool::Check, &args, &cli.global, out),
        Command::WhyRebuild(args) => why_rebuild::run(&args, &cli.global, out),
        Command::Watch(args) => watch::run(&args, &cli.global, out),
        Command::Tool(ToolCommand::Run {
            tool,
            exe,
            yes,
            args,
        }) => tool::run(&tool, (exe.as_deref(), yes), &args, &cli.global),
        Command::Pool(args) => pool::run(&args, &cli.global),
        Command::Publish(args) => publish::run(&args, &cli.global, out),
        Command::Pack(args) => out.finish(pack::run(&args, &cli.global, out)),
        Command::Vendor(args) => vendor::run(&args, &cli.global, out),
        Command::Export(ExportCommand::Nix(args)) => {
            out.finish(export::nix(&args, &cli.global, out))
        }
        command => not_available(&command.path(), out),
    }
}

/// Run a `zan cache` command.
fn cache_command(command: CacheCommand, global: &GlobalArgs, out: &Output) -> ExitCode {
    match command {
        CacheCommand::Get(args) => out.finish(cache_get::get(&args, global, out)),
        CacheCommand::Dir => out.finish(maintain::dir(global, out)),
        CacheCommand::Size => out.finish(maintain::size(global, out)),
        CacheCommand::Clean { packages } => out.finish(maintain::clean(&packages, global, out)),
        CacheCommand::Prune { ci, dry_run } => {
            out.finish(maintain::prune(ci, dry_run, global, out))
        }
        CacheCommand::Verify => out.finish(maintain::verify(global, out)),
        CacheCommand::Stage(args) => out.finish(cache_stage::stage(&args, global, out)),
        CacheCommand::Unstage(args) => out.finish(cache_stage::unstage(&args, global, out)),
        CacheCommand::Put(args) => out.finish(cache_put::put(&args, global, out)),
        CacheCommand::PutStaged(args) => out.finish(cache_put::put_staged(&args, global, out)),
        command @ CacheCommand::Stats => not_available(&Command::Cache(command).path(), out),
    }
}

/// Run a `zan toolchain` command.
fn toolchain_command(command: ToolchainCommand, global: &GlobalArgs, out: &Output) -> ExitCode {
    match command {
        ToolchainCommand::Install { toolchains } => {
            out.finish(toolchain::install(&toolchains, global, out))
        }
        ToolchainCommand::List => out.finish(toolchain::list(global, out)),
        ToolchainCommand::Uninstall { toolchains } => {
            out.finish(toolchain::uninstall(&toolchains, global, out))
        }
        ToolchainCommand::Show => out.finish(active::show(global, out)),
        ToolchainCommand::Which { tool } => out.finish(active::which(&tool, global, out)),
        ToolchainCommand::Default { toolchain } => {
            out.finish(active::default(&toolchain, global, out))
        }
        ToolchainCommand::Pin {
            toolchain,
            set_override,
            path,
            unset,
            channel,
        } => {
            let args = active::PinArgs {
                toolchain: toolchain.as_deref(),
                set_override,
                path: path.as_deref(),
                unset,
                channel,
            };
            out.finish(active::pin(&args, global, out))
        }
        command => not_available(&Command::Toolchain(command).path(), out),
    }
}

/// The error for a command that this version of zan does not have yet.
fn not_available(path: &str, out: &Output) -> ExitCode {
    out.error(&missing(&format!("zan {path}")), Exit::Failure)
}

/// The message for a command or an option that this version does not have.
fn missing(what: &str) -> String {
    format!("`{what}` is not available in zan {VERSION}. See {PLAN_URL} for the plan")
}

/// One warning for the environment variables of options that this version
/// does not have. It is not an error, because a CI image can set them for
/// a later version.
fn warn_variables(names: &[String], out: &Output) {
    if names.is_empty() {
        return;
    }
    let list: Vec<String> = names.iter().map(|name| format!("`{name}`")).collect();
    let have = if names.len() == 1 { "has" } else { "have" };
    out.warn(&format!(
        "{} {have} no effect in zan {VERSION}",
        list.join(", ")
    ));
}

/// Writes events, summaries and errors in the output mode of the command.
#[derive(Debug)]
struct Output {
    printer: Printer,
    painter: Painter,
    /// Draw progress on stderr. It is off for JSON, for `-q` and when stderr
    /// is not a terminal.
    progress: bool,
    /// What the last event of the command says.
    last: Mutex<Last>,
}

/// The parts of the `result` event, which comes at the end of each command
/// with `--json`.
#[derive(Debug, Default)]
struct Last {
    /// The `result` event of a command that makes its own.
    result: Option<Event>,
    /// The `data` of the other commands.
    data: Option<Value>,
    /// The `data` of a command that zan also runs as a part of others, and
    /// the commands whose `data` it is.
    inside: Option<(&'static [&'static str], Value)>,
}

impl Output {
    fn new(global: &GlobalArgs) -> Self {
        let lookup = |name: &str| std::env::var_os(name);
        let settings = global.output(lookup);
        let env = Environment::from_lookup(lookup);
        let terminal = io::stderr().is_terminal();
        let color = settings.color.use_color(&env, terminal);
        let progress = settings.progress && terminal && settings.mode != Mode::Json;
        Self::of(Printer::new(settings.mode, color), progress)
    }

    fn of(printer: Printer, progress: bool) -> Self {
        Self {
            painter: printer.painter(),
            printer,
            progress,
            last: Mutex::default(),
        }
    }

    fn mode(&self) -> Mode {
        self.printer.mode()
    }

    fn elapsed_ms(&self) -> u64 {
        self.printer.elapsed_ms()
    }

    /// Write a JSON event to stdout. Other modes write nothing. A `result`
    /// event waits for the end of the command, see [`Output::end`].
    fn event(&self, event: &Event) {
        if self.mode() != Mode::Json {
            return;
        }
        if event.kind() == RESULT {
            self.last().result = Some(event.clone());
        } else {
            let _ = event.write_to(io::stdout().lock());
        }
    }

    /// Write the event that says what the command did. Its fields are also
    /// the `data` of the `result` event.
    fn done(&self, event: &Event) {
        self.event(event);
        self.data(event.data());
    }

    /// Write an event as [`Output::done`] does, for work that is most often
    /// a part of another command. Its fields are the `data` of `commands`
    /// only.
    fn done_inside(&self, commands: &'static [&'static str], event: &Event) {
        self.event(event);
        self.last().inside = Some((commands, event.data().into()));
    }

    /// Set the `data` of the `result` event.
    fn data(&self, data: impl Into<Value>) {
        // A debug build checks the data in each mode, see `end`.
        if self.mode() == Mode::Json || cfg!(debug_assertions) {
            self.last().data = Some(data.into());
        }
    }

    /// Add a field to the `data` that the command has.
    fn add_data(&self, name: &str, value: impl Into<Value>) {
        if let Some(Value::Object(data)) = &mut self.last().data {
            data.insert(name.to_owned(), value.into());
        }
    }

    fn last(&self) -> MutexGuard<'_, Last> {
        self.last.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Write the `result` event, the last line of each command with
    /// `--json`. `command` is the name of the command, and `code` is the
    /// exit code of zan.
    ///
    /// # Panics
    ///
    /// In a debug build, if the fields are not those of
    /// [`zan_cli::data::ANSWERS`]. So each test of a command also tests what
    /// the documentation says about its result.
    fn end(&self, command: &str, code: ExitCode) -> ExitCode {
        let json = self.mode() == Mode::Json;
        if !json && !cfg!(debug_assertions) {
            return code;
        }
        let Last {
            result,
            data,
            inside,
        } = std::mem::take(&mut *self.last());
        let inside = inside.filter(|(of, _)| of.contains(&command));
        let data = data.or(inside.map(|(_, data)| data));
        if !json && data.is_none() {
            // Some commands make their data only for JSON.
            return code;
        }
        // `ExitCode` does not give its number, only a comparison.
        let number = (0..=u8::MAX).find(|&n| ExitCode::from(n) == code);
        let now = self.elapsed_ms();
        let fields = |event: Event| {
            event
                .field("ok", code == ExitCode::SUCCESS)
                .field("exit_code", number)
                .field("elapsed_ms", now)
        };
        let event = match result {
            Some(own) => fields(own.at(now)),
            None => fields(Event::new(RESULT, now)).field("data", data),
        };
        if json {
            let _ = event.write_to(io::stdout().lock());
        }
        if cfg!(debug_assertions) {
            let faults = zan_cli::data::faults(command, &event.data());
            assert!(
                faults.is_empty(),
                "the result of `zan {command}` is not as in zan_cli::data: {faults:#?}"
            );
        }
        code
    }

    /// Write a summary line to stderr, except in quiet and JSON modes.
    fn summary(&self, line: &str) {
        let _ = self.printer.summary(line, &mut io::stderr().lock());
    }

    /// Write the error of a command, if any, and give the exit code.
    fn finish(&self, result: Result<(), Diagnostic>) -> ExitCode {
        match result {
            Ok(()) => Exit::Success.into(),
            Err(diagnostic) => {
                let _ = self.printer.diagnostic(
                    &diagnostic,
                    &mut io::stdout().lock(),
                    &mut io::stderr().lock(),
                );
                diagnostic.exit_status().into()
            }
        }
    }

    /// Write a warning to stderr, or a `warning` event in JSON mode.
    /// Silent mode writes nothing.
    fn warn(&self, message: &str) {
        match self.mode() {
            Mode::Json => {
                self.event(&Event::new("warning", self.elapsed_ms()).field("message", message));
            }
            Mode::Silent => {}
            _ => {
                let label = self.painter.paint(Style::Warning, "warning");
                let text = self.painter.paint_code_spans(message);
                let _ = writeln!(io::stderr().lock(), "{label}: {text}");
            }
        }
    }

    /// Write a note to stderr, except in quiet, silent and JSON modes.
    fn note(&self, message: &str) {
        self.summary(&format!("note: {message}"));
    }

    /// Write a diagnostic, most often a warning. The command goes on.
    fn warn_diagnostic(&self, diagnostic: &Diagnostic) {
        let _ = self.printer.diagnostic(
            diagnostic,
            &mut io::stdout().lock(),
            &mut io::stderr().lock(),
        );
    }

    fn error(&self, message: &str, exit: Exit) -> ExitCode {
        if self.mode() == Mode::Json {
            // An error with a code has `exit_code`. `exit` is the old name.
            let event = Event::new("error", self.elapsed_ms())
                .field("message", message)
                .field("exit", exit.code())
                .field("exit_code", exit.code());
            let _ = event.write_to(io::stdout().lock());
        } else {
            let label = self.painter.paint(Style::Error, "error");
            let text = self.painter.paint_code_spans(message);
            let _ = writeln!(io::stderr().lock(), "{label}: {text}");
        }
        exit.into()
    }
}

/// The usage error for a bad `+toolchain` argument.
fn override_error(err: &OverrideError) -> &'static str {
    match err {
        OverrideError::Empty => "`+` must have a toolchain name after it",
        OverrideError::NotUtf8 => "the toolchain name after `+` is not valid UTF-8",
    }
}

/// Whether the user asks for JSON, before zan knows if the command line is
/// correct: `--json` before a `--`, or `ZAN_JSON`.
fn asks_json(args: &[OsString]) -> bool {
    let mut options = args.iter().take_while(|arg| *arg != "--");
    options.any(|arg| arg == "--json")
        || std::env::var_os("ZAN_JSON").is_some_and(|value| zan_cli::value::is_on(&value))
}

/// The error for a wrong command line in JSON. The `result` event is the
/// last line here too.
fn json_usage_error(message: &str) -> ExitCode {
    let out = Output::of(Printer::new(Mode::Json, false), false);
    out.end("", out.error(message, Exit::Usage))
}

fn usage_error(message: &str) -> ExitCode {
    let painter =
        Painter::new(io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none());
    let label = painter.paint(Style::Error, "error");
    let _ = writeln!(io::stderr().lock(), "{label}: {message}");
    Exit::Usage.into()
}

#[cfg(test)]
mod global_options;
#[cfg(test)]
mod hint_commands;
