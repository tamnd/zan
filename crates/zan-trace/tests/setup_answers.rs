//! Compare the answers of `zan_trace::setup` with the answers of real Lake.
//!
//! The fixture is the project in `tests/fixtures/setup/project`: a library
//! `Fix` with modules of the module system and modules outside it, with
//! `public import`, `meta import`, `import all` and `leanOptions`. For each
//! tag in [`setup::CHECKED_TAGS`], `tests/fixtures/setup/<tag>` has the
//! requests that were sent to `lake setup-file Fix/Edit.lean -` of that
//! toolchain after `lake build` with `LAKE_ARTIFACT_CACHE=false`: the header
//! on stdin (`N.header`), the exit code (`N.code`) and stdout (`N.out`),
//! with the path of the project replaced by `@ROOT@`. Two kinds of request
//! must be declined: an import of a name of the library with no source
//! (`Fix.Nope`), and an import whose file imports the edited module
//! (`Fix.Cyc`).

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;
use zan_imports::Part;
use zan_trace::Epoch;
use zan_trace::setup::{
    self, Decline, Found, Header, Import, Level, ModuleOutputs, ModuleSetup, Name, OptionValue,
    Outputs,
};

const ROOT: &str = "@ROOT@";

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/setup")
}

/// The modules of the library, from the sources of the fixture, with the
/// output paths in `.lake/build`.
fn workspace() -> HashMap<Name, Found> {
    let src = fixtures().join("project");
    let mut files = vec![src.join("Fix.lean")];
    for entry in fs::read_dir(src.join("Fix")).unwrap() {
        files.push(entry.unwrap().path());
    }
    let mut modules = HashMap::new();
    for file in files {
        // The name and the path from the components, so that the test
        // gives the same on Windows.
        let stem = file.strip_prefix(&src).unwrap().with_extension("");
        let parts: Vec<&str> = stem
            .components()
            .map(|part| part.as_os_str().to_str().unwrap())
            .collect();
        let name = Name::from_strs(parts.iter().copied());
        let rel = parts.join("/");
        let header = zan_imports::parse(&fs::read_to_string(&file).unwrap()).unwrap();
        let base = format!("{ROOT}/.lake/build/lib/lean/{rel}");
        let outputs = Outputs {
            olean: format!("{base}.olean"),
            module: header.is_module.then(|| ModuleOutputs {
                olean_server: format!("{base}.olean.server"),
                olean_private: format!("{base}.olean.private"),
                ir_sig: format!("{base}.ir.sig"),
                ir: format!("{base}.ir"),
            }),
        };
        modules.insert(name, Found::One(header, outputs));
    }
    modules
}

/// The header of a request, from the JSON on stdin.
fn request(path: &Path) -> Header {
    let value: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    Header {
        is_module: value["isModule"].as_bool().unwrap(),
        imports: value["imports"]
            .as_array()
            .unwrap()
            .iter()
            .map(|imp| Import {
                module: Name::from_json_str(imp["module"].as_str().unwrap()).unwrap(),
                is_exported: imp["isExported"].as_bool().unwrap(),
                is_meta: imp["isMeta"].as_bool().unwrap(),
                import_all: imp["importAll"].as_bool().unwrap(),
            })
            .collect(),
    }
}

/// `leanOptions` of `lakefile.toml`.
fn options() -> BTreeMap<String, OptionValue> {
    BTreeMap::from([
        ("maxSynthPendingDepth".to_owned(), OptionValue::Nat(3)),
        ("pp.unicode.fun".to_owned(), OptionValue::Bool(true)),
        (
            "weak.fixture.text".to_owned(),
            OptionValue::String("a \"quoted\" value".to_owned()),
        ),
    ])
}

fn answer(
    modules: &HashMap<Name, Found>,
    header: &Header,
    epoch: Epoch,
) -> Result<String, Decline> {
    // The library `Fix` claims `Fix` and each name under it.
    let no_source = Found::NoSource;
    let find = |name: &Name| {
        let in_fix = matches!(name.parts().first(), Some(Part::Str(root)) if root == "Fix");
        modules.get(name).or_else(|| in_fix.then_some(&no_source))
    };
    let edited = Name::from_strs(["Fix", "Edit"]);
    let level = Level::of_setup(header.is_module, epoch);
    let import_arts = setup::trans_import_arts(&edited, header, level, false, find)?;
    ModuleSetup {
        name: "Fix.Edit".to_owned(),
        package: Some("fixture".to_owned()),
        is_module: header.is_module,
        import_arts,
        dynlibs: Vec::new(),
        plugins: Vec::new(),
        options: options(),
    }
    .render()
}

#[test]
fn the_fixture_has_each_checked_tag() {
    let mut tags: Vec<String> = fs::read_dir(fixtures())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with('v'))
        .collect();
    tags.sort();
    assert_eq!(tags, setup::CHECKED_TAGS);
}

#[test]
fn the_answers_of_lake() {
    let modules = workspace();
    let cyc = Name::from_strs(["Fix", "Cyc"]);
    for tag in setup::CHECKED_TAGS {
        let dir = fixtures().join(tag);
        let epoch = Epoch::for_tag(tag).unwrap();
        let mut count = 0;
        for n in 1.. {
            let header = dir.join(format!("{n}.header"));
            if !header.exists() {
                break;
            }
            let header = request(&header);
            let code = fs::read_to_string(dir.join(format!("{n}.code"))).unwrap();
            let out = fs::read_to_string(dir.join(format!("{n}.out"))).unwrap();
            let ours = answer(&modules, &header, epoch);
            if code.trim() != "0" {
                // Lake finds `Fix.Nope` in the library, and then fails to
                // build it because it has no source.
                assert_eq!(
                    ours,
                    Err(Decline::NoSource("Fix.Nope".to_owned())),
                    "{tag} {n}"
                );
                assert_eq!(out, "", "{tag} {n}");
                continue;
            }
            if header.imports.iter().any(|imp| imp.module == cyc) {
                // `Fix/Cyc.lean` imports `Fix.Edit`. Lake reports no cycle:
                // it builds `Fix/Edit.lean` from the disk and puts it in the
                // answer. That answer depends on the file that the editor
                // changes, so zan asks Lake.
                assert!(out.contains("\"Fix.Edit\":[["), "{tag} {n}");
                assert_eq!(
                    ours,
                    Err(Decline::ImportsItself("Fix.Edit".to_owned())),
                    "{tag} {n}"
                );
                continue;
            }
            assert_eq!(ours.unwrap(), out, "{tag} request {n}");
            count += 1;
        }
        assert_eq!(count, 20, "{tag}: answers");
    }
}
