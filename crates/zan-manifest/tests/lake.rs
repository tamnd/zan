//! Compare zan with Lake on the manifests in `tests/fixtures/lake`.
//!
//! `fixtures/lake.expected` is the output of `fixtures/Oracle.lean`, which
//! reads each manifest with `Lake.Manifest.parse` of Lean v4.36.0:
//!
//! ```text
//! cd tests/fixtures/lake && lean --run ../Oracle.lean $(ls *.json) > ../lake.expected
//! ```
//!
//! `fixtures/gen_lake.py` writes the manifests.

use std::collections::BTreeMap;
use std::path::Path;

#[path = "common/oracle.rs"]
mod oracle;

/// The expected output, split into one block for each file.
fn expected(text: &str) -> BTreeMap<String, String> {
    let mut blocks = BTreeMap::new();
    for block in text
        .split_inclusive('\n')
        .fold(Vec::<String>::new(), |mut blocks, line| {
            if line.starts_with("file ") || blocks.is_empty() {
                blocks.push(String::new());
            }
            if let Some(last) = blocks.last_mut() {
                last.push_str(line);
            }
            blocks
        })
    {
        let file = block
            .lines()
            .next()
            .unwrap_or("")
            .trim_start_matches("file ")
            .to_owned();
        blocks.insert(file, block);
    }
    blocks
}

#[test]
fn same_as_lake() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let expected = expected(&std::fs::read_to_string(root.join("lake.expected")).unwrap());
    let mut checked = 0;
    let mut failures = Vec::new();
    for entry in std::fs::read_dir(root.join("lake")).unwrap() {
        let path = entry.unwrap().path();
        let file = path.file_name().unwrap().to_string_lossy().into_owned();
        let actual = oracle::show(&file, zan_manifest::parse(&std::fs::read(&path).unwrap()));
        match expected.get(&file) {
            Some(want) if *want == actual => {}
            Some(want) => failures.push(format!("--- lake\n{want}--- zan\n{actual}")),
            None => failures.push(format!("no expected output for {file}")),
        }
        checked += 1;
    }
    assert_eq!(
        checked,
        expected.len(),
        "the fixtures and the expected output differ"
    );
    assert!(
        failures.is_empty(),
        "{} of {checked} differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
