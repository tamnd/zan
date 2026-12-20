//! Unpack a `.tar.zst` stream from standard input into a new directory.
//!
//! This is a tool to check zan-fetch against real archives:
//!
//! ```text
//! curl -L https://example.org/lean.tar.zst | cargo run --release --example unpack -- DEST [SHA256]
//! ```

#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use zan_fetch::{Expected, ExtractOptions, Sha256};

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(dest) = args.next().map(PathBuf::from) else {
        eprintln!("usage: unpack DEST [SHA256]");
        return ExitCode::from(2);
    };
    let sha256 = match args.next().map(|s| s.parse::<Sha256>()) {
        None => None,
        Some(Ok(digest)) => Some(digest),
        Some(Err(e)) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    let expected = Expected { sha256, size: None };
    let start = Instant::now();
    match zan_fetch::unpack(
        io::stdin().lock(),
        &dest,
        &expected,
        &ExtractOptions::default(),
    ) {
        Ok(unpacked) => {
            let s = unpacked.summary;
            println!("top       {}", s.top.unwrap_or_default());
            println!("entries   {}", s.entries);
            println!("files     {}", s.files);
            println!("dirs      {}", s.dirs);
            println!("symlinks  {}", s.symlinks);
            println!("unpacked  {}", s.unpacked_size);
            println!("size      {}", unpacked.size);
            println!("sha256    {}", unpacked.sha256);
            println!("seconds   {:.2}", start.elapsed().as_secs_f64());
            ExitCode::SUCCESS
        }
        Err(e) => {
            let diagnostic = e.to_diagnostic();
            eprintln!(
                "error[{}]: {}",
                diagnostic.code().as_str(),
                diagnostic.message()
            );
            for cause in diagnostic.causes() {
                eprintln!("  caused by: {cause}");
            }
            ExitCode::FAILURE
        }
    }
}
