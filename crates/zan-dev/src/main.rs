//! Development tasks for zan. This binary is not published.
//!
//! ```text
//! zan-dev catalogue [--data DIR] [--nightly-days N] [--unpack TAG/PLATFORM]... [--work DIR]
//! zan-dev catalogue --check [--data DIR]
//! ```
//!
//! `catalogue` makes the toolchain catalogue again from
//! `release.lean-lang.org` and the GitHub release API, and writes
//! `catalogue.bin` and `catalogue.txt` in the data directory. It reuses the
//! entries of the old catalogue for releases that did not change, so a run
//! with no new release makes no request to the GitHub API and changes no
//! file. Set `GITHUB_TOKEN` to raise the rate limit of the GitHub API.
//!
//! `--unpack v4.37.1/linux` also downloads that asset, extracts it with
//! `zan-fetch` and records the unpacked size, the number of entries and the
//! tree hash of `zan-store`.

#![allow(clippy::print_stdout, clippy::print_stderr)]

mod catalogue;

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("catalogue") => catalogue::run(&args[1..]),
        _ => Err(
            "usage: zan-dev catalogue [--check] [--data DIR] [--nightly-days N] [--unpack TAG/PLATFORM]... [--work DIR]"
                .into(),
        ),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
