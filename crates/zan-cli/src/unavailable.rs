//! The commands that this version of zan runs, and the global options that
//! have no effect in it.
//!
//! The definitions in [`crate::args`] also have the options that a later
//! version gives an effect. The help and the completions do not show them.
//! On the command line such an option is an error of the binary, and its
//! environment variable is a warning.

use clap::builder::Resettable;
use clap::parser::ValueSource;
use clap::{ArgMatches, Command};

use crate::value::is_on;

/// The commands that this version of zan runs, as
/// [`Command::path`](crate::Command::path) gives them. The binary gives an
/// error for the others. A test there checks that the hints and messages
/// name only these commands.
pub const AVAILABLE: &[&str] = &[
    "new",
    "init",
    "toolchain install",
    "toolchain list",
    "toolchain uninstall",
    "toolchain pin",
    "toolchain default",
    "toolchain which",
    "toolchain show",
    "cache get",
    "cache clean",
    "cache prune",
    "cache verify",
    "cache dir",
    "cache size",
    "cache put",
    "cache put-staged",
    "cache stage",
    "cache unstage",
    "gc",
    "update",
    "upgrade",
    "add",
    "remove",
    "tree",
    "why",
    "outdated",
    "plan",
    "build",
    "run",
    "test",
    "lint",
    "check",
    "why-rebuild",
    "watch",
    "lock",
    "sync",
    "pack",
    "pack import",
    "vendor",
    "export nix",
    "self update",
    "self install",
    "self uninstall",
    "elan restore",
    "tool run",
    "pool",
    "publish",
    "doctor",
    "generate-shell-completion",
    "help",
];

/// The fields of [`GlobalArgs`](crate::GlobalArgs) that no code reads.
/// Remove a name when the option gets an effect. A test of the `zan` crate
/// checks that each field is here or has a reader.
pub const NOT_AVAILABLE: &[&str] = &[
    "refresh",
    "no_revocation_check",
    "preview",
    "preview_features",
    "config_file",
    "no_config",
    "reconfigure",
    "show_settings",
];

/// What a command line and its environment ask of the options in
/// [`NOT_AVAILABLE`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Unavailable {
    /// The first of these options on the command line, for example `--preview`.
    pub option: Option<String>,
    /// The environment variables of these options that have a value.
    pub variables: Vec<String>,
}

/// Hide the options in [`NOT_AVAILABLE`]. They also lose their environment
/// variables, so clap does not check the values of these.
pub(crate) fn hide(command: Command) -> Command {
    NOT_AVAILABLE.iter().fold(command, |command, id| {
        command.mut_arg(id, |arg| arg.hide(true).env(Resettable::Reset))
    })
}

/// The environment variables of the options in [`NOT_AVAILABLE`] that are
/// set. A flag with a value such as `0` asks for nothing. `command` is the
/// command before [`hide`].
pub(crate) fn variables(command: &Command) -> Vec<String> {
    command
        .get_arguments()
        .filter(|arg| NOT_AVAILABLE.contains(&arg.get_id().as_str()))
        .filter_map(|arg| {
            let name = arg.get_env()?;
            let value = std::env::var_os(name)?;
            let set = if arg.get_action().takes_values() {
                !value.is_empty()
            } else {
                is_on(&value)
            };
            set.then(|| name.to_string_lossy().into_owned())
        })
        .collect()
}

/// The first option in [`NOT_AVAILABLE`] that is on the command line.
pub(crate) fn option(command: &Command, matches: &ArgMatches) -> Option<String> {
    command
        .get_arguments()
        .filter(|arg| NOT_AVAILABLE.contains(&arg.get_id().as_str()))
        .find(|arg| matches.value_source(arg.get_id().as_str()) == Some(ValueSource::CommandLine))
        .and_then(|arg| arg.get_long())
        .map(|long| format!("--{long}"))
}
