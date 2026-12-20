//! Render diagnostics for people.

use crate::color::{Painter, Style};
use std::fmt::Write as _;
use zan_errors::{Diagnostic, Level};

/// The maximum number of detail lines without `-v`.
pub const MAX_DETAILS: usize = 10;

/// Options for [`render`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RenderOptions {
    /// Write colour codes.
    pub color: bool,
    /// Show all detail lines and the link to the documentation page.
    pub verbose: bool,
}

/// Render a diagnostic in the zan error anatomy.
///
/// ```text
/// error[Z0304]: No project found in this directory or any parent
///   cause: lean-toolchain was not found
/// hint: Run `zan new` to make a project
/// ```
///
/// The output ends with a newline.
pub fn render(diagnostic: &Diagnostic, options: RenderOptions) -> String {
    let p = Painter::new(options.color);
    let label_style = match diagnostic.level() {
        Level::Error => Style::Error,
        Level::Warning => Style::Warning,
    };
    let label = format!("{}[{}]", diagnostic.level(), diagnostic.code());
    let mut out = format!(
        "{}: {}\n",
        p.paint(label_style, &label),
        p.paint_code_spans(diagnostic.message())
    );

    let details = diagnostic.details();
    let shown = if options.verbose {
        details.len()
    } else {
        details.len().min(MAX_DETAILS)
    };
    for detail in &details[..shown] {
        out.push_str("  ");
        out.push_str(detail);
        out.push('\n');
    }
    if shown < details.len() {
        let _ = writeln!(
            out,
            "  \u{2026} and {} more (use -v to list all)",
            details.len() - shown
        );
    }

    for cause in diagnostic.causes() {
        let _ = writeln!(
            out,
            "  {}: {}",
            p.paint(Style::Bold, "cause"),
            p.paint_code_spans(cause)
        );
    }
    for hint in diagnostic.hints() {
        let _ = writeln!(
            out,
            "{}: {}",
            p.paint(Style::Hint, "hint"),
            p.paint_code_spans(hint)
        );
    }
    if options.verbose {
        let _ = writeln!(
            out,
            "  {}: {}",
            p.paint(Style::Dim, "docs"),
            diagnostic.code().url()
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use zan_errors::Code;

    fn refuse_build() -> Diagnostic {
        Diagnostic::new(
            Code::RefuseBuild,
            "Refusing to compile 1,204 modules of `mathlib` that should come from the cache",
        )
        .cause("no cached artifacts for input hash 9c1e (Mathlib.Order.Basic)")
        .cause("your lean-toolchain is v4.37.0 but mathlib was built with v4.37.1")
        .hint("Run `zan toolchain pin v4.37.1` to match mathlib")
    }

    #[test]
    fn plain_rendering() {
        let text = render(&refuse_build(), RenderOptions::default());
        assert_eq!(
            text,
            "error[Z0201]: Refusing to compile 1,204 modules of `mathlib` that should come from the cache\n\
             \x20 cause: no cached artifacts for input hash 9c1e (Mathlib.Order.Basic)\n\
             \x20 cause: your lean-toolchain is v4.37.0 but mathlib was built with v4.37.1\n\
             hint: Run `zan toolchain pin v4.37.1` to match mathlib\n"
        );
    }

    #[test]
    fn verbose_rendering_adds_the_docs_link() {
        let text = render(
            &refuse_build(),
            RenderOptions {
                color: false,
                verbose: true,
            },
        );
        assert!(text.ends_with("  docs: https://zan.tamnd.com/docs/errors/Z0201\n"));
    }

    #[test]
    fn colour_rendering() {
        let d =
            Diagnostic::new(Code::LinkFallback, "Using copies").hint("Set `ZAN_LINK_MODE=copy`");
        let text = render(
            &d,
            RenderOptions {
                color: true,
                verbose: false,
            },
        );
        assert_eq!(
            text,
            "\x1b[1;33mwarning[Z0510]\x1b[0m: Using copies\n\
             \x1b[1;36mhint\x1b[0m: Set `\x1b[32mZAN_LINK_MODE=copy\x1b[0m`\n"
        );
    }

    #[test]
    fn details_stop_at_ten() {
        let mut d = Diagnostic::new(Code::ImportCycle, "The imports form a cycle");
        for i in 0..12 {
            d = d.detail(format!("Mod{i}"));
        }
        let text = render(&d, RenderOptions::default());
        assert!(text.contains("  Mod9\n"));
        assert!(!text.contains("Mod10"));
        assert!(text.contains("  \u{2026} and 2 more (use -v to list all)\n"));

        let verbose = render(
            &d,
            RenderOptions {
                color: false,
                verbose: true,
            },
        );
        assert!(verbose.contains("  Mod11\n"));
        assert!(!verbose.contains("more (use -v"));
    }
}
