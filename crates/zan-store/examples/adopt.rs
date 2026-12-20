//! Adopt directories into a store and show what the store shares.
//!
//! This is a tool to check zan-store against real toolchains. The tool changes
//! the files in each directory to read-only links into the store, so give it
//! copies:
//!
//! ```text
//! cp -a ~/.elan/toolchains/leanprover--lean4---v4.36.0 /scratch/a
//! cargo run --release --example adopt -- /scratch/store /scratch/a /scratch/b
//! ```

#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use zan_store::Store;

fn main() -> ExitCode {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let [root, dirs @ ..] = args.as_slice() else {
        eprintln!("usage: adopt STORE DIR...");
        return ExitCode::from(2);
    };
    match run(root, dirs) {
        Ok(()) => ExitCode::SUCCESS,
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

fn run(root: &PathBuf, dirs: &[PathBuf]) -> Result<(), zan_store::Error> {
    let store = Store::open(root)?;
    println!("dir\tfiles\tbytes\tnew\tnew_bytes\tshared\tshared_bytes\tcopies\tseconds\ttree");
    for dir in dirs {
        let start = Instant::now();
        let adopted = store.adopt(dir)?;
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{:.2}\t{}",
            dir.display(),
            adopted.files,
            adopted.bytes,
            adopted.new_objects,
            adopted.new_bytes,
            adopted.shared,
            adopted.shared_bytes,
            adopted.copies,
            start.elapsed().as_secs_f64(),
            adopted.tree.id(),
        );
    }
    Ok(())
}
