#![no_main]
//! A trace that zan writes is one that zan reads, with the same values.

use libfuzzer_sys::fuzz_target;
use serde_json::Value;
use zan_trace::{Artifact, TraceFile, read_hash_file, write_hash_file};

/// Whether `value` has a number with a fraction. Such a number can change in
/// its last digit when it is read and written again. Lake writes none in a
/// trace.
fn has_fraction(value: &Value) -> bool {
    match value {
        Value::Number(n) => n.is_f64(),
        Value::Array(items) => items.iter().any(has_fraction),
        Value::Object(map) => map.values().any(has_fraction),
        _ => false,
    }
}

fuzz_target!(|data: &[u8]| {
    if let Some(hash) = read_hash_file(data) {
        assert_eq!(write_hash_file(hash).as_bytes(), data);
    }
    if let Ok(name) = std::str::from_utf8(data) {
        Artifact::parse(name);
    }
    let Ok(trace) = TraceFile::parse(data) else {
        return;
    };
    let _ = trace.artifacts();
    let text = trace.write();
    let again = TraceFile::parse(text.as_bytes()).expect("zan reads the trace that it writes");
    assert_eq!(again.dep_hash, trace.dep_hash);
    if !serde_json::from_slice(data).is_ok_and(|value| has_fraction(&value)) {
        assert_eq!(again.write(), text);
    }
});
