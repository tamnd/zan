//! Output settings from the global options and the environment.

use std::ffi::OsString;

use zan_output::{ColorChoice, Mode};

use crate::args::{ColorArg, GlobalArgs};

/// How zan writes output for one command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputSettings {
    /// The output mode.
    pub mode: Mode,
    /// The verbosity level: 0 is normal, and 1 to 3 come from `-v` to `-vvv`.
    pub verbosity: u8,
    /// The colour choice.
    pub color: ColorChoice,
    /// Show progress bars. The binary also turns them off when stderr is not a terminal.
    pub progress: bool,
}

impl GlobalArgs {
    /// Makes the output settings. `lookup` reads environment variables, for
    /// example `std::env::var_os`. `ZAN_QUIET` and `ZAN_VERBOSE` hold a number
    /// and apply only when the flags are not on the command line.
    pub fn output(&self, lookup: impl Fn(&str) -> Option<OsString>) -> OutputSettings {
        let level = |name: &str| -> u8 {
            lookup(name)
                .and_then(|v| v.to_str().and_then(|s| s.trim().parse().ok()))
                .unwrap_or(0)
        };
        let (quiet, verbose) = if self.quiet > 0 || self.verbose > 0 {
            (self.quiet, self.verbose)
        } else {
            (level("ZAN_QUIET"), level("ZAN_VERBOSE"))
        };
        let mode = if self.json {
            Mode::Json
        } else if quiet >= 2 {
            Mode::Silent
        } else if quiet == 1 {
            Mode::Quiet
        } else if verbose > 0 {
            Mode::Verbose
        } else {
            Mode::Normal
        };
        let color = match self.color {
            Some(ColorArg::Always) => ColorChoice::Always,
            Some(ColorArg::Never) => ColorChoice::Never,
            Some(ColorArg::Auto) | None => ColorChoice::Auto,
        };
        OutputSettings {
            mode,
            verbosity: verbose.min(3),
            color,
            progress: !self.no_progress && !self.json && quiet == 0,
        }
    }
}
