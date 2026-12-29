#![no_main]
//! A damaged `.olean` file gives an error, and never a panic.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let header = zan_olean::read_header(data);
    if let Ok(olean) = zan_olean::read(data) {
        assert_eq!(header, Ok(olean.header));
    }
});
