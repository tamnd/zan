//! Output for zan: number and size formats, colour, diagnostics and the
//! `--json` event stream.
//!
//! Library crates do not print. They return values and diagnostics, and the
//! binary uses this crate to show them.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

pub mod color;
pub mod format;
pub mod json;
pub mod path;
pub mod render;

pub use color::{ColorChoice, Environment, Painter, Style};
pub use json::Event;
pub use render::{RenderOptions, render};

use std::collections::HashSet;
use std::io::{self, Write};
use std::sync::Mutex;
use std::time::Instant;
use zan_errors::{Code, Diagnostic, Level};

/// How much zan writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// Summary lines, warnings and errors.
    #[default]
    Normal,
    /// Show more: all detail lines and documentation links (`-v`).
    Verbose,
    /// Warnings and errors only (`-q`).
    Quiet,
    /// Errors only (`-qq`).
    Silent,
    /// Events on stdout, and nothing on stderr (`--json`).
    Json,
}

/// Writes diagnostics and summary lines in the current mode.
///
/// The printer remembers which warnings it wrote with [`Printer::warn_once`],
/// so that a warning with the same code and message shows one time only.
#[derive(Debug)]
pub struct Printer {
    mode: Mode,
    color: bool,
    start: Instant,
    seen: Mutex<HashSet<(Code, String)>>,
}

impl Printer {
    /// Make a printer.
    pub fn new(mode: Mode, color: bool) -> Self {
        Self {
            mode,
            color: color && mode != Mode::Json,
            start: Instant::now(),
            seen: Mutex::new(HashSet::new()),
        }
    }

    /// The mode.
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// A painter for the stderr stream.
    pub fn painter(&self) -> Painter {
        Painter::new(self.color)
    }

    /// Milliseconds since the printer was made.
    pub fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Write a diagnostic to `err`, or as an event to `out` in JSON mode.
    pub fn diagnostic(
        &self,
        diagnostic: &Diagnostic,
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> io::Result<()> {
        match (self.mode, diagnostic.level()) {
            (Mode::Json, _) => Event::diagnostic(diagnostic, self.elapsed_ms()).write_to(out),
            (Mode::Silent, Level::Warning) => Ok(()),
            (mode, _) => {
                let text = render(
                    diagnostic,
                    RenderOptions {
                        color: self.color,
                        verbose: mode == Mode::Verbose,
                    },
                );
                err.write_all(text.as_bytes())
            }
        }
    }

    /// Write a warning one time only for each code and message.
    ///
    /// Return true if the warning was written.
    pub fn warn_once(
        &self,
        diagnostic: &Diagnostic,
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> io::Result<bool> {
        let key = (diagnostic.code(), diagnostic.message().to_owned());
        let first = self
            .seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key);
        if first {
            self.diagnostic(diagnostic, out, err)?;
        }
        Ok(first)
    }

    /// Write a summary line, for example `Installed v4.37.1 in 9.4s`.
    ///
    /// Quiet, silent and JSON modes do not write summary lines.
    pub fn summary(&self, line: &str, err: &mut dyn Write) -> io::Result<()> {
        match self.mode {
            Mode::Normal | Mode::Verbose => writeln!(err, "{line}"),
            Mode::Quiet | Mode::Silent | Mode::Json => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn warning() -> Diagnostic {
        Diagnostic::new(Code::LinkFallback, "Using copies")
    }

    #[test]
    fn warn_once_writes_one_time() {
        let p = Printer::new(Mode::Normal, false);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert!(p.warn_once(&warning(), &mut out, &mut err).unwrap());
        assert!(!p.warn_once(&warning(), &mut out, &mut err).unwrap());
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "warning[Z0510]: Using copies\n"
        );
        assert_eq!(out, b"");
    }

    #[test]
    fn silent_mode_drops_warnings_and_keeps_errors() {
        let p = Printer::new(Mode::Silent, false);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        p.diagnostic(&warning(), &mut out, &mut err).unwrap();
        assert_eq!(err, b"");
        let e = Diagnostic::new(Code::NoProject, "No project found");
        p.diagnostic(&e, &mut out, &mut err).unwrap();
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "error[Z0304]: No project found\n"
        );
    }

    #[test]
    fn json_mode_writes_events_to_stdout() {
        let p = Printer::new(Mode::Json, true);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        p.diagnostic(&warning(), &mut out, &mut err).unwrap();
        p.summary("Installed", &mut err).unwrap();
        assert_eq!(err, b"");
        let line = String::from_utf8(out).unwrap();
        assert!(line.starts_with(r#"{"zan":1,"type":"warning","t":"#));
        assert!(line.ends_with('\n'));
    }

    #[test]
    fn quiet_mode_drops_summaries() {
        let p = Printer::new(Mode::Quiet, false);
        let mut err = Vec::new();
        p.summary("Installed", &mut err).unwrap();
        assert_eq!(err, b"");
        let p = Printer::new(Mode::Normal, false);
        p.summary("Installed", &mut err).unwrap();
        assert_eq!(err, b"Installed\n");
    }
}
