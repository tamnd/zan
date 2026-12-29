#![no_main]
//! Small files of zan and elan, and texts from the command line.

use std::path::Path;

use libfuzzer_sys::fuzz_target;
use zan_toolchain::{Receipt, elan::settings::ElanSettings};

fuzz_target!(|text: &str| {
    if let Some(receipt) = Receipt::decode(text) {
        assert_eq!(Receipt::decode(&receipt.encode()), Some(receipt));
    }
    if let Ok(receipt) = zan_self::Receipt::parse(text) {
        assert_eq!(zan_self::Receipt::parse(&receipt.to_json()), Ok(receipt));
    }
    let _ = ElanSettings::parse(Path::new("settings.toml"), text);
    let _ = zan_pool::Address::parse(text);
    let _ = zan_git::RemoteUrl::parse(text, zan_git::Origin::User);
});
