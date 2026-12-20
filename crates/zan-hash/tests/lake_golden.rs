//! Check zan's hashes against files that Lake wrote.
//!
//! The fixtures in `tests/fixtures/taocp` come from a real Lake build. The
//! test `lake_build_dir` checks every `.hash` file in a Lake build directory.
//! It runs only when `ZAN_LAKE_BUILD_DIR` is set, for example:
//!
//! ```text
//! ZAN_LAKE_BUILD_DIR=~/taocp/taocp-lean/.lake cargo test -p zan-hash -- --ignored
//! ```

use serde_json::Value;
use std::path::{Path, PathBuf};
use zan_hash::Hash;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/taocp/TAOCP")
        .join(name)
}

fn read(name: &str) -> Vec<u8> {
    std::fs::read(fixture(name)).unwrap()
}

fn read_hash_file(path: &Path) -> Hash {
    let text = std::fs::read_to_string(path).unwrap();
    Hash::parse_hex(&text).unwrap_or_else(|| panic!("{}: not a hash: {text:?}", path.display()))
}

#[test]
fn artifact_hashes_match_hash_files() {
    for artifact in ["Basic.olean", "Basic.ilean"] {
        let expected = read_hash_file(&fixture(&format!("{artifact}.hash")));
        assert_eq!(Hash::of_bytes(&read(artifact)), expected, "{artifact}");
    }
}

#[test]
fn hash_files_have_no_newline() {
    for name in ["Basic.olean.hash", "Basic.ilean.hash"] {
        assert_eq!(read(name).len(), 16, "{name}");
    }
}

#[test]
fn source_hash_matches_trace() {
    assert_eq!(
        Hash::of_text(&read("Basic.lean")).to_string(),
        "bfd4d33e94048573"
    );
}

#[test]
fn source_hash_is_the_same_with_crlf() {
    let lf = read("Basic.lean");
    let crlf: Vec<u8> = String::from_utf8(lf.clone())
        .unwrap()
        .replace('\n', "\r\n")
        .into_bytes();
    assert_eq!(Hash::of_text(&crlf), Hash::of_text(&lf));
}

#[test]
fn trace_outputs_match_artifacts() {
    let trace: Value = serde_json::from_slice(&read("Basic.trace")).unwrap();
    let outputs = &trace["outputs"];
    let olean = Hash::of_bytes(&read("Basic.olean"));
    let ilean = Hash::of_bytes(&read("Basic.ilean"));
    assert_eq!(
        outputs["o"][0].as_str(),
        Some(format!("{olean}.olean").as_str())
    );
    assert_eq!(
        outputs["i"].as_str(),
        Some(format!("{ilean}.ilean").as_str())
    );
}

/// Compute the hash of a trace node in the JSON form of a `.trace` file.
///
/// A node is `[caption, hash]` for a leaf, or `[caption, [node, ...]]` for a
/// node with inputs. The hash of a node with inputs is the fold of `mix` over
/// the hashes of the inputs, from `Hash.nil`.
fn node_hash(node: &Value) -> Hash {
    let pair = node.as_array().expect("a trace node is an array");
    match &pair[1] {
        Value::String(hex) => Hash::parse_hex(hex).expect("a leaf hash"),
        Value::Array(inputs) => Hash::of_inputs(inputs.iter().map(node_hash)),
        other => panic!("unexpected trace node: {other}"),
    }
}

#[test]
fn dep_hash_is_the_fold_of_inputs() {
    let trace: Value = serde_json::from_slice(&read("Basic.trace")).unwrap();
    let inputs = trace["inputs"].as_array().unwrap();
    let dep_hash = Hash::of_inputs(inputs.iter().map(node_hash));
    assert_eq!(dep_hash.to_string(), trace["depHash"].as_str().unwrap());
    assert_eq!(dep_hash.to_string(), "4b1315cdaf8d199b");
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            walk(&path, out);
        } else if kind.is_file() && path.extension().is_some_and(|e| e == "hash") {
            out.push(path);
        }
    }
}

#[test]
#[ignore = "needs ZAN_LAKE_BUILD_DIR"]
#[allow(clippy::print_stderr)]
fn lake_build_dir() {
    let Some(root) = std::env::var_os("ZAN_LAKE_BUILD_DIR") else {
        return;
    };
    let mut hash_files = Vec::new();
    walk(Path::new(&root), &mut hash_files);
    let mut checked = 0;
    for hash_file in &hash_files {
        let artifact = hash_file.with_extension("");
        let Ok(bytes) = std::fs::read(&artifact) else {
            continue;
        };
        assert_eq!(
            Hash::of_bytes(&bytes),
            read_hash_file(hash_file),
            "{}",
            artifact.display()
        );
        checked += 1;
    }
    assert!(checked > 0, "no .hash files with an artifact found");
    eprintln!("checked {checked} artifacts");
}
