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
        if indent + self.mark.chars().count() + 2 > width {
            return line.chars().take(width).collect();
        }
        let mut out = line[..indent].to_owned();
        out.push_str(&self.cut(&line[indent..], width - indent));
        out
    }

    /// The rows as a table: the columns line up, with two spaces between
    /// them. If the table is wider than the terminal, zan cuts the middle
    /// of the cells of the widest column, and again, down to
    /// [`MIN_COLUMN`] characters. Then [`Fit::line`] cuts what is still
    /// too wide.
    pub(crate) fn table(&self, rows: &[Vec<String>]) -> Vec<String> {
        const GAP: usize = 2;
        let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
        let mut widths: Vec<usize> = (0..columns)
            .map(|c| {
                rows.iter()
                    .filter_map(|row| row.get(c))
                    .map(|cell| cell.chars().count())
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        if let Some(width) = self.width {
            let total = |w: &[usize]| w.iter().sum::<usize>() + GAP * w.len().saturating_sub(1);
            while total(&widths) > width {
                let widest = widths
                    .iter()
                    .enumerate()
                    .filter(|&(_, &w)| w > MIN_COLUMN)
                    .max_by_key(|&(c, &w)| (w, c));
                let Some((c, _)) = widest else { break };
                widths[c] -= 1;
            }
        }
        rows.iter()
            .map(|row| {
                let mut line = String::new();
                for (c, cell) in row.iter().enumerate() {
                    let text = self.cut(cell, widths[c]);
                    line.push_str(&text);
                    if c + 1 < row.len() {
                        let pad = widths[c] + GAP - text.chars().count();
                        line.extend(std::iter::repeat_n(' ', pad));
                    }
                }
                self.line(&line)
            })
            .collect()
    }

    /// The text, with its middle cut if it has more than `width`
    /// characters.
    fn cut(&self, text: &str, width: usize) -> String {
        let count = text.chars().count();
        if count <= width {
            return text.to_owned();
        }
        let mark = self.mark.chars().count();
        if mark + 2 > width {
            return text.chars().take(width).collect();
        }
        let room = width - mark;
        let head = room.div_ceil(2);
        let tail = room - head;
        let mut out: String = text.chars().take(head).collect();
        out.push_str(self.mark);
        out.extend(text.chars().skip(count - tail));
        out
    }
}

/// The narrowest that [`Fit::table`] makes a column.
const MIN_COLUMN: usize = 8;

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

    #[test]
    fn a_table_lines_up_and_cuts_its_widest_column() {
        let rows: Vec<Vec<String>> = [
            ["Package", "Current", "Latest needs"],
            [
                "batteries",
                "208461c (mathlib)",
                "leanprover/lean4:v4.38.0-rc2",
            ],
        ]
        .iter()
        .map(|r| r.iter().map(|c| (*c).to_owned()).collect())
        .collect();
        assert_eq!(
            Fit::new(None).table(&rows),
            [
                "Package    Current            Latest needs",
                "batteries  208461c (mathlib)  leanprover/lean4:v4.38.0-rc2",
            ]
        );
        let lines = Fit::new(Some(50)).table(&rows);
        assert_eq!(
            lines,
            [
                "Package    Current            Latest needs",
                "batteries  208461c (mathlib)  leanprover\u{2026}.38.0-rc2",
            ]
        );
        // Too narrow even with each column at its least: the lines are cut.
        for line in Fit::new(Some(20)).table(&rows) {
            assert!(line.chars().count() <= 20, "{line}");
        }
    }
}
