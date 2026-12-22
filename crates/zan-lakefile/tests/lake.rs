//! Compare the decoder with real Lake.
//!
//! Each directory in `tests/lake` has a `lakefile.toml` and what
//! `lake translate-config toml out.toml` of Lean v4.9.0, v4.16.0, v4.24.0
//! and v4.37.0 did with it, run in a directory with only that file:
//! `lake-v4.N.0.toml` is the file that Lake wrote, and `lake-v4.N.0.error`
//! is what Lake wrote to the terminal when it did not load the file.
//!
//! Lake writes what it read. So when zan reads the same values from the
//! original file and from the file of Lake, zan read the original as Lake
//! did. When Lake did not load the file, zan must give the same errors at
//! the same positions, in the same order.

use std::fs;
use std::path::Path;

use zan_lakefile::{LakeVersion, Lakefile, LakefileError};

const FILE: &str = "lakefile.toml";

fn check(dir: &Path, minor: u32) -> Result<(), String> {
    let lake = LakeVersion::new(minor);
    let text = fs::read_to_string(dir.join(FILE)).unwrap();
    let zan = Lakefile::parse(FILE, &text, lake);
    let out = dir.join(format!("lake-v4.{minor}.0.toml"));
    if out.exists() {
        let zan = zan.map_err(|e| format!("zan rejects it, Lake reads it: {e}"))?;
        let lake_text = fs::read_to_string(out).unwrap();
        let from_lake = Lakefile::parse(FILE, &lake_text, lake)
            .map_err(|e| format!("zan rejects the file that Lake wrote: {e}"))?;
        if let Some(key) = from_lake.unknown_keys().first() {
            return Err(format!("Lake writes a key that zan does not know: {key}"));
        }
        if zan.config() != from_lake.config() {
            return Err(format!(
                "zan reads other values than Lake:\nzan  {:?}\nLake {:?}",
                zan.config(),
                from_lake.config()
            ));
        }
        return Ok(());
    }
    let lake_error = fs::read_to_string(dir.join(format!("lake-v4.{minor}.0.error"))).unwrap();
    let want: Vec<&str> = lake_error
        .lines()
        .filter_map(|l| l.strip_prefix("error: lakefile.toml:"))
        .collect();
    let got: Vec<String> = match zan {
        Ok(_) => return Err(format!("Lake rejects it, zan reads it: {want:?}")),
        Err(LakefileError::Decode { errors, .. }) => errors
            .iter()
            .map(|e| format!("{}:{}: {}", e.line, e.column, e.message))
            .collect(),
        Err(e) => return Err(format!("zan does not read the TOML: {e}")),
    };
    if got == want {
        Ok(())
    } else {
        Err(format!("other errors:\nzan  {got:?}\nLake {want:?}"))
    }
}

#[test]
fn decode_as_lake_does() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lake");
    let mut dirs: Vec<_> = fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    dirs.sort();
    let mut failures = Vec::new();
    let mut checked = 0;
    for dir in &dirs {
        for minor in [9, 16, 24, 37] {
            checked += 1;
            if let Err(e) = check(dir, minor) {
                let name = dir.file_name().unwrap().to_string_lossy();
                failures.push(format!("{name} with Lake v4.{minor}.0: {e}"));
            }
        }
    }
    assert_eq!(checked, 4 * 17);
    assert_eq!(failures, Vec::<String>::new());
}
