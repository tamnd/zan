//! The formats of the Lake cache that a toolchain uses.

/// The hash that names an artifact in the Lake cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ContentHash {
    /// Lake's 64-bit `Hash.ofByteArray`, written as 16 hex digits.
    Murmur64,
}

/// The formats of the Lake cache for one toolchain.
///
/// Lake changes these formats between releases. Each one has a date, and
/// zan reads the files that have the date of the profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LakeCacheProfile {
    /// The hash of the artifact names.
    pub content_hash: ContentHash,
    /// The date on line 1 of a mappings file, for example `"2026-03-17"`.
    pub cache_map_schema: &'static str,
    /// The `schemaVersion` of an outputs file.
    pub cache_output_schema: &'static str,
    /// The `schemaVersion` of a `.trace` file.
    pub trace_schema: &'static str,
}

impl LakeCacheProfile {
    /// The formats of Lean v4.37 and v4.38.
    pub const V4_37: Self = Self {
        content_hash: ContentHash::Murmur64,
        cache_map_schema: "2026-03-17",
        cache_output_schema: "2026-02-25",
        trace_schema: "2025-09-10",
    };

    /// The profile for a toolchain name, for example
    /// `leanprover/lean4:v4.38.0`. All toolchains that have `lake cache`
    /// use [`LakeCacheProfile::V4_37`] today.
    pub fn for_toolchain(_toolchain: &str) -> Self {
        Self::V4_37
    }
}

impl Default for LakeCacheProfile {
    fn default() -> Self {
        Self::V4_37
    }
}
