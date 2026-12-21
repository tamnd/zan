//! The Lean version that Lake reads from a toolchain name.
//!
//! This is a port of `ToolchainVer.ofString` and `StdVer.parse` in
//! `Lake/Util/Version.lean` of Lean v4.36.0 (Apache-2.0). Lake uses the
//! version for the Mathlib revision of a new math package.

/// The origin of the official Lean releases.
const DEFAULT_ORIGIN: &str = "leanprover/lean4";

/// The Lean version of a toolchain name, if Lake reads the name as a
/// release. Lake writes this version, with a `v` before it, as the Mathlib
/// revision of a new math package.
///
/// ```
/// use zan_lakefile::lean_version;
///
/// assert_eq!(lean_version("leanprover/lean4:v4.36.0").as_deref(), Some("4.36.0"));
/// assert_eq!(lean_version("v4.38.0-rc2").as_deref(), Some("4.38.0-rc2"));
/// assert_eq!(lean_version("4.36.0").as_deref(), Some("4.36.0"));
/// assert_eq!(lean_version("leanprover/lean4:nightly-2026-12-01"), None);
/// assert_eq!(lean_version("mytoolchain"), None);
/// ```
pub fn lean_version(toolchain: &str) -> Option<String> {
    let (origin, tag) = toolchain.split_once(':').unwrap_or(("", toolchain));
    let origin_ok = origin.is_empty() || origin == DEFAULT_ORIGIN;
    if let Some(rest) = tag.strip_prefix('v') {
        std_version(rest).filter(|_| origin_ok)
    } else if tag.starts_with("nightly-") || tag.starts_with("pr-release-") {
        None
    } else {
        // Lake parses all of the name here, so a name with an origin never
        // gives a version.
        std_version(toolchain).filter(|_| origin_ok)
    }
}

/// `StdVer.parse` of Lake: three numbers with dots, then an optional `-`
/// and a suffix up to white space, then the end. The result is the
/// version as Lake writes it, so `04.1.0` gives `4.1.0`.
fn std_version(text: &str) -> Option<String> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut end = text.len();
    for (i, c) in text.char_indices() {
        if c == '.' {
            parts.push(&text[start..i]);
            start = i + 1;
        } else if !(c.is_ascii_alphanumeric() || c == '*') {
            end = i;
            break;
        }
    }
    parts.push(&text[start..end]);
    let [major, minor, patch] = parts.as_slice() else {
        return None;
    };
    let mut version = format!("{}.{}.{}", nat(major)?, nat(minor)?, nat(patch)?);
    let rest = &text[end..];
    if let Some(suffix) = rest.strip_prefix('-') {
        let len = suffix.find([' ', '\t', '\r', '\n']).unwrap_or(suffix.len());
        if len == 0 || len != suffix.len() {
            return None;
        }
        version.push('-');
        version.push_str(suffix);
    } else if !rest.is_empty() {
        return None;
    }
    Some(version)
}

/// A decimal number as Lean writes it, with no zeros before it.
fn nat(digits: &str) -> Option<&str> {
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let trimmed = digits.trim_start_matches('0');
    Some(if trimmed.is_empty() { "0" } else { trimmed })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_give_a_version() {
        for (name, version) in [
            ("leanprover/lean4:v4.36.0", "4.36.0"),
            ("leanprover/lean4:v4.38.0-rc2", "4.38.0-rc2"),
            ("v4.37.1", "4.37.1"),
            ("4.0.0-m1", "4.0.0-m1"),
            ("v04.010.00", "4.10.0"),
        ] {
            assert_eq!(lean_version(name).as_deref(), Some(version), "{name}");
        }
    }

    #[test]
    fn other_names_give_none() {
        for name in [
            "leanprover/lean4:nightly-2026-12-01",
            "nightly-2026-12-01",
            "leanprover/lean4-pr-releases:pr-release-123",
            "pr-release-123",
            "other/lean4:v4.36.0",
            "leanprover/lean4:4.36.0",
            "v4.36",
            "v4.36.0.1",
            "v4.36.0-",
            "v4.36.0-rc1 x",
            "v4.36.x",
            "v4.36.0+meta",
            "mytc",
            "",
        ] {
            assert_eq!(lean_version(name), None, "{name}");
        }
    }
}
