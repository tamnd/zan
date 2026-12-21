//! Read `.olean` files that Lean made.
//!
//! Each fixture is `Lean/Elab/Deriving/TypeName.olean` from an official
//! toolchain. `lean --deps-json` gives these imports for the source file.
//! A test on a server compared all core `.olean` files of these toolchains
//! with `lean --deps-json` of their sources, and found no difference.

use zan_olean::{Import, Name};

/// Read a fixture and check the result.
fn check(file: &str, version: u8, flags: u8, lean_version: &str, githash: &str) {
    let path = format!("{}/tests/fixtures/{file}", env!("CARGO_MANIFEST_DIR"));
    let bytes = std::fs::read(&path).unwrap();
    let olean = zan_olean::read(&bytes).unwrap();
    assert_eq!(olean.header.version, version);
    assert_eq!(olean.header.flags, flags);
    assert_eq!(olean.header.lean_version, lean_version);
    assert_eq!(olean.header.githash, githash);
    assert_eq!(olean.header.base_addr, 0x6eab_9d98_0000);
    assert_eq!(
        olean.header,
        zan_olean::read_header(&bytes[..zan_olean::HEADER_LEN]).unwrap()
    );
    assert_eq!(
        olean.imports,
        [Import::new(Name::parse("Lean.Elab.Deriving.Basic"))]
    );
    assert!(olean.is_module);
}

#[test]
fn version_2() {
    check(
        "TypeName-v4.36.0.olean",
        2,
        1,
        "4.36.0",
        "611c117bfaf7b7ae1cfcf246ce6fba31e8f509e9",
    );
}

#[test]
fn version_4() {
    check(
        "TypeName-v4.37.1.olean",
        4,
        1,
        "4.37.1",
        "6be762c4573d467cf3159beda61a8e74cc269a36",
    );
}

#[test]
fn version_5() {
    check(
        "TypeName-v4.38.0-rc2.olean",
        5,
        0,
        "4.38.0-rc2",
        "f0762daa887268d43a6198ba4c4eed7f8e3ad59b",
    );
}

/// Damaged copies of a real file give errors, never a panic.
#[test]
fn damaged_files() {
    for file in [
        "TypeName-v4.36.0.olean",
        "TypeName-v4.37.1.olean",
        "TypeName-v4.38.0-rc2.olean",
    ] {
        let path = format!("{}/tests/fixtures/{file}", env!("CARGO_MANIFEST_DIR"));
        let bytes = std::fs::read(&path).unwrap();
        for end in 0..bytes.len() {
            let _ = zan_olean::read(&bytes[..end]);
        }
        for index in 0..bytes.len() {
            for flip in [0x01, 0x80, 0xff] {
                let mut copy = bytes.clone();
                copy[index] ^= flip;
                let _ = zan_olean::read(&copy);
            }
        }
    }
}
