//! The import part of a module trace: Lake's `ModuleImportInfo` and
//! `ModuleExportInfo`.
//!
//! The source is `src/lake/Lake/Build/Module.lean` of each tag:
//! `ModuleImportInfo.addImport`, `Module.computeExportInfo` and, from
//! v4.36, `Module.computeMetaExportInfo`.

use serde_json::Value;
use zan_hash::Hash;
use zan_imports::{Import, Name};

use crate::epoch::Epoch;
use crate::file::{Artifact, output_artifacts};
use crate::module::Unknown;
use crate::tree::BuildTrace;

/// The hashes of the artifacts of a built module, from the `outputs` of
/// its `.trace` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleArtifacts {
    /// `m`: whether the module uses the module system.
    pub is_module: bool,
    /// The `.olean` file (`o`, first).
    pub olean: Hash,
    /// The `.olean.server` file (`o`, second), for a module file.
    pub olean_server: Option<Hash>,
    /// The `.olean.private` file (`o`, third), for a module file.
    pub olean_private: Option<Hash>,
    /// The `.ir` file (`r`), for a module file.
    pub ir: Option<Hash>,
    /// The `.ir.sig` file (`rs`), for a module file from v4.36.
    pub ir_sig: Option<Hash>,
}

impl ModuleArtifacts {
    /// Read the artifacts from the `outputs` of a module trace, or `None`
    /// if there is no `.olean` or no `m`.
    pub fn from_outputs(outputs: &Value) -> Option<ModuleArtifacts> {
        let is_module = outputs.get("m")?.as_bool()?;
        let files = output_artifacts(outputs).ok()??;
        let find = |key: &str, ext: &str| {
            files
                .iter()
                .find(|(k, a)| k == key && a.ext == ext)
                .map(|(_, a): &(String, Artifact)| a.hash)
        };
        Some(ModuleArtifacts {
            is_module,
            olean: find("o", "olean")?,
            olean_server: find("o", "olean.server"),
            olean_private: find("o", "olean.private"),
            ir: find("r", "ir"),
            ir_sig: find("rs", "ir.sig"),
        })
    }
}

/// What an importer needs from an imported module (`ModuleExportInfo` and
/// `ModuleMetaExportInfo`).
///
/// The traces of the artifacts are leaves, as `withoutInputs` makes them
/// when Lake mixes them in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportInfo {
    arts: BuildTrace,
    meta_arts: BuildTrace,
    ir_sig_arts: BuildTrace,
    all_arts: BuildTrace,
    trans: BuildTrace,
    meta_trans: BuildTrace,
    all_trans: BuildTrace,
    legacy_trans: BuildTrace,
    ir_sig_trans: BuildTrace,
    recorded: bool,
}

impl ExportInfo {
    /// The export information of a module from its import information and
    /// the artifacts of its build.
    ///
    /// A module file needs all of its artifacts. A module that sets
    /// `compiler.postponeCompile` is unknown: Lake then makes its IR in a
    /// later job, and its artifacts in the trace change.
    pub fn new(
        epoch: Epoch,
        name: &Name,
        info: &ImportInfo,
        arts: &ModuleArtifacts,
        postpones_compile: bool,
    ) -> Result<ExportInfo, Unknown> {
        if postpones_compile {
            return Err(Unknown::PostponeCompile(name.to_string()));
        }
        let leaf = |caption: &str, hashes: &[Hash]| {
            BuildTrace::of_hash(Hash::of_inputs(hashes.iter().copied()), caption)
        };
        let olean = arts.olean;
        let (meta, ir_sig, all) = if arts.is_module {
            let missing = |what: &str| Unknown::MissingArtifact(format!("{name}: {what}"));
            let server = arts.olean_server.ok_or_else(|| missing(".olean.server"))?;
            let private = arts
                .olean_private
                .ok_or_else(|| missing(".olean.private"))?;
            let ir = arts.ir.ok_or_else(|| missing(".ir"))?;
            if epoch.has_ir_sig() {
                let sig = arts.ir_sig.ok_or_else(|| missing(".ir.sig"))?;
                (
                    vec![olean, sig, ir],
                    vec![olean, sig],
                    vec![olean, server, private, sig, ir],
                )
            } else {
                (
                    vec![olean, ir],
                    vec![olean],
                    vec![olean, ir, server, private],
                )
            }
        } else {
            (vec![olean], vec![olean], vec![olean])
        };
        Ok(ExportInfo {
            arts: leaf(&format!("{name}:importArts"), &[olean]),
            meta_arts: leaf(&format!("{name}:importArts (meta)"), &meta),
            ir_sig_arts: leaf(&format!("{name}:importArts (leanir)"), &ir_sig),
            all_arts: leaf(&format!("{name}:importAllArts"), &all),
            trans: info.trans.clone(),
            meta_trans: info.meta_trans.clone(),
            all_trans: info.all_trans.clone(),
            legacy_trans: info.legacy_trans.clone(),
            ir_sig_trans: info.ir_sig_trans.clone(),
            recorded: info.recorded,
        })
    }

    /// Mark that the module of this information has a recorded trace, so
    /// that its importers are recorded too.
    #[must_use]
    pub fn recorded(mut self) -> ExportInfo {
        self.recorded = true;
        self
    }
}

/// The import traces of a module (`ModuleImportInfo`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportInfo {
    /// `imports`: the input of the module trace.
    pub(crate) trace: BuildTrace,
    trans: BuildTrace,
    meta_trans: BuildTrace,
    all_trans: BuildTrace,
    legacy_trans: BuildTrace,
    /// `imports (leanir)`: an input of the trace of a module file from
    /// v4.38.
    pub(crate) ir_sig: BuildTrace,
    ir_sig_trans: BuildTrace,
    /// Whether an import has a recorded trace.
    pub(crate) recorded: bool,
}

/// An import of a module and the export information of the workspace
/// module that it names.
///
/// Lake skips an import that names no workspace module, such as `Init`.
#[derive(Debug, Clone, Copy)]
pub struct ResolvedImport<'a> {
    /// The import as the header has it.
    pub import: &'a Import,
    /// The export information of the imported module.
    pub export: &'a ExportInfo,
}

impl ImportInfo {
    /// `ModuleImportInfo.nil` with each import added in order.
    ///
    /// From v4.38, Lake adds a plain import of a module file with
    /// `addElabImport`. Without `compiler.postponeCompile`, this gives the
    /// same `imports` and transitive traces as `addImport`.
    pub fn new(name: &Name, is_module: bool, imports: &[ResolvedImport<'_>]) -> ImportInfo {
        let mut info = ImportInfo::nil(name);
        for imp in imports {
            info.add(!is_module, imp.import, imp.export);
        }
        info
    }

    fn nil(name: &Name) -> ImportInfo {
        ImportInfo {
            trace: BuildTrace::nil("imports"),
            trans: BuildTrace::nil(format!("{name} transitive imports (public)")),
            meta_trans: BuildTrace::nil(format!("{name} transitive imports (meta)")),
            all_trans: BuildTrace::nil(format!("{name} transitive imports (all)")),
            legacy_trans: BuildTrace::nil(format!("{name} transitive imports (legacy)")),
            ir_sig: BuildTrace::nil("imports (leanir)"),
            ir_sig_trans: BuildTrace::nil(format!("{name} transitive imports (leanir)")),
            recorded: false,
        }
    }

    /// `ModuleImportInfo.addImport`.
    fn add(&mut self, non_module: bool, imp: &Import, exp: &ExportInfo) {
        let mix2 = |t: &BuildTrace, a: &BuildTrace, b: &BuildTrace| {
            t.clone().mix(a.clone()).mix(b.clone())
        };
        let trans2 =
            |t: &BuildTrace, a: &BuildTrace, b: &BuildTrace| mix2(t, a, b).without_inputs();
        self.recorded |= exp.recorded;
        let (trans, arts) = if non_module {
            (&exp.legacy_trans, &exp.all_arts)
        } else if imp.import_all {
            (&exp.all_trans, &exp.all_arts)
        } else if imp.is_meta {
            (&exp.meta_trans, &exp.meta_arts)
        } else {
            (&exp.trans, &exp.arts)
        };
        self.trace = mix2(&self.trace, trans, arts);
        self.legacy_trans = trans2(&self.legacy_trans, &exp.legacy_trans, &exp.all_arts);
        self.all_trans = if imp.import_all {
            trans2(&self.all_trans, &exp.all_trans, &exp.all_arts)
        } else if imp.is_meta {
            trans2(&self.all_trans, &exp.meta_trans, &exp.meta_arts)
        } else {
            trans2(&self.all_trans, &exp.trans, &exp.arts)
        };
        self.meta_trans = trans2(&self.meta_trans, &exp.meta_trans, &exp.meta_arts);
        self.ir_sig = if non_module || imp.import_all {
            mix2(&self.ir_sig, &exp.all_trans, &exp.all_arts)
        } else {
            mix2(&self.ir_sig, &exp.ir_sig_trans, &exp.ir_sig_arts)
        };
        if imp.is_exported {
            self.trans = if imp.is_meta {
                trans2(&self.trans, &exp.meta_trans, &exp.meta_arts)
            } else {
                trans2(&self.trans, &exp.trans, &exp.arts)
            };
            self.ir_sig_trans = trans2(&self.ir_sig_trans, &exp.ir_sig_trans, &exp.ir_sig_arts);
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_module_file_has_all_its_artifacts() {
        let outputs = json!({
            "rs": "0000000000000005.ir.sig",
            "r": "0000000000000004.ir",
            "o": ["0000000000000001.olean", "0000000000000002.olean.server",
                  "0000000000000003.olean.private"],
            "m": true,
            "i": "0000000000000006.ilean",
            "c": "0000000000000007.c"
        });
        let arts = ModuleArtifacts::from_outputs(&outputs).unwrap();
        assert!(arts.is_module);
        assert_eq!(arts.olean, Hash(1));
        assert_eq!(arts.ir_sig, Some(Hash(5)));
        let name = Name::parse("A");
        let info = ImportInfo::new(&name, true, &[]);
        let exp = ExportInfo::new(Epoch::V4_36, &name, &info, &arts, false).unwrap();
        assert_eq!(exp.arts.hash, Hash::NIL.mix(Hash(1)));
        assert_eq!(exp.all_arts.caption, "A:importAllArts");
        let mut no_sig = arts.clone();
        no_sig.ir_sig = None;
        assert!(ExportInfo::new(Epoch::V4_32, &name, &info, &no_sig, false).is_ok());
        assert_eq!(
            ExportInfo::new(Epoch::V4_38, &name, &info, &no_sig, false),
            Err(Unknown::MissingArtifact("A: .ir.sig".into()))
        );
        assert_eq!(
            ExportInfo::new(Epoch::V4_36, &name, &info, &arts, true),
            Err(Unknown::PostponeCompile("A".into()))
        );
    }
}
