#![no_main]
//! Versions and version ranges. Each line of the input is one version.

use std::cmp::Ordering;

use libfuzzer_sys::fuzz_target;
use zan_version::LeanRelease;
use zan_version::lake::{Date, StdVer, ToolchainVer, VerRange};

fuzz_target!(|text: &str| {
    let lines: Vec<&str> = text.lines().take(6).collect();
    for line in &lines {
        assert_eq!(LeanRelease::parse(line).to_string(), *line);
        ToolchainVer::parse(line);
        Date::parse(line);
        let _ = zan_version::parse_resolved(line);
        zan_lakefile::lean_version(line);
    }
    let versions: Vec<StdVer> = lines.iter().filter_map(|l| StdVer::parse(l).ok()).collect();
    is_order(&versions, StdVer::cmp);
    is_order(&versions, StdVer::zan_cmp);
    for range in lines.iter().filter_map(|line| VerRange::parse(line).ok()) {
        for version in &versions {
            range.test(version);
            range.test_zan(version);
        }
    }
});

/// Sorting needs an order with no circles, or it can panic.
fn is_order(versions: &[StdVer], cmp: impl Fn(&StdVer, &StdVer) -> Ordering) {
    for a in versions {
        for b in versions {
            assert_eq!(cmp(a, b), cmp(b, a).reverse(), "{a} and {b}");
            for c in versions {
                if cmp(a, b).is_le() && cmp(b, c).is_le() {
                    assert!(cmp(a, c).is_le(), "{a} <= {b} <= {c}");
                }
            }
        }
    }
}
