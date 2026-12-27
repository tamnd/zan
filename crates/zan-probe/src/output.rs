//! The `zan-probe/1` output.
//!
//! The probe prints one JSON object. The fields of `package`, `lean_libs`,
//! `lean_exes`, `input_files` and `input_dirs` have Lake's own TOML names,
//! because the probe takes them from Lake's TOML encoder. Like Lake's
//! `translate-config`, the encoder leaves out a field that has its default
//! value.
//!
//! Each name of a package, a `require`, a target, a script or a module is
//! `Name.toString` of Lean, as Lake writes it in TOML and in
//! `lake-manifest.json`. A part that is not an identifier has `«` and `»`:
//! `«Http.lean»` is one part, `Http.lean` is two, and `«doc-gen4»` has a
//! dash. TOML keys and option names, such as `pp.unicode.fun`, have no
//! escapes.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde_json::{Map, Value};

use crate::error::Error;

/// The parts of the output that decide the package graph and the build.
const CONFIG_FIELDS: [&str; 5] = [
    "package",
    "lean_libs",
    "lean_exes",
    "input_files",
    "input_dirs",
];

/// The checked output of one probe run.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeOutput {
    json: Map<String, Value>,
}

/// The version part of a `require`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Version {
    /// `@ git "rev"`.
    Git(String),
    /// `@ "range"`, a version range for Reservoir.
    Range(String),
}

/// The source part of a `require`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// `from "dir"`, a directory relative to the package.
    Path {
        /// The directory.
        dir: String,
        /// `true` if Lake copies the directory.
        copy: bool,
    },
    /// `from git "url" @ "rev" / "subdir"`.
    Git {
        /// The repository URL.
        url: String,
        /// The revision, if the `require` gives one.
        rev: Option<String>,
        /// The package directory in the repository.
        sub_dir: Option<String>,
    },
}

/// One `require` of the package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Require {
    /// The package name, with escapes, for example `«doc-gen4»`.
    pub name: String,
    /// The Reservoir scope, or an empty string.
    pub scope: String,
    /// The version, if the `require` gives one.
    pub version: Option<Version>,
    /// The source. A `require` without one comes from Reservoir.
    pub source: Option<Source>,
    /// The `with` options.
    pub options: BTreeMap<String, String>,
    /// `true` if the `require` is made of literals and `get_config?` only.
    /// zan can then edit it in place (spec 8.6.4). Each `require` of a
    /// `lakefile.toml` is static.
    pub is_static: bool,
    /// The line and column of the `require` in a `lakefile.lean`.
    pub position: Option<(u64, u64)>,
}

impl ProbeOutput {
    /// Parse and check the output of the probe.
    ///
    /// The schema must be `zan-probe/1`, and the epoch and the Lean commit
    /// must be those of the probe that zan ran. Output of an older probe
    /// in the cache is then an error, not a wrong answer.
    pub fn parse(bytes: &[u8], epoch: u8, githash: &str) -> Result<Self, Error> {
        let bad = |message: String| Error::Output { message };
        let value: Value =
            serde_json::from_slice(bytes).map_err(|e| bad(format!("it is not JSON: {e}")))?;
        let Value::Object(json) = value else {
            return Err(bad("it is not a JSON object".to_owned()));
        };
        let schema = json.get("schema").and_then(Value::as_str);
        if schema != Some(crate::SCHEMA) {
            return Err(bad(format!(
                "the schema is {}, not {}",
                schema.unwrap_or("missing"),
                crate::SCHEMA
            )));
        }
        let probe = json.get("probe");
        let got_epoch = probe.and_then(|p| p.get("epoch")).and_then(Value::as_u64);
        if got_epoch != Some(u64::from(epoch)) {
            let got = got_epoch.map_or("missing".to_owned(), |e| e.to_string());
            return Err(bad(format!("the probe epoch is {got}, not {epoch}")));
        }
        let got_hash = probe
            .and_then(|p| p.get("lean_githash"))
            .and_then(Value::as_str);
        if got_hash != Some(githash) {
            let got = got_hash.unwrap_or("missing");
            return Err(bad(format!("the Lean commit is {got}, not {githash}")));
        }
        for field in CONFIG_FIELDS.iter().skip(1).chain(&["requires"]) {
            if !json.get(*field).is_some_and(Value::is_array) {
                return Err(bad(format!("`{field}` is not an array")));
            }
        }
        if !json.get("package").is_some_and(Value::is_object) {
            return Err(bad("`package` is not an object".to_owned()));
        }
        let out = Self { json };
        for r in out.array("requires") {
            Require::from_json(r).ok_or_else(|| bad(format!("bad `require`: {r}")))?;
        }
        Ok(out)
    }

    /// The whole output as JSON.
    pub fn json(&self) -> &Map<String, Value> {
        &self.json
    }

    /// The probe epoch that made the output. It is 0 if Lake's
    /// `translate-config` made it (spec 8.6.6).
    pub fn epoch(&self) -> u8 {
        self.json
            .get("probe")
            .and_then(|p| p.get("epoch"))
            .and_then(Value::as_u64)
            .and_then(|e| u8::try_from(e).ok())
            .unwrap_or_default()
    }

    /// `true` if Lake's `translate-config` made the output in place of the
    /// probe. The output then has no custom targets, facets, scripts or
    /// hooks, and no `require` positions.
    pub fn is_partial(&self) -> bool {
        self.json.get("partial") == Some(&Value::Bool(true))
    }

    /// The package fields, with Lake's TOML names, for example
    /// `{"name": "mathlib", "testDriver": "MathlibTest"}`.
    pub fn package(&self) -> &Map<String, Value> {
        static EMPTY: LazyLock<Map<String, Value>> = LazyLock::new(Map::new);
        // `parse` checked that `package` is an object.
        self.json
            .get("package")
            .and_then(Value::as_object)
            .unwrap_or(&EMPTY)
    }

    /// The package name, with escapes, for example `«doc-gen4»`.
    pub fn name(&self) -> Option<&str> {
        self.package().get("name").and_then(Value::as_str)
    }

    /// The dependencies, in the order of the lakefile.
    pub fn requires(&self) -> Vec<Require> {
        // `parse` checked each one.
        self.array("requires")
            .iter()
            .filter_map(Require::from_json)
            .collect()
    }

    /// The `lean_lib` targets, with Lake's TOML names.
    pub fn lean_libs(&self) -> &[Value] {
        self.array("lean_libs")
    }

    /// The `lean_exe` targets, with Lake's TOML names.
    pub fn lean_exes(&self) -> &[Value] {
        self.array("lean_exes")
    }

    /// The scripts, each with a `name` with escapes and a `doc`. A
    /// [partial](Self::is_partial) output has none, also if the package
    /// has scripts.
    pub fn scripts(&self) -> &[Value] {
        self.array("scripts")
    }

    /// The default targets, with escapes.
    pub fn default_targets(&self) -> Vec<&str> {
        self.array("default_targets")
            .iter()
            .filter_map(Value::as_str)
            .collect()
    }

    /// The `.olean` files of the lakefile's imports that are not part of
    /// the toolchain. Their bytes are part of the cache key.
    pub fn imports(&self) -> Vec<String> {
        self.json
            .get("inputs")
            .and_then(|i| i.get("imports"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|i| i.get("olean").and_then(Value::as_str))
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect()
    }

    /// A BLAKE3 hash of the package and target configuration.
    ///
    /// It covers `package`, `lean_libs`, `lean_exes`, `input_files` and
    /// `input_dirs`, as JSON with sorted keys. A lakefile edit that changes
    /// a comment or a `require` only does not change it, so zan does not
    /// rebuild for it.
    pub fn config_digest(&self) -> blake3::Hash {
        let mut h = blake3::Hasher::new();
        for field in CONFIG_FIELDS {
            let mut text = String::new();
            canonical(self.json.get(field).unwrap_or(&Value::Null), &mut text);
            h.update(field.as_bytes());
            h.update(&[0]);
            h.update(&(text.len() as u64).to_le_bytes());
            h.update(text.as_bytes());
        }
        h.finalize()
    }

    fn array(&self, field: &str) -> &[Value] {
        self.json
            .get(field)
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice)
    }
}

impl Require {
    fn from_json(v: &Value) -> Option<Self> {
        let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
        let opt_s = |v: &Value, k: &str| match v.get(k) {
            None | Some(Value::Null) => Some(None),
            Some(Value::String(s)) => Some(Some(s.clone())),
            Some(_) => None,
        };
        let version = match v.get("version")? {
            Value::Null => None,
            ver => match ver.get("kind")?.as_str()? {
                "git" => Some(Version::Git(s(ver, "rev")?)),
                "ver" => Some(Version::Range(s(ver, "range")?)),
                _ => return None,
            },
        };
        let source = match v.get("src")? {
            Value::Null => None,
            src => match src.get("type")?.as_str()? {
                "path" => Some(Source::Path {
                    dir: portable(s(src, "dir")?),
                    copy: src.get("copy")?.as_bool()?,
                }),
                "git" => Some(Source::Git {
                    url: s(src, "url")?,
                    rev: opt_s(src, "rev")?,
                    sub_dir: opt_s(src, "subDir")?.map(portable),
                }),
                _ => return None,
            },
        };
        let options = v
            .get("options")?
            .as_object()?
            .iter()
            .map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
            .collect::<Option<_>>()?;
        let position = match v.get("pos")? {
            Value::Null => None,
            p => Some((p.get("line")?.as_u64()?, p.get("col")?.as_u64()?)),
        };
        Some(Self {
            name: s(v, "name")?,
            scope: s(v, "scope")?,
            version,
            source,
            options,
            is_static: v.get("static")?.as_bool()?,
            position,
        })
    }
}

/// Write JSON with the keys of each object in sorted order and no spaces.
fn canonical(v: &Value, out: &mut String) {
    match v {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::from(k.as_str()).to_string());
                out.push(':');
                canonical(&map[k], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical(item, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// The text that Lake writes for a path in `lake-manifest.json` and in its
/// TOML: with `/` on Windows too, where a path that a lakefile joins has `\`.
fn portable(path: String) -> String {
    if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "f0762daa887268d43a6198ba4c4eed7f8e3ad59b";

    fn sample() -> String {
        format!(
            r#"{{"schema":"zan-probe/1","probe":{{"epoch":1,"lean_githash":"{HASH}","platform":"x86_64-unknown-linux-gnu"}},
            "package":{{"name":"t1","testDriver":"T"}},
            "requires":[
              {{"name":"batteries","scope":"leanprover-community","version":{{"kind":"git","rev":"main"}},"src":null,"options":{{}},"static":true,"pos":{{"line":4,"col":0}}}},
              {{"name":"foo","scope":"","version":null,"src":{{"type":"git","url":"https://example.com/foo","rev":"v1","subDir":"sub"}},"options":{{}},"static":true,"pos":null}},
              {{"name":"bar","scope":"","version":null,"src":{{"type":"path","dir":"../bar","copy":false}},"options":{{"x":"1"}},"static":false,"pos":{{"line":9,"col":0}}}}
            ],
            "lean_libs":[{{"name":"Foo"}}],"lean_exes":[],"input_files":[],"input_dirs":[],
            "custom_targets":[],"facets":[],"scripts":[],"cache_services":[],"post_update_hooks":0,
            "default_targets":["Foo"],
            "inputs":{{"lakefile":"lakefile.lean","imports":[{{"module":"Local","olean":"/w/.lake/build/lib/lean/Local.olean"}}],"options":{{}}}},
            "lake_constants":{{}}}}"#
        )
    }

    #[test]
    fn parses_the_requires() {
        let out = ProbeOutput::parse(sample().as_bytes(), 1, HASH).unwrap();
        assert_eq!(out.name(), Some("t1"));
        let r = out.requires();
        assert_eq!(r.len(), 3);
        assert_eq!(r[0].scope, "leanprover-community");
        assert_eq!(r[0].version, Some(Version::Git("main".to_owned())));
        assert_eq!(r[0].position, Some((4, 0)));
        assert_eq!(
            r[1].source,
            Some(Source::Git {
                url: "https://example.com/foo".to_owned(),
                rev: Some("v1".to_owned()),
                sub_dir: Some("sub".to_owned()),
            })
        );
        assert!(!r[2].is_static);
        assert_eq!(r[2].options["x"], "1");
        assert_eq!(out.default_targets(), ["Foo"]);
        assert_eq!(out.imports(), ["/w/.lake/build/lib/lean/Local.olean"]);
    }

    #[test]
    fn names_keep_their_escapes() {
        // `«Http.lean»` has one part and `Http.lean` has two.
        let names = ["«Http.lean»", "Http.lean", "«doc-gen4»", "«monoid.space»"];
        for name in names {
            let s = sample()
                .replace(r#""name":"t1""#, &format!(r#""name":"{name}""#))
                .replace(r#""name":"foo""#, &format!(r#""name":"{name}""#))
                .replace(r#"["Foo"]"#, &format!(r#"["{name}"]"#));
            let out = ProbeOutput::parse(s.as_bytes(), 1, HASH).unwrap();
            assert_eq!(out.name(), Some(name));
            assert_eq!(out.requires()[1].name, name);
            assert_eq!(out.default_targets(), [name]);
            assert_eq!(zan_lakefile::LeanName::parse(name).to_string(), name);
        }
        let parts = |s: &str| zan_lakefile::LeanName::parse(s).parts().len();
        assert_eq!(parts(names[0]), 1);
        assert_eq!(parts(names[1]), 2);
    }

    #[test]
    fn rejects_output_of_another_probe() {
        let s = sample();
        assert!(ProbeOutput::parse(s.as_bytes(), 2, HASH).is_err());
        assert!(ProbeOutput::parse(s.as_bytes(), 1, "0").is_err());
        let other = s.replace("zan-probe/1", "zan-probe/2");
        assert!(ProbeOutput::parse(other.as_bytes(), 1, HASH).is_err());
        assert!(ProbeOutput::parse(b"Lean (version 4)", 1, HASH).is_err());
        let bad = s.replace(
            r#""static":true,"pos":null"#,
            r#""static":"yes","pos":null"#,
        );
        assert!(ProbeOutput::parse(bad.as_bytes(), 1, HASH).is_err());
    }

    #[test]
    fn the_config_digest_ignores_key_order_and_requires() {
        let a = ProbeOutput::parse(sample().as_bytes(), 1, HASH).unwrap();
        let reordered = sample().replace(
            r#"{"name":"t1","testDriver":"T"}"#,
            r#"{"testDriver":"T","name":"t1"}"#,
        );
        let b = ProbeOutput::parse(reordered.as_bytes(), 1, HASH).unwrap();
        assert_eq!(a.config_digest(), b.config_digest());
        let fewer = sample().replace(r#""options":{"x":"1"}"#, r#""options":{}"#);
        let c = ProbeOutput::parse(fewer.as_bytes(), 1, HASH).unwrap();
        assert_eq!(a.config_digest(), c.config_digest());
        let changed = sample().replace(r#"[{"name":"Foo"}]"#, r#"[{"name":"Bar"}]"#);
        let d = ProbeOutput::parse(changed.as_bytes(), 1, HASH).unwrap();
        assert_ne!(a.config_digest(), d.config_digest());
    }
}
