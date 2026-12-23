//! `--locked` and `--frozen`: zan must not change `lake-manifest.json` or
//! `lean-toolchain`.
//!
//! A command whose purpose is such a change calls [`refuse`] first, before
//! it reads the project or uses the network. A command that changes a file
//! only sometimes finds out if it would, and then gives
//! [`Hold::diagnostic`] before the first write. Both options give Z0308.
//! `tests/pinned.rs` has the table of these commands.
//!
//! The `lean` and `lake` proxies do not read `ZAN_LOCKED` and
//! `ZAN_FROZEN`, so a `lake update` that you run works as without zan.

use zan_cli::args::GlobalArgs;
use zan_errors::{Code, Diagnostic};

/// The option that holds the two files as they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hold {
    /// `--locked`.
    Locked,
    /// `--frozen`.
    Frozen,
}

impl Hold {
    /// The option of this run, if there is one.
    pub(crate) fn of(global: &GlobalArgs) -> Option<Self> {
        if global.locked {
            Some(Hold::Locked)
        } else if global.frozen {
            Some(Hold::Frozen)
        } else {
            None
        }
    }

    /// The option, and its variable.
    fn names(self) -> (&'static str, &'static str) {
        match self {
            Hold::Locked => ("--locked", "ZAN_LOCKED"),
            Hold::Frozen => ("--frozen", "ZAN_FROZEN"),
        }
    }

    /// The error of a command. `change` says what the command does, for
    /// example "`zan add` changes the manifest".
    pub(crate) fn diagnostic(self, change: &str) -> Diagnostic {
        let (option, _) = self.names();
        Diagnostic::new(
            Code::ManifestOutOfDate,
            format!("{change}, and `{option}` does not allow a change"),
        )
    }

    /// The hint to run `command` without the option. It names the variable
    /// too, if that is set: then the user can have given no option.
    pub(crate) fn run_without(self, command: &str) -> String {
        let (option, variable) = self.names();
        let more = if zan_cli::value::env_flag(variable) {
            format!(" and `{variable}`")
        } else {
            String::new()
        };
        format!("Run {command} without `{option}`{more}")
    }
}

/// Refuse `zan <command>` with `--locked` or `--frozen`. `files` says what
/// the command changes.
pub(crate) fn refuse(command: &str, files: &str, global: &GlobalArgs) -> Result<(), Diagnostic> {
    let Some(hold) = Hold::of(global) else {
        return Ok(());
    };
    let command = format!("`zan {command}`");
    Err(hold
        .diagnostic(&format!("{command} changes {files}"))
        .hint(hold.run_without(&command)))
}
