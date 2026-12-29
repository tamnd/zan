#![no_main]
//! What a lakefile told zan about its project.

use libfuzzer_sys::fuzz_target;
use zan_probe::ProbeOutput;

fuzz_target!(|data: &[u8]| {
    let _ = ProbeOutput::parse(data, 3, "0");
});
