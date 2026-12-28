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
        // Each of these modules is in `found`.
        if !Name::from_json_str(&module).is_some_and(|n| found.contains_key(&n)) {
            return Err(unreadable(&module));
        }
        let arrays = value
            .as_arrays()
            .iter()
            .map(|inner| Value::Array(inner.iter().cloned().map(Value::String).collect()))
            .collect();
        import_arts.insert(module, Value::Array(arrays));
    }
    let mut opts = Map::new();
    for (key, value) in options.iter() {
        let key = readable(key)?;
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
    let module = readable(name)?;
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

/// Accept only the text of a name that Lean reads back as the same name.
/// Lean writes some names with no `«»` although they need them, such as a
/// name whose last part is `_hyg`.
fn readable(name: &Name) -> Result<String, String> {
    let text = name.to_string();
    if Name::from_json_str(&text).as_ref() == Some(name) {
        Ok(text)
    } else {
        Err(unreadable(&text))
    }
}

fn unreadable(name: &str) -> String {
    format!("Lean cannot read the name {name} back")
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
    fn a_name_has_the_escapes_of_lean() {
        let header = zan_imports::parse("import A.«1st»\n").unwrap();
        let first = zan_imports::parse("").unwrap();
        let outputs = Outputs {
            olean: "/w/A/1st.olean".into(),
            module: None,
        };
        let found = HashMap::from([(Name::parse("A.«1st»"), Found::One(first, outputs))]);
        let setup = |name| setup_file(&name, None, &header, &LeanOptions::new(), &found, false);
        let text = setup(Name::parse("A.«my-mod»")).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["name"], "A.«my-mod»");
        let arts = serde_json::json!({"A.«1st»": [["/w/A/1st.olean"]]});
        assert_eq!(value["importArts"], arts);

        // `Name.toString` gives these names no escapes, so Lean does not
        // read them back.
        for name in [
            Name::from_strs(["A", "my-mod", "_hyg"]),
            Name::from_strs(["A", "my.mod", "_hyg"]),
            Name::from_strs(["A", "b»c"]),
        ] {
            assert!(setup(name).is_err());
        }
    }
}
