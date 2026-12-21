//! Print the imports of Lean files as `lean --deps-json` does.
//!
//! The output is the same compact JSON as the output of Lean, so the two
//! can be compared byte for byte:
//!
//! ```text
//! cargo run -p zan-imports --example deps_json -- A.lean B.lean
//! ```
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::fmt::Write as _;

fn main() {
    let mut out = String::from("{\"imports\":[");
    for (index, file) in std::env::args().skip(1).enumerate() {
        if index > 0 {
            out.push(',');
        }
        let text = match std::fs::read_to_string(&file) {
            Ok(text) => text,
            Err(error) => {
                eprintln!("{file}: {error}");
                std::process::exit(1);
            }
        };
        match zan_imports::parse(&text) {
            Ok(header) => {
                out.push_str("{\"errors\":[],\"result\":{\"imports\":[");
                for (index, import) in header.imports.iter().enumerate() {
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
                let _ = write!(out, "],\"isModule\":{}}}}}", header.is_module);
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
