#![no_main]
//! Answers of servers, and values in them.

use libfuzzer_sys::fuzz_target;
use zan_reservoir::{check, response_data};

fuzz_target!(|text: &str| {
    let _ = zan_self::parse_releases(text.as_bytes());
    zan_self::find_checksum(text, "zan.zip");
    zan_catalogue::split_asset_name(text);
    zan_catalogue::upstream::parse_rfc3339(text);
    if let Ok(value) = zan_manifest::json::parse(text) {
        let _ = response_data(value);
    }
    if check::dir_name(text).is_ok() {
        assert!(!text.contains(['/', '\\', ':', '\0']) && !matches!(text, "" | "." | ".."));
    }
    if check::sub_dir(text).is_ok() {
        assert!(!text.starts_with(['/', '\\']) && text.split(['/', '\\']).all(|part| part != ".."));
    }
    if check::ref_name(text).is_ok() {
        assert!(!text.starts_with('-'));
    }
    let _ = check::commit(text);
    let _ = check::https_url(text);
    // A password never gets into a message.
    let url = format!("https://user:SECRET@host/{text}");
    // A URL loses its line ends and tabs, which can make this word again.
    let joined = text.replace(['\n', '\r', '\t'], "");
    if !joined.contains("SECRET") {
        assert!(!zan_http::redact_url(&url).contains("SECRET"), "{url:?}");
    }
});
