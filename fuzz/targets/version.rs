#![no_main]
//! Versions and version ranges. Each line of the input is one version.

use std::cmp::Ordering;

use libfuzzer_sys::fuzz_target;
use zan_version::lake::{Date, StdVer, ToolchainVer, VerRange};
use zan_version::{LeanRelease, Pre};

fuzz_target!(|text: &str| {
    let lines: Vec<&str> = text.lines().take(6).collect();
    for line in &lines {
        assert_eq!(LeanRelease::parse(line).to_string(), *line);
        ToolchainVer::parse(line);
        Date::parse(line);
        let _ = zan_version::parse_resolved(line);
        zan_lakefile::lean_version(line);
    }
    let releases: Vec<LeanRelease> = lines.iter().map(|line| LeanRelease::parse(line)).collect();
    for a in &releases {
        for b in &releases {
            assert_eq!(a.partial_cmp(b), order(a, b), "{a} and {b}");
        }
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

/// The order of two releases, from their parts. zan compares versions as one
/// number instead, which must give the same.
fn order(a: &LeanRelease, b: &LeanRelease) -> Option<Ordering> {
    (a.kind() == b.kind()).then(|| parts(a).cmp(&parts(b)))
}

fn parts(release: &LeanRelease) -> (Vec<u32>, Option<Pre>, &str) {
    match release {
        LeanRelease::Version {
            major,
            minor,
            patch,
            pre,
        } => {
            let numbers = [major, minor, patch].map(|&n| n.into());
            (numbers.to_vec(), Some(*pre), "")
        }
        LeanRelease::Nightly { date, rev } => (vec![*date, (*rev).into()], None, ""),
        LeanRelease::Pr { number } => (vec![*number], None, ""),
        LeanRelease::Other(text) => (Vec::new(), None, text),
    }
}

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
