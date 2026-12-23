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

/// The captions of the traces of [`ExportInfo`] after the module name, in
/// the order of the fields.
const CAPTIONS: [&str; 9] = [
    ":importArts",
    ":importArts (meta)",
    ":importArts (leanir)",
    ":importAllArts",
    " transitive imports (public)",
    " transitive imports (meta)",
    " transitive imports (all)",
    " transitive imports (legacy)",
    " transitive imports (leanir)",
];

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

    /// The hashes of the nine traces, and whether the module is recorded,
    /// for the trace index. `None` if a trace has inputs or a caption that
    /// [`ExportInfo::from_hashes`] does not give back.
    pub(crate) fn hashes(&self, name: &Name) -> Option<([Hash; 9], bool)> {
        let name = name.to_string();
        let same = self.parts().iter().zip(CAPTIONS).all(|(t, what)| {
            t.inputs.is_empty() && t.caption.strip_prefix(name.as_str()) == Some(what)
        });
        same.then(|| (self.parts().map(|t| t.hash), self.recorded))
    }

    /// The export information of the module `name` from the hashes that
    /// [`ExportInfo::hashes`] gives.
    pub(crate) fn from_hashes(name: &Name, hashes: [Hash; 9], recorded: bool) -> ExportInfo {
        let [
            arts,
            meta_arts,
            ir_sig_arts,
            all_arts,
            trans,
            meta_trans,
            all_trans,
            legacy,
            ir_sig,
        ] = hashes;
        let name = name.to_string();
        let t = |hash: Hash, i: usize| BuildTrace::of_hash(hash, format!("{name}{}", CAPTIONS[i]));
        ExportInfo {
            arts: t(arts, 0),
            meta_arts: t(meta_arts, 1),
            ir_sig_arts: t(ir_sig_arts, 2),
            all_arts: t(all_arts, 3),
            trans: t(trans, 4),
            meta_trans: t(meta_trans, 5),
            all_trans: t(all_trans, 6),
            legacy_trans: t(legacy, 7),
            ir_sig_trans: t(ir_sig, 8),
            recorded,
        }
    }

    /// The nine traces, in the order of the fields.
    fn parts(&self) -> [&BuildTrace; 9] {
        let ExportInfo {
            arts,
            meta_arts,
            ir_sig_arts,
            all_arts,
            trans,
            meta_trans,
            all_trans,
            legacy_trans,
            ir_sig_trans,
            recorded: _,
        } = self;
        [
            arts,
            meta_arts,
            ir_sig_arts,
            all_arts,
            trans,
            meta_trans,
            all_trans,
            legacy_trans,
            ir_sig_trans,
        ]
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
    ///
    /// Lake writes `t.mix a |>.mix b`, and for a transitive trace also
    /// `.withoutInputs`. zan changes `t` in place: a copy of `t` for each
    /// import makes the work grow with the square of the number of imports,
    /// and a root module such as `Mathlib` has thousands. The result is the
    /// same for any `a` and `b`, with or without inputs of their own.
    fn add(&mut self, non_module: bool, imp: &Import, exp: &ExportInfo) {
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
        mix2(&mut self.trace, trans, arts);
        trans2(&mut self.legacy_trans, &exp.legacy_trans, &exp.all_arts);
        if imp.import_all {
            trans2(&mut self.all_trans, &exp.all_trans, &exp.all_arts);
        } else if imp.is_meta {
            trans2(&mut self.all_trans, &exp.meta_trans, &exp.meta_arts);
        } else {
            trans2(&mut self.all_trans, &exp.trans, &exp.arts);
        }
        trans2(&mut self.meta_trans, &exp.meta_trans, &exp.meta_arts);
        if non_module || imp.import_all {
            mix2(&mut self.ir_sig, &exp.all_trans, &exp.all_arts);
        } else {
            mix2(&mut self.ir_sig, &exp.ir_sig_trans, &exp.ir_sig_arts);
        }
        if imp.is_exported {
            if imp.is_meta {
                trans2(&mut self.trans, &exp.meta_trans, &exp.meta_arts);
            } else {
                trans2(&mut self.trans, &exp.trans, &exp.arts);
            }
            trans2(&mut self.ir_sig_trans, &exp.ir_sig_trans, &exp.ir_sig_arts);
        }
    }
}

/// `t.mix a |>.mix b`, in place.
fn mix2(t: &mut BuildTrace, a: &BuildTrace, b: &BuildTrace) {
    t.hash = t.hash.mix(a.hash).mix(b.hash);
    t.inputs.push(a.clone());
    t.inputs.push(b.clone());
}

/// `(t.mix a |>.mix b).withoutInputs`, in place: the caption of `t` stays.
fn trans2(t: &mut BuildTrace, a: &BuildTrace, b: &BuildTrace) {
    t.hash = t.hash.mix(a.hash).mix(b.hash);
    t.inputs.clear();
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// `ModuleImportInfo.addImport` as Lake writes it, with a new trace
    /// for each step: the code before zan changed the traces in place.
    fn lake_add(info: &ImportInfo, non_module: bool, imp: &Import, exp: &ExportInfo) -> ImportInfo {
        let mix2 = |t: &BuildTrace, a: &BuildTrace, b: &BuildTrace| {
            t.clone().mix(a.clone()).mix(b.clone())
        };
        let trans2 =
            |t: &BuildTrace, a: &BuildTrace, b: &BuildTrace| mix2(t, a, b).without_inputs();
        let mut new = info.clone();
        new.recorded |= exp.recorded;
        let (trans, arts) = if non_module {
            (&exp.legacy_trans, &exp.all_arts)
        } else if imp.import_all {
            (&exp.all_trans, &exp.all_arts)
        } else if imp.is_meta {
            (&exp.meta_trans, &exp.meta_arts)
        } else {
            (&exp.trans, &exp.arts)
        };
        new.trace = mix2(&info.trace, trans, arts);
        new.legacy_trans = trans2(&info.legacy_trans, &exp.legacy_trans, &exp.all_arts);
        new.all_trans = if imp.import_all {
            trans2(&info.all_trans, &exp.all_trans, &exp.all_arts)
        } else if imp.is_meta {
            trans2(&info.all_trans, &exp.meta_trans, &exp.meta_arts)
        } else {
            trans2(&info.all_trans, &exp.trans, &exp.arts)
        };
        new.meta_trans = trans2(&info.meta_trans, &exp.meta_trans, &exp.meta_arts);
        new.ir_sig = if non_module || imp.import_all {
            mix2(&info.ir_sig, &exp.all_trans, &exp.all_arts)
        } else {
            mix2(&info.ir_sig, &exp.ir_sig_trans, &exp.ir_sig_arts)
        };
        if imp.is_exported {
            new.trans = if imp.is_meta {
                trans2(&info.trans, &exp.meta_trans, &exp.meta_arts)
            } else {
                trans2(&info.trans, &exp.trans, &exp.arts)
            };
            new.ir_sig_trans = trans2(&info.ir_sig_trans, &exp.ir_sig_trans, &exp.ir_sig_arts);
        }
        new
    }

    /// A small xorshift generator, so that the test needs no crate.
    struct Rng(u64);

    impl Rng {
        fn step(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn flip(&mut self) -> bool {
            self.step() & 1 == 1
        }

        /// A trace, often with inputs of its own, down to `depth`.
        fn trace(&mut self, depth: u32) -> BuildTrace {
            let mut t = BuildTrace::of_hash(Hash(self.step()), format!("t{}", self.step() % 100));
            if depth > 0 {
                for _ in 0..self.step() % 3 {
                    t = t.mix(self.trace(depth - 1));
                }
            }
            t
        }

        fn export(&mut self) -> ExportInfo {
            ExportInfo {
                arts: self.trace(2),
                meta_arts: self.trace(2),
                ir_sig_arts: self.trace(2),
                all_arts: self.trace(2),
                trans: self.trace(2),
                meta_trans: self.trace(2),
                all_trans: self.trace(2),
                legacy_trans: self.trace(2),
                ir_sig_trans: self.trace(2),
                recorded: self.step().is_multiple_of(5),
            }
        }
    }

    /// Real export information has leaves only, but the in-place code must
    /// give Lake's result for any traces.
    #[test]
    fn imports_mixed_in_place_give_the_traces_of_lake() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let name = Name::parse("A.B");
        for _ in 0..200 {
            let non_module = rng.flip();
            let count = rng.step() % 12;
            let exports: Vec<ExportInfo> = (0..count).map(|_| rng.export()).collect();
            let imports: Vec<Import> = (0..count)
                .map(|i| Import {
                    module: Name::parse(&format!("M{i}")),
                    import_all: rng.flip(),
                    is_exported: rng.flip(),
                    is_meta: rng.flip(),
                })
                .collect();
            let resolved: Vec<ResolvedImport<'_>> = imports
                .iter()
                .zip(&exports)
                .map(|(import, export)| ResolvedImport { import, export })
                .collect();
            let mut lake = ImportInfo::nil(&name);
            for r in &resolved {
                lake = lake_add(&lake, non_module, r.import, r.export);
            }
            assert_eq!(ImportInfo::new(&name, !non_module, &resolved), lake);
        }
    }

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
