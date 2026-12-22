//! The fields of a manifest that Lake does not read.
//!
//! Lake reads the fields that it knows and ignores the others, so it drops
//! them the next time that it writes the manifest. zan does the same. This
//! list lets zan tell the user which fields go.

use crate::json::Value;
use crate::model::{self, Object};

/// The fields of the manifest object that Lake reads.
const MANIFEST: [&str; 7] = [
    "version",
    "schemaVersion",
    "fixedToolchain",
    "name",
    "lakeDir",
    "packagesDir",
    "packages",
];

/// The fields of each entry from version `7` on, other than the fields of
/// the source.
const ENTRY: [&str; 6] = [
    "name",
    "scope",
    "type",
    "inherited",
    "configFile",
    "manifestFile",
];
const PATH: [&str; 2] = ["dir", "copy"];
const GIT: [&str; 4] = ["url", "rev", "inputRev", "subDir"];

/// The fields of the entries of versions `5` and `6`, under the key `path`
/// or `git`.
const PATH_V6: [&str; 4] = ["name", "opts", "inherited", "dir"];
const GIT_V6: [&str; 7] = [
    "name",
    "opts",
    "inherited",
    "url",
    "rev",
    "inputRev?",
    "subDir?",
];

/// The fields of a manifest that Lake of Lean v4.36 does not read, such as
/// `packages[2].note`. Lake drops them when it writes the manifest.
///
/// A `schemaVersion` next to a `version` is in the list, because Lake reads
/// only `version` then. The result is empty for a value that is not an
/// object.
///
/// ```
/// let value = zan_manifest::json::parse(r#"{"version": "1.1.0", "packagesDir": ".lake/packages",
///   "comment": "pinned", "packages": [{"type": "path", "name": "a", "dir": "a",
///   "inherited": false, "note": 1}]}"#).unwrap();
/// assert_eq!(zan_manifest::unknown_fields(&value), ["comment", "packages[0].note"]);
/// ```
pub fn unknown_fields(value: &Value) -> Vec<String> {
    let Value::Object(obj) = value else {
        return Vec::new();
    };
    let mut fields: Vec<String> = obj
        .keys()
        .filter(|key| {
            !MANIFEST.contains(&key.as_str())
                || (*key == "schemaVersion" && obj.contains_key("version"))
        })
        .cloned()
        .collect();
    let v6 = model::version(obj).is_ok_and(|version| version.core() < (0, 7, 0));
    if let Some(Value::Array(entries)) = obj.get("packages") {
        for (index, entry) in entries.iter().enumerate() {
            let Value::Object(entry) = entry else {
                continue;
            };
            let prefix = format!("packages[{index}]");
            if v6 {
                entry_v6(entry, &prefix, &mut fields);
            } else {
                entry_v7(entry, &prefix, &mut fields);
            }
        }
    }
    fields
}

fn entry_v7(entry: &Object, prefix: &str, fields: &mut Vec<String>) {
    let source: &[&str] = match entry.get("type") {
        Some(Value::String(kind)) if kind == "path" => &PATH,
        Some(Value::String(kind)) if kind == "git" => &GIT,
        _ => &[],
    };
    for key in entry.keys() {
        if !ENTRY.contains(&key.as_str()) && !source.contains(&key.as_str()) {
            fields.push(format!("{prefix}.{key}"));
        }
    }
}

fn entry_v6(entry: &Object, prefix: &str, fields: &mut Vec<String>) {
    for (tag, known) in [("path", &PATH_V6[..]), ("git", &GIT_V6[..])] {
        if let Some(Value::Object(payload)) = entry.get(tag) {
            for key in payload.keys() {
                if !known.contains(&key.as_str()) {
                    fields.push(format!("{prefix}.{tag}.{key}"));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::parse;

    fn unknown(text: &str) -> Vec<String> {
        unknown_fields(&parse(text).unwrap())
    }

    #[test]
    fn manifest_fields() {
        assert_eq!(
            unknown(r#"{"version": 7, "schemaVersion": 7, "x": 1, "packages": null}"#),
            ["schemaVersion", "x"]
        );
        assert_eq!(unknown(r#"{"schemaVersion": 7}"#), Vec::<String>::new());
        assert_eq!(unknown("[]"), Vec::<String>::new());
    }

    #[test]
    fn entry_fields() {
        let text = r#"{"version": "1.3.0", "packages": [
            {"type": "git", "name": "a", "url": "u", "rev": "r", "inputRev": null,
             "subDir": null, "dir": "d", "scope": "", "inherited": false},
            {"type": "path", "name": "b", "dir": "b", "copy": true, "url": "u"},
            {"type": "svn", "name": "c", "dir": "c"},
            3]}"#;
        assert_eq!(
            unknown(text),
            ["packages[0].dir", "packages[1].url", "packages[2].dir"]
        );
    }

    #[test]
    fn v6_fields() {
        let text = r#"{"version": 6, "packages": [
            {"git": {"name": "a", "opts": {}, "inherited": false, "url": "u",
                     "rev": "r", "inputRev?": null, "subDir?": null, "scope": ""}},
            {"path": {"name": "b", "opts": {}, "inherited": false, "dir": "b"}}]}"#;
        assert_eq!(unknown(text), ["packages[0].git.scope"]);
    }
}
