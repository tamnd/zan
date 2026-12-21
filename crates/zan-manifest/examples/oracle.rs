//! Print manifests as `tests/fixtures/Oracle.lean` prints them, to compare
//! zan with Lake on more files:
//!
//! ```text
//! cargo run -p zan-manifest --example oracle -- *.json
//! ```
#![allow(clippy::print_stdout, clippy::print_stderr)]

#[path = "../tests/common/oracle.rs"]
mod oracle;

fn main() {
    for file in std::env::args().skip(1) {
        let bytes = match std::fs::read(&file) {
            Ok(bytes) => bytes,
            Err(error) => {
                eprintln!("{file}: {error}");
                std::process::exit(1);
            }
        };
        print!("{}", oracle::show(&file, zan_manifest::parse(&bytes)));
    }
}
