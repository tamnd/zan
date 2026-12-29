#![no_main]
//! A trace that zan writes is one that zan reads, with the same values.

use libfuzzer_sys::fuzz_target;
use zan_trace::{Artifact, TraceFile, read_hash_file, write_hash_file};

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
    assert_eq!(again.write(), text);
});
