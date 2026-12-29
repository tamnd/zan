#![no_main]
//! The catalogue of Lean versions, and the lists that it comes from.

use libfuzzer_sys::fuzz_target;
use zan_catalogue::{decode, encode, to_text, upstream};

fuzz_target!(|data: &[u8]| {
    let _ = upstream::Index::parse(data);
    let _ = upstream::parse_github_release(data);
    let Ok(catalogue) = decode(data) else { return };
    to_text(&catalogue);
    assert_eq!(decode(&encode(&catalogue)), Ok(catalogue));
});
