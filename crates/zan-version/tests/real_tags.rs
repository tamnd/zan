//! Parse the real tags of the Lean repositories.

use std::collections::BTreeSet;
use zan_version::{Kind, LeanRelease, match_grammar};

fn tags(file: &str) -> Vec<String> {
    let path = format!("{}/tests/fixtures/{file}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

#[test]
fn every_tag_round_trips() {
    for file in ["lean4-tags.txt", "lean4-nightly-tags.txt"] {
        for tag in tags(file) {
            assert_eq!(LeanRelease::parse(&tag).to_string(), tag, "{file}: {tag}");
        }
    }
}

#[test]
fn every_nightly_tag_is_a_nightly() {
    let all = tags("lean4-nightly-tags.txt");
    assert!(all.len() > 1000);
    for tag in &all {
        assert_eq!(LeanRelease::parse(tag).kind(), Kind::Nightly, "{tag}");
        assert!(match_grammar(tag).is_some(), "{tag}");
    }
}

#[test]
fn version_tags_are_versions() {
    let odd: BTreeSet<String> = tags("lean4-tags.txt")
        .into_iter()
        .filter(|t| t.starts_with("v4.") && LeanRelease::parse(t).kind() != Kind::Version)
        .collect();
    let expected: BTreeSet<String> = [
        "v4.0.0-M1",
        "v4.0.0-bundle-rc",
        "v4.0.0-m4'",
        "v4.5.0-rc1-unused",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    assert_eq!(odd, expected);
}

#[test]
fn stable_releases_sort_in_tag_order() {
    let mut stable: Vec<LeanRelease> = tags("lean4-tags.txt")
        .iter()
        .map(|t| LeanRelease::parse(t.as_str()))
        .filter(LeanRelease::is_stable)
        .collect();
    stable.sort_by_key(LeanRelease::packed);
    let names: Vec<String> = stable.iter().map(ToString::to_string).collect();
    let i9 = names.iter().position(|n| n == "v4.9.0").unwrap();
    let i10 = names.iter().position(|n| n == "v4.10.0").unwrap();
    assert!(i9 < i10, "v4.9.0 sorts before v4.10.0");
}
