//! The answer of `lake setup-file` for a module of a library: Lean's
//! `ModuleSetup`, as `Json.compress` writes it, with a newline at the end.
//!
//! This module is pure. It gets the header of the edited file, the headers
//! and artifact paths of the modules of the workspace, and the values from
//! the configuration, and gives the bytes that Lake would print. It does
//! not read files, and it does not decide if the artifacts are up to date.
//! The caller must make sure that Lake would build nothing and write
//! nothing for the request.
//!
//! The rules are from `setupEditedModule`, `fetchImportInfo`,
//! `ModuleImportInfo.addImport`, `fetchTransImportArts` and
//! `Module.computeMetaExportInfo` in `Lake/Build/Module.lean`, and from
//! `ModuleSetup` and `ImportArtifacts` in `Lean/Setup.lean`. They changed
//! between Lake releases, so they are used only for the tags in
//! [`CHECKED_TAGS`]. Each of these tags was compared with the answers of its
//! real Lake (`tests/setup_answers.rs`). For any other tag the caller must
//! ask Lake.
//!
//! Where Lake does something that this module does not model, it gives a
//! [`Decline`], and the caller must ask Lake.

use std::collections::{BTreeMap, HashMap, HashSet};

/// The header of a file and its imports are the types of [`zan_imports`],
/// the same as in the module traces.
pub use zan_imports::{Header, Import, Name};

use crate::Epoch;
use crate::json::{CompactObject, push_string};

/// The toolchain tags whose answers these rules give, each compared with
/// the answers of its real Lake.
///
/// - v4.37.0, v4.37.1 and v4.38.0-rc2 have the same rules for
///   `lake setup-file`. Lake has no change from v4.37.0 to v4.37.1. The
///   changes in v4.38.0-rc2 (`elabOnly`, the `.ir.sig` export info) are
///   only for builds, and the test of a module-system entry (`.olean.server`
///   in v4.37.0, `isModule` in v4.38.0-rc2) gives the same result.
/// - v4.35.0 and v4.36.0 have the same rules as v4.37.0, but for a module
///   file Lake loads the imports at `.exported` and not at `.server`
///   ([`Level::of_setup`]). The answer then has no artifacts for the
///   modules that only a private import reaches. Of the 23 requests, only
///   the answers to 10, 14, 15 and 16 differ from those of v4.37.0.
/// - v4.32.0 and older write `ImportArtifacts` as one flat array. The tags
///   from v4.33.0 to v4.34.x were not compared.
pub const CHECKED_TAGS: &[&str] = &["v4.35.0", "v4.36.0", "v4.37.0", "v4.37.1", "v4.38.0-rc2"];

/// Whether the rules of this module give the answer of the toolchain
/// `tag`, such as `v4.37.0`.
pub fn is_checked(tag: &str) -> bool {
    CHECKED_TAGS.contains(&tag)
}

/// Why this module gives no answer. The caller must ask Lake.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Decline {
    /// A module name that `Name.toString` would write with `«»` escapes, or
    /// that is empty. Such names are not modelled.
    Name(String),
    /// More than one module of the workspace has this name. Lake then
    /// compares the modules, and it can fail.
    Ambiguous(String),
    /// The edited module imports itself. In the header, Lake logs an
    /// error. Through another import (the file on disk of an imported module
    /// imports the edited module), Lake reports no cycle: it builds the
    /// file on disk of the edited module and puts its artifacts in the
    /// answer. Then the answer depends on the file that the editor changes,
    /// so this module gives no answer in both cases.
    ImportsItself(String),
    /// A name that belongs to a library of the workspace, but has no source
    /// file. Lake tries to build it and fails.
    NoSource(String),
    /// Dynamic libraries or plugins. Lake must build them.
    Libraries,
}

/// The output paths of a module build. A module of the module system
/// (`is_module` in its header) has all five. Other modules have only the
/// `.olean`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outputs {
    /// `.olean`.
    pub olean: String,
    /// `.olean.server`, `.olean.private`, `.ir.sig` and `.ir`, for a module
    /// of the module system.
    pub module: Option<ModuleOutputs>,
}

/// The outputs that only a module of the module system has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleOutputs {
    /// `.olean.server`.
    pub olean_server: String,
    /// `.olean.private`.
    pub olean_private: String,
    /// `.ir.sig`.
    pub ir_sig: String,
    /// `.ir`.
    pub ir: String,
}

/// What the workspace knows about a module name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// One module of the workspace, with its header and its outputs.
    One(Header, Outputs),
    /// More than one module of the workspace.
    Many,
    /// A name that a library of the workspace claims (under one of its
    /// roots, or matched by one of its globs) with no source file. Lake
    /// finds the module and fails to build it, so this is not the same as
    /// a name outside the workspace.
    NoSource,
}

/// The artifacts of one import in the answer: Lean's `ImportArtifacts`,
/// `[[olean, olean.server?, olean.private?], [ir.sig, ir]?]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportArts(Vec<Vec<String>>);

impl ImportArts {
    /// `arts` of `ModuleMetaExportInfo`: for a module of the module system,
    /// the `.olean`, `.olean.server`, `.ir.sig` and `.ir`.
    fn arts(outputs: &Outputs) -> Self {
        match &outputs.module {
            Some(m) => ImportArts(vec![
                vec![outputs.olean.clone(), m.olean_server.clone()],
                vec![m.ir_sig.clone(), m.ir.clone()],
            ]),
            None => ImportArts(vec![vec![outputs.olean.clone()]]),
        }
    }

    /// `arts` of `ModuleExportInfo`: only the `.olean`.
    fn elab_arts(outputs: &Outputs) -> Self {
        ImportArts(vec![vec![outputs.olean.clone()]])
    }

    /// `allArts`: also the `.olean.private`.
    fn all_arts(outputs: &Outputs) -> Self {
        match &outputs.module {
            Some(m) => ImportArts(vec![
                vec![
                    outputs.olean.clone(),
                    m.olean_server.clone(),
                    m.olean_private.clone(),
                ],
                vec![m.ir_sig.clone(), m.ir.clone()],
            ]),
            None => ImportArts(vec![vec![outputs.olean.clone()]]),
        }
    }

    /// `oleanPrivate?.isSome`.
    fn has_private(&self) -> bool {
        self.0.first().is_some_and(|olean| olean.len() > 2)
    }

    /// The nested arrays.
    pub fn as_arrays(&self) -> &[Vec<String>] {
        &self.0
    }
}

/// The level at which Lean loads the imports (`OLeanLevel`), in the order
/// of Lake: `exported < server < private`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// `.exported`.
    Exported,
    /// `.server`.
    Server,
    /// `.private`.
    Private,
}

impl Level {
    /// `importLevel isModule (inServer := true)`, the level of
    /// `setupEditedModule` from Lake v4.37.0.
    pub fn of_server(is_module: bool) -> Self {
        if is_module {
            Level::Server
        } else {
            Level::Private
        }
    }

    /// The level of `lake setup-file` in the Lake of `epoch`. From v4.37.0
    /// it is [`Level::of_server`]. Before, Lake calls `fetchTransImportArts`
    /// with `nonModule := !isModule`, which is `.exported` for a module file
    /// and `.private` for a file outside the module system.
    pub fn of_setup(is_module: bool, epoch: Epoch) -> Self {
        if is_module && !epoch.setup_is_in_server() {
            Level::Exported
        } else {
            Level::of_server(is_module)
        }
    }
}

/// The value of a Lean option, as in `LeanOptionValue`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OptionValue {
    /// A string.
    String(String),
    /// A Boolean.
    Bool(bool),
    /// A natural number.
    Nat(u64),
}

/// The fields of the answer, as in Lean's `ModuleSetup`. `imports?` is
/// always absent in an answer of `lake setup-file`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleSetup {
    /// The module name.
    pub name: String,
    /// `Package.id?` of its package. Absent for a file outside the
    /// workspace.
    pub package: Option<String>,
    /// `isModule` of the header.
    pub is_module: bool,
    /// The artifacts of the imports, by module name.
    pub import_arts: BTreeMap<String, ImportArts>,
    /// The dynamic libraries. This module gives no answer with any.
    pub dynlibs: Vec<String>,
    /// The plugins. This module gives no answer with any.
    pub plugins: Vec<String>,
    /// The options for the server (`Module.serverOptions`), by name.
    pub options: BTreeMap<String, OptionValue>,
}

impl ModuleSetup {
    /// The answer of `lake setup-file`: `Json.compress` of the
    /// `ModuleSetup` and a newline.
    pub fn render(&self) -> Result<String, Decline> {
        if !self.dynlibs.is_empty() || !self.plugins.is_empty() {
            return Err(Decline::Libraries);
        }
        let paths: usize = self
            .import_arts
            .iter()
            .map(|(name, arts)| {
                name.len() + arts.0.iter().flatten().map(String::len).sum::<usize>()
            })
            .sum();
        let mut out = String::with_capacity(paths + 16 * self.import_arts.len() + 256);
        let mut object = CompactObject::new(&mut out);
        object.field_raw("dynlibs", "[]");
        {
            let arts = object.field_with("importArts");
            let mut map = CompactObject::new(arts);
            // Lean's `Json` object is sorted by the string key, and
            // `Name.toString` of a name with no escapes is the same text,
            // so the order of the `BTreeMap` is the order of Lean.
            for (name, value) in &self.import_arts {
                check_name(name)?;
                let out = map.field_with(name);
                push_arrays(out, &value.0);
            }
            map.finish();
        }
        object.field_raw("isModule", if self.is_module { "true" } else { "false" });
        check_name(&self.name)?;
        push_string(object.field_with("name"), &self.name);
        {
            let options = object.field_with("options");
            let mut map = CompactObject::new(options);
            for (name, value) in &self.options {
                check_name(name)?;
                let out = map.field_with(name);
                match value {
                    OptionValue::String(s) => push_string(out, s),
                    OptionValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
                    OptionValue::Nat(n) => out.push_str(&n.to_string()),
                }
            }
            map.finish();
        }
        if let Some(package) = &self.package {
            push_string(object.field_with("package"), package);
        }
        object.field_raw("plugins", "[]");
        object.finish();
        out.push('\n');
        Ok(out)
    }
}

fn push_arrays(out: &mut String, arrays: &[Vec<String>]) {
    out.push('[');
    for (i, inner) in arrays.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push('[');
        for (j, path) in inner.iter().enumerate() {
            if j > 0 {
                out.push(',');
            }
            push_string(out, path);
        }
        out.push(']');
    }
    out.push(']');
}

/// Accept only names that `Name.toString` writes as they are: each
/// component an ASCII identifier (`[A-Za-z_][A-Za-z0-9_'!?]*`). Lean
/// escapes other components with `«»`, or writes them as they are in some
/// cases, and this module does not model that.
fn check_name(name: &str) -> Result<(), Decline> {
    let plain = |part: &str| {
        let mut bytes = part.bytes();
        bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'\'' | b'!' | b'?'))
    };
    if name.split('.').all(plain) {
        Ok(())
    } else {
        Err(Decline::Name(name.to_owned()))
    }
}

/// An entry of the walk: `TransImportEntry`.
struct Entry<'a> {
    name: &'a Name,
    import_all: bool,
    needs_meta: bool,
}

/// The artifacts of the transitive imports of an edited module, as
/// `setupEditedModule` computes them: `info.directArts` of
/// `fetchImportInfo`, then `fetchTransImportArts` at `level`.
///
/// `elab_only` is the `elabOnly` of Lake: for the build of a module file
/// from v4.38. A plain import then gives only its `.olean`. An imported
/// module that sets `compiler.postponeCompile` would also give its
/// `.ir.sig`, and the caller must not ask for such a module. For
/// `lake setup-file` it is `false`.
///
/// `module` is the name of the edited module, and `header` its header from
/// the request. `find` gives what the workspace knows about a module name.
/// `None` is a name outside the workspace, such as a module of Lean
/// itself. Lake leaves such imports out of the answer, so they are left
/// out here too. A name that a library claims but that has no source file
/// must be [`Found::NoSource`], not `None`.
pub fn trans_import_arts<'w>(
    module: &Name,
    header: &'w Header,
    level: Level,
    elab_only: bool,
    find: impl Fn(&Name) -> Option<&'w Found>,
) -> Result<BTreeMap<String, ImportArts>, Decline> {
    // `find` with the cases that Lake handles in another way.
    let one = |name: &Name| -> Result<Option<(&'w Header, &'w Outputs)>, Decline> {
        match find(name) {
            None => Ok(None),
            Some(Found::Many) => Err(Decline::Ambiguous(name.to_string())),
            Some(Found::NoSource) => Err(Decline::NoSource(name.to_string())),
            Some(Found::One(header, outputs)) => Ok(Some((header, outputs))),
        }
    };

    // `fetchImportInfo` with `addImport`, in the order of the header.
    let non_module = !header.is_module;
    // `needsIR`: a module can have two lines in the header, and one of them
    // can ask for more.
    let more = header.imports.iter().filter(|i| i.is_meta || i.import_all);
    let needs_ir: HashSet<&Name> = more.map(|i| &i.module).collect();
    let mut arts: HashMap<&'w Name, ImportArts> = HashMap::new();
    for imp in &header.imports {
        if imp.module == *module {
            return Err(Decline::ImportsItself(module.to_string()));
        }
        let Some((_, outputs)) = one(&imp.module)? else {
            continue;
        };
        if elab_only && !non_module && !needs_ir.contains(&imp.module) {
            arts.entry(&imp.module)
                .or_insert_with(|| ImportArts::elab_arts(outputs));
        } else if non_module || imp.import_all {
            arts.insert(&imp.module, ImportArts::all_arts(outputs));
        } else {
            arts.entry(&imp.module)
                .or_insert_with(|| ImportArts::arts(outputs));
        }
    }

    // `fetchTransImportArts`. The queue is a stack: `foldr` pushes the last
    // import first, and the walk takes the top.
    let mut queue: Vec<Entry<'w>> = Vec::new();
    for imp in header.imports.iter().rev() {
        let Some((input, _)) = one(&imp.module)? else {
            continue;
        };
        let import_all = level == Level::Private || imp.import_all;
        enqueue(&mut queue, input, import_all, imp.is_meta, level, &one)?;
    }
    let mut all_visited: HashSet<&'w Name> = HashSet::new();
    let mut meta_visited: HashSet<&'w Name> = HashSet::new();
    while let Some(Entry {
        name,
        import_all,
        needs_meta,
    }) = queue.pop()
    {
        if name == module {
            return Err(Decline::ImportsItself(module.to_string()));
        }
        let Some((input, outputs)) = one(name)? else {
            continue;
        };
        let do_all = import_all && !all_visited.contains(name);
        let do_meta = needs_meta && !meta_visited.contains(name);
        let existing_private = match arts.get(name) {
            Some(existing) => {
                if !(input.is_module && (do_all || do_meta)) {
                    continue;
                }
                existing.has_private()
            }
            None => false,
        };
        if import_all {
            all_visited.insert(name);
        }
        if needs_meta {
            meta_visited.insert(name);
        }
        let want_all = all_visited.contains(name) || existing_private;
        let value = if want_all {
            ImportArts::all_arts(outputs)
        } else if elab_only && !meta_visited.contains(name) {
            ImportArts::elab_arts(outputs)
        } else {
            ImportArts::arts(outputs)
        };
        arts.insert(name, value);
        enqueue(&mut queue, input, import_all, needs_meta, level, &one)?;
    }
    Ok(arts
        .into_iter()
        .map(|(name, value)| (name.to_string(), value))
        .collect())
}

/// `enqueue` of `fetchTransImportArts`: push the imports of `input` that
/// Lean loads at `level`.
fn enqueue<'w>(
    queue: &mut Vec<Entry<'w>>,
    input: &'w Header,
    import_all: bool,
    needs_meta: bool,
    level: Level,
    one: &impl Fn(&Name) -> Result<Option<(&'w Header, &'w Outputs)>, Decline>,
) -> Result<(), Decline> {
    for imp in input.imports.iter().rev() {
        if one(&imp.module)?.is_none() {
            continue;
        }
        let reachable = import_all || imp.is_exported;
        let child_all = level == Level::Private || (import_all && imp.import_all);
        let child_meta = needs_meta || (reachable && imp.is_meta);
        if reachable || child_meta || level > Level::Exported {
            queue.push(Entry {
                name: &imp.module,
                import_all: child_all,
                needs_meta: child_meta,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outputs(name: &str, module: bool) -> Outputs {
        let base = format!("/p/{}", name.replace('.', "/"));
        Outputs {
            olean: format!("{base}.olean"),
            module: module.then(|| ModuleOutputs {
                olean_server: format!("{base}.olean.server"),
                olean_private: format!("{base}.olean.private"),
                ir_sig: format!("{base}.ir.sig"),
                ir: format!("{base}.ir"),
            }),
        }
    }

    fn imp(module: &str) -> Import {
        Import::new(Name::parse(module))
    }

    /// The answers are those of `fetchTransImportArts` in v4.38.0-rc2, read
    /// from its source. `.github/build-engine` compares them with real builds.
    #[test]
    fn a_build_of_a_module_file_gets_only_the_olean_of_a_plain_import() {
        let found: Vec<(Name, Found)> = [
            ("P", "module\npublic import Q\nimport R\n"),
            ("Q", "module\n"),
            ("R", "module\n"),
            ("M", "module\npublic import N\npublic import Q\n"),
            ("N", "module\n"),
            ("T", "module\n"),
        ]
        .map(|(name, text)| {
            let file = |kind: &str| format!("{name}.{kind}");
            let outputs = Outputs {
                olean: file("olean"),
                module: Some(ModuleOutputs {
                    olean_server: file("olean.server"),
                    olean_private: file("olean.private"),
                    ir_sig: file("ir.sig"),
                    ir: file("ir"),
                }),
            };
            let header = zan_imports::parse(text).unwrap();
            (Name::parse(name), Found::One(header, outputs))
        })
        .into();
        let arts = |text: &str, elab_only: bool| {
            let header = zan_imports::parse(text).unwrap();
            let find = |n: &Name| found.iter().find(|(name, _)| name == n).map(|(_, f)| f);
            let arts =
                trans_import_arts(&Name::parse("E"), &header, Level::Exported, elab_only, find);
            let sizes = arts.unwrap().into_iter().map(|(name, arts)| {
                let sizes: Vec<String> = arts
                    .as_arrays()
                    .iter()
                    .map(|a| a.len().to_string())
                    .collect();
                format!("{name}:{}", sizes.join("+"))
            });
            sizes.collect::<Vec<_>>().join(" ")
        };
        let plain = "module\nimport P\n";
        assert_eq!(arts(plain, true), "P:1 Q:1");
        assert_eq!(arts(plain, false), "P:2+2 Q:2+2");
        // `Q` is behind a plain and a meta import, in both orders.
        let meta = "module\nimport P\nmeta import M\n";
        assert_eq!(arts(meta, true), "M:2+2 N:2+2 P:1 Q:2+2");
        let meta = "module\nmeta import M\nimport P\n";
        assert_eq!(arts(meta, true), "M:2+2 N:2+2 P:1 Q:2+2");
        // Two lines for one module: the plain one must not make it less.
        let both = "module\nimport T\nmeta import T\n";
        assert_eq!(arts(both, true), "T:2+2");
        let all = "module\nimport all P\n";
        assert_eq!(arts(all, true), "P:3+2 Q:1 R:1");
    }

    #[test]
    fn names_with_escapes_are_declined() {
        for name in ["A.b", "_x.y'", "A.b!?", "A1.b2"] {
            assert_eq!(check_name(name), Ok(()), "{name}");
        }
        for name in ["", "A..b", "1A", "A.«b c»", "A.b-c", "Ä", "A.✝"] {
            assert!(check_name(name).is_err(), "{name}");
        }
    }

    #[test]
    fn libraries_are_declined() {
        let mut setup = ModuleSetup {
            name: "A".to_owned(),
            package: None,
            is_module: false,
            import_arts: BTreeMap::new(),
            dynlibs: vec!["/x.so".to_owned()],
            plugins: Vec::new(),
            options: BTreeMap::new(),
        };
        assert_eq!(setup.render(), Err(Decline::Libraries));
        setup.dynlibs.clear();
        setup.plugins.push("/x.so".to_owned());
        assert_eq!(setup.render(), Err(Decline::Libraries));
    }

    #[test]
    fn the_empty_answer() {
        let setup = ModuleSetup {
            name: "A.B".to_owned(),
            package: None,
            is_module: true,
            import_arts: BTreeMap::new(),
            dynlibs: Vec::new(),
            plugins: Vec::new(),
            options: BTreeMap::new(),
        };
        assert_eq!(
            setup.render().unwrap(),
            "{\"dynlibs\":[],\"importArts\":{},\"isModule\":true,\"name\":\"A.B\",\"options\":{},\"plugins\":[]}\n"
        );
    }

    #[test]
    fn ambiguous_and_self_imports_are_declined() {
        let many = Found::Many;
        let header = Header {
            is_module: false,
            imports: vec![imp("X")],
        };
        assert_eq!(
            trans_import_arts(&Name::parse("E"), &header, Level::Private, false, |_| Some(
                &many
            )),
            Err(Decline::Ambiguous("X".to_owned()))
        );
        let header = Header {
            is_module: false,
            imports: vec![imp("E")],
        };
        assert_eq!(
            trans_import_arts(&Name::parse("E"), &header, Level::Private, false, |_| None),
            Err(Decline::ImportsItself("E".to_owned()))
        );
    }

    /// A file outside the module system loads all its imports at the
    /// private level, so the imports of its imports are in the answer.
    #[test]
    fn the_closure_of_files_outside_the_module_system() {
        let old1 = Found::One(Header::default(), outputs("Old1", false));
        let old2 = Found::One(
            Header {
                is_module: false,
                imports: vec![imp("Old1")],
            },
            outputs("Old2", false),
        );
        let header = Header {
            is_module: false,
            imports: vec![imp("Old2")],
        };
        let found = |name: &Name| match name.to_string().as_str() {
            "Old1" => Some(&old1),
            "Old2" => Some(&old2),
            _ => None,
        };
        let arts =
            trans_import_arts(&Name::parse("E"), &header, Level::Private, false, found).unwrap();
        assert_eq!(arts.keys().collect::<Vec<_>>(), ["Old1", "Old2"]);
    }
}
