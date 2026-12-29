#![no_main]
//! Hashes of text: Lake reads a file with the line endings of Windows as
//! the same text.

use libfuzzer_sys::fuzz_target;
use zan_hash::{Hash, crlf_to_lf};

fuzz_target!(|data: &[u8]| {
    let text = crlf_to_lf(data);
    assert_eq!(*text, *simple(data));
    assert_eq!(Hash::of_text(data), Hash::of_bytes(&text));

    // The same text, as Git writes it on Unix and on Windows.
    let unix: Vec<u8> = data.iter().copied().filter(|&b| b != b'\r').collect();
    let mut windows = Vec::new();
    for &byte in &unix {
        if byte == b'\n' {
            windows.push(b'\r');
        }
        windows.push(byte);
    }
    let hash = Hash::of_text(&unix);
    assert_eq!(Hash::of_text(&windows), hash);

    assert_eq!(Hash::parse_hex(&hash.to_string()), Some(hash));
    if let Ok(text) = str::from_utf8(data) {
        assert_eq!(Hash::of_str(text), Hash::of_bytes(data));
        if let Some(hash) = Hash::parse_hex(text) {
            assert_eq!(hash.to_string(), text);
        }
    }
});

/// The same as `crlf_to_lf`, but simple and slow.
fn simple(data: &[u8]) -> Vec<u8> {
    let stays = |&i: &usize| data[i] != b'\r' || data.get(i + 1) != Some(&b'\n');
    (0..data.len()).filter(stays).map(|i| data[i]).collect()
}
