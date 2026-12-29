//! The command line of zan: the clap definitions of all commands and
//! options, the dispatch on `argv[0]`, and the output settings.
//!
//! This crate and the `zan` binary are the only crates that read the process
//! environment. They give typed settings to the library crates.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

pub mod args;
pub mod data;
pub mod dispatch;
pub mod settings;
pub mod unavailable;
pub mod value;

use std::ffi::OsString;
use std::io::Write;
use std::str::FromStr;

use clap::{CommandFactory, FromArgMatches};
use zan_errors::Code;

pub use args::{Cli, Command, GlobalArgs};
pub use dispatch::{OverrideError, Personality, take_toolchain_override, zanx_to_zan};
pub use settings::OutputSettings;
pub use unavailable::{AVAILABLE, NOT_AVAILABLE, Unavailable};

/// The clap command for zan, for help, completions and the CLI reference.
/// It hides the options that have no effect in this version.
pub fn command() -> clap::Command {
    unavailable::hide(Cli::command())
}

/// The command for the completion scripts. `clap_complete` also writes the
/// hidden options, so this command does not have them.
fn completion_command() -> clap::Command {
    let full = command();
    clap::Command::new("zan")
        .version(env!("CARGO_PKG_VERSION"))
        .about(full.get_about().cloned().unwrap_or_default())
        .disable_help_subcommand(true)
        .args(full.get_arguments().filter(|arg| !arg.is_hide_set()))
        .subcommands(full.get_subcommands())
}

/// Parses the arguments of the zan CLI. The first argument is the program name.
pub fn parse<I, T>(args: I) -> Result<Cli, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cmd = Cli::command();
    let variables = unavailable::variables(&cmd);
    let mut cmd = unavailable::hide(cmd);
    let line: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let matches = cmd.try_get_matches_from_mut(&line)?;
    let mut cli = Cli::from_arg_matches(&matches).map_err(|err| err.format(&mut cmd))?;
    match &mut cli.command {
        Command::Lint(args) | Command::Check(args) => args.keep_escape(&line),
        Command::Run(args) => args.split(&line),
        _ => {}
    }
    cli.unavailable = Unavailable {
        option: unavailable::option(&cmd, &matches),
        variables,
    };
    Ok(cli)
}

/// Writes a completion script for `shell` to `out`.
///
/// `clap_complete` panics when a write fails, for example when the reader
/// of a pipe closes it early. So the script goes into memory first, and the
/// caller gets the write error.
///
/// # Errors
///
/// The error of the write to `out`.
pub fn write_completions(shell: args::Shell, out: &mut dyn Write) -> std::io::Result<()> {
    use clap_complete::Shell as S;
    let mut script = Vec::new();
    let shell = match shell {
        args::Shell::Bash => S::Bash,
        args::Shell::Elvish => S::Elvish,
        args::Shell::Fish => S::Fish,
        args::Shell::Nushell => {
            let generator = clap_complete_nushell::Nushell;
            clap_complete::generate(generator, &mut completion_command(), "zan", &mut script);
            return write_all(out, &script);
        }
        args::Shell::Powershell => S::PowerShell,
        args::Shell::Zsh => S::Zsh,
    };
    clap_complete::generate(shell, &mut completion_command(), "zan", &mut script);
    write_all(out, &script)
}

fn write_all(out: &mut dyn Write, script: &[u8]) -> std::io::Result<()> {
    out.write_all(script)?;
    out.flush()
}

/// An unknown topic for `zan help`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownTopic(pub String);

impl std::fmt::Display for UnknownTopic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "there is no command, error code or topic `{}`", self.0)
    }
}

impl std::error::Error for UnknownTopic {}

/// The text for `zan help <topic>`.
///
/// With no topic, this is the help of zan. A command path (for example
/// `cache get`) gives the help of that command. An error code (for example
/// `Z0201`) gives its summary and the link to its page.
pub fn help_text(topic: &[String]) -> Result<String, UnknownTopic> {
    if let [one] = topic
        && let Ok(code) = Code::from_str(one)
    {
        return Ok(format!(
            "{code}: {}\n\nLevel: {}\nMore information: {}\n",
            code.summary(),
            code.level(),
            code.url()
        ));
    }
    let mut cmd = command();
    cmd.build();
    let mut current = &mut cmd;
    for name in topic {
        current = current
            .find_subcommand_mut(name)
            .ok_or_else(|| UnknownTopic(topic.join(" ")))?;
    }
    Ok(current.render_long_help().to_string())
}

#[cfg(test)]
mod tests {
    #[test]
    fn clap_definitions_are_valid() {
        fn check(cmd: &clap::Command) {
            cmd.clone().debug_assert();
            for sub in cmd.get_subcommands() {
                check(sub);
            }
        }
        let mut cmd = super::command();
        cmd.build();
        check(&cmd);
    }
}
