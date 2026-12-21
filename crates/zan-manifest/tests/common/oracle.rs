//! Print a manifest as `tests/fixtures/Oracle.lean` prints it.

use std::fmt::Write as _;

use zan_imports::{Name, Part};
use zan_manifest::{Manifest, PackageEntry, Source};

/// A name as the oracle prints it: the parts, then `toString`.
fn show_name(name: &Name) -> String {
    let parts: Vec<String> = name
        .parts()
        .iter()
        .map(|part| match part {
            Part::Str(s) => format!("s:{s}"),
            Part::Num(n) => format!("n:{n}"),
        })
        .collect();
    format!("[{}] {name}", parts.join(", "))
}

fn show_opt(value: Option<&String>) -> &str {
    value.map_or("<none>", String::as_str)
}

fn show_entry(entry: &PackageEntry) -> String {
    let mut out = format!(
        "package name={} scope={} inherited={} configFile={} manifestFile={}",
        show_name(&entry.name),
        entry.scope,
        entry.inherited,
        entry.config_file,
        show_opt(entry.manifest_file.as_ref()),
    );
    match &entry.source {
        Source::Path { dir, copy } => {
            let _ = write!(out, " type=path dir={dir} copy={copy}");
        }
        Source::Git {
            url,
            rev,
            input_rev,
            sub_dir,
        } => {
            let _ = write!(
                out,
                " type=git url={url} rev={rev} inputRev={} subDir={}",
                show_opt(input_rev.as_ref()),
                show_opt(sub_dir.as_ref()),
            );
        }
    }
    out
}

pub(crate) fn show(file: &str, result: Result<Manifest, zan_manifest::Error>) -> String {
    let mut out = format!("file {file}\n");
    match result {
        Err(error) => {
            let _ = writeln!(out, "error {error}");
        }
        Ok(m) => {
            let _ = writeln!(out, "name {}", show_name(&m.name));
            let _ = writeln!(out, "lakeDir {}", m.lake_dir);
            let _ = writeln!(out, "packagesDir {}", show_opt(m.packages_dir.as_ref()));
            let _ = writeln!(out, "fixedToolchain {}", m.fixed_toolchain);
            for entry in &m.packages {
                let _ = writeln!(out, "{}", show_entry(entry));
            }
        }
    }
    out
}
