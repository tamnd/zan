#![no_main]
//! A manifest that zan writes is one that zan reads, and it stays the same.

use libfuzzer_sys::fuzz_target;
use zan_imports::Name;
use zan_manifest::{Format, parse, parse_str, unknown_fields};

fuzz_target!(|data: &[u8]| {
    if let Some(value) = std::str::from_utf8(data)
        .ok()
        .and_then(|text| zan_manifest::json::parse(text).ok())
    {
        unknown_fields(&value);
    }
    let manifest = match parse(data) {
        Ok(manifest) => manifest,
        Err(error) => {
            error.to_diagnostic("lake-manifest.json");
            return;
        }
    };
    manifest.with_overrides(&manifest);
    // Lean writes some names without the quotes that they need, for example
    // `«#a b»`. The test `imports` looks at names, so leave these out here.
    let names = manifest.packages.iter().map(|package| &package.name);
    if !names.chain([&manifest.name]).all(reads_back) {
        return;
    }
    for format in [Format::V1_2, Format::V1_3] {
        let read = |text: &str| parse_str(text).expect("zan reads the manifest that it writes");
        // From an old manifest, zan writes `null` for a field that has a
        // default now, as Lake does. So only the second text stays the same.
        let text = read(&manifest.to_text(format)).to_text(format);
        assert_eq!(read(&text).to_text(format), text);
    }
});

/// Whether a name is the same after it was written and read.
fn reads_back(name: &Name) -> bool {
    Name::from_json_str(&name.to_string()).as_ref() == Some(name)
}
