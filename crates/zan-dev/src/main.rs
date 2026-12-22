//! Development tasks for zan. This binary is not published.
//!
//! ```text
//! zan-dev catalogue [--data DIR] [--nightly-days N] [--unpack TAG/PLATFORM]... [--work DIR]
//! zan-dev catalogue --check [--data DIR]
//! zan-dev stress [--seed N] [--procs N] [--seconds N] [--kill-ms N] [--grace-ms N]
//!                [--no-faults] [--dir DIR] [--keep]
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
//!
//! `stress` runs many processes on one store, kills some of them, and
//! checks the store at the end. See the `stress` module.

#![allow(clippy::print_stdout, clippy::print_stderr)]

mod catalogue;
mod stress;

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("catalogue") => catalogue::run(&args[1..]),
        Some("stress") => stress::run(&args[1..]),
        _ => Err(
            "usage: zan-dev catalogue [--check] [--data DIR] [--nightly-days N] [--unpack TAG/PLATFORM]... [--work DIR]\n       zan-dev stress [--seed N] [--procs N] [--seconds N] [--kill-ms N] [--grace-ms N] [--no-faults] [--dir DIR] [--keep]"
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
