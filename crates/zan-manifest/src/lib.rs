//! Read `lake-manifest.json` as Lake reads it.
//!
//! The manifest is the lockfile of a Lake workspace: it records the exact
//! revision of each dependency. [`parse`] accepts the files that Lake of
//! Lean v4.36 accepts, gives the same values, and rejects the other files
//! with the message of Lake. It reads every schema version that Lake reads,
//! from `5` to `1.3.0`.
//!
//! This crate does no I/O, and it does not write manifests.
//!
//! ```
//! let text = br#"{"version": "1.3.0", "packagesDir": ".lake/packages", "name": "demo",
//!   "packages": [{"type": "git", "name": "batteries", "scope": "leanprover-community",
//!     "url": "https://github.com/leanprover-community/batteries", "rev": "8d2a2b4",
//!     "inputRev": "main", "inherited": false, "configFile": "lakefile.toml"}]}"#;
//! let manifest = zan_manifest::parse(text).unwrap();
//! assert_eq!(manifest.name.to_string(), "demo");
//! assert_eq!(manifest.packages[0].config_file, "lakefile.toml");
//! ```
//!
//! The JSON reader is a port of the parser of Lean, and the decoder follows
//! Lake's `Manifest.fromJson?`. Each file says which Lean file it comes
//! from (Apache-2.0).

mod error;
pub mod json;
mod model;
mod pretty;
mod version;

pub use error::Error;
pub use model::{
    DEFAULT_CONFIG_FILE, DEFAULT_LAKE_DIR, DEFAULT_MANIFEST_FILE, Manifest, PackageEntry, Source,
};
pub use version::Version;

/// Read a manifest from the bytes of the file.
///
/// # Errors
///
/// The bytes are not UTF-8, not JSON, or not a manifest that Lake reads.
pub fn parse(bytes: &[u8]) -> Result<Manifest, Error> {
    let text = std::str::from_utf8(bytes).map_err(|e| Error::Utf8 {
        offset: e.valid_up_to(),
    })?;
    parse_str(text)
}

/// Read a manifest from the text of the file.
///
/// # Errors
///
/// The text is not JSON, or not a manifest that Lake reads.
pub fn parse_str(text: &str) -> Result<Manifest, Error> {
    let value = json::parse(text).map_err(|e| {
        let (line, column) = line_column(text, e.offset);
        Error::Json {
            offset: e.offset,
            line,
            column,
            message: e.message,
        }
    })?;
    model::decode(&value)
}

/// The line and the column of a byte offset, both from 1. The column
/// counts characters.
fn line_column(text: &str, offset: usize) -> (usize, usize) {
    let before = &text[..offset.min(text.len())];
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    (
        before.matches('\n').count() + 1,
        before[line_start..].chars().count() + 1,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_have_positions() {
        let error = parse(b"{\n  \"version\": 1.3.0}").unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid JSON: offset 19: unexpected character in object"
        );
        let Error::Json { line, column, .. } = error else {
            panic!("{error:?}")
        };
        assert_eq!((line, column), (2, 18));
        assert_eq!(parse(b"\xff").unwrap_err(), Error::Utf8 { offset: 0 });
    }

    #[test]
    fn diagnostics() {
        let error = parse(br#"{"version": 4}"#).unwrap_err();
        let diagnostic = error.to_diagnostic("lake-manifest.json");
        assert_eq!(diagnostic.code(), zan_errors::Code::ManifestUnreadable);
        assert_eq!(
            diagnostic.causes(),
            ["incompatible manifest version '0.4.0'"]
        );
    }
}
