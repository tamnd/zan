#![no_main]
//! The archives that `zan self update` reads.

use libfuzzer_sys::fuzz_target;
use zan_self::extract;

fuzz_target!(|data: &[u8]| {
    let _ = extract("zan.zip", data, "zan/zan.exe");
    let _ = extract("zan.tar.gz", data, "zan/zan");
});
