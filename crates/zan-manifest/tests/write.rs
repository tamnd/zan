//! Compare the manifests that zan writes with the manifests that Lake
//! writes.
//!
//! `fixtures/written-1.3.0.expected` and `fixtures/written-1.2.0.expected`
//! are the outputs of `fixtures/Writer.lean` with Lean v4.36.0 and v4.33.1.
//! Writer reads each file of `fixtures/write` and each file of
//! `fixtures/lake` with `Manifest.parse` and writes it with
//! `Manifest.save`. A file that Lake does not read has no block:
//!
//! ```text
//! cd tests/fixtures && ls write/*.json lake/*.json > /tmp/list
//! lean --run Writer.lean . /tmp/out /tmp/list
//! for f in $(cat /tmp/list); do [ -f /tmp/out/$f ] && { echo "file $f"; cat /tmp/out/$f; }; done
//! ```
//!
//! `fixtures/corpus` has manifests from Reservoir packages, as Lake wrote
//! them. Its README names the source of each file.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use zan_manifest::{Format, Version};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// The blocks of an expected file, by the path of the input file.
fn blocks(name: &str) -> BTreeMap<String, String> {
    let text = fs::read_to_string(fixtures().join(name)).unwrap();
    let mut blocks = BTreeMap::new();
    let mut current: Option<(String, String)> = None;
    for line in text.split_inclusive('\n') {
        if let Some(file) = line.strip_prefix("file ") {
            blocks.extend(current.take());
            current = Some((file.trim_end().to_owned(), String::new()));
        } else if let Some((_, block)) = &mut current {
            block.push_str(line);
        }
    }
    blocks.extend(current);
    blocks
}

/// The input files, relative to the fixtures.
fn inputs() -> Vec<String> {
    let mut files = Vec::new();
    for dir in ["write", "lake"] {
        for entry in fs::read_dir(fixtures().join(dir)).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "json") {
                let name = path.file_name().unwrap().to_str().unwrap();
                files.push(format!("{dir}/{name}"));
            }
        }
    }
    files.sort();
    files
}

/// `skip` names the files that the Lake of `expected` reads and Lake of
/// Lean v4.36 does not read.
fn same_as_lake(expected: &str, format: Format, skip: &[&str]) {
    let mut blocks = blocks(expected);
    for file in skip {
        assert!(blocks.remove(*file).is_some(), "{file}");
    }
    let mut written = 0;
    for file in inputs() {
        let bytes = fs::read(fixtures().join(&file)).unwrap();
        match (zan_manifest::parse(&bytes), blocks.get(&file)) {
            (Ok(manifest), Some(lake)) => {
                assert_eq!(&manifest.to_text(format), lake, "{file}");
                written += 1;
            }
            (Err(_), None) => {}
            (zan, lake) => panic!("{file}: zan {zan:?}, Lake {lake:?}"),
        }
    }
    assert_eq!(written, blocks.len());
}

#[test]
fn same_as_lake_1_3_0() {
    same_as_lake("written-1.3.0.expected", Format::V1_3, &[]);
}

#[test]
fn same_as_lake_1_2_0() {
    // The JSON parser of Lean v4.33 takes the last of two equal keys.
    same_as_lake(
        "written-1.2.0.expected",
        Format::V1_2,
        &["lake/dup-keys.json"],
    );
}

/// What zan writes, it reads back as the same manifest.
#[test]
fn reads_what_it_writes() {
    for file in inputs() {
        let Ok(manifest) = zan_manifest::parse(&fs::read(fixtures().join(&file)).unwrap()) else {
            continue;
        };
        // Lake gives entries of version 6 no `manifestFile`, writes `null`,
        // and reads `null` as the default.
        if manifest.version < Version::new(0, 7, 0) {
            continue;
        }
        let text = manifest.to_text(Format::LATEST);
        let mut again = zan_manifest::parse_str(&text).unwrap();
        again.version.clone_from(&manifest.version);
        assert_eq!(again, manifest, "{file}");
        assert_eq!(again.to_text(Format::LATEST), text, "{file}");
    }
}

/// Each older format leaves out the fields that came later.
#[test]
fn older_formats() {
    let bytes = fs::read(fixtures().join("write/options.json")).unwrap();
    let manifest = zan_manifest::parse(&bytes).unwrap();
    let v7 = manifest.to_text(Format::V7);
    assert!(v7.starts_with("{\"version\": 7,\n"), "{v7}");
    for (format, has, lacks) in [
        (Format::V7, "", "\"scope\""),
        (Format::V1_0, "\"1.0.0\"", "\"scope\""),
        (Format::V1_1, "\"scope\"", "\"fixedToolchain\""),
        (Format::V1_2, "\"fixedToolchain\"", "\"copy\""),
        (Format::V1_3, "\"copy\"", "\"version\": 7"),
    ] {
        let text = manifest.to_text(format);
        assert!(text.contains(has), "{format:?}: {text}");
        assert!(!text.contains(lacks), "{format:?}: {text}");
        assert!(text.ends_with("}\n") && !text.contains('\r'), "{format:?}");
    }
}

/// Manifests that Lake wrote keep their bytes when zan writes them in the
/// format of their own version.
#[test]
fn corpus_round_trip() {
    let mut count = 0;
    for entry in fs::read_dir(fixtures().join("corpus")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let bytes = fs::read(&path).unwrap();
        let manifest = zan_manifest::parse(&bytes).unwrap();
        let format = Format::of(&manifest.version).unwrap();
        assert_eq!(
            manifest.to_text(format),
            String::from_utf8(bytes).unwrap(),
            "{}",
            path.display()
        );
        count += 1;
    }
    assert!(count >= 5, "{count}");
}
