//! Colour choice and terminal styles.
//!
//! zan uses only the 8 standard colours, so that the user's terminal theme
//! controls the real colours. This crate does not read the environment. The
//! binary reads it once and gives the values in [`Environment`].

/// The value of `--color`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorChoice {
    /// Use colour when the stream is a terminal and the environment allows it.
    #[default]
    Auto,
    /// Always use colour, also into pipes.
    Always,
    /// Never use colour.
    Never,
}

/// The environment variables that control colour and progress.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Environment {
    /// `NO_COLOR` has a value that is not empty.
    pub no_color: bool,
    /// `FORCE_COLOR` has a value that is not empty.
    pub force_color: bool,
    /// `TERM` is `dumb`.
    pub term_dumb: bool,
    /// `ZAN_NO_PROGRESS` has a value that is not empty.
    pub no_progress: bool,
    /// `GITHUB_ACTIONS` is `true`.
    pub github_actions: bool,
}

impl Environment {
    /// Read the values with a lookup function, for example `std::env::var_os`.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<std::ffi::OsString>) -> Self {
        let set = |name: &str| lookup(name).is_some_and(|v| !v.is_empty());
        Self {
            no_color: set("NO_COLOR"),
            force_color: set("FORCE_COLOR"),
            term_dumb: lookup("TERM").is_some_and(|v| v == "dumb"),
            no_progress: set("ZAN_NO_PROGRESS"),
            github_actions: lookup("GITHUB_ACTIONS").is_some_and(|v| v == "true"),
        }
    }
}

impl ColorChoice {
    /// Decide if a stream gets colour.
    ///
    /// `--color always` and `FORCE_COLOR` turn colour on. `--color never`,
    /// `NO_COLOR` and `TERM=dumb` turn it off. Otherwise a terminal gets colour.
    pub fn use_color(self, env: &Environment, is_terminal: bool) -> bool {
        match self {
            ColorChoice::Always => true,
            ColorChoice::Never => false,
            ColorChoice::Auto => {
                if env.force_color {
                    true
                } else if env.no_color || env.term_dumb {
                    false
                } else {
                    is_terminal
                }
            }
        }
    }
}

/// A text style.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    /// `error` labels.
    Error,
    /// `warning` labels.
    Warning,
    /// `hint` labels.
    Hint,
    /// `cause` labels and counts in summaries.
    Bold,
    /// Commands and flags in hints.
    Command,
    /// Package, module and file names.
    Name,
    /// Text of less importance.
    Dim,
}

impl Style {
    const fn ansi(self) -> &'static str {
        match self {
            Style::Error => "\x1b[1;31m",
            Style::Warning => "\x1b[1;33m",
            Style::Hint => "\x1b[1;36m",
            Style::Bold => "\x1b[1m",
            Style::Command => "\x1b[32m",
            Style::Name => "\x1b[36m",
            Style::Dim => "\x1b[2m",
        }
    }
}

const RESET: &str = "\x1b[0m";

/// Write text with a style, or with no style when colour is off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Painter {
    color: bool,
}

impl Painter {
    /// Make a painter. With `color` false, the painter writes plain text.
    pub const fn new(color: bool) -> Self {
        Self { color }
    }

    /// True if the painter writes colour codes.
    pub const fn color(self) -> bool {
        self.color
    }

    /// Write text with a style.
    pub fn paint(self, style: Style, text: &str) -> String {
        if self.color && !text.is_empty() {
            format!("{}{text}{RESET}", style.ansi())
        } else {
            text.to_owned()
        }
    }

    /// Write text, and paint each part in backticks as a command.
    ///
    /// The backticks stay in the output, also when colour is on.
    pub fn paint_code_spans(self, text: &str) -> String {
        if !self.color {
            return text.to_owned();
        }
        let mut out = String::with_capacity(text.len() + 16);
        let mut parts = text.split('`');
        if let Some(first) = parts.next() {
            out.push_str(first);
        }
        let rest: Vec<&str> = parts.collect();
        for (i, part) in rest.iter().enumerate() {
            out.push('`');
            // A part with an even index is inside a span. If no backtick
            // follows it, the span is open, and zan does not paint it.
            if i % 2 == 0 && i + 1 < rest.len() {
                out.push_str(&self.paint(Style::Command, part));
            } else {
                out.push_str(part);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn env(vars: &[(&str, &str)]) -> Environment {
        Environment::from_lookup(|name| {
            vars.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| OsString::from(v))
        })
    }

    #[test]
    fn environment_reads_values() {
        assert_eq!(env(&[]), Environment::default());
        assert!(env(&[("NO_COLOR", "1")]).no_color);
        assert!(!env(&[("NO_COLOR", "")]).no_color);
        assert!(env(&[("TERM", "dumb")]).term_dumb);
        assert!(!env(&[("TERM", "xterm")]).term_dumb);
        assert!(env(&[("GITHUB_ACTIONS", "true")]).github_actions);
    }

    #[test]
    fn color_choice() {
        let plain = Environment::default();
        assert!(ColorChoice::Auto.use_color(&plain, true));
        assert!(!ColorChoice::Auto.use_color(&plain, false));
        assert!(ColorChoice::Always.use_color(&plain, false));
        assert!(!ColorChoice::Never.use_color(&plain, true));
        assert!(!ColorChoice::Auto.use_color(&env(&[("NO_COLOR", "1")]), true));
        assert!(!ColorChoice::Auto.use_color(&env(&[("TERM", "dumb")]), true));
        assert!(ColorChoice::Auto.use_color(&env(&[("FORCE_COLOR", "1")]), false));
        assert!(!ColorChoice::Never.use_color(&env(&[("FORCE_COLOR", "1")]), true));
    }

    #[test]
    fn painter_without_color_is_plain() {
        let p = Painter::new(false);
        assert_eq!(p.paint(Style::Error, "error"), "error");
        assert_eq!(p.paint_code_spans("Run `zan sync`"), "Run `zan sync`");
    }

    #[test]
    fn painter_paints_code_spans() {
        let p = Painter::new(true);
        assert_eq!(p.paint(Style::Error, "error"), "\x1b[1;31merror\x1b[0m");
        assert_eq!(
            p.paint_code_spans("Run `zan sync` or `zan lock`"),
            "Run `\x1b[32mzan sync\x1b[0m` or `\x1b[32mzan lock\x1b[0m`"
        );
        assert_eq!(p.paint_code_spans("A ` alone"), "A ` alone");
        assert_eq!(p.paint_code_spans("no spans"), "no spans");
    }
}
