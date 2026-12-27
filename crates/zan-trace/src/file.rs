//! `.trace` files: Lake's `BuildMetadata`.
//!
//! The source is `src/lake/Lake/Build/Common.lean`. Every toolchain from
//! v4.32.0 to v4.38.0-rc2 writes schema `2025-09-10`:
//!
//! ```text
//! {schemaVersion, depHash, inputs, outputs, log, synthetic}
//! ```
//!
//! Lake writes the object with `Json.pretty`, so the keys come out in
//! descending order, and the file has no newline at the end. A trace that
//! comes from a cache (`synthetic: true`, or the compact traces of leantar)
//! has no `inputs`. Lake also reads two older forms: an object with no
//! `schemaVersion` and a decimal `depHash`, and a bare number.

use serde_json::{Map, Value};
use zan_hash::Hash;

use crate::error::Error;
use crate::json;

/// The `schemaVersion` that Lake writes, in every supported toolchain.
pub const SCHEMA_VERSION: &str = "2025-09-10";

/// The contents of a `.trace` file.
#[derive(Debug, Clone, PartialEq)]
pub struct TraceFile {
    /// The form of the file that zan read.
    pub form: Form,
    /// `depHash`: the hash of the inputs of the build.
    pub dep_hash: Hash,
    /// `inputs`: the input tree of the build, without its root.
    ///
    /// It is empty in a trace from a cache.
    pub inputs: Vec<Input>,
    /// `outputs`: the artifacts of the build, such as
    /// `{"o": ["47b9a79f0c14f079.olean"], ...}`. `None` is JSON `null`.
    pub outputs: Option<Value>,
    /// `log`: the messages of the build, as Lake wrote them.
    pub log: Value,
    /// `synthetic`: `true` if Lake made the trace from a cache.
    pub synthetic: bool,
}

/// The form of a `.trace` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Form {
    /// An object with `schemaVersion`, which holds this value.
    Schema(String),
    /// An object with no `schemaVersion` and a decimal `depHash`.
    Decimal,
    /// A bare number: the oldest form.
    Stub,
}

/// One node of the input tree of a trace: `[caption, value]`.
#[derive(Debug, Clone, PartialEq)]
pub struct Input {
    /// The caption, such as `"deps"` or `"isModule: false"`.
    ///
    /// Lake does not hash captions. Some hold absolute paths.
    pub caption: String,
    /// The hash or the inputs of the node.
    pub value: InputValue,
}

/// The value of an [`Input`].
#[derive(Debug, Clone, PartialEq)]
pub enum InputValue {
    /// The hash of a node with no inputs.
    Hash(Hash),
    /// The inputs of a node. Lake does not write the hash of such a node.
    Inputs(Vec<Input>),
    /// Any other JSON. Lake reads it, but it does not write it.
    Other(Value),
}

impl Input {
    /// A node with no inputs.
    pub fn leaf(caption: impl Into<String>, hash: Hash) -> Input {
        Input {
            caption: caption.into(),
            value: InputValue::Hash(hash),
        }
    }

    /// A node with inputs.
    pub fn node(caption: impl Into<String>, inputs: Vec<Input>) -> Input {
        Input {
            caption: caption.into(),
            value: InputValue::Inputs(inputs),
        }
    }

    fn to_json(&self) -> Value {
        let value = match &self.value {
            InputValue::Hash(hash) => Value::String(hash.to_string()),
            InputValue::Inputs(inputs) => inputs_to_json(inputs),
            InputValue::Other(value) => value.clone(),
        };
        Value::Array(vec![Value::String(self.caption.clone()), value])
    }

    fn from_json(value: &Value) -> Result<Input, String> {
        let Some([caption, value]) = value.as_array().map(Vec::as_slice) else {
            return Err("an input is not a pair of a caption and a value".to_owned());
        };
        let Some(caption) = caption.as_str() else {
            return Err("the caption of an input is not a string".to_owned());
        };
        let value = match value {
            Value::String(s) => match parse_hash(s) {
                Some(hash) => InputValue::Hash(hash),
                None => InputValue::Other(Value::String(s.clone())),
            },
            Value::Array(items) => match items.iter().map(Input::from_json).collect() {
                Ok(inputs) => InputValue::Inputs(inputs),
                Err(_) => InputValue::Other(Value::Array(items.clone())),
            },
            other => InputValue::Other(other.clone()),
        };
        Ok(Input {
            caption: caption.to_owned(),
            value,
        })
    }
}

fn inputs_to_json(inputs: &[Input]) -> Value {
    Value::Array(inputs.iter().map(Input::to_json).collect())
}

impl TraceFile {
    /// Whether `lake build` shows messages of the saved log when the
    /// target is up to date.
    pub fn shows_log(&self) -> bool {
        is_shown(&self.log)
    }

    /// The messages of the saved log that `lake build` shows when the
    /// target is up to date, each one once, if all of them are warnings
    /// about the module system. `None` if there is another message.
    ///
    /// Lake v4.37 saves the warnings about the indirect imports of a module
    /// in the trace of the module. One warning can be there many times.
    pub(crate) fn module_warnings(&self) -> Option<Vec<String>> {
        let mut out: Vec<String> = Vec::new();
        for entry in self.log.as_array().into_iter().flatten() {
            if is_hidden(entry) {
                continue;
            }
            let text = entry.get("message").and_then(Value::as_str)?;
            let level = entry.get("level").and_then(Value::as_str);
            if level != Some("warning") || !is_module_warning(text) {
                return None;
            }
            if !out.iter().any(|w| w == text) {
                out.push(text.to_owned());
            }
        }
        Some(out)
    }

    /// The trace that Lake writes after a build.
    pub fn new(dep_hash: Hash, inputs: Vec<Input>, outputs: Option<Value>, log: Value) -> Self {
        TraceFile {
            form: Form::Schema(SCHEMA_VERSION.to_owned()),
            dep_hash,
            inputs,
            outputs,
            log,
            synthetic: false,
        }
    }

    /// Read a `.trace` file as Lake's `BuildMetadata.parse` does.
    ///
    /// A field that is not there gets Lake's default. A field with a value
    /// that Lake cannot read is an error, and Lake then builds again.
    pub fn parse(bytes: &[u8]) -> Result<TraceFile, Error> {
        let value: Value =
            serde_json::from_slice(bytes).map_err(|e| Error::Format(format!("not JSON: {e}")))?;
        match value {
            Value::Number(n) => {
                let dep_hash = n
                    .as_u64()
                    .map(Hash)
                    .ok_or_else(|| Error::Format("invalid trace stub".to_owned()))?;
                Ok(TraceFile {
                    form: Form::Stub,
                    dep_hash,
                    inputs: Vec::new(),
                    outputs: None,
                    log: Value::Array(Vec::new()),
                    synthetic: false,
                })
            }
            Value::Object(obj) => from_object(&obj).map_err(Error::Format),
            _ => Err(Error::Format(
                "unknown trace format: expected JSON number or object".to_owned(),
            )),
        }
    }

    /// The JSON object that Lake writes. It always has the current schema.
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("schemaVersion".into(), SCHEMA_VERSION.into());
        obj.insert("depHash".into(), self.dep_hash.to_string().into());
        obj.insert("inputs".into(), inputs_to_json(&self.inputs));
        obj.insert(
            "outputs".into(),
            self.outputs.clone().unwrap_or(Value::Null),
        );
        obj.insert("log".into(), self.log.clone());
        obj.insert("synthetic".into(), self.synthetic.into());
        Value::Object(obj)
    }

    /// The bytes that Lake writes for this trace: `Json.pretty`, with no
    /// newline at the end.
    pub fn write(&self) -> String {
        json::pretty(&self.to_json())
    }

    /// The artifacts that `outputs` names, or `None` if it names none. See
    /// [`output_artifacts`].
    pub fn artifacts(&self) -> Result<Option<Vec<(String, Artifact)>>, String> {
        match &self.outputs {
            Some(outputs) => output_artifacts(outputs),
            None => Ok(None),
        }
    }
}

fn from_object(obj: &Map<String, Value>) -> Result<TraceFile, String> {
    let schema = obj.get("schemaVersion");
    let fields = || -> Result<TraceFile, String> {
        let (form, dep_hash) = match schema {
            None => {
                let text = obj
                    .get("depHash")
                    .and_then(Value::as_str)
                    .ok_or("expected string 'depHash' of decimal digits")?;
                let hash =
                    parse_decimal(text).ok_or("expected string 'depHash' of decimal digits")?;
                (Form::Decimal, hash)
            }
            Some(version) => {
                let hash = obj.get("depHash").ok_or("property not found: depHash")?;
                let version = version.as_str().unwrap_or_default().to_owned();
                (Form::Schema(version), hash_from_json(hash)?)
            }
        };
        let inputs = match obj.get("inputs") {
            None => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .map(Input::from_json)
                .collect::<Result<_, _>>()?,
            Some(_) => return Err("'inputs' is not an array".to_owned()),
        };
        let outputs = match obj.get("outputs") {
            None | Some(Value::Null) => None,
            Some(value) => Some(value.clone()),
        };
        let log = match obj.get("log") {
            None => Value::Array(Vec::new()),
            Some(log) => check_log(log).map(|()| log.clone())?,
        };
        let synthetic = match obj.get("synthetic") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err("'synthetic' is not a Boolean".to_owned()),
        };
        Ok(TraceFile {
            form,
            dep_hash,
            inputs,
            outputs,
            log,
            synthetic,
        })
    };
    fields().map_err(|e| {
        if schema.and_then(Value::as_str) == Some(SCHEMA_VERSION) {
            format!("invalid trace: {e}")
        } else {
            format!("unknown trace format: {e}")
        }
    })
}

/// Whether Lake shows an entry of the log when it replays the build:
/// `lake build` shows the levels from `info` on, and a `trace` entry, such
/// as the command line, only with `--verbose`.
fn is_shown(log: &Value) -> bool {
    log.as_array().is_some_and(|log| !log.iter().all(is_hidden))
}

fn is_hidden(entry: &Value) -> bool {
    entry.get("level").and_then(Value::as_str) == Some("trace")
}

/// Whether a warning can be one of `fetchImportInfo` in
/// `src/lake/Lake/Build/Module.lean`, about a file with no `module` in its
/// header.
fn is_module_warning(text: &str) -> bool {
    text.contains("designed for use with the module system")
        || text.ends_with("required by the `requiresModuleSystem` option")
}

/// Check a log as Lake's `FromJson Log` does: an array of objects, each
/// with a `level` (`trace`, `info`, `warning` or `error`) and a `message`.
/// Lake ignores other fields.
fn check_log(log: &Value) -> Result<(), String> {
    let Some(entries) = log.as_array() else {
        return Err("log: expected an array".to_owned());
    };
    for entry in entries {
        let level = entry.get("level").and_then(Value::as_str);
        if !matches!(level, Some("trace" | "info" | "warning" | "error")) {
            return Err("log: an entry has no valid 'level'".to_owned());
        }
        if !entry.get("message").is_some_and(Value::is_string) {
            return Err("log: an entry has no string 'message'".to_owned());
        }
    }
    Ok(())
}

/// `Hash.fromJson?`: 16 lowercase hex digits, or a natural number.
fn hash_from_json(value: &Value) -> Result<Hash, String> {
    match value {
        Value::String(s) => parse_hash(s)
            .ok_or_else(|| "invalid hash: expected hexadecimal string of length 16".to_owned()),
        Value::Number(n) => n
            .as_u64()
            .map(Hash)
            .ok_or_else(|| "invalid hash: number is not a natural below 2^64".to_owned()),
        _ => Err("invalid hash: expected string or number".to_owned()),
    }
}

/// `Hash.ofDecimal?` for the old form: decimal digits, taken modulo 2^64
/// as Lean's `Nat.toUInt64` does.
fn parse_decimal(s: &str) -> Option<Hash> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(Hash(s.bytes().fold(0u64, |n, b| {
        n.wrapping_mul(10).wrapping_add(u64::from(b - b'0'))
    })))
}

/// The artifacts that the `outputs` value of a trace names, with the key
/// of each, or `None` if it names none.
///
/// `outputs` is an object. Each value is a name such as
/// `"47b9a79f0c14f079.olean"`, a list of names, or a value that is not a
/// file, such as `"m": true`. An `outputs` that is not an object names no
/// file. A string that is not a hash and an extension is an error.
pub fn output_artifacts(outputs: &Value) -> Result<Option<Vec<(String, Artifact)>>, String> {
    let Value::Object(outputs) = outputs else {
        return Ok(None);
    };
    let mut found = Vec::new();
    for (key, value) in outputs {
        let names: Vec<&str> = match value {
            Value::String(name) => vec![name.as_str()],
            Value::Array(names) => names.iter().filter_map(Value::as_str).collect(),
            _ => continue,
        };
        for name in names {
            let artifact = Artifact::parse(name).ok_or_else(|| {
                format!("`outputs.{key}` has `{name}`, which is not a hash and an extension")
            })?;
            found.push((key.clone(), artifact));
        }
    }
    Ok((!found.is_empty()).then_some(found))
}

/// Parse a hash as Lake's `Hash.ofHex?` does: exactly 16 hex digits.
///
/// Lake's `isHex` accepts only `0-9` and `a-f`, in every toolchain from
/// v4.32.0 to v4.38.0-rc2. Its branch for `A-F` comes after the test for
/// `c <= 'f'`, so it never runs. An uppercase digit makes the hash
/// unreadable, and Lake then hashes the file again or builds again.
pub fn parse_hash(s: &str) -> Option<Hash> {
    if s.len() != 16 || !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    u64::from_str_radix(s, 16).ok().map(Hash)
}

/// The hash that Lake reads from a `.hash` file, or `None` if Lake cannot
/// read it.
///
/// Lake's `Hash.load?` reads the file as UTF-8 and applies
/// [`parse_hash`]. Nothing may come before or after the 16 digits, not even
/// a newline. Some `.hash` files in the Mathlib cache have 15 decimal
/// digits, for example `862738888366786` for `0862738888366786`. Lake does
/// not read them, so it hashes the file again.
pub fn read_hash_file(bytes: &[u8]) -> Option<Hash> {
    parse_hash(std::str::from_utf8(bytes).ok()?)
}

/// The `outputs` of the trace of a module build (`ModuleOutputDescrs.toJson`).
///
/// `hashes` are the hashes of the artifacts with their extensions, such as
/// `olean` or `ir.sig`.
pub fn module_outputs(is_module: bool, hashes: &[(Hash, &str)]) -> Value {
    let name = |(hash, ext): &(Hash, &str)| Value::String(format!("{hash}.{ext}"));
    let find = |ext: &str| hashes.iter().find(|(_, e)| *e == ext).map(name);
    let mut obj = Map::new();
    obj.insert("m".into(), is_module.into());
    let olean = ["olean", "olean.server", "olean.private"]
        .iter()
        .filter_map(|ext| find(ext))
        .collect();
    obj.insert("o".into(), Value::Array(olean));
    for (key, ext) in [("i", "ilean"), ("rs", "ir.sig"), ("r", "ir"), ("c", "c")] {
        if let Some(value) = find(ext) {
            obj.insert(key.into(), value);
        }
    }
    Value::Object(obj)
}

/// The contents of the `.hash` file that Lake writes for `hash`.
pub fn write_hash_file(hash: Hash) -> String {
    hash.to_string()
}

/// An artifact in the `outputs` of a trace: `<16 hex digits>.<extension>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artifact {
    /// The `Hash.ofByteArray` of the file.
    pub hash: Hash,
    /// The extension, such as `olean` or `ir.sig`.
    pub ext: String,
}

impl Artifact {
    /// Read `<16 hex digits>.<extension>`, as Lake's
    /// `ArtifactDescr.ofFilePath?` does for a file name with an extension.
    ///
    /// zan wants a file, so a name with no extension or with a path
    /// separator in it gives `None`.
    pub fn parse(name: &str) -> Option<Artifact> {
        let (hash, ext) = name.split_once('.')?;
        if ext.is_empty() || ext.contains(['/', '\\']) {
            return None;
        }
        Some(Artifact {
            hash: parse_hash(hash)?,
            ext: ext.to_owned(),
        })
    }
}

impl std::fmt::Display for Artifact {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.hash, self.ext)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_hash_is_lowercase_only() {
        assert_eq!(parse_hash("00000000000006bb"), Some(Hash::NIL));
        assert_eq!(parse_hash("00000000000006BB"), None);
        assert_eq!(parse_hash("6bb"), None);
        assert_eq!(parse_hash("+000000000006bb0"), None);
        assert_eq!(read_hash_file(b"00000000000006bb"), Some(Hash::NIL));
        assert_eq!(read_hash_file(b"00000000000006bb\n"), None);
        assert_eq!(read_hash_file(b"862738888366786"), None);
        assert_eq!(read_hash_file(b"\xff\xff00000000000006"), None);
        assert_eq!(write_hash_file(Hash::NIL), "00000000000006bb");
    }

    #[test]
    fn a_log_with_only_warnings_about_the_module_system() {
        let warnings = |log: Value| {
            TraceFile::new(Hash::NIL, Vec::new(), None, log)
                .module_warnings()
                .map(|w| w.join("|"))
        };
        let entry = |level: &str, message: &str| json!({"level": level, "message": message});
        let a = "A.lean: imports `Dep` from package `dep`, which is designed for use with the module system; consider adding `module` to the start of this file";
        let b = "B.lean: missing `module` header as required by the `requiresModuleSystem` option";
        assert_eq!(warnings(json!([])).as_deref(), Some(""));
        assert_eq!(
            warnings(json!([entry("trace", ".> lean")])).as_deref(),
            Some("")
        );
        let both = json!([
            entry("warning", a),
            entry("warning", b),
            entry("trace", ".> lean"),
            entry("warning", a)
        ]);
        assert_eq!(warnings(both), Some(format!("{a}|{b}")));
        // Another message, or the text of the warning with another level.
        let other = json!([entry("warning", a), entry("warning", "A.lean:1:1: unused")]);
        assert_eq!(warnings(other), None);
        assert_eq!(warnings(json!([entry("info", a)])), None);
    }

    #[test]
    fn old_forms() {
        let stub = TraceFile::parse(b"1723").unwrap();
        assert_eq!((stub.form, stub.dep_hash), (Form::Stub, Hash::NIL));
        let old = TraceFile::parse(br#"{"depHash": "1723"}"#).unwrap();
        assert_eq!((old.form, old.dep_hash), (Form::Decimal, Hash::NIL));
        let wrap = TraceFile::parse(br#"{"depHash": "18446744073709551617"}"#).unwrap();
        assert_eq!(wrap.dep_hash, Hash(1));
        assert!(TraceFile::parse(br#"{"depHash": 1723}"#).is_err());
        assert!(TraceFile::parse(b"-1").is_err());
        assert!(TraceFile::parse(b"\"x\"").is_err());
    }

    #[test]
    fn defaults_and_errors() {
        let t = TraceFile::parse(br#"{"schemaVersion":"2025-09-10","depHash":"00000000000006bb"}"#)
            .unwrap();
        assert_eq!(t.form, Form::Schema(SCHEMA_VERSION.to_owned()));
        assert!(t.inputs.is_empty() && t.outputs.is_none() && !t.synthetic);
        assert_eq!(t.log, json!([]));
        let numeric = TraceFile::parse(br#"{"schemaVersion":"x","depHash":1723}"#).unwrap();
        assert_eq!(numeric.dep_hash, Hash::NIL);
        let bad =
            TraceFile::parse(br#"{"schemaVersion":"2025-09-10","depHash":"00000000000006BB"}"#);
        assert!(matches!(bad, Err(Error::Format(e)) if e.starts_with("invalid trace:")));
        let other = TraceFile::parse(br#"{"schemaVersion":"1999","depHash":"x"}"#);
        assert!(matches!(other, Err(Error::Format(e)) if e.starts_with("unknown trace format:")));
        let head = r#"{"schemaVersion":"2025-09-10","depHash":"00000000000006bb""#;
        for tail in [
            r#","inputs":null}"#,
            r#","log":null}"#,
            r#","synthetic":null}"#,
            r#","log":[{"level":"debug","message":"x"}]}"#,
            r#","log":[{"level":"info"}]}"#,
            r#","inputs":[["a"]]}"#,
        ] {
            assert!(
                TraceFile::parse(format!("{head}{tail}").as_bytes()).is_err(),
                "{tail}"
            );
        }
        let ok =
            format!(r#"{head},"outputs":null,"log":[{{"level":"info","message":"m","x":1}}]}}"#);
        assert!(TraceFile::parse(ok.as_bytes()).is_ok());
    }

    #[test]
    fn write_has_the_current_schema_and_null_outputs() {
        let t = TraceFile::new(
            Hash::NIL,
            vec![Input::leaf("a", Hash::NIL)],
            None,
            json!([]),
        );
        assert_eq!(
            t.write(),
            "{\"synthetic\": false,\n \"schemaVersion\": \"2025-09-10\",\n \"outputs\": null,\n \
             \"log\": [],\n \"inputs\": [[\"a\", \"00000000000006bb\"]],\n \"depHash\": \
             \"00000000000006bb\"}"
        );
    }

    #[test]
    fn input_values() {
        let value = json!([
            ["leaf", "00000000000006bb"],
            ["node", [["x", "0000000000000001"]]],
            ["text", "not a hash"],
            ["empty", []]
        ]);
        let inputs: Vec<Input> = value
            .as_array()
            .unwrap()
            .iter()
            .map(|v| Input::from_json(v).unwrap())
            .collect();
        assert_eq!(inputs[0], Input::leaf("leaf", Hash::NIL));
        assert_eq!(
            inputs[1],
            Input::node("node", vec![Input::leaf("x", Hash(1))])
        );
        assert_eq!(inputs[2].value, InputValue::Other(json!("not a hash")));
        assert_eq!(inputs[3], Input::node("empty", vec![]));
        assert_eq!(inputs_to_json(&inputs), value);
        assert!(Input::from_json(&json!(["a"])).is_err());
        assert!(Input::from_json(&json!([1, "00000000000006bb"])).is_err());
    }

    #[test]
    fn artifacts() {
        let mut t = TraceFile::new(Hash::NIL, vec![], None, json!([]));
        assert_eq!(t.artifacts(), Ok(None));
        t.outputs = Some(
            json!({"m": true, "o": ["0000000000000001.olean"], "i": "0000000000000002.ilean"}),
        );
        let found = t.artifacts().unwrap().unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].1.to_string(), "0000000000000001.olean");
        t.outputs = Some(json!({"o": [123], "i": 456}));
        assert_eq!(t.artifacts(), Ok(None));
        t.outputs = Some(json!({"o": ["00000000000000AB.olean"]}));
        assert!(t.artifacts().is_err());
        t.outputs = Some(json!(["0000000000000001.olean"]));
        assert_eq!(t.artifacts(), Ok(None));
        assert_eq!(output_artifacts(&json!(null)), Ok(None));
        assert_eq!(
            output_artifacts(&json!({"o": "nothex.olean"})),
            Err("`outputs.o` has `nothex.olean`, which is not a hash and an extension".to_owned())
        );
        assert_eq!(
            Artifact::parse("0000000000000001.ir.sig").unwrap().ext,
            "ir.sig"
        );
        assert_eq!(Artifact::parse("0000000000000001"), None);
        assert_eq!(Artifact::parse("0000000000000001./x"), None);
    }

    #[test]
    fn the_outputs_of_a_plain_file_have_no_ir() {
        let hashes = [(Hash(1), "olean"), (Hash(2), "ilean"), (Hash(3), "c")];
        let value = module_outputs(false, &hashes);
        let want = json!({
            "m": false,
            "o": ["0000000000000001.olean"],
            "i": "0000000000000002.ilean",
            "c": "0000000000000003.c",
        });
        assert_eq!(value, want);
    }
}
