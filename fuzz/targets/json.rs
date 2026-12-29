#![no_main]
//! The JSON that zan writes means the same as the JSON that it read.

use libfuzzer_sys::fuzz_target;
use zan_manifest::json::{Value, parse};

fuzz_target!(|text: &str| {
    let Ok(value) = parse(text) else { return };
    for written in [value.render(), value.pretty(1), value.pretty(80)] {
        let again = parse(&written);
        assert!(
            again.as_ref().is_ok_and(|again| same(again, &value)),
            "{value:?} was written as {written:?}, which is {again:?}"
        );
    }
});

/// Whether two values are the same. `4.0` and `4` are the same number: Lean
/// and zan write both as `4`.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => a.to_string() == b.to_string(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|((k, a), (l, b))| k == l && same(a, b))
        }
        _ => a == b,
    }
}
