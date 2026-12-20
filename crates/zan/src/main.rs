//! The `zan` binary.

use std::io::Write;
use std::process::ExitCode;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() -> ExitCode {
    let first = std::env::args().nth(1);
    if let Some("--version" | "-V" | "version") = first.as_deref() {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "zan {VERSION}");
        return ExitCode::SUCCESS;
    }
    let mut err = std::io::stderr().lock();
    let _ = writeln!(
        err,
        "zan {VERSION}: this is a development build with no commands yet."
    );
    let _ = writeln!(err, "See https://github.com/tamnd/zan for the plan.");
    ExitCode::from(2)
}
