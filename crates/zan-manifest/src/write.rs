//! Write a manifest as Lake writes it.
//!
//! This file is a translation of `PackageEntry.toJson`, `Manifest.toJson`
//! and `Manifest.save` in `src/lake/Lake/Load/Manifest.lean` from Lean 4
//! (Copyright (c) 2022 Mac Malone, Gabriel Ebner, 2024 Mac Malone,
//! Apache-2.0), at each tag where the written fields changed.
//!
//! Lake builds each object with `Json.mkObj` and prints it with
//! `Json.pretty`, so the keys come out in descending order. An `Option`
//! that is `none` is written as `null`; Lake never leaves out a key.

use std::collections::BTreeMap;

use zan_imports::Name;

use crate::json::{Number, Value};
use crate::model::{Manifest, PackageEntry, Source};
use crate::version::Version;

/// The line width of `Json.pretty`.
const WIDTH: usize = 80;

/// A manifest format: the `version` value and the fields that one range of
/// Lake releases writes.
///
/// | Format | `version` | Lean releases | Added fields |
/// |---|---|---|---|
/// | [`V7`](Format::V7) | `7` | v4.3.0-rc2 to v4.8 | |
/// | [`V1_0`](Format::V1_0) | `"1.0.0"` | v4.9 | |
/// | [`V1_1`](Format::V1_1) | `"1.1.0"` | v4.10 to v4.29 | `scope` in each entry |
/// | [`V1_2`](Format::V1_2) | `"1.2.0"` | v4.30 to v4.35.0-rc2 | `fixedToolchain` |
/// | [`V1_3`](Format::V1_3) | `"1.3.0"` | v4.35.0-rc3 on | `copy` in path entries |
///
/// Lake of v4.0 to v4.3.0-rc1 writes versions `5` and `6`, with the
/// entries in another shape. zan reads them but does not write them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum Format {
    /// Version `7`, a JSON number.
    V7,
    /// Version `"1.0.0"`.
    V1_0,
    /// Version `"1.1.0"`.
    V1_1,
    /// Version `"1.2.0"`.
    V1_2,
    /// Version `"1.3.0"`.
    V1_3,
}

/// The dates of the Lean commits that changed the written version, and the
/// format from that commit on. A nightly of a later date has the new format.
const NIGHTLY_CHANGES: [(&str, Option<Format>); 6] = [
    ("2023-09-21", None),
    ("2023-11-15", Some(Format::V7)),
    ("2024-05-24", Some(Format::V1_0)),
    ("2024-06-29", Some(Format::V1_1)),
    ("2026-03-17", Some(Format::V1_2)),
    ("2026-09-17", Some(Format::V1_3)),
];

/// The last nightly and the last release that the table in [`Format`] was
/// checked against.
const LAST_NIGHTLY: &str = "2026-12-22";
const LAST_MINOR: u64 = 38;

impl Format {
    /// The format that Lake of Lean v4.36 writes.
    pub const LATEST: Format = Format::V1_3;

    /// The format of a schema version, without its suffix. Versions `5`
    /// and `6` and versions that zan does not know give `None`.
    ///
    /// ```
    /// use zan_manifest::{Format, Version};
    ///
    /// assert_eq!(Format::of(&Version::new(0, 7, 0)), Some(Format::V7));
    /// assert_eq!(Format::of(&Version::new(1, 1, 0)), Some(Format::V1_1));
    /// assert_eq!(Format::of(&Version::new(0, 6, 0)), None);
    /// assert_eq!(Format::of(&Version::new(1, 4, 0)), None);
    /// ```
    pub fn of(version: &Version) -> Option<Format> {
        match version.core() {
            (0, 7, 0) => Some(Format::V7),
            (1, 0, 0) => Some(Format::V1_0),
            (1, 1, 0) => Some(Format::V1_1),
            (1, 2, 0) => Some(Format::V1_2),
            (1, 3, 0) => Some(Format::V1_3),
            _ => None,
        }
    }

    /// The format that Lake of a toolchain writes. The toolchain is the
    /// text of `lean-toolchain`, such as `leanprover/lean4:v4.24.0` or
    /// `leanprover/lean4-nightly:nightly-2025-01-10`.
    ///
    /// The result is `None` when zan does not know: a toolchain that
    /// writes version `5` or `6`, a nightly of the day of a change, a
    /// release or nightly newer than the table, or a toolchain that is not
    /// a release or a nightly.
    ///
    /// ```
    /// use zan_manifest::Format;
    ///
    /// assert_eq!(Format::of_toolchain("leanprover/lean4:v4.9.0"), Some(Format::V1_0));
    /// assert_eq!(Format::of_toolchain("leanprover/lean4:v4.35.0-rc2"), Some(Format::V1_2));
    /// assert_eq!(Format::of_toolchain("leanprover/lean4:v4.35.0-rc3"), Some(Format::V1_3));
    /// assert_eq!(Format::of_toolchain("leanprover/lean4:nightly-2024-06-30"), Some(Format::V1_1));
    /// assert_eq!(Format::of_toolchain("leanprover/lean4:v4.2.0"), None);
    /// ```
    pub fn of_toolchain(toolchain: &str) -> Option<Format> {
        let text = toolchain.trim();
        let name = text.rsplit_once(':').map_or(text, |(_, name)| name);
        if let Some(date) = name.strip_prefix("nightly-") {
            return of_nightly(date);
        }
        let name = name.strip_prefix('v').unwrap_or(name);
        let (core, rc) = match name.split_once("-rc") {
            Some((core, rc)) => (core, Some(rc.parse::<u64>().ok()?)),
            None => (name, None),
        };
        let mut parts = core.split('.').map(|part| {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            part.parse::<u64>().ok()
        });
        let (Some(Some(4)), Some(Some(minor)), Some(Some(_)), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return None;
        };
        // A release is after all of its release candidates.
        let rc = rc.unwrap_or(u64::MAX);
        match minor {
            0..=2 => None,
            3 if rc < 2 => None,
            3..=8 => Some(Format::V7),
            9 => Some(Format::V1_0),
            10..=29 => Some(Format::V1_1),
            35 if rc >= 3 => Some(Format::V1_3),
            30..=35 => Some(Format::V1_2),
            36..=LAST_MINOR => Some(Format::V1_3),
            _ => None,
        }
    }

    /// The schema version that the format writes.
    pub fn version(self) -> Version {
        match self {
            Format::V7 => Version::new(0, 7, 0),
            Format::V1_0 => Version::new(1, 0, 0),
            Format::V1_1 => Version::new(1, 1, 0),
            Format::V1_2 => Version::new(1, 2, 0),
            Format::V1_3 => Version::new(1, 3, 0),
        }
    }

    /// The `version` value: a number before `1.0.0`, then a string.
    fn version_json(self) -> Value {
        match self {
            Format::V7 => Value::Number(Number::from(7)),
            _ => Value::String(self.version().to_string()),
        }
    }
}

/// The format of a nightly, from a date such as `2024-06-30`.
fn of_nightly(date: &str) -> Option<Format> {
    let well_formed = date.len() == 10
        && date.bytes().enumerate().all(|(i, b)| match i {
            4 | 7 => b == b'-',
            _ => b.is_ascii_digit(),
        });
    if !well_formed || date > LAST_NIGHTLY {
        return None;
    }
    // ISO dates in the same form compare as text.
    let mut format = None;
    for (change, next) in NIGHTLY_CHANGES {
        if date == change {
            return None;
        }
        if date > change {
            format = next;
        }
    }
    format
}

impl Manifest {
    /// The JSON value that Lake writes for this manifest in a format.
    ///
    /// The value of `version` comes from the format, not from
    /// [`Manifest::version`], as Lake writes its own version. Fields that
    /// the format does not have are left out, so a `1.1.0` manifest has no
    /// `fixedToolchain`.
    pub fn to_json(&self, format: Format) -> Value {
        let mut obj = BTreeMap::new();
        obj.insert("version".to_owned(), format.version_json());
        if format >= Format::V1_2 {
            obj.insert(
                "fixedToolchain".to_owned(),
                Value::Bool(self.fixed_toolchain),
            );
        }
        obj.insert("name".to_owned(), name(&self.name));
        obj.insert("lakeDir".to_owned(), string(&self.lake_dir));
        obj.insert(
            "packagesDir".to_owned(),
            optional(self.packages_dir.as_deref()),
        );
        obj.insert(
            "packages".to_owned(),
            Value::Array(
                self.packages
                    .iter()
                    .map(|entry| entry.to_json(format))
                    .collect(),
            ),
        );
        Value::Object(obj)
    }

    /// The text of `lake-manifest.json` that Lake writes for this manifest
    /// in a format: `Json.pretty` with a width of 80, then a line feed.
    ///
    /// ```
    /// use zan_manifest::Format;
    ///
    /// let manifest = zan_manifest::parse(br#"{"version": "1.3.0", "name": "demo",
    ///     "packagesDir": ".lake/packages", "packages": []}"#).unwrap();
    /// assert_eq!(
    ///     manifest.to_text(Format::V1_1),
    ///     "{\"version\": \"1.1.0\",\n \"packagesDir\": \".lake/packages\",\n \
    ///      \"packages\": [],\n \"name\": \"demo\",\n \"lakeDir\": \".lake\"}\n"
    /// );
    /// ```
    pub fn to_text(&self, format: Format) -> String {
        let mut text = self.to_json(format).pretty(WIDTH);
        text.push('\n');
        text
    }
}

impl PackageEntry {
    /// The JSON value that Lake writes for this entry in a format.
    pub fn to_json(&self, format: Format) -> Value {
        let mut obj = BTreeMap::new();
        let mut insert = |key: &str, value| {
            obj.insert(key.to_owned(), value);
        };
        insert("name", name(&self.name));
        if format >= Format::V1_1 {
            insert("scope", string(&self.scope));
        }
        insert("configFile", string(&self.config_file));
        insert("manifestFile", optional(self.manifest_file.as_deref()));
        insert("inherited", Value::Bool(self.inherited));
        match &self.source {
            Source::Path { dir, copy } => {
                insert("type", string("path"));
                insert("dir", string(dir));
                if format >= Format::V1_3 {
                    insert("copy", Value::Bool(*copy));
                }
            }
            Source::Git {
                url,
                rev,
                input_rev,
                sub_dir,
            } => {
                insert("type", string("git"));
                insert("url", string(url));
                insert("rev", string(rev));
                insert("inputRev", optional(input_rev.as_deref()));
                insert("subDir", optional(sub_dir.as_deref()));
            }
        }
        Value::Object(obj)
    }
}

/// `toJson` of a `Name`: `toString` with escapes, such as `«doc-gen4»`.
fn name(name: &Name) -> Value {
    Value::String(name.to_string())
}

fn string(text: &str) -> Value {
    Value::String(text.to_owned())
}

fn optional(text: Option<&str>) -> Value {
    text.map_or(Value::Null, string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toolchains() {
        let of = Format::of_toolchain;
        assert_eq!(of("leanprover/lean4:v4.0.0"), None);
        assert_eq!(of("leanprover/lean4:v4.3.0-rc1"), None);
        assert_eq!(of("leanprover/lean4:v4.3.0-rc2"), Some(Format::V7));
        assert_eq!(of("leanprover/lean4:v4.8.0\n"), Some(Format::V7));
        assert_eq!(of("v4.9.1"), Some(Format::V1_0));
        assert_eq!(of("leanprover/lean4:v4.10.0-rc1"), Some(Format::V1_1));
        assert_eq!(of("leanprover/lean4:v4.29.1"), Some(Format::V1_1));
        assert_eq!(of("leanprover/lean4:v4.30.0-rc1"), Some(Format::V1_2));
        assert_eq!(of("leanprover/lean4:v4.35.0"), Some(Format::V1_3));
        assert_eq!(of("leanprover/lean4:v4.38.0-rc2"), Some(Format::V1_3));
        assert_eq!(of("leanprover/lean4:v4.39.0"), None);
        assert_eq!(of("leanprover/lean4:v5.0.0"), None);
        assert_eq!(of("leanprover/lean4:v4.9"), None);
        assert_eq!(of("leanprover/lean4:v4.9.0.1"), None);
        assert_eq!(of("leanprover/lean4:v4.9.x"), None);
        assert_eq!(of("leanprover/lean4:v4.9.0-rcx"), None);
        assert_eq!(of("leanprover/lean4-pr-releases:pr-release-101"), None);
        assert_eq!(of("stable"), None);
    }

    #[test]
    fn nightlies() {
        let of = |date: &str| Format::of_toolchain(&format!("leanprover/lean4:nightly-{date}"));
        assert_eq!(of("2023-11-14"), None);
        assert_eq!(of("2023-11-15"), None);
        assert_eq!(of("2023-11-16"), Some(Format::V7));
        assert_eq!(of("2024-05-24"), None);
        assert_eq!(of("2024-05-25"), Some(Format::V1_0));
        assert_eq!(of("2025-01-01"), Some(Format::V1_1));
        assert_eq!(of("2026-03-18"), Some(Format::V1_2));
        assert_eq!(of("2026-09-18"), Some(Format::V1_3));
        assert_eq!(of(LAST_NIGHTLY), Some(Format::V1_3));
        assert_eq!(of("2026-12-23"), None);
        assert_eq!(of("2025-1-01"), None);
        assert_eq!(of("2025-01-01x"), None);
    }

    #[test]
    fn versions() {
        for format in [
            Format::V7,
            Format::V1_0,
            Format::V1_1,
            Format::V1_2,
            Format::V1_3,
        ] {
            assert_eq!(Format::of(&format.version()), Some(format));
        }
        assert_eq!(Format::LATEST.version(), Version::LAKE);
        let mut suffixed = Version::new(1, 1, 0);
        suffixed.suffix = "rc1".to_owned();
        assert_eq!(Format::of(&suffixed), Some(Format::V1_1));
        assert_eq!(Format::of(&Version::new(0, 5, 0)), None);
    }
}
