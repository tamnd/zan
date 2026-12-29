#![no_main]
//! The file of `zan pack`. The input is the index, two zero bytes, and the
//! rest of the file.

use std::io::{Cursor, sink};

use libfuzzer_sys::fuzz_target;
use zan_pack::{Index, Reader, Writer};

fuzz_target!(|data: &[u8]| {
    read(data);
    let split = data.windows(2).position(|two| two == [0, 0]);
    let (index, rest) = split.map_or((data, &[][..]), |at| (&data[..at], &data[at + 2..]));
    let Ok(index) = Index::parse(index) else {
        return;
    };
    let again = Index::parse(index.encode().as_bytes()).expect("zan reads its own index");
    assert_eq!(again, index);
    let mut file = Vec::new();
    if Writer::new(Cursor::new(&mut file), index).is_ok() {
        file.extend_from_slice(rest);
        read(&file);
    }
});

/// Read a bundle to its end or to the first error.
fn read(data: &[u8]) {
    let Ok(mut reader) = Reader::open(data) else {
        return;
    };
    while reader.next().is_some() {
        if reader.copy_to(&mut sink()).is_err() {
            return;
        }
    }
    let _ = reader.finish();
}
