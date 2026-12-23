//! Compute module traces and compare them with the traces that Lake wrote.
//!
//! The fixtures in `tests/fixtures/lake/<tag>` come from `lake build` with
//! each Lake tag in `TAGS` on a GitHub runner, in the folder of
//! `root.txt`:
//!
//! - `dep`: a module file with no imports.
//! - `pmod`: `public import`, `meta import`, `import all`, a private
//!   import, files with no `module`, a name that needs `«»`, many
//!   `leanOptions`, `moreLeanArgs` and `weakLeanArgs` of the package and of
//!   a library, `platformIndependent`, `precompileModules`, a source with
//!   CRLF line ends and the path package `dep`.
//! - `lfile`: a `lakefile.lean` with custom targets in `extraDepTargets`.
//!
//! `names.txt` has the output of a Lean program: `Name.hash`, and the order
//! of a `NameMap` of options.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use zan_imports::Name;
use zan_trace::{
    Epoch, ExportInfo, ExtraDep, ImportInfo, LeanOptions, ModuleArtifacts, ModuleInput,
    OptionValue, Outcome, ResolvedImport, Toolchain, TraceFile, Unknown, module_trace, name_hash,
    recorded_extra_dep,
};

const TAGS: [&str; 12] = [
    "v4.32.0",
    "v4.32.1",
    "v4.32.2",
    "v4.33.0",
    "v4.33.1",
    "v4.34.0",
    "v4.34.1",
    "v4.35.0",
    "v4.36.0",
    "v4.37.0",
    "v4.37.1",
    "v4.38.0-rc2",
];

fn fixture(tag: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/lake")
        .join(tag)
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// One module of the fixtures, in an order where imports come first.
struct Module {
    project: &'static str,
    name: &'static str,
    file: &'static str,
    library: &'static str,
}

const MODULES: &[Module] = &[
    m("dep", "Dep", "Dep", "Dep"),
    m("pmod", "Pmod.A", "Pmod/A", "Pmod"),
    m("pmod", "Pmod.B", "Pmod/B", "Pmod"),
    m("pmod", "Pmod.C", "Pmod/C", "Pmod"),
    m("pmod", "Pmod", "Pmod", "Pmod"),
    m("pmod", "Pmod.D", "Pmod/D", "Pmod"),
    m("pmod", "Pmod.E", "Pmod/E", "Pmod"),
    m("pmod", "Pmod.«my-mod»", "Pmod/my-mod", "Pmod"),
    m("pmod", "Plain", "Plain", "Plain"),
    m("pmod", "Plat", "Plat", "Plat"),
    m("pmod", "Pre", "Pre", "Pre"),
    m("pmod", "UsePre", "UsePre", "UsePre"),
    m("pmod", "Crlf", "Crlf", "Crlf"),
    m("lfile", "Lf", "Lf", "Lf"),
    m("lfile", "Lg", "Lg", "Lg"),
];

const fn m(
    project: &'static str,
    name: &'static str,
    file: &'static str,
    library: &'static str,
) -> Module {
    Module {
        project,
        name,
        file,
        library,
    }
}

fn options(project: &str) -> LeanOptions {
    use OptionValue::{Bool, Nat, Str};
    let list: Vec<(&str, OptionValue)> = match project {
        "pmod" => vec![
            ("autoImplicit", Bool(false)),
            ("relaxedAutoImplicit", Bool(false)),
            ("pp.unicode.fun", Bool(true)),
            ("pp.proofs", Bool(true)),
            ("pp.oneline", Bool(false)),
            ("pp.mvars", Bool(true)),
            ("pp.fieldNotation.generalized", Bool(true)),
            ("pp.deepTerms.threshold", Nat(60)),
            ("trace.profiler.output", Str("⋯ \"x\"".to_owned())),
            ("linter.unusedVariables", Bool(false)),
            ("linter.missingDocs", Bool(false)),
            ("maxSynthPendingDepth", Nat(3)),
            ("synthInstance.maxHeartbeats", Nat(30000)),
            ("trace.Meta.synthInstance", Bool(false)),
            ("diagnostics.threshold", Nat(25)),
        ],
        "lfile" => vec![("autoImplicit", Bool(false)), ("pp.all", Bool(true))],
        _ => vec![],
    };
    let mut options = LeanOptions::new();
    for (name, value) in list {
        options.insert(Name::parse(name), value);
    }
    options
}

fn lean_args(project: &str, library: &str) -> Vec<String> {
    let args: &[&str] = match (project, library) {
        ("pmod", "Crlf") => &["-DmaxHeartbeats=400000", "-DmaxRecDepth=700"],
        ("pmod", _) => &["-DmaxHeartbeats=400000"],
        ("lfile", _) => &["-DmaxHeartbeats=300000"],
        _ => &[],
    };
    args.iter().map(|&a| a.to_owned()).collect()
}

/// The values that each tag gives for the fixtures.
struct Tag {
    epoch: Epoch,
    root: String,
    toolchain: Toolchain,
}

fn tag(tag: &str) -> Tag {
    let dir = fixture(tag);
    let root = read(&dir.join("root.txt"));
    let root = root.trim().strip_prefix("src=").unwrap().to_owned();
    let version = tag.strip_prefix('v').unwrap();
    Tag {
        epoch: Epoch::for_tag(tag).unwrap(),
        root,
        toolchain: Toolchain {
            version_core: version.split('-').next().unwrap().to_owned(),
            githash: read(&dir.join("lean-githash.txt")).trim().to_owned(),
        },
    }
}

/// Compute the trace of each module from its source, its options and the
/// traces of its imports, as `lake build` does.
fn compute(tag_name: &str) -> Vec<(&'static Module, TraceFile, Outcome)> {
    let t = tag(tag_name);
    let dir = fixture(tag_name);
    let mut exports: HashMap<Name, ExportInfo> = HashMap::new();
    let mut results = Vec::new();
    for module in MODULES {
        let name = Name::parse(module.name);
        let base = dir.join(module.project).join(module.file);
        let source = std::fs::read(base.with_extension("lean")).unwrap();
        let header = zan_imports::parse(std::str::from_utf8(&source).unwrap()).unwrap();
        let file = TraceFile::parse(read(&base.with_extension("trace")).as_bytes()).unwrap();
        let resolved: Vec<ResolvedImport<'_>> = header
            .imports
            .iter()
            .filter_map(|import| {
                let export = exports.get(&import.module)?;
                Some(ResolvedImport { import, export })
            })
            .collect();
        let info = ImportInfo::new(&name, header.is_module, &resolved);
        let options = options(module.project);
        let more_args = lean_args(module.project, module.library);
        let source_path = format!("{}/{}/{}.lean", t.root, module.project, module.file);
        let package = Name::parse(module.project);
        let library = Name::parse(module.library);
        let input = ModuleInput {
            name: &name,
            source_path: &source_path,
            source: &source,
            is_module: header.is_module,
            imports: &info,
            package: &package,
            package_id: Some(module.project),
            library: &library,
            extra_dep: if module.project == "lfile" {
                ExtraDep::Recorded(recorded_extra_dep(t.epoch, &file).unwrap())
            } else {
                ExtraDep::Plain
            },
            options: &options,
            lean_args: &more_args,
            platform_independent: match module.library {
                "Plain" => Some(true),
                "Plat" => Some(false),
                _ => None,
            },
            platform_target: Some("x86_64-unknown-linux-gnu"),
            native_libs: (module.name == "UsePre").then_some("import dynlibs: Pre"),
            toolchain: &t.toolchain,
        };
        let outcome = module_trace(t.epoch, &input);
        let arts = ModuleArtifacts::from_outputs(file.outputs.as_ref().unwrap()).unwrap();
        let mut export = ExportInfo::new(t.epoch, &name, &info, &arts, false).unwrap();
        if matches!(outcome, Outcome::Recorded(_)) {
            export = export.recorded();
        }
        exports.insert(name, export);
        results.push((module, file, outcome));
    }
    results
}

#[test]
fn computed_traces_are_the_traces_that_lake_wrote() {
    for tag_name in TAGS {
        for (module, file, outcome) in compute(tag_name) {
            let at = format!("{tag_name} {}", module.name);
            let recorded = matches!(outcome, Outcome::Recorded(_));
            let trace = match (module.name, outcome) {
                ("UsePre", outcome) => {
                    assert!(
                        matches!(outcome, Outcome::Unknown(Unknown::NativeLibs(_))),
                        "{at}: {outcome:?}"
                    );
                    continue;
                }
                // Lf and Lg depend on a custom target, so they must be
                // recorded, and the others must be known.
                (name, Outcome::Recorded(trace) | Outcome::Known(trace))
                    if matches!(name, "Lf" | "Lg") == recorded =>
                {
                    trace
                }
                (_, outcome) => panic!("{at}: {outcome:?}"),
            };
            assert_eq!(trace.to_inputs(), file.inputs, "{at}");
            assert_eq!(trace.hash, file.dep_hash, "{at}");
        }
    }
}

#[test]
fn an_untested_tag_has_no_epoch() {
    assert_eq!(Epoch::for_tag("v4.37.2"), None);
    assert!(Epoch::tested_tags().eq(TAGS));
}

/// The lines of `names.txt` that start with `kind`, without the kind.
fn lines(tag: &str, kind: &str) -> Vec<String> {
    read(&fixture(tag).join("names.txt"))
        .lines()
        .filter_map(|l| l.strip_prefix(kind)?.strip_prefix(' ').map(str::to_owned))
        .collect()
}

#[test]
fn name_hashes_are_the_hashes_of_lean() {
    for tag in TAGS {
        let hashes = lines(tag, "hash");
        assert!(hashes.len() > 40, "{tag}");
        for line in hashes {
            let (hash, text) = line.split_once(' ').unwrap();
            let name = Name::parse(text);
            assert_eq!(name.to_string(), text, "{tag}");
            assert_eq!(
                name_hash(&name),
                hash.parse::<u64>().unwrap(),
                "{tag} {text}"
            );
        }
    }
}

#[test]
fn options_come_in_the_order_of_lean() {
    for tag in TAGS {
        let order = lines(tag, "order");
        assert!(order.len() > 40, "{tag}");
        let mut options = LeanOptions::new();
        // Insert in the order of the hash lines, as the Lean program does.
        for line in lines(tag, "hash") {
            let (_, text) = line.split_once(' ').unwrap();
            options.insert(Name::parse(text), OptionValue::Bool(true));
        }
        let ours: Vec<String> = options
            .iter()
            .map(|(n, v)| format!("-D{n}={}", v.cli_value()))
            .collect();
        assert_eq!(ours, order, "{tag}");

        let mut values = LeanOptions::new();
        values.insert(Name::parse("s"), OptionValue::Str("⋯ \"x\"".into()));
        values.insert(
            Name::parse("n"),
            OptionValue::Nat(12_345_678_901_234_567_890_123),
        );
        values.insert(Name::parse("t"), OptionValue::Bool(false));
        values.insert(Name::parse("s"), OptionValue::Str("second".into()));
        let ours: Vec<String> = values
            .iter()
            .map(|(n, v)| format!("-D{n}={}", v.cli_value()))
            .collect();
        assert_eq!(ours, lines(tag, "value"), "{tag}");
    }
}
