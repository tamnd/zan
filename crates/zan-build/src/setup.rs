//! The setup file that Lake writes before it runs `lean` on a module:
//! `mkModuleSetup` in `Lake/Build/Module.lean` as `Json.pretty`, with no
//! newline at the end. Lean reads the artifacts of the imports from it.
//!
//! The artifacts of the imports are `fetchTransImportArts` at the level
//! `.exported` for a module file and `.private` for other files. In v4.36.0
//! Lake calls it with `nonModule := !isModule`, and in v4.37.1 with
//! `importLevel isModule (inServer := false)`. Both give the same level.
//! From v4.38, a module file gets only the `.olean` of a plain import
//! (`elabOnlyImports`).
//! [`zan_trace::setup::trans_import_arts`] has the walk.

use std::collections::HashMap;

use serde_json::{Map, Number, Value};
use zan_imports::{Header, Name};
use zan_trace::setup::{Found, Level, trans_import_arts};
use zan_trace::{LeanOptions, OptionValue};

/// The text of the setup file of the module `name`, or the reason why the
/// engine does not write it. `found` has each module of the build.
/// `elab_only` says that Lake has `elabOnlyImports`.
pub(crate) fn setup_file(
    name: &Name,
    package_id: Option<&str>,
    header: &Header,
    options: &LeanOptions,
    found: &HashMap<Name, Found>,
    elab_only: bool,
) -> Result<String, String> {
    let level = if header.is_module {
        Level::Exported
    } else {
        Level::Private
    };
    let in_server = options.get(&Name::parse("Elab.inServer")) == Some(&OptionValue::Bool(true));
    let elab_only = elab_only && header.is_module && !in_server;
    let arts = trans_import_arts(name, header, level, elab_only, |n| found.get(n))
        .map_err(|e| format!("the setup of {name}: {e:?}"))?;
    let mut import_arts = Map::new();
    for (module, value) in arts {
        plain(&module)?;
        let arrays = value
            .as_arrays()
            .iter()
            .map(|inner| Value::Array(inner.iter().cloned().map(Value::String).collect()))
            .collect();
        import_arts.insert(module, Value::Array(arrays));
    }
    let mut opts = Map::new();
    for (key, value) in options.iter() {
        let key = key.to_string();
        plain(&key)?;
        let value = match value {
            OptionValue::Str(s) => Value::String(s.clone()),
            OptionValue::Bool(b) => Value::Bool(*b),
            OptionValue::Nat(n) => match u64::try_from(*n) {
                Ok(n) => Value::Number(Number::from(n)),
                Err(_) => return Err(format!("the option {key} is too large")),
            },
        };
        opts.insert(key, value);
    }
    let module = name.to_string();
    plain(&module)?;
    let mut obj = Map::new();
    obj.insert("name".into(), Value::String(module));
    if let Some(id) = package_id {
        obj.insert("package".into(), Value::String(id.to_owned()));
    }
    obj.insert("isModule".into(), Value::Bool(header.is_module));
    obj.insert("importArts".into(), Value::Object(import_arts));
    obj.insert("dynlibs".into(), Value::Array(Vec::new()));
    obj.insert("plugins".into(), Value::Array(Vec::new()));
    obj.insert("options".into(), Value::Object(opts));
    Ok(zan_trace::json::pretty(&Value::Object(obj)))
}

/// Accept only a name that `Name.toString` writes with no `«»`: each part
/// an ASCII identifier. The engine does not model the escapes of Lean.
fn plain(name: &str) -> Result<(), String> {
    let part_ok = |part: &str| {
        let mut bytes = part.bytes();
        bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'\'' | b'!' | b'?'))
    };
    if name.split('.').all(part_ok) {
        Ok(())
    } else {
        Err(format!("the name {name} needs escapes"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zan_trace::setup::Outputs;

    #[test]
    fn a_plain_file_gets_the_olean_of_each_import() {
        let header = zan_imports::parse("import B\n").unwrap();
        let b = zan_imports::parse("").unwrap();
        let mut found = HashMap::new();
        let outputs = Outputs {
            olean: "/w/B.olean".into(),
            module: None,
        };
        found.insert(Name::parse("B"), Found::One(b, outputs));
        let mut options = LeanOptions::new();
        options.insert(Name::parse("pp.all"), OptionValue::Bool(true));
        let text = setup_file(
            &Name::parse("A"),
            Some("app"),
            &header,
            &options,
            &found,
            false,
        )
        .unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        let want = serde_json::json!({
            "name": "A", "package": "app", "isModule": false,
            "importArts": {"B": [["/w/B.olean"]]},
            "dynlibs": [], "plugins": [], "options": {"pp.all": true},
        });
        assert_eq!(value, want);
        assert!(!text.ends_with('\n'));
    }

    #[test]
    fn a_name_with_escapes_is_declined() {
        let header = zan_imports::parse("").unwrap();
        let name = Name::parse("A.«my-mod»");
        let found = HashMap::new();
        assert!(setup_file(&name, None, &header, &LeanOptions::new(), &found, false).is_err());
    }
}
