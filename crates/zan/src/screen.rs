//! Text for the terminal from files that other people write.
//!
//! Names, URLs and revisions in manifests and lakefiles can hold control
//! characters, such as an escape sequence that moves the cursor. [`clean`]
//! removes them. Lines are never wider than the terminal (spec 15.2):
//! [`Fit`] cuts the middle of a long line.

use std::io::{self, IsTerminal};

/// Text with no control characters and no characters that change the
/// direction of the text (U+202A to U+202E, U+2066 to U+2069).
pub(crate) fn clean(text: &str) -> String {
    text.chars()
        .filter(|&c| {
            !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect()
}

/// The width of the lines that zan writes to stdout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Fit {
    /// The number of columns, or `None` for no limit.
    width: Option<usize>,
    /// The mark of a cut: `…`, or `...` if the terminal has no UTF-8.
    mark: &'static str,
}

impl Fit {
    /// The width of the terminal on stdout. `COLUMNS` wins if it is set.
    /// Output to a file or a pipe has no limit.
    pub(crate) fn stdout() -> Fit {
        let lookup = |name: &str| std::env::var_os(name);
        let columns = std::env::var("COLUMNS")
            .ok()
            .and_then(|c| c.trim().parse::<usize>().ok())
            .filter(|&c| c > 0);
        let terminal = || {
            let stdout = io::stdout();
            if !stdout.is_terminal() {
                return None;
            }
            terminal_size::terminal_size_of(stdout).map(|(w, _)| usize::from(w.0))
        };
        Fit {
            width: columns.or_else(terminal),
            mark: if crate::doctor::is_utf8(lookup) {
                "\u{2026}"
            } else {
                "..."
            },
        }
    }

    /// A fit with this width.
    #[cfg(test)]
    pub(crate) fn new(width: Option<usize>) -> Fit {
        Fit {
            width,
            mark: "\u{2026}",
        }
    }

    /// The line, with its middle cut if it is wider than the terminal. The
    /// spaces at the start stay, so the indentation of a tree stays.
    pub(crate) fn line(&self, line: &str) -> String {
        let Some(width) = self.width else {
            return line.to_owned();
        };
        let count = line.chars().count();
        if count <= width {
            return line.to_owned();
        }
        let indent = line.len() - line.trim_start_matches(' ').len();
        let mark = self.mark.chars().count();
        if indent + mark + 2 > width {
            return line.chars().take(width).collect();
        }
        let room = width - indent - mark;
        let head = room.div_ceil(2);
        let tail = room - head;
        let body: Vec<char> = line[indent..].chars().collect();
        let mut out = line[..indent].to_owned();
        out.extend(&body[..head]);
        out.push_str(self.mark);
        out.extend(&body[body.len() - tail..]);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_removes_control_and_direction_characters() {
        assert_eq!(clean("ma\u{1b}[2Jth\u{202e}lib\r\n"), "ma[2Jthlib");
        assert_eq!(clean("«doc-gen4»"), "«doc-gen4»");
    }

    #[test]
    fn a_long_line_loses_its_middle() {
        let fit = Fit::new(Some(12));
        assert_eq!(fit.line("short"), "short");
        assert_eq!(fit.line("  abcdefghijklmnop"), "  abcde…mnop");
        assert_eq!(fit.line("  abcdefghijklmnop").chars().count(), 12);
        assert_eq!(Fit::new(None).line("abcdefghijklmnop"), "abcdefghijklmnop");
        // Deep indentation: the line is cut at the end.
        assert_eq!(Fit::new(Some(4)).line("      abc"), "    ");
    }
}
