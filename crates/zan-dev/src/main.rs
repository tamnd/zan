//! Development tasks for zan. This binary is not published.
//!
//! ```text
//! zan-dev catalogue [--data DIR] [--nightly-days N] [--unpack TAG/PLATFORM]... [--work DIR]
//! zan-dev catalogue --check [--data DIR]
//! zan-dev bench --project DIR --zan DIR [--elan DIR] [--file FILE] [--runs N] [--warmup N] [--only ID]... [--out FILE]
//! zan-dev lakefile-corpus DIR [--lake MINOR|newest] [--expect DIR | --edit OUT | --lean]
//! zan-dev manifest-corpus DIR [--as VERSION [--expect DIR]]
//! zan-dev promise [--out FILE]
//! zan-dev reference [--out FILE]
//! zan-dev replay-setup-file --project DIR --lake PROXY [--requests N] [--seed N] [--edit-every N] [--edit-during N] [--toolchain NAME] [--file FILE]... [--out FILE]
//! zan-dev trace-diff WORKSPACE --toolchain DIR [--tools DIR] [--platform TARGET] [--bytes] [--json]
//! zan-dev partial-diff WORKSPACE --toolchain DIR [--tools DIR] [--platform TARGET] [--json]
//! zan-dev plan WORKSPACE --toolchain DIR [--tools DIR] [--platform TARGET] [--json] [TARGET]...
//! zan-dev plan-check PLAN.json LAKE.log
//! zan-dev toolchain DIR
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
//! `bench` times the commands of zan against elan and Lake (spec 13.9).
//! `lakefile-corpus` reads each `lakefile.toml` of a corpus and compares
//! the result with real Lake (spec 08.2.6). With `--edit`, it edits the
//! `[[require]]` entries of each file and checks the edits. With `--lean`,
//! it runs the guarded `lakefile.lean` editor on each `lakefile.lean`.
//! `manifest-corpus` writes each `lake-manifest.json` of a corpus again and
//! compares the bytes with the file (spec 08.3.8).
//! `promise` prints what a script can count on, for the test that finds
//! breaking changes. See the `promise` module.
//! `reference` prints the commands and options of zan as JSON, for the
//! website. See the `reference` module.
//! `replay-setup-file` compares the `setup-file` memo of the `lake` proxy
//! with Lake over many editor requests (spec 18.3).
//! `trace-diff` computes the trace of each module of a workspace and
//! compares it with the `.trace` file that Lake wrote. See the
//! `trace_diff` module.
//! `partial-diff` compares the plan from the probe with the plan from
//! Lake's `translate-config`. See the `partial_diff` module.
//! `plan` prints the plan of `zan-plan` for a workspace, and `plan-check`
//! compares a plan with the output of the `lake build -v` that ran after
//! it. See the `plan_check` module.
//! `toolchain` prints the Lean commit and the release that zan reads from
//! the toolchain in `DIR`, with a space between them, or `none` for no
//! release. CI gives it a directory with only `lib/lean/Init.olean`, so zan
//! must read both from the header and cannot ask `lean`.
//! `stress` runs many processes on one store, kills some of them, and
//! checks the store at the end. See the `stress` module.

#![allow(clippy::print_stdout, clippy::print_stderr)]

mod answers;
mod bench;
mod catalogue;
mod lakefile_corpus;
mod manifest_corpus;
mod measure;
mod partial_diff;
mod plan_check;
mod promise;
mod reference;
mod replay;
mod stress;
mod trace_diff;
mod variables;

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("catalogue") => catalogue::run(&args[1..]),
        Some("bench") => bench::run(&args[1..]),
        Some("lakefile-corpus") => lakefile_corpus::run(&args[1..]),
        Some("manifest-corpus") => manifest_corpus::run(&args[1..]),
        Some("promise") => promise::run(&args[1..]),
        Some("reference") => reference::run(&args[1..]),
        Some("replay-setup-file") => replay::run(&args[1..]),
        Some("stress") => stress::run(&args[1..]),
        Some("trace-diff") => trace_diff::run(&args[1..]),
        Some("partial-diff") => partial_diff::run(&args[1..]),
        Some("plan") => plan_check::plan(&args[1..]),
        Some("plan-check") => plan_check::check(&args[1..]),
        Some("toolchain") => toolchain(&args[1..]),
        _ => Err(
            "usage: zan-dev catalogue [--check] [--data DIR] [--nightly-days N] [--unpack TAG/PLATFORM]... [--work DIR]\n       zan-dev bench --project DIR --zan DIR [...]\n       zan-dev lakefile-corpus DIR [--lake MINOR|newest] [--expect DIR | --edit OUT | --lean]\n       zan-dev manifest-corpus DIR [--as VERSION [--expect DIR]]\n       zan-dev promise [--out FILE]\n       zan-dev reference [--out FILE]\n       zan-dev replay-setup-file --project DIR --lake PROXY [...]\n       zan-dev trace-diff WORKSPACE --toolchain DIR [--tools DIR] [--platform TARGET] [--bytes] [--json]\n       zan-dev partial-diff WORKSPACE --toolchain DIR [--tools DIR] [--platform TARGET] [--json]\n       zan-dev plan WORKSPACE --toolchain DIR [...] [TARGET]...\n       zan-dev plan-check PLAN.json LAKE.log\n       zan-dev toolchain DIR\n       zan-dev stress [--seed N] [--procs N] [--seconds N] [--kill-ms N] [--grace-ms N] [--no-faults] [--dir DIR] [--keep]"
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

/// `zan-dev toolchain DIR`: the commit and the release of the toolchain.
fn toolchain(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let [dir] = args else {
        return Err("usage: zan-dev toolchain DIR".into());
    };
    let toolchain = zan_probe::Toolchain::open(dir)?;
    let release = toolchain
        .release()
        .map_or_else(|| "none".to_owned(), ToString::to_string);
    println!("{} {release}", toolchain.githash());
    Ok(())
}
