//! Download a `.tar.zst` archive and unpack it into a new directory.
//!
//! This is a tool to check zan-fetch and zan-http against real servers:
//!
//! ```text
//! cargo run --release --example download -- URL DEST [SHA256 [SIZE]]
//! ```

#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use zan_fetch::{Expected, ExtractOptions, Sha256};
use zan_http::{Client, Config};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(url), Some(dest)) = (args.first(), args.get(1).map(PathBuf::from)) else {
        eprintln!("usage: download URL DEST [SHA256 [SIZE]]");
        return ExitCode::from(2);
    };
    let sha256 = match args.get(2).map(|s| s.parse::<Sha256>()) {
        None => None,
        Some(Ok(digest)) => Some(digest),
        Some(Err(e)) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    let size = match args.get(3).map(|s| s.parse::<u64>()) {
        None => None,
        Some(Ok(size)) => Some(size),
        Some(Err(e)) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    let client = match Config::from_lookup(|name| std::env::var_os(name)).and_then(Client::new) {
        Ok(client) => client,
        Err(e) => {
            eprintln!("error[{}]: {e}", e.code().as_str());
            return ExitCode::FAILURE;
        }
    };
    let expected = Expected { sha256, size };
    let start = Instant::now();
    match zan_fetch::download(&client, url, &dest, &expected, &ExtractOptions::default()) {
        Ok(unpacked) => {
            let s = unpacked.summary;
            println!("top       {}", s.top.unwrap_or_default());
            println!("entries   {}", s.entries);
            println!("files     {}", s.files);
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
            for detail in diagnostic.details() {
                eprintln!("  {detail}");
            }
            for cause in diagnostic.causes() {
                eprintln!("  caused by: {cause}");
            }
            ExitCode::FAILURE
        }
    }
}
