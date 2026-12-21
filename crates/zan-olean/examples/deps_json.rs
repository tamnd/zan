//! Print the imports of `.olean` files as `lean --deps-json` prints the
//! imports of the source files.
//!
//! The output is the same compact JSON as the output of Lean for the
//! sources, so the two can be compared byte for byte:
//!
//! ```text
//! cargo run -p zan-olean --example deps_json -- A.olean B.olean
//! ```
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::fmt::Write as _;

fn main() {
    let mut out = String::from("{\"imports\":[");
    for (index, file) in std::env::args().skip(1).enumerate() {
        if index > 0 {
            out.push(',');
        }
        let bytes = match std::fs::read(&file) {
            Ok(bytes) => bytes,
            Err(error) => {
                eprintln!("{file}: {error}");
                std::process::exit(1);
            }
        };
        match zan_olean::read(&bytes) {
            Ok(olean) => {
                out.push_str("{\"errors\":[],\"result\":{\"imports\":[");
                for (index, import) in olean.imports.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    let _ = write!(
                        out,
                        "{{\"importAll\":{},\"isExported\":{},\"isMeta\":{},\"module\":",
                        import.import_all, import.is_exported, import.is_meta
                    );
                    push_string(&mut out, &import.module.to_string());
                    out.push('}');
                }
                let _ = write!(out, "],\"isModule\":{}}}}}", olean.is_module);
            }
            Err(error) => {
                out.push_str("{\"errors\":[");
                push_string(&mut out, &format!("{file}:{error}"));
                out.push_str("]}");
            }
        }
    }
    out.push_str("]}");
    println!("{out}");
}

/// A JSON string as `Lean.Json.renderString` writes it.
fn push_string(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if u32::from(c) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}
