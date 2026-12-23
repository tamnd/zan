//! Each directory that zan makes at the top of the store is in
//! `zan_store::BUCKETS`. `zan doctor` warns about the other names, and
//! prune only knows the old versions of the names in the list.
//!
//! The test reads the sources of the workspace. A string literal such as
//! `"lake-proxy-v1"` names a versioned directory. Each one must be in the
//! list, or in the short list of the directories that zan keeps outside
//! the store.

use std::fs;
use std::path::{Path, PathBuf};

/// Versioned directories that zan keeps outside the store.
const OUTSIDE: [&str; 4] = [
    // In `.lake/zan` of a project. zan removes the old ones.
    "setup-file-v1",
    "setup-file-v2",
    "setup-file-v3",
    // A file at the root of a Mathlib build tree, not a bucket.
    "zan-hashes-v1",
];

/// Whether `text` is a versioned directory name, such as `trees-v1`.
fn is_versioned(text: &str) -> bool {
    let Some((base, version)) = text.rsplit_once("-v") else {
        return false;
    };
    !base.is_empty()
        && base.starts_with(|c: char| c.is_ascii_lowercase())
        && base
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !version.is_empty()
        && version.chars().all(|c| c.is_ascii_digit())
}

/// The `.rs` files below `dir`.
fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The versioned names in the string literals of a source file. The test
/// module at the end of a file does not count, and neither do comments.
fn versioned_names(text: &str) -> Vec<String> {
    let code = text.split("#[cfg(test)]").next().unwrap_or_default();
    let mut names = Vec::new();
    for line in code.lines() {
        if line.trim_start().starts_with("//") {
            continue;
        }
        for (i, part) in line.split('"').enumerate() {
            if i % 2 == 1 && is_versioned(part) {
                names.push(part.to_owned());
            }
        }
    }
    names
}

#[test]
fn the_scan_finds_versioned_names() {
    assert!(is_versioned("lake-proxy-v1"));
    assert!(is_versioned("objects-v12"));
    assert!(!is_versioned("tmp"));
    assert!(!is_versioned("env-v1.json"));
    assert!(!is_versioned("leanprover--lean4---v4.9.0"));
    assert!(!is_versioned("-v1"));
    let text = "let a = root.join(\"lake-proxy-v1\");\n// \"notes-v1\"\n#[cfg(test)]\n\"x-v1\"";
    assert_eq!(versioned_names(text), ["lake-proxy-v1"]);
}

#[test]
fn every_store_directory_is_a_known_bucket() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for entry in fs::read_dir(&crates).unwrap() {
        let src = entry.unwrap().path().join("src");
        if src.is_dir() {
            sources(&src, &mut files);
        }
    }
    assert!(files.len() > 20, "found only {} files", files.len());
    let mut missing = Vec::new();
    let mut seen = 0;
    for file in files {
        let text = fs::read_to_string(&file).unwrap();
        for name in versioned_names(&text) {
            seen += 1;
            if !zan_store::BUCKETS.contains(&name.as_str()) && !OUTSIDE.contains(&name.as_str()) {
                missing.push(format!("{name} in {}", file.display()));
            }
        }
    }
    assert!(seen > 0);
    assert!(
        missing.is_empty(),
        "add these names to zan_store::BUCKETS, or to OUTSIDE if zan keeps them outside the store: {missing:#?}"
    );
}
