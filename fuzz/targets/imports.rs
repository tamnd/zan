#![no_main]
//! The header of a Lean file, and the names in it.

use libfuzzer_sys::fuzz_target;
use zan_imports::{Name, parse, parse_with_end};

fuzz_target!(|text: &str| {
    let name = Name::parse(text);
    // Lean writes these names without quotes, so it can't read all of them.
    let special = ["✝", "#", "?", "_"].iter().any(|s| text.contains(s));
    if !special && !name.is_anonymous() {
        assert_eq!(Name::parse(&name.to_string()), name);
    }
    Name::from_json_str(text);
    match parse_with_end(text) {
        Ok((header, end)) => {
            // What comes after the header has no effect on it.
            assert_eq!(parse(&text[..end]).as_ref(), Ok(&header));
        }
        Err(error) => assert!(error.line <= text.matches('\n').count() + 1),
    }
});
