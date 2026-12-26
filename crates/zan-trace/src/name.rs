//! `Name.hash`, `Name.quickCmp` and `Name.cmp` of Lean.
//!
//! Lake keeps the options of a module in a `NameMap`, which is
//! `Std.TreeMap Name α Name.quickCmp` in every tag from v4.32.0 to
//! v4.38.0-rc2 (`src/Lean/Data/NameMap/Basic.lean`). The order of the
//! options in a trace is the order of this map, so it depends on the hash
//! of each name.

use std::cmp::Ordering;

use zan_hash::NamePart;
use zan_imports::{Name, Part};

/// Lean's `Name.hash`.
///
/// A string part mixes in the hash of the string. A number part mixes in
/// the number, or 17 if the number does not fit in a `UInt64`.
pub fn name_hash(name: &Name) -> u64 {
    zan_hash::name_hash(name.parts().iter().map(|part| match part {
        Part::Str(s) => NamePart::Str(s),
        // A number with more digits than a `u128` is also too big for a
        // `UInt64`, so it hashes as 17 too.
        Part::Num(digits) => NamePart::Num(digits.parse().unwrap_or(u128::MAX)),
    }))
}

/// Lean's `Name.quickCmp`: the hashes first, then `Name.quickCmpAux`.
///
/// `quickCmpAux` compares the last parts first. A number part comes before
/// a string part. Numbers compare by value and strings by code point.
pub fn quick_cmp(a: &Name, b: &Name) -> Ordering {
    name_hash(a)
        .cmp(&name_hash(b))
        .then_with(|| quick_cmp_aux(a.parts(), b.parts()))
}

fn quick_cmp_aux(a: &[Part], b: &[Part]) -> Ordering {
    match (a.split_last(), b.split_last()) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some((x, a)), Some((y, b))) => cmp_part(x, y).then_with(|| quick_cmp_aux(a, b)),
    }
}

/// Lean's `Name.cmp`, which `Name.lt` uses.
///
/// It goes to the front of the names first, so a name with fewer parts
/// comes before a name with more parts: `A.C` is before `A.B.D`. Of names
/// with as many parts, the first part that differs decides. But a number
/// against a string decides at once, on the way to the front.
pub(crate) fn cmp(a: &Name, b: &Name) -> Ordering {
    cmp_parts(a.parts(), b.parts())
}

fn cmp_parts(a: &[Part], b: &[Part]) -> Ordering {
    match (a.split_last(), b.split_last()) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some((x @ Part::Num(_), _)), Some((y @ Part::Str(_), _)))
        | (Some((x @ Part::Str(_), _)), Some((y @ Part::Num(_), _))) => cmp_part(x, y),
        (Some((x, a)), Some((y, b))) => cmp_parts(a, b).then_with(|| cmp_part(x, y)),
    }
}

/// Compare one part of two names.
fn cmp_part(a: &Part, b: &Part) -> Ordering {
    match (a, b) {
        (Part::Num(a), Part::Num(b)) => cmp_digits(a, b),
        (Part::Num(_), Part::Str(_)) => Ordering::Less,
        (Part::Str(_), Part::Num(_)) => Ordering::Greater,
        (Part::Str(a), Part::Str(b)) => a.cmp(b),
    }
}

/// Compare two numbers written as digits with no leading zeros.
fn cmp_digits(a: &str, b: &str) -> Ordering {
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

#[cfg(test)]
mod tests {
    use zan_hash::mix;

    use super::*;

    fn num(prefix: &str, n: &str) -> Name {
        let mut name = Name::parse(prefix);
        name.push(Part::Num(n.to_owned()));
        name
    }

    #[test]
    fn a_number_part_hashes_its_value_or_17() {
        let a = Name::parse("a");
        assert_eq!(name_hash(&num("a", "3")), mix(name_hash(&a), 3));
        let big = num("a", "18446744073709551616");
        assert_eq!(name_hash(&big), mix(name_hash(&a), 17));
        assert_eq!(
            name_hash(&num("a", "18446744073709551615")),
            mix(name_hash(&a), u64::MAX)
        );
    }

    #[test]
    fn equal_hashes_compare_the_last_part_first() {
        // Both numbers hash as 17, so the values decide.
        let small = num("a", "18446744073709551616");
        let large = num("a", "100000000000000000000000");
        assert_eq!(name_hash(&small), name_hash(&large));
        assert_eq!(quick_cmp(&small, &large), Ordering::Less);
        assert_eq!(quick_cmp(&large, &small), Ordering::Greater);
        assert_eq!(quick_cmp(&small, &small), Ordering::Equal);
        assert_eq!(
            quick_cmp_aux(Name::parse("b.a").parts(), Name::parse("a.b").parts()),
            Ordering::Less
        );
        assert_eq!(
            quick_cmp_aux(num("x", "1").parts(), Name::parse("x.y").parts()),
            Ordering::Less
        );
        assert_eq!(
            quick_cmp_aux(Name::parse("a").parts(), Name::parse("x.a").parts()),
            Ordering::Less
        );
    }

    /// The order is the one that Lean v4.38.0-rc2 gives with
    /// `Array.qsort (·.lt ·)`.
    #[test]
    fn a_name_with_fewer_parts_comes_first() {
        let sorted = [
            num("Z", "2"),
            num("A.B", "9"),
            num("A.B", "10"),
            Name::parse("Z"),
            Name::parse("Extra.One"),
            Name::parse("Extra.Two"),
            Name::parse("Extra.Sub.Three"),
            Name::parse("Extra.Two.A"),
        ];
        for (i, a) in sorted.iter().enumerate() {
            for (j, b) in sorted.iter().enumerate() {
                assert_eq!(cmp(a, b), i.cmp(&j), "{a} and {b}");
            }
        }
    }
}
