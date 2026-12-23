//! The traces of all modules of a workspace, compared with the traces that
//! Lake wrote.
//!
//! The sources are `Glob`, `LeanLibConfig.isBuildableModule`,
//! `Package.findModule?`, `Workspace.findModules`,
//! `Module.recComputePrecompileImports` and `Module.fetchImportLibs` in
//! `src/lake/Lake` of each tag.
//!
//! Lake finds the module of an import by its name only. In each package,
//! the last library that can build the module has it. An import that no
//! package has, such as `Init`, does not enter the trace. zan gives
//! [`Unknown::Ambiguous`] if more than one package has the module: Lake
//! then compares the modules of the packages before it takes the first.
//!
//! A module is known only if each import is the same as its trace on the
//! disk. If Lake builds an import again, the artifacts of the import can
//! change, and so can the trace of the module.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};

use zan_imports::{Header, Name, Part};

use crate::epoch::Epoch;
use crate::file::{Input, InputValue, TraceFile};
use crate::import::{ExportInfo, ImportInfo, ModuleArtifacts, ResolvedImport};
use crate::module::{
    ExtraDep, ModuleInput, Outcome, Toolchain, Unknown, module_trace, postpones_compile,
    recorded_extra_dep,
};
use crate::options::LeanOptions;
use crate::tree::BuildTrace;

/// A module glob of a library (`Glob`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Glob {
    /// The module, written `A.B`.
    One(Name),
    /// The modules under it, written `A.B.+`.
    Submodules(Name),
    /// The module and the modules under it, written `A.B.*`.
    AndSubmodules(Name),
}

impl Glob {
    /// `Glob.matches`.
    pub fn matches(&self, module: &Name) -> bool {
        match self {
            Glob::One(n) => n == module,
            Glob::Submodules(n) => is_prefix(n, module) && n != module,
            Glob::AndSubmodules(n) => is_prefix(n, module),
        }
    }

    /// `Glob.forEachModuleIn`: the modules of the glob in the source
    /// directory. A directory that cannot be read gives no modules.
    fn modules(&self, src_dir: &Path, out: &mut Vec<Name>) {
        match self {
            Glob::One(n) => out.push(n.clone()),
            Glob::Submodules(n) => walk(&module_path(src_dir, n, None), n, out),
            Glob::AndSubmodules(n) => {
                out.push(n.clone());
                walk(&module_path(src_dir, n, None), n, out);
            }
        }
    }
}

/// A library of a package, with the settings that enter the traces of its
/// modules.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone)]
pub struct Library {
    /// The library name.
    pub name: Name,
    /// The source directory: the package directory, then the `srcDir` of
    /// the package, then the `srcDir` of the library.
    pub src_dir: PathBuf,
    /// `roots`.
    pub roots: Vec<Name>,
    /// `globs`. Lake makes it `roots` if the configuration has no globs.
    pub globs: Vec<Glob>,
    /// `LeanLib.leanOptions`.
    pub options: LeanOptions,
    /// `LeanLib.leanArgs`.
    pub lean_args: Vec<String>,
    /// `LeanLib.platformIndependent`.
    pub platform_independent: Option<bool>,
    /// `LeanLib.precompileImports`: `precompileModules` of the package or
    /// the library, or `precompileImports` of the package or the library.
    pub precompile_imports: bool,
    /// `LeanLib.shouldPrecompile`: `precompileModules` of the package or
    /// the library, or `precompileLibrary` of the library.
    pub should_precompile: bool,
    /// The `dynlibs` and `plugins` of the package and the library, if
    /// there are any.
    pub native_libs: Option<String>,
    /// The `extraDepTargets` of the package or the library, or the `needs`
    /// of the library, if there are any. The trace then takes the
    /// `extraDep` subtree from the trace on the disk.
    pub custom_deps: Option<String>,
    /// A value of the configuration that zan does not compute.
    pub unknown: Option<String>,
}

impl Library {
    /// `LeanLibConfig.isBuildableModule`.
    pub fn is_buildable(&self, module: &Name) -> bool {
        self.globs.iter().any(|g| g.matches(module))
            || self
                .roots
                .iter()
                .any(|r| is_prefix(r, module) && self.globs.iter().any(|g| g.matches(r)))
    }
}

/// A package of the workspace.
#[derive(Debug, Clone)]
pub struct Package {
    /// `Package.baseName`.
    pub name: Name,
    /// `Package.id?`.
    pub id: Option<String>,
    /// The directory of the `.olean` and `.trace` files: the package
    /// directory, then `buildDir`, then `leanLibDir`.
    pub lib_dir: PathBuf,
    /// The libraries, in the order of the configuration.
    pub libs: Vec<Library>,
    /// Whether the package has `extern_lib` targets.
    pub extern_libs: bool,
}

/// The packages of a workspace and the toolchain.
#[derive(Debug, Clone)]
pub struct Workspace {
    /// The packages, in the order of Lake.
    pub packages: Vec<Package>,
    /// The tag of the toolchain, such as `v4.37.0`.
    pub tag: String,
    /// The toolchain part of the traces.
    pub toolchain: Toolchain,
    /// `System.Platform.target` of the toolchain, if it is known.
    pub platform_target: Option<String>,
}

/// The first place where a computed trace and the trace on the disk are
/// not the same.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Difference {
    /// The captions from the top of the trace to the input that differs.
    pub path: Vec<String>,
    /// What zan computed.
    pub ours: String,
    /// What the trace on the disk has.
    pub disk: String,
}

impl fmt::Display for Difference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.path.is_empty() {
            f.write_str("(top)")?;
        } else {
            f.write_str(&self.path.join(" > "))?;
        }
        write!(f, ": zan {}, disk {}", self.ours, self.disk)
    }
}

/// How the computed trace of a module compares with the trace on the disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Class {
    /// The same `depHash` and the same input tree. Only the caption of the
    /// source file can be different, because the workspace can move.
    SameTree,
    /// The same `depHash`. The trace on the disk has no input tree, as in a
    /// trace from a cache.
    SameDepHash,
    /// The trace differs.
    Differs(Difference),
    /// zan cannot know the trace.
    Unknown(Unknown),
    /// The trace takes the subtree of a custom target from the trace on the
    /// disk, so it does not tell if the module is up to date. The value is
    /// the first difference, if there is one.
    Recorded(Option<Difference>),
    /// There is no trace on the disk.
    NoTrace,
}

/// The result for one module.
#[derive(Debug, Clone)]
pub struct Report {
    /// The module name.
    pub module: Name,
    /// The package of the module, if exactly one package has it.
    pub package: Option<Name>,
    /// The library of the module, if exactly one package has it.
    pub library: Option<Name>,
    /// The `.trace` file of the module.
    pub trace: Option<PathBuf>,
    /// The comparison.
    pub class: Class,
}

/// Compute the trace of each module of the libraries of the workspace and
/// of their imports, and compare it with the trace on the disk.
///
/// The reports come in the order of the packages, then of the names.
///
/// The function compares traces only. It does not check that the `.olean`
/// and other artifacts are on the disk, or that they have the hashes of the
/// trace. So [`Class::SameTree`] alone does not mean "up to date": a build
/// plan must also check the artifacts.
pub fn trace_workspace(ws: &Workspace) -> Vec<Report> {
    let nodes = graph(ws);
    let epoch = Epoch::for_tag(&ws.tag);
    let mut done: Vec<Option<Done>> = vec![None; nodes.len()];
    for id in order(&nodes) {
        done[id] = Some(evaluate(ws, epoch, &nodes, id, &done));
    }
    let mut reports: Vec<(usize, Report)> = nodes
        .iter()
        .zip(done)
        .map(|(node, d)| {
            let class = match d {
                Some(d) => d.class,
                None => Class::Unknown(Unknown::Cycle(node.name.to_string())),
            };
            let owner = node
                .owner
                .map(|(p, l)| (p, &ws.packages[p], &ws.packages[p].libs[l]));
            let report = Report {
                module: node.name.clone(),
                package: owner.map(|(_, p, _)| p.name.clone()),
                library: owner.map(|(_, _, l)| l.name.clone()),
                trace: owner.map(|(_, p, _)| module_path(&p.lib_dir, &node.name, Some("trace"))),
                class,
            };
            (owner.map_or(usize::MAX, |(p, _, _)| p), report)
        })
        .collect();
    reports.sort_by(|(a, x), (b, y)| {
        a.cmp(b)
            .then_with(|| x.module.to_string().cmp(&y.module.to_string()))
    });
    reports.into_iter().map(|(_, r)| r).collect()
}

/// A module of the workspace.
#[derive(Debug)]
struct Node {
    name: Name,
    /// The package and the library, if exactly one package has the module.
    owner: Option<(usize, usize)>,
    /// A reason why the trace cannot be known that comes before the trace.
    problem: Option<Unknown>,
    source: Vec<u8>,
    source_path: String,
    header: Header,
    /// For each import of the header, the module of the workspace that it
    /// names.
    imports: Vec<Option<usize>>,
}

/// What an importer needs to know of a module.
#[derive(Debug, Clone)]
struct Done {
    class: Class,
    /// The export information, or why the importers are unknown.
    export: Result<ExportInfo, String>,
    /// Whether the module or one of its imports is precompiled, so that
    /// the dynamic library enters the traces of the importers.
    native: bool,
}

/// `Workspace.findModules`: for each package that has the module, the
/// package and the last library that can build it.
fn find(ws: &Workspace, module: &Name) -> Vec<(usize, usize)> {
    ws.packages
        .iter()
        .enumerate()
        .filter_map(|(p, pkg)| {
            let l = pkg.libs.iter().rposition(|lib| lib.is_buildable(module))?;
            Some((p, l))
        })
        .collect()
}

/// The modules of the libraries and all their imports in the workspace.
fn graph(ws: &Workspace) -> Vec<Node> {
    let mut ids: HashMap<Name, usize> = HashMap::new();
    let mut nodes: Vec<Node> = Vec::new();
    let mut queue = VecDeque::new();
    for (p, pkg) in ws.packages.iter().enumerate() {
        for (l, lib) in pkg.libs.iter().enumerate() {
            let mut names = Vec::new();
            for glob in &lib.globs {
                glob.modules(&lib.src_dir, &mut names);
            }
            for name in names {
                let id = intern(ws, &mut ids, &mut nodes, &mut queue, name);
                let node = &mut nodes[id];
                if let Some((op, ol)) = node.owner.filter(|&o| o != (p, l)) {
                    let other = &ws.packages[op].libs[ol].name;
                    let why =
                        Unknown::Ambiguous(format!("two libraries: {other} and {}", lib.name));
                    node.problem.get_or_insert(why);
                }
            }
        }
    }
    while let Some(id) = queue.pop_front() {
        load(ws, &mut nodes[id]);
        let names: Vec<Name> = nodes[id]
            .header
            .imports
            .iter()
            .map(|i| i.module.clone())
            .collect();
        let mut imports = Vec::with_capacity(names.len());
        for name in names {
            if name == nodes[id].name {
                nodes[id].problem = Some(Unknown::ImportsItself(name.to_string()));
                imports.push(None);
            } else if find(ws, &name).is_empty() {
                imports.push(None);
            } else {
                imports.push(Some(intern(ws, &mut ids, &mut nodes, &mut queue, name)));
            }
        }
        nodes[id].imports = imports;
    }
    nodes
}

/// The node of a module, made if it is new.
fn intern(
    ws: &Workspace,
    ids: &mut HashMap<Name, usize>,
    nodes: &mut Vec<Node>,
    queue: &mut VecDeque<usize>,
    name: Name,
) -> usize {
    if let Some(&id) = ids.get(&name) {
        return id;
    }
    let owners = find(ws, &name);
    let (owner, problem) = match owners.as_slice() {
        [one] => (Some(*one), None),
        many => {
            let names: Vec<String> = many
                .iter()
                .map(|(p, _)| ws.packages[*p].name.to_string())
                .collect();
            let what = if names.is_empty() {
                "no library".to_owned()
            } else {
                format!("the packages {}", names.join(", "))
            };
            (None, Some(Unknown::Ambiguous(what)))
        }
    };
    let id = nodes.len();
    nodes.push(Node {
        name: name.clone(),
        owner,
        problem,
        source: Vec::new(),
        source_path: String::new(),
        header: Header::default(),
        imports: Vec::new(),
    });
    ids.insert(name, id);
    queue.push_back(id);
    id
}

/// Read the source and the header of a module.
fn load(ws: &Workspace, node: &mut Node) {
    let Some((p, l)) = node.owner else {
        return;
    };
    let path = module_path(&ws.packages[p].libs[l].src_dir, &node.name, Some("lean"));
    node.source_path = path.to_string_lossy().into_owned();
    let Ok(source) = std::fs::read(&path) else {
        node.problem
            .get_or_insert(Unknown::MissingSource(node.source_path.clone()));
        return;
    };
    match std::str::from_utf8(&source) {
        Ok(text) => match zan_imports::parse(text) {
            Ok(header) => node.header = header,
            Err(e) => {
                let why = Unknown::Header(format!("{}:{e}", node.source_path));
                node.problem.get_or_insert(why);
            }
        },
        Err(_) => {
            node.problem
                .get_or_insert(Unknown::NotUtf8(node.source_path.clone()));
        }
    }
    node.source = source;
}

/// The modules with their imports first. A module in an import cycle, or
/// that imports one, is not in the order.
fn order(nodes: &[Node]) -> Vec<usize> {
    let mut waiting: Vec<usize> = nodes
        .iter()
        .map(|n| n.imports.iter().flatten().count())
        .collect();
    let mut importers: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    for (id, node) in nodes.iter().enumerate() {
        for &imp in node.imports.iter().flatten() {
            importers[imp].push(id);
        }
    }
    let mut ready: VecDeque<usize> = (0..nodes.len()).filter(|&i| waiting[i] == 0).collect();
    let mut out = Vec::with_capacity(nodes.len());
    while let Some(id) = ready.pop_front() {
        out.push(id);
        for &next in &importers[id] {
            waiting[next] -= 1;
            if waiting[next] == 0 {
                ready.push_back(next);
            }
        }
    }
    out
}

/// Compute and compare the trace of one module. Its imports are done.
fn evaluate(
    ws: &Workspace,
    epoch: Option<Epoch>,
    nodes: &[Node],
    id: usize,
    done: &[Option<Done>],
) -> Done {
    let node = &nodes[id];
    let imports = || {
        node.imports
            .iter()
            .flatten()
            .filter_map(|&i| done[i].as_ref())
    };
    let Some((p, l)) = node.owner else {
        let why = node
            .problem
            .clone()
            .unwrap_or(Unknown::Ambiguous(String::new()));
        return Done::unknown(why, imports().any(|d| d.native));
    };
    let pkg = &ws.packages[p];
    let lib = &pkg.libs[l];
    let native = lib.should_precompile || imports().any(|d| d.native);
    let path = module_path(&pkg.lib_dir, &node.name, Some("trace"));
    let file = match std::fs::read(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Done {
                class: Class::NoTrace,
                export: Err("has no trace".to_owned()),
                native,
            };
        }
        // A trace that is there but cannot be read, such as a directory,
        // is not a missing trace.
        Err(e) => {
            return Done::unknown(Unknown::Trace(format!("{}: {e}", path.display())), native);
        }
        Ok(bytes) => match TraceFile::parse(&bytes) {
            Ok(file) => file,
            Err(e) => {
                return Done::unknown(Unknown::Trace(format!("{}: {e}", path.display())), native);
            }
        },
    };
    let (class, info) = match compute(ws, epoch, nodes, id, (pkg, lib), &file, done) {
        Ok((Outcome::Known(t), info)) => (classify(true, &t, &file, &node.source_path), Some(info)),
        Ok((Outcome::Recorded(t), info)) => {
            (classify(false, &t, &file, &node.source_path), Some(info))
        }
        Ok((Outcome::Unknown(why), _)) | Err(why) => (Class::Unknown(why), None),
    };
    let export = match (&class, info, epoch) {
        (Class::SameTree | Class::SameDepHash | Class::Recorded(None), Some(info), Some(epoch)) => {
            export(
                epoch,
                node,
                lib,
                &info,
                &file,
                matches!(class, Class::Recorded(_)),
            )
        }
        (Class::Unknown(why), _, _) => Err(format!("is unknown ({})", why.kind())),
        _ => Err("differs from its trace".to_owned()),
    };
    Done {
        class,
        export,
        native,
    }
}

impl Done {
    fn unknown(why: Unknown, native: bool) -> Done {
        let export = Err(format!("is unknown ({})", why.kind()));
        Done {
            class: Class::Unknown(why),
            export,
            native,
        }
    }
}

/// The trace of a module whose trace file was read.
fn compute(
    ws: &Workspace,
    epoch: Option<Epoch>,
    nodes: &[Node],
    id: usize,
    (pkg, lib): (&Package, &Library),
    file: &TraceFile,
    done: &[Option<Done>],
) -> Result<(Outcome, ImportInfo), Unknown> {
    let node = &nodes[id];
    if let Some(why) = &node.problem {
        return Err(why.clone());
    }
    let epoch = epoch.ok_or_else(|| Unknown::UntestedLake(ws.tag.clone()))?;
    if let Some(what) = &lib.unknown {
        return Err(Unknown::Config(what.clone()));
    }
    let mut resolved = Vec::new();
    for (import, imp) in node.header.imports.iter().zip(&node.imports) {
        let Some(imp) = *imp else {
            continue;
        };
        let d = done[imp]
            .as_ref()
            .ok_or_else(|| Unknown::Cycle(nodes[imp].name.to_string()))?;
        let export = d
            .export
            .as_ref()
            .map_err(|why| Unknown::Import(format!("{} {why}", import.module)))?;
        resolved.push(ResolvedImport { import, export });
    }
    let native = native_libs(nodes, id, pkg, lib, done);
    let extra_dep = match &lib.custom_deps {
        None => ExtraDep::Plain,
        Some(what) => ExtraDep::Recorded(
            recorded_extra_dep(epoch, file).ok_or_else(|| Unknown::CustomTarget(what.clone()))?,
        ),
    };
    let info = ImportInfo::new(&node.name, node.header.is_module, &resolved);
    let input = ModuleInput {
        name: &node.name,
        source_path: &node.source_path,
        source: &node.source,
        is_module: node.header.is_module,
        imports: &info,
        package: &pkg.name,
        package_id: pkg.id.as_deref(),
        library: &lib.name,
        extra_dep,
        options: &lib.options,
        lean_args: &lib.lean_args,
        platform_independent: lib.platform_independent,
        platform_target: ws.platform_target.as_deref(),
        native_libs: native.as_deref(),
        toolchain: &ws.toolchain,
    };
    Ok((module_trace(epoch, &input), info))
}

/// The native libraries that can enter the trace of a module. zan does
/// not compute them, so any of them makes the trace unknown.
///
/// This is more than Lake takes: Lake does not load a module of the same
/// library unless the library sets `precompileModules`.
fn native_libs(
    nodes: &[Node],
    id: usize,
    pkg: &Package,
    lib: &Library,
    done: &[Option<Done>],
) -> Option<String> {
    if let Some(what) = &lib.native_libs {
        return Some(what.clone());
    }
    if lib.precompile_imports && pkg.extern_libs {
        return Some("package external libraries".to_owned());
    }
    let mut imports = nodes[id].imports.iter().flatten().copied().peekable();
    if lib.precompile_imports && imports.peek().is_some() {
        return Some(format!(
            "import dynlibs: {} precompiles its imports",
            lib.name
        ));
    }
    let imp = imports.find(|&i| done[i].as_ref().is_some_and(|d| d.native))?;
    Some(format!(
        "import dynlibs: {} or one of its imports is precompiled",
        nodes[imp].name
    ))
}

/// The export information of a module that is the same as its trace.
fn export(
    epoch: Epoch,
    node: &Node,
    lib: &Library,
    info: &ImportInfo,
    file: &TraceFile,
    recorded: bool,
) -> Result<ExportInfo, String> {
    let arts = file
        .outputs
        .as_ref()
        .and_then(ModuleArtifacts::from_outputs)
        .ok_or_else(|| "has no artifacts in its trace".to_owned())?;
    let export = ExportInfo::new(
        epoch,
        &node.name,
        info,
        &arts,
        postpones_compile(&lib.options),
    )
    .map_err(|why| format!("is unknown ({})", why.kind()))?;
    Ok(if recorded { export.recorded() } else { export })
}

/// Compare a computed trace with the trace on the disk.
fn classify(known: bool, ours: &BuildTrace, file: &TraceFile, source_path: &str) -> Class {
    let mut diff = None;
    if !file.inputs.is_empty() {
        diff = first_difference(
            &ours.to_inputs(),
            &file.inputs,
            source_path,
            &mut Vec::new(),
        );
    }
    if diff.is_none() && ours.hash != file.dep_hash {
        diff = Some(Difference {
            path: vec!["depHash".to_owned()],
            ours: ours.hash.to_string(),
            disk: file.dep_hash.to_string(),
        });
    }
    match diff {
        _ if !known => Class::Recorded(diff),
        Some(d) => Class::Differs(d),
        None if file.inputs.is_empty() => Class::SameDepHash,
        None => Class::SameTree,
    }
}

/// The first input that is not the same, in the order of the trees. The
/// caption of the source file can differ.
fn first_difference(
    ours: &[Input],
    disk: &[Input],
    source_path: &str,
    path: &mut Vec<String>,
) -> Option<Difference> {
    for i in 0..ours.len().max(disk.len()) {
        let (a, b) = match (ours.get(i), disk.get(i)) {
            (Some(a), Some(b)) => (a, b),
            (a, b) => {
                let say =
                    |x: Option<&Input>| x.map_or("no input".to_owned(), |x| x.caption.clone());
                return Some(Difference {
                    path: path.clone(),
                    ours: say(a),
                    disk: say(b),
                });
            }
        };
        if a.caption != b.caption && a.caption != source_path {
            return Some(Difference {
                path: path.clone(),
                ours: format!("{:?}", a.caption),
                disk: format!("{:?}", b.caption),
            });
        }
        path.push(a.caption.clone());
        match (&a.value, &b.value) {
            (InputValue::Hash(x), InputValue::Hash(y)) if x == y => {}
            (InputValue::Inputs(x), InputValue::Inputs(y)) => {
                if let Some(d) = first_difference(x, y, source_path, path) {
                    return Some(d);
                }
            }
            (x, y) => {
                return Some(Difference {
                    path: path.clone(),
                    ours: describe(x),
                    disk: describe(y),
                });
            }
        }
        path.pop();
    }
    None
}

fn describe(value: &InputValue) -> String {
    match value {
        InputValue::Hash(h) => h.to_string(),
        InputValue::Inputs(inputs) => format!("{} inputs", inputs.len()),
        InputValue::Other(v) => v.to_string(),
    }
}

/// `Name.isPrefixOf`.
fn is_prefix(prefix: &Name, name: &Name) -> bool {
    name.parts().starts_with(prefix.parts())
}

/// `modToFilePath`: the file of a module under a directory, with an
/// extension added to the last part.
fn module_path(base: &Path, module: &Name, ext: Option<&str>) -> PathBuf {
    let parts = module.parts();
    let mut path = base.to_path_buf();
    for (i, part) in parts.iter().enumerate() {
        let text = match part {
            Part::Str(s) | Part::Num(s) => s.as_str(),
        };
        match ext {
            Some(ext) if i + 1 == parts.len() => path.push(format!("{text}.{ext}")),
            _ => path.push(text),
        }
    }
    path
}

/// `Lean.forEachModuleInDir`: each `.lean` file under the directory, as a
/// module under `prefix`.
fn walk(dir: &Path, prefix: &Name, out: &mut Vec<Name>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(file_name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let mut name = prefix.clone();
        if path.is_dir() {
            name.push(Part::Str(file_name));
            walk(&path, &name, out);
        } else if path.extension().is_some_and(|e| e == "lean") {
            let stem = file_name.strip_suffix(".lean").unwrap_or(&file_name);
            name.push(Part::Str(stem.to_owned()));
            out.push(name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs_match_as_in_lake() {
        let a = Name::parse("A");
        let ab = Name::parse("A.B");
        assert!(Glob::One(a.clone()).matches(&a));
        assert!(!Glob::One(a.clone()).matches(&ab));
        assert!(!Glob::Submodules(a.clone()).matches(&a));
        assert!(Glob::Submodules(a.clone()).matches(&ab));
        assert!(Glob::AndSubmodules(a.clone()).matches(&a));
        assert!(Glob::AndSubmodules(a.clone()).matches(&ab));
        assert!(!Glob::AndSubmodules(ab.clone()).matches(&a));
    }

    #[test]
    fn a_module_path_adds_the_extension_to_the_last_part() {
        let name = Name::parse("A.«b.c»");
        assert_eq!(
            module_path(Path::new("/s"), &name, Some("lean")),
            Path::new("/s/A/b.c.lean")
        );
        assert_eq!(
            module_path(Path::new("/s"), &name, None),
            Path::new("/s/A/b.c")
        );
    }

    #[test]
    fn the_first_difference_names_the_input() {
        let ours = vec![
            Input::leaf("/a/A.lean", zan_hash::Hash(1)),
            Input::node("deps", vec![Input::leaf("x", zan_hash::Hash(2))]),
        ];
        let mut disk = ours.clone();
        disk[0].caption = "/b/A.lean".to_owned();
        assert_eq!(
            first_difference(&ours, &disk, "/a/A.lean", &mut Vec::new()),
            None
        );
        disk[1] = Input::node("deps", vec![Input::leaf("x", zan_hash::Hash(3))]);
        let d = first_difference(&ours, &disk, "/a/A.lean", &mut Vec::new()).unwrap();
        assert_eq!(d.path, ["deps", "x"]);
        assert_eq!(
            d.to_string(),
            format!(
                "deps > x: zan {}, disk {}",
                zan_hash::Hash(2),
                zan_hash::Hash(3)
            )
        );
    }
}
