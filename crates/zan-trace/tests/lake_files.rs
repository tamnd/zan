//! Read and write `.trace` files that Lake wrote, and compare the bytes.
//!
//! The fixtures in `v4.36.0` come from real builds with Lake v4.36.0:
//!
//! - `pmod`: a project that uses the module system, with `public import`,
//!   `meta import`, `import all`, `leanOptions`, `moreLeanArgs`,
//!   `weakLeanArgs` and a path package `dep`.
//! - `app`: a project with no module system and Git packages.
//! - `proofwidgets`: the trace of a custom target, with a long log. This
//!   file is in the Git repository of `ProofWidgets`, and it has a newline at
//!   the end that Lake did not write. Lake reads it all the same.
//! - `taocp` (in `zan-hash`): a module that imports `Mathlib.Init`.
//!
//! The fixtures in `lake/<tag>` come from builds with each Lake tag from
//! v4.32.0 to v4.38.0-rc2 that zan-trace tested. `tests/module_traces.rs`
//! tells what they hold.

use std::path::{Path, PathBuf};

use serde_json::json;
use zan_hash::Hash;
use zan_trace::{Form, Input, InputValue, SCHEMA_VERSION, TraceFile};

fn fixtures() -> Vec<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut found = vec![root.join("../zan-hash/tests/fixtures/taocp/TAOCP/Basic.trace")];
    let mut dirs = vec![root.join("tests/fixtures")];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "trace") {
                found.push(path);
            }
        }
    }
    found.sort();
    assert!(found.len() >= 8, "{found:?}");
    found
}

/// The text of a fixture, with the newline at the end that Git added to the
/// `ProofWidgets` file taken away, and the parsed trace.
fn read(path: &Path) -> (String, TraceFile) {
    let mut text = std::fs::read_to_string(path).unwrap();
    let trace = TraceFile::parse(text.as_bytes()).unwrap();
    if path.ends_with("proofwidgets/lake.trace") {
        assert_eq!(text.pop(), Some('\n'));
    }
    (text, trace)
}

#[test]
fn write_gives_the_bytes_that_lake_wrote() {
    for path in fixtures() {
        let (text, trace) = read(&path);
        assert_eq!(trace.write(), text, "{}", path.display());
    }
}

#[test]
fn lake_writes_keys_in_descending_order_and_no_newline() {
    for path in fixtures() {
        let (text, _) = read(&path);
        assert!(text.starts_with("{\"synthetic\": "), "{}", path.display());
        assert!(text.ends_with('}'), "{}", path.display());
        let keys = ["schemaVersion", "outputs", "log", "inputs", "depHash"];
        let at: Vec<usize> = keys
            .iter()
            .map(|k| text.find(&format!("\n \"{k}\":")).unwrap())
            .collect();
        assert!(
            at.windows(2).all(|w| w[0] < w[1]),
            "{}: {at:?}",
            path.display()
        );
    }
}

#[test]
fn a_module_trace_has_the_fields_lake_wrote() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v4.36.0");
    let (_, trace) = read(&root.join("pmod/C.trace"));
    assert_eq!(trace.form, Form::Schema(SCHEMA_VERSION.to_owned()));
    assert_eq!(trace.dep_hash, Hash(0x6730_adb3_e310_e2b8));
    assert!(!trace.synthetic);
    let captions: Vec<&str> = trace.inputs.iter().map(|i| i.caption.as_str()).collect();
    assert_eq!(
        captions,
        [
            "deps",
            "libs",
            "Lean 4.36.0, commit 611c117bfaf7b7ae1cfcf246ce6fba31e8f509e9",
            "/root/zan-lock-c5/trace/pmod/Pmod/C.lean",
            "options",
            "isModule: true",
            "Module.name: Pmod.C",
            "Package.id?: (some pmod)",
            "Module.leanArgs: #[-DmaxHeartbeats=400000]",
        ]
    );
    let InputValue::Inputs(deps) = &trace.inputs[0].value else {
        panic!("deps has no inputs");
    };
    assert_eq!(
        deps[1],
        Input::node(
            "imports",
            vec![
                Input::leaf(
                    "Pmod.B transitive imports (all)",
                    Hash(0x7a21_c091_3e46_0c61)
                ),
                Input::leaf("Pmod.B:importAllArts", Hash(0x50cb_3a30_0ef0_8c20)),
            ]
        )
    );
    let artifacts = trace.artifacts().unwrap().unwrap();
    let names: Vec<String> = artifacts.iter().map(|(_, a)| a.to_string()).collect();
    assert!(names.contains(&"3910ebb51fc551da.olean.private".to_owned()));
    assert_eq!(names.len(), 7);
}

#[test]
fn a_trace_from_the_cache_has_no_inputs() {
    // A trace with only a depHash and outputs, as the Mathlib cache gives it.
    let text = r#"{"schemaVersion":"2025-09-10","depHash":"30115a68229f27de","outputs":{"m":true,"o":["cb66a8c0c0e4a6b1.olean"],"i":"2fd0aaaaaaaaaaaa.ilean"}}"#;
    let trace = TraceFile::parse(text.as_bytes()).unwrap();
    assert_eq!(trace.inputs, []);
    assert_eq!(trace.log, json!([]));
    assert_eq!(
        trace.write(),
        "{\"synthetic\": false,\n \"schemaVersion\": \"2025-09-10\",\n \"outputs\":\n \
         {\"o\": [\"cb66a8c0c0e4a6b1.olean\"], \"m\": true, \"i\": \"2fd0aaaaaaaaaaaa.ilean\"},\n \
         \"log\": [],\n \"inputs\": [],\n \"depHash\": \"30115a68229f27de\"}"
    );
}
