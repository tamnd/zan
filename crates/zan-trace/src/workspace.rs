//! The traces of all modules of a workspace, compared with the traces that
//! Lake wrote.
//!
//! The sources are `Glob`, `LeanLibConfig.isBuildableModule`,
//! `Package.findModule?`, `Workspace.findModules`,
//! `Module.recComputePrecompileImports` and `Module.fetchImportLibs` in
//! `src/lake/Lake` of each tag.
//!
//! Lake finds the module of an import by its name only. In each package,
//! the last library that can build the module has it. A target can name the
//! module through another library of the package. zan knows the module only
//! if both libraries have the same settings. An import that no package
//! has, such as `Init`, does not enter the trace. zan gives
//! [`Unknown::Ambiguous`] if more than one package has the module: Lake
//! then compares the modules of the packages before it takes the first.
//!
//! A module is known only if each import is the same as its trace on the
//! disk. If Lake builds an import again, the artifacts of the import can
//! change, and so can the trace of the module.

mod indexed;

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use zan_hash::Hash;
use zan_imports::{Header, Name, Part};

use crate::ahead::{self, Files};
use crate::answer;
use crate::epoch::Epoch;
use crate::fetch::{self, Action, Fetched, Restore, Saved};
use crate::file::{Form, Input, InputValue, TraceFile};
use crate::import::{ExportInfo, ImportInfo, ResolvedImport};
use crate::index::{self, Index, IndexConfig, IndexStats};
use crate::known::{KnownDep, KnownJob};
use crate::module::{
    ExtraDep, ModuleInput, Outcome, Toolchain, Unknown, module_trace, postpones_compile,
    recorded_extra_dep,
};
use crate::name;
use crate::native::{ExeLink, Native};
use crate::options::LeanOptions;
use crate::probe::{self, Fact, Kept, Seen};
use crate::tree::BuildTrace;
use crate::warning::import_warning;
use indexed::Session;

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
    pub(crate) fn modules(&self, src_dir: &Path, out: &mut Vec<Name>) {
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
    /// The one custom target that the library needs, if zan computes its
    /// job. It comes before [`Library::custom_deps`].
    pub known_dep: Option<KnownDep>,
    /// The targets of `needs` that have modules. Lake builds them before
    /// it builds a module of the library, so their modules come in too.
    pub needs: Vec<Target>,
    /// A value of the configuration that zan does not compute.
    pub unknown: Option<String>,
    /// Why Lake may build the modules of the library in a way that zan does
    /// not see, for example with a facet that a lakefile declares and that
    /// zan cannot read. Then zan does not know if Lake builds a module, also
    /// when the module has no trace.
    pub hidden: Option<String>,
    /// `LeanLib.requiresModuleSystem`: Lake warns about a file with no
    /// `module` in its header that imports a module of the library.
    pub requires_module_system: bool,
    /// `LeanLib.allowNonModules`: Lake does not give that warning for the
    /// files of the library.
    pub allow_non_modules: bool,
    /// What Lake does with the files of the package before it builds, such
    /// as the checkout of another commit. The files on the disk are then
    /// not the files that Lake builds, so zan knows no trace of the
    /// library.
    pub checkout: Option<String>,
    /// The settings of the object files and of the static library.
    pub native: Native,
}

impl Library {
    /// Whether Lake builds a module the same in this library and in
    /// `other`: the same source directory and the same settings. The name,
    /// the roots, the globs, the settings of the object files and the
    /// settings of a warning do not enter the build of a module.
    pub fn builds_like(&self, other: &Library) -> bool {
        let Library {
            name: _,
            src_dir,
            roots: _,
            globs: _,
            options,
            lean_args,
            platform_independent,
            precompile_imports,
            should_precompile,
            native_libs,
            custom_deps,
            known_dep,
            needs,
            unknown,
            hidden,
            requires_module_system: _,
            allow_non_modules: _,
            checkout,
            native: _,
        } = self;
        *src_dir == other.src_dir
            && *options == other.options
            && *lean_args == other.lean_args
            && *platform_independent == other.platform_independent
            && *precompile_imports == other.precompile_imports
            && *should_precompile == other.should_precompile
            && *native_libs == other.native_libs
            && *custom_deps == other.custom_deps
            && *known_dep == other.known_dep
            && *needs == other.needs
            && *unknown == other.unknown
            && *hidden == other.hidden
            && *checkout == other.checkout
    }

    /// Whether zan can tell what Lake does with a module that this library
    /// and `other` of the same package have. Lake builds it once, for the
    /// target that comes first, so all settings must be the same. The
    /// libraries must also bring no modules: with a precompiled library,
    /// the library of a module says which shared libraries Lake links.
    fn can_share(&self, other: &Library) -> bool {
        self.builds_like(other)
            && self.requires_module_system == other.requires_module_system
            && self.allow_non_modules == other.allow_non_modules
            && self.native.compiles_like(&other.native)
            && !self.brings_modules()
    }

    /// `LeanLib.getModuleArray`: the modules of the globs, in the order of
    /// Lake. From v4.38 Lake sorts them with `Name.lt`. Before, they have the
    /// order of the directory entries.
    pub fn modules(&self, epoch: Option<Epoch>) -> Vec<Name> {
        let mut modules = Vec::new();
        for glob in &self.globs {
            glob.modules(&self.src_dir, &mut modules);
        }
        if epoch == Some(Epoch::V4_38) {
            modules.sort_by(name::cmp);
        }
        modules
    }

    /// Whether a build of a module of this library, or of an importer of
    /// it, can also build modules that nothing imports.
    pub fn brings_modules(&self) -> bool {
        self.precompile_imports || self.should_precompile || !self.needs.is_empty()
    }

    /// `LeanLibConfig.isBuildableModule`.
    pub fn is_buildable(&self, module: &Name) -> bool {
        self.globs.iter().any(|g| g.matches(module))
            || self
                .roots
                .iter()
                .any(|r| is_prefix(r, module) && self.globs.iter().any(|g| g.matches(r)))
    }
}

/// A `lean_exe` target. Lake builds its root module as the one module of
/// a library that it makes from the configuration of the executable
/// (`LeanExe.root`, `LeanExe.toLeanLib` and
/// `LeanExeConfig.toLeanLibConfig`).
#[derive(Debug, Clone)]
pub struct Executable {
    /// `root`.
    pub root: Name,
    /// The library of the root. It has no roots and no globs, as in Lake,
    /// so no import finds a module in it.
    pub lib: Library,
    /// The settings of its link.
    pub link: ExeLink,
}

/// A package of the workspace.
#[derive(Debug, Clone)]
pub struct Package {
    /// `Package.baseName`.
    pub name: Name,
    /// `Package.id?`.
    pub id: Option<String>,
    /// The package directory.
    pub dir: PathBuf,
    /// The directory of the `.olean` and `.trace` files: the package
    /// directory, then `buildDir`, then `leanLibDir`.
    pub lib_dir: PathBuf,
    /// The directory of the `.c` and `.ltar` files: the package directory,
    /// then `buildDir`, then `irDir`.
    pub ir_dir: PathBuf,
    /// The directory of the static libraries: the package directory, then
    /// `buildDir`, then `nativeLibDir`.
    pub native_dir: PathBuf,
    /// The directory of the executables: the package directory, then
    /// `buildDir`, then `binDir`.
    pub bin_dir: PathBuf,
    /// `Package.isArtifactCacheReadable`: Lake looks for the artifacts in
    /// its artifact cache before it builds.
    pub cache_read: bool,
    /// `Package.isArtifactCacheWritable`: Lake saves the artifacts in its
    /// artifact cache, and looks there first.
    pub cache_write: bool,
    /// The files that Lake copies from its artifact cache to the build
    /// directory, with [`Package::cache_write`].
    pub copies: Copies,
    /// The libraries, in the order of the configuration.
    pub libs: Vec<Library>,
    /// The executables, in the order of the configuration.
    pub exes: Vec<Executable>,
    /// Whether the package has `extern_lib` targets.
    pub extern_libs: bool,
}

impl Package {
    /// [`Library::brings_modules`] for a library or an executable of the
    /// package.
    pub fn brings_modules(&self) -> bool {
        let exes = self.exes.iter().map(|e| &e.lib);
        self.libs.iter().chain(exes).any(Library::brings_modules)
    }

    pub(crate) fn library(&self, id: LibId) -> &Library {
        match id {
            LibId::Lib(l) => &self.libs[l],
            LibId::Exe(e) => &self.exes[e].lib,
        }
    }
}

/// A library of a package: one of [`Package::libs`], or the library of
/// one of [`Package::exes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum LibId {
    Lib(usize),
    Exe(usize),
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
    /// `MACOSX_DEPLOYMENT_TARGET` as Lake gets it, if it is set. It enters
    /// the link of an executable.
    pub deployment_target: Option<String>,
    /// The directory of Lake's artifact cache (`Workspace.lakeCache`).
    pub lake_cache: PathBuf,
    /// What `lake build` builds, or `None` for all libraries of all
    /// packages. The imports of the modules come in too.
    pub targets: Option<Vec<Target>>,
}

/// A target of `lake build` whose modules zan follows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// The modules of a library, as (package, library) indices.
    Library(usize, usize),
    /// The modules of a library whose shared library Lake builds, and of
    /// the other libraries that this shared library needs.
    Shared(usize, usize),
    /// One module, such as `lake build Mathlib.Order.Basic` builds.
    Module(Name),
    /// The root module of an executable, as (package, executable)
    /// indices. It has the library of the executable, so it must be in no
    /// other library.
    Executable(usize, usize),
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
    /// What `lake build` does with the module.
    pub action: Action,
    /// Whether the trace on the disk has messages that `lake build` shows
    /// again when the module is up to date, and that are not in the
    /// `warnings` of a report.
    pub shows_log: bool,
    /// The warnings that `lake build` shows for the module each time, also
    /// when the module is up to date. Lake computes them again in each
    /// build.
    pub warnings: Vec<String>,
}

/// Compute the trace of each module of the libraries of the workspace and
/// of their imports, compare it with the trace on the disk, and follow
/// what `lake build` does with the module (see [`Action`]).
///
/// The reports come in the order of the packages, then of the names.
///
/// [`Class::SameTree`] alone does not mean "up to date": the artifacts must
/// be there too. [`Report::action`] checks them, as Lake does.
pub fn trace_workspace(ws: &Workspace) -> Vec<Report> {
    run(ws, None).0
}

/// [`trace_workspace`] with the trace index of `config`: a module whose
/// facts, settings and imports are the same as in the last run takes its
/// result from the index. The reports are the same as without the index.
///
/// On a network file system this is [`trace_workspace`], and the stats say
/// why.
pub fn trace_workspace_with(ws: &Workspace, config: &IndexConfig) -> (Vec<Report>, IndexStats) {
    let (reports, write) = trace_workspace_later(ws, config);
    let stats = write.finish(&reports);
    (reports, stats)
}

/// [`trace_workspace_with`], with the writes of the index left to
/// [`IndexWrite::finish`]: a caller can show the reports before zan
/// writes the new index and keeps the answer.
pub fn trace_workspace_later<'c>(
    ws: &Workspace,
    config: &'c IndexConfig,
) -> (Vec<Report>, IndexWrite<'c>) {
    let mut write = IndexWrite {
        session: None,
        stats: IndexStats::default(),
        times: None,
    };
    let stats = &mut write.stats;
    let start = Instant::now();
    if let Some(kind) = config.path.parent().and_then(probe::remote) {
        stats.notes.push(format!(
            "the trace index is not used: it is on a network file system or in user space ({kind})"
        ));
        return (run(ws, None).0, write);
    }
    let key = index::key(ws, &config.salt);
    let place = if answer::checks_out(ws) {
        stats
            .notes
            .push("no answer: Lake checks out the commit of a package first".to_owned());
        None
    } else {
        answer::Place::new(config, ws, &key)
    };
    if let Some(place) = &place {
        match answer::take(place, std::time::SystemTime::now()) {
            Ok((reports, facts)) => {
                stats.loaded = true;
                stats.answered = true;
                stats.reused = reports.len();
                stats.notes.push(format!(
                    "nothing changed: {facts} facts are the same, in {:.1?}",
                    start.elapsed()
                ));
                return (reports, write);
            }
            Err(why) => stats
                .notes
                .push(format!("the kept answer is not used: {why}")),
        }
    }
    let mut session = Session::open(config, key, place, stats);
    let opened = start.elapsed();
    let reports = run(ws, session.as_mut()).0;
    write.session = session;
    write.times = Some((opened, start.elapsed()));
    (reports, write)
}

/// What [`trace_workspace_later`] leaves to do: write the new index and
/// keep the answer of the run.
#[derive(Debug)]
pub struct IndexWrite<'c> {
    session: Option<Session<'c>>,
    stats: IndexStats,
    /// The time to open the index, and the time from the start to the end
    /// of the run.
    times: Option<(Duration, Duration)>,
}

impl IndexWrite<'_> {
    /// Write the new index and keep the answer, if zan may, and give what
    /// the index did. `reports` must be the reports of the run. If zan
    /// cannot write, the stats say why, and nothing else changes.
    #[must_use]
    pub fn finish(self, reports: &[Report]) -> IndexStats {
        let IndexWrite {
            session,
            mut stats,
            times,
        } = self;
        let begin = Instant::now();
        if let Some(session) = session {
            session.finish(&mut stats, reports);
        }
        if let Some((opened, ran)) = times {
            stats.notes.push(format!(
                "times: open {opened:.1?}, run {:.1?}, finish {:.1?}",
                ran.saturating_sub(opened),
                begin.elapsed()
            ));
        }
        stats
    }
}

/// [`trace_workspace`], and the time that zan took to compute the modules,
/// with no trace index: the time of the same work as the `evaluate` of
/// the notes of the index, with no facts recorded.
pub fn trace_workspace_timed(ws: &Workspace) -> (Vec<Report>, Duration) {
    run(ws, None)
}

/// [`trace_workspace`], with an index if there is a session. The time is
/// that of `evaluate` with no session.
fn run(ws: &Workspace, mut session: Option<&mut Session<'_>>) -> (Vec<Report>, Duration) {
    let (nodes, before) = graph(ws, session.as_deref_mut());
    let skip = session
        .as_deref_mut()
        .map_or_else(|| vec![false; nodes.len()], |s| s.prepare(&nodes));
    let cx = Context {
        ws,
        epoch: Epoch::for_tag(&ws.tag),
        nodes: &nodes,
        restorable: (0..ws.packages.len()).map(|_| OnceCell::new()).collect(),
        jobs: (0..ws.packages.len()).map(|_| OnceCell::new()).collect(),
    };
    let order = order(&nodes, &need_cycles(&nodes, &before));
    let epoch = cx.epoch;
    // A module that will likely come from the index reads nothing.
    let job = |i: usize| {
        let id = order[i];
        if skip[id] {
            Files::default()
        } else {
            files(ws, epoch, &nodes[id])
        }
    };
    let mut done: Vec<Option<Done>> = vec![None; nodes.len()];
    let mut plain = Duration::ZERO;
    ahead::ahead(order.len(), job, |progress| {
        for (i, &id) in order.iter().enumerate() {
            progress.start(i);
            let d = if let Some(s) = session.as_deref_mut() {
                s.step(&cx, id, &done)
            } else {
                let begin = Instant::now();
                let d = evaluate(&cx, id, &done);
                plain += begin.elapsed();
                d
            };
            done[id] = Some(d);
        }
    });
    (reports(ws, &nodes, done), plain)
}

/// The reports of the modules, in the order of the packages, then of the
/// names.
fn reports(ws: &Workspace, nodes: &[Node], done: Vec<Option<Done>>) -> Vec<Report> {
    let warnings: Vec<Vec<String>> = nodes.iter().map(|n| warnings(ws, nodes, n)).collect();
    // Lake can save the warning about an import in the trace of a module.
    // A warning that no file has now comes only from the trace.
    let known: HashSet<String> = warnings.iter().flatten().cloned().collect();
    let shows = |saved: Option<Vec<String>>| {
        saved.is_none_or(|log| log.iter().any(|text| !known.contains(text)))
    };
    let mut reports: Vec<(usize, Report)> = nodes
        .iter()
        .zip(done)
        .zip(warnings)
        .map(|((node, d), warnings)| {
            let (class, action, shows_log) = d.map_or_else(
                || {
                    let why = Unknown::Cycle(node.name.to_string());
                    (Class::Unknown(why.clone()), Action::Unknown(why), false)
                },
                |d| (d.class, d.action, shows(d.saved_log)),
            );
            let owner = node
                .owner
                .map(|(p, l)| (p, &ws.packages[p], ws.packages[p].library(l)));
            let report = Report {
                module: node.name.clone(),
                package: owner.map(|(_, p, _)| p.name.clone()),
                library: owner.map(|(_, _, l)| l.name.clone()),
                trace: owner.map(|(_, p, _)| module_path(&p.lib_dir, &node.name, Some("trace"))),
                class,
                action,
                shows_log,
                warnings,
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

/// What Lake says in each build about a file with no `module` in its
/// header, for each import from a library that requires the module system
/// (`fetchImportInfo` in `src/lake/Lake/Build/Module.lean`).
fn warnings(ws: &Workspace, nodes: &[Node], node: &Node) -> Vec<String> {
    let Some((p, l)) = node.owner.filter(|_| !node.header.is_module) else {
        return Vec::new();
    };
    let pkg = &ws.packages[p];
    if pkg.library(l).allow_non_modules {
        return Vec::new();
    }
    let source = Path::new(&node.source_path);
    let file = source.strip_prefix(&pkg.dir).unwrap_or(source);
    let file = file.display().to_string();
    node.header
        .imports
        .iter()
        .zip(&node.imports)
        .filter_map(|(import, id)| {
            let (q, m) = nodes[(*id)?].owner?;
            let from = &ws.packages[q];
            if !from.library(m).requires_module_system {
                return None;
            }
            let package = (q != p).then_some(&from.name);
            Some(import_warning(&file, &import.module, package))
        })
        .collect()
}

/// What all modules share.
struct Context<'a> {
    ws: &'a Workspace,
    epoch: Option<Epoch>,
    nodes: &'a [Node],
    /// For each package, whether Lake's artifact cache has outputs of it.
    restorable: Vec<OnceCell<Kept<bool>>>,
    /// For each package, the job of its known custom target.
    jobs: Vec<OnceCell<Kept<Result<KnownJob, String>>>>,
}

impl Context<'_> {
    /// The job of the known custom target of a library of the package.
    fn job(&self, p: usize, dep: &KnownDep) -> &Result<KnownJob, String> {
        self.jobs[p]
            .get_or_init(|| Kept::of(|| dep.job(self.epoch, self.ws.packages[p].cache_write)))
            .get()
    }

    /// Whether Lake can find the outputs of a module of the package in
    /// its artifact cache: the package reads the cache, and the cache has
    /// outputs for the package or the trace names outputs. With `changed`,
    /// the input hash is surely not the one of the trace, so the outputs of
    /// the trace do not count.
    fn may_restore(&self, p: usize, saved: &Saved, changed: bool) -> bool {
        let pkg = &self.ws.packages[p];
        if !pkg.cache_read {
            return false;
        }
        if !changed && saved.file().is_some_and(|f| f.outputs.is_some()) {
            return true;
        }
        *self.restorable[p]
            .get_or_init(|| {
                Kept::of(|| {
                    cache_may_have_outputs(&self.ws.lake_cache, &pkg.name.to_string_unescaped())
                })
            })
            .get()
    }
}

/// Whether Lake's artifact cache `lake_cache` (`Workspace.lake_cache`) can
/// have outputs of the package `package`: `outputs/PACKAGE` has an entry,
/// or zan cannot read the directory. A directory that is not there has no
/// outputs.
pub fn cache_may_have_outputs(lake_cache: &Path, package: &str) -> bool {
    match probe::read_dir(&lake_cache.join("outputs").join(package)) {
        Ok(mut entries) => entries.next().is_some(),
        Err(e) => e.kind() != ErrorKind::NotFound,
    }
}

/// The files of a module with its artifacts in Lake's artifact cache that
/// Lake copies to the build directory (`Package.restoreAllArtifacts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Copies {
    /// Only the `.ilean` file. Lake uses the others from the cache.
    Needed,
    /// Each file: `restoreAllArtifacts = true`.
    All,
}

/// A module of the workspace.
#[derive(Debug)]
struct Node {
    name: Name,
    /// The package and the library, if exactly one package has the module.
    owner: Option<(usize, LibId)>,
    /// A reason why the trace cannot be known that comes before the trace.
    problem: Option<Unknown>,
    /// The bytes of the source, if zan read them: a header from the index
    /// needs no bytes until zan computes the trace.
    source: Option<Vec<u8>>,
    source_path: String,
    /// The fact of the source file, if the module has a library.
    source_fact: Option<Fact>,
    header: Header,
    /// Why the header of the source cannot be read, if it cannot.
    header_error: Option<Unknown>,
    /// For each import of the header, the module of the workspace that it
    /// names.
    imports: Vec<Option<usize>>,
}

/// What an importer needs to know of a module.
#[derive(Debug, Clone)]
struct Done {
    class: Class,
    action: Action,
    export: Export,
    /// Whether the module or one of its imports is precompiled, so that
    /// the dynamic library enters the traces of the importers.
    native: bool,
    /// Why the hashes that the importers get are not the `outputs` of the
    /// trace, if they are not.
    note: Option<String>,
    /// The messages of the trace on the disk that Lake shows again when the
    /// module is up to date. `None` if one of them is not a warning about
    /// the module system.
    saved_log: Option<Vec<String>>,
}

/// The export information of a module, as its importers see it before
/// Lake runs.
#[derive(Debug, Clone)]
enum Export {
    /// It is known.
    Ready(Box<ExportInfo>),
    /// Lake changes the artifacts first. The value says how, such as
    /// "builds".
    Pending(&'static str),
    /// zan does not know it. The value says why.
    Unknown(String),
    /// It is known, from the trace index: the hashes of the nine traces,
    /// and whether the module is recorded (see [`ExportInfo::hashes`]).
    Indexed([Hash; 9], bool),
}

/// Why the input hash of a module is not known before Lake runs.
enum Blocked {
    /// zan does not know it.
    Unknown(Unknown),
    /// These imports build, unpack an archive, or may build. The text says
    /// what the first one does.
    Pending(Vec<Name>, &'static str),
}

/// `Workspace.findModules`: for each package that has the module, the
/// package and the last library that can build it.
pub(crate) fn find(ws: &Workspace, module: &Name) -> Vec<(usize, usize)> {
    ws.packages
        .iter()
        .enumerate()
        .filter_map(|(p, pkg)| {
            let l = pkg.libs.iter().rposition(|lib| lib.is_buildable(module))?;
            Some((p, l))
        })
        .collect()
}

/// The modules that Lake builds before it builds a module of a library
/// with `needs`.
type Before = HashMap<(usize, LibId), Vec<usize>>;

/// The modules of the libraries, all their imports in the workspace, the
/// modules of the libraries whose shared library Lake builds for them, and
/// the modules of the targets that the libraries need.
fn graph(ws: &Workspace, mut session: Option<&mut Session<'_>>) -> (Vec<Node>, Before) {
    let mut ids: HashMap<Name, usize> = HashMap::new();
    let mut nodes: Vec<Node> = Vec::new();
    let mut queue = VecDeque::new();
    for (p, pkg) in ws.packages.iter().enumerate() {
        for l in 0..pkg.libs.len() {
            let is_it = |t: &Target| matches!(t, Target::Library(q, m) | Target::Shared(q, m) if (*q, *m) == (p, l));
            if ws.targets.as_ref().is_some_and(|t| !t.iter().any(is_it)) {
                continue;
            }
            let session = session.as_deref_mut();
            library_modules(ws, session, &mut ids, &mut nodes, &mut queue, (p, l));
        }
    }
    let mut shared = HashSet::new();
    for target in ws.targets.iter().flatten() {
        match target {
            Target::Module(name) => {
                intern(ws, &mut ids, &mut nodes, &mut queue, name.clone());
            }
            Target::Executable(p, e) => {
                root(ws, &mut ids, &mut nodes, &mut queue, (*p, *e));
            }
            Target::Shared(p, l) => {
                shared.insert((*p, *l));
            }
            Target::Library(..) => {}
        }
    }
    let mut before = Before::new();
    loop {
        let old = session.as_deref().and_then(Session::old);
        load_imports(ws, old, &mut ids, &mut nodes, &mut queue);
        let more = shared_libs(ws, &nodes, &mut shared);
        let needs = needed(ws, &nodes, &mut before);
        if more.is_empty() && needs.is_empty() {
            return (nodes, before);
        }
        for id in more {
            let session = session.as_deref_mut();
            library_modules(ws, session, &mut ids, &mut nodes, &mut queue, id);
        }
        for (owner, target) in needs {
            let session = session.as_deref_mut();
            let modules = match target {
                Target::Module(name) => {
                    vec![intern(ws, &mut ids, &mut nodes, &mut queue, name.clone())]
                }
                Target::Executable(p, e) => {
                    vec![root(ws, &mut ids, &mut nodes, &mut queue, (*p, *e))]
                }
                Target::Library(p, l) | Target::Shared(p, l) => {
                    if matches!(target, Target::Shared(..)) {
                        shared.insert((*p, *l));
                    }
                    library_modules(ws, session, &mut ids, &mut nodes, &mut queue, (*p, *l))
                }
            };
            before.entry(owner).or_default().extend(modules);
        }
    }
}

/// The targets that the libraries of the modules `nodes` need, for each
/// library with `needs` that is not in `before` yet. The function adds these
/// libraries to `before`. Lake asks for the `extraDep` facet of the library
/// before it builds a module of it.
fn needed<'a>(
    ws: &'a Workspace,
    nodes: &[Node],
    before: &mut Before,
) -> Vec<((usize, LibId), &'a Target)> {
    let mut targets = Vec::new();
    for owner in nodes.iter().filter_map(|n| n.owner) {
        let needs = &ws.packages[owner.0].library(owner.1).needs;
        if !needs.is_empty() && !before.contains_key(&owner) {
            before.insert(owner, Vec::new());
            targets.extend(needs.iter().map(|target| (owner, target)));
        }
    }
    targets
}

/// The libraries that need a module of their own through `needs` and
/// imports, or that need a module of such a library. Lake stops with a build
/// cycle there, and builds no module of these libraries.
fn need_cycles(nodes: &[Node], before: &Before) -> HashSet<(usize, LibId)> {
    // The libraries with `needs` that each of them reaches.
    let reached: HashMap<(usize, LibId), HashSet<(usize, LibId)>> = before
        .iter()
        .map(|(&owner, first)| {
            let mut libs = HashSet::new();
            let mut seen = HashSet::new();
            let mut queue = first.clone();
            while let Some(id) = queue.pop() {
                if !seen.insert(id) {
                    continue;
                }
                queue.extend(nodes[id].imports.iter().flatten());
                if let Some(lib) = nodes[id].owner
                    && let Some(more) = before.get(&lib)
                    && libs.insert(lib)
                {
                    queue.extend(more);
                }
            }
            (owner, libs)
        })
        .collect();
    let own = |lib: &(usize, LibId)| reached.get(lib).is_some_and(|libs| libs.contains(lib));
    reached
        .iter()
        .filter(|&(lib, libs)| own(lib) || libs.iter().any(own))
        .map(|(&lib, _)| lib)
        .collect()
}

/// Add the modules of the globs of the library `l` of the package `p`, and
/// give their nodes.
fn library_modules(
    ws: &Workspace,
    mut session: Option<&mut Session<'_>>,
    ids: &mut HashMap<Name, usize>,
    nodes: &mut Vec<Node>,
    queue: &mut VecDeque<usize>,
    (p, l): (usize, usize),
) -> Vec<usize> {
    let lib = &ws.packages[p].libs[l];
    let mut names = Vec::new();
    for (g, glob) in lib.globs.iter().enumerate() {
        match session.as_deref_mut() {
            Some(s) if !matches!(glob, Glob::One(_)) => {
                s.modules((p, l, g), glob, &lib.src_dir, &mut names);
            }
            _ => glob.modules(&lib.src_dir, &mut names),
        }
    }
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let id = intern(ws, ids, nodes, queue, name);
        out.push(id);
        let node = &mut nodes[id];
        if let Some((op, ol)) = node.owner.filter(|&o| o != (p, LibId::Lib(l))) {
            let other = ws.packages[op].library(ol);
            if op != p || !lib.can_share(other) {
                let what = format!("two libraries: {} and {}", other.name, lib.name);
                node.problem.get_or_insert(Unknown::Ambiguous(what));
            }
        }
    }
    out
}

/// Read the headers of the modules in the queue, and add their imports in
/// the workspace.
fn load_imports(
    ws: &Workspace,
    index: Option<&Index>,
    ids: &mut HashMap<Name, usize>,
    nodes: &mut Vec<Node>,
    queue: &mut VecDeque<usize>,
) {
    // One level of the search at a time, so that the sources of a level
    // are read together. The nodes get the same ids as one by one.
    while !queue.is_empty() {
        let level: Vec<usize> = queue.drain(..).collect();
        load_level(ws, nodes, &level, index);
        for id in level {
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
                    imports.push(Some(intern(ws, ids, nodes, queue, name)));
                }
            }
            nodes[id].imports = imports;
        }
    }
}

/// The libraries whose shared library Lake builds for the modules `nodes`,
/// if they are not in `shared` yet. The function adds them to `shared`.
///
/// Lake links a shared library from all modules of the library, so it also
/// builds the modules that nothing imports. `Module.fetchImportLibs` asks
/// for the shared library of an import from another library if the library
/// of the importer precompiles its imports, or if the library of the
/// import is precompiled. `LeanLib.recBuildShared` then asks for the shared
/// library of each other library that these modules import, also when that
/// library is not precompiled. Lake looks at all transitive imports. To
/// follow the direct imports of each library gives the same libraries.
fn shared_libs(
    ws: &Workspace,
    nodes: &[Node],
    shared: &mut HashSet<(usize, usize)>,
) -> Vec<(usize, usize)> {
    let mut new = Vec::new();
    if shared.is_empty() && !ws.packages.iter().any(Package::brings_modules) {
        return new;
    }
    loop {
        let before = new.len();
        for node in nodes {
            let Some((ap, a)) = node.owner else {
                continue;
            };
            let importer = ws.packages[ap].library(a);
            for &imp in node.imports.iter().flatten() {
                let Some((p, LibId::Lib(l))) = nodes[imp].owner else {
                    continue;
                };
                let lib = &ws.packages[p].libs[l];
                // Lake compares the libraries by name.
                if lib.name != importer.name
                    && (importer.precompile_imports
                        || lib.should_precompile
                        || matches!(a, LibId::Lib(a) if shared.contains(&(ap, a))))
                    && shared.insert((p, l))
                {
                    new.push((p, l));
                }
            }
        }
        if new.len() == before {
            return new;
        }
    }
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
        &[(p, l)] => (Some((p, LibId::Lib(l))), None),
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
    push(ids, nodes, queue, name, owner, problem)
}

/// A new node, to load.
fn push(
    ids: &mut HashMap<Name, usize>,
    nodes: &mut Vec<Node>,
    queue: &mut VecDeque<usize>,
    name: Name,
    owner: Option<(usize, LibId)>,
    problem: Option<Unknown>,
) -> usize {
    let id = nodes.len();
    nodes.push(Node {
        name: name.clone(),
        owner,
        problem,
        source: None,
        source_path: String::new(),
        source_fact: None,
        header: Header::default(),
        header_error: None,
        imports: Vec::new(),
    });
    ids.insert(name, id);
    queue.push_back(id);
    id
}

/// The node of the root module of the executable `e` of the package `p`,
/// with the library of the executable. If another target has the root
/// too, the root is unknown: Lake builds it once, with the library that
/// it takes first. The value is the node.
fn root(
    ws: &Workspace,
    ids: &mut HashMap<Name, usize>,
    nodes: &mut Vec<Node>,
    queue: &mut VecDeque<usize>,
    (p, e): (usize, usize),
) -> usize {
    let exe = &ws.packages[p].exes[e];
    let owner = (p, LibId::Exe(e));
    let Some(&id) = ids.get(&exe.root) else {
        return push(ids, nodes, queue, exe.root.clone(), Some(owner), None);
    };
    let node = &mut nodes[id];
    if let Some((op, ol)) = node.owner.filter(|&o| o != owner) {
        let other = &ws.packages[op].library(ol).name;
        let what = format!("two targets: {other} and {}", exe.lib.name);
        node.problem.get_or_insert(Unknown::Ambiguous(what));
    }
    id
}

/// Read and parse the sources of the nodes `level`, with many threads. A
/// source whose fact is the same as in the index takes its header from
/// the index, and zan does not read it.
fn load_level(ws: &Workspace, nodes: &mut [Node], level: &[usize], index: Option<&Index>) {
    let (ids, wants): (Vec<usize>, Vec<Want<'_>>) = level
        .iter()
        .filter_map(|&id| {
            let (p, l) = nodes[id].owner?;
            let src_dir = &ws.packages[p].library(l).src_dir;
            let path = module_path(src_dir, &nodes[id].name, Some("lean"));
            let known = index.and_then(|index| indexed::header(index, &nodes[id].name, &path));
            Some((id, Want { path, known }))
        })
        .unzip();
    let sources = ahead::map_each(&wants, |want| {
        if let Some((seen, header)) = &want.known
            && probe::stat(&want.path) == *seen
            && let Some(header) = crate::codec::In::new(header).header()
        {
            return (None, header, *seen);
        }
        read_source(&want.path)
    });
    for ((id, want), source) in ids.into_iter().zip(wants).zip(sources) {
        load(&mut nodes[id], want.path, source);
    }
}

/// A source file to load, with what the index knows of it: the fact of
/// the file and the bytes of its header.
struct Want<'a> {
    path: PathBuf,
    known: Option<(Seen, &'a [u8])>,
}

/// The bytes of a source file if zan read them, its header and its fact.
pub(crate) type Source = (Option<Vec<u8>>, Result<Header, Unknown>, Seen);

/// Read and parse a source file. A file that cannot be read has no
/// bytes. Its fact comes from the failed read itself: "not there", or an
/// error that the index does not keep.
pub(crate) fn read_source(path: &Path) -> Source {
    let (bytes, seen) = probe::read_with_fp(path);
    let Ok(bytes) = bytes else {
        let why = Unknown::MissingSource(path.to_string_lossy().into_owned());
        return (None, Err(why), seen);
    };
    let header = parse_header(path, &bytes);
    (Some(bytes), header, seen)
}

/// The header of a source file.
fn parse_header(path: &Path, bytes: &[u8]) -> Result<Header, Unknown> {
    match std::str::from_utf8(bytes) {
        Ok(text) => zan_imports::parse(text)
            .map_err(|e| Unknown::Header(format!("{}:{e}", path.to_string_lossy()))),
        Err(_) => Err(Unknown::NotUtf8(path.to_string_lossy().into_owned())),
    }
}

/// Fill a node from its source file at `path`.
fn load(node: &mut Node, path: PathBuf, (bytes, header, seen): Source) {
    node.source_path = path.to_string_lossy().into_owned();
    node.source_fact = Some(Fact { path, seen });
    match header {
        Ok(header) => node.header = header,
        Err(why) => {
            node.problem.get_or_insert(why.clone());
            node.header_error = Some(why);
        }
    }
    node.source = bytes;
}

/// The bytes of the source of a module, for its trace. A header from the
/// index has no bytes yet: they are read now, and a file that changed
/// since its header was taken must have the same header.
fn source_bytes(node: &Node) -> Result<std::borrow::Cow<'_, [u8]>, Unknown> {
    if let Some(bytes) = &node.source {
        return Ok(bytes.as_slice().into());
    }
    let Some(fact) = &node.source_fact else {
        return Ok(Vec::new().into());
    };
    let (bytes, seen) = probe::read_with_fp(&fact.path);
    let Ok(bytes) = bytes else {
        probe::spoil();
        return Err(Unknown::MissingSource(node.source_path.clone()));
    };
    if seen != fact.seen {
        probe::spoil();
        if parse_header(&fact.path, &bytes).ok().as_ref() != Some(&node.header) {
            return Err(Unknown::Header(format!(
                "{}: the file changed while zan read it",
                node.source_path
            )));
        }
    }
    Ok(bytes.into())
}

/// The files that [`evaluate`] reads for a module, to read them ahead.
fn files(ws: &Workspace, epoch: Option<Epoch>, node: &Node) -> Files {
    let Some((p, _)) = node.owner else {
        return Files::default();
    };
    let pkg = &ws.packages[p];
    let trace = module_path(&pkg.lib_dir, &node.name, Some("trace"));
    let item = fetch::Item {
        name: &node.name,
        is_module: node.header.is_module,
        pkg,
        epoch: epoch.unwrap_or(Epoch::V4_36),
        trace: &trace,
    };
    item.files()
}

/// The modules with their imports first. A module in an import cycle, or
/// that imports one, is not in the order, and also not a module of the
/// libraries `cycles`.
fn order(nodes: &[Node], cycles: &HashSet<(usize, LibId)>) -> Vec<usize> {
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
    for (id, node) in nodes.iter().enumerate() {
        if node.owner.is_some_and(|lib| cycles.contains(&lib)) {
            waiting[id] += 1; // Nothing takes this one away.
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

/// Compute and compare the trace of one module, and follow what Lake does
/// with it. Its imports are done.
fn evaluate(cx: &Context<'_>, id: usize, done: &[Option<Done>]) -> Done {
    let node = &cx.nodes[id];
    let imports = || {
        node.imports
            .iter()
            .flatten()
            .filter_map(|&i| done[i].as_ref())
    };
    let Some((pi, li)) = node.owner else {
        let why = node
            .problem
            .clone()
            .unwrap_or(Unknown::Ambiguous(String::new()));
        return Done::unknown(why, imports().any(|d| d.native));
    };
    let pkg = &cx.ws.packages[pi];
    let lib = pkg.library(li);
    let native = lib.should_precompile || imports().any(|d| d.native);
    let path = module_path(&pkg.lib_dir, &node.name, Some("trace"));
    let saved = match Saved::read(&path) {
        Ok(saved) => saved,
        Err(why) => return Done::unknown(why, native),
    };
    // With no trace, or a trace that Lake cannot read or of an old form,
    // Lake decides by the times of the files. The index does not keep it.
    if !matches!(&saved, Saved::Ok(f) if matches!(f.form, Form::Schema(_))) {
        probe::spoil();
    }
    let computed = compute(cx, id, (pi, lib), saved.file(), done);
    let own = own_change(cx, node, (pkg, lib), saved.file(), &computed);
    let class = class_of(&saved, &computed, own.as_ref(), &path, &node.source_path);
    let notes: Vec<&str> = imports().filter_map(|d| d.note.as_deref()).collect();
    let item = fetch::Item {
        name: &node.name,
        is_module: node.header.is_module,
        pkg,
        epoch: cx.epoch.unwrap_or(Epoch::V4_36),
        trace: &path,
    };
    let (fetched, info) = act(
        cx,
        pi,
        lib,
        &item,
        &saved,
        (&class, own.as_ref()),
        computed,
        &notes,
    );
    let export = match (&fetched.artifacts, info, cx.epoch) {
        (Some(arts), Some(info), Some(epoch)) => {
            match ExportInfo::new(
                epoch,
                &node.name,
                &info,
                arts,
                postpones_compile(&lib.options),
            ) {
                Ok(e) if matches!(class, Class::Recorded(_)) => {
                    Export::Ready(Box::new(e.recorded()))
                }
                Ok(e) => Export::Ready(Box::new(e)),
                Err(why) => Export::Unknown(format!("is unknown ({})", why.kind())),
            }
        }
        _ => Export::of(&fetched.action),
    };
    Done {
        class,
        action: fetched.action,
        export,
        native,
        note: fetched.note,
        saved_log: saved
            .file()
            .map_or_else(|| Some(Vec::new()), TraceFile::module_warnings),
    }
}

/// The first input of the module itself that changed since the trace on the
/// disk: the toolchain, the source, the options or another setting, but not
/// an import. With another value there, Lake computes another `depHash`,
/// whatever the imports get, so this needs no artifacts of the imports.
fn own_change(
    cx: &Context<'_>,
    node: &Node,
    (pkg, lib): (&Package, &Library),
    file: Option<&TraceFile>,
    computed: &Result<(Outcome, ImportInfo), Blocked>,
) -> Option<Difference> {
    let file = file.filter(|f| !f.inputs.is_empty())?;
    match computed {
        Ok((Outcome::Known(t) | Outcome::Recorded(t), _)) => {
            return (t.hash != file.dep_hash)
                .then(|| own_difference(t, file, &node.source_path, true))?;
        }
        Ok((Outcome::Unknown(why), _)) | Err(Blocked::Unknown(why))
            if !builds_without_hash(why) =>
        {
            return None;
        }
        _ => {}
    }
    let source = source_bytes(node).ok()?;
    let input = ModuleInput {
        name: &node.name,
        source_path: &node.source_path,
        source: &source,
        is_module: node.header.is_module,
        imports: &ImportInfo::new(&node.name, node.header.is_module, &[]),
        package: &pkg.name,
        package_id: pkg.id.as_deref(),
        library: &lib.name,
        extra_dep: ExtraDep::Plain,
        options: &lib.options,
        lean_args: &lib.lean_args,
        platform_independent: lib.platform_independent,
        platform_target: cx.ws.platform_target.as_deref(),
        native_libs: None,
        toolchain: &cx.ws.toolchain,
    };
    match module_trace(cx.epoch?, &input) {
        // With a setting that zan does not know, only the toolchain and the
        // source are sure.
        Outcome::Known(t) => own_difference(&t, file, &node.source_path, lib.unknown.is_none()),
        _ => None,
    }
}

/// How the computed trace compares with the trace on the disk. `own` is the
/// result of [`own_change`].
fn class_of(
    saved: &Saved,
    computed: &Result<(Outcome, ImportInfo), Blocked>,
    own: Option<&Difference>,
    path: &Path,
    source_path: &str,
) -> Class {
    match (saved, computed) {
        (Saved::Missing, _) => Class::NoTrace,
        (Saved::Invalid(e), _) => {
            Class::Unknown(Unknown::Trace(format!("{}: {e}", path.display())))
        }
        (Saved::Ok(_), Ok((Outcome::Recorded(_), _))) if own.is_some() => {
            Class::Recorded(own.cloned())
        }
        (Saved::Ok(_), _) if let Some(own) = own => Class::Differs(own.clone()),
        (Saved::Ok(file), Ok((Outcome::Known(t), _))) => classify(true, t, file, source_path),
        (Saved::Ok(file), Ok((Outcome::Recorded(t), _))) => classify(false, t, file, source_path),
        (Saved::Ok(_), Ok((Outcome::Unknown(why), _)) | Err(Blocked::Unknown(why))) => {
            Class::Unknown(why.clone())
        }
        (Saved::Ok(_), Err(Blocked::Pending(names, how))) => {
            Class::Unknown(Unknown::Import(format!("{} {how}", names[0])))
        }
    }
}

/// What Lake does with the module, and the import information of the
/// module if its trace is computed. `own` is the result of [`own_change`].
#[allow(clippy::too_many_arguments)]
fn act(
    cx: &Context<'_>,
    pi: usize,
    lib: &Library,
    item: &fetch::Item<'_>,
    saved: &Saved,
    (class, own): (&Class, Option<&Difference>),
    computed: Result<(Outcome, ImportInfo), Blocked>,
    notes: &[&str],
) -> (Fetched, Option<ImportInfo>) {
    let cache = &cx.ws.lake_cache;
    match computed {
        Ok((Outcome::Known(t), info)) => {
            let job = lib
                .known_dep
                .as_ref()
                .and_then(|dep| Some((dep, *cx.job(pi, dep).as_ref().ok()?)));
            let differs = || {
                let mut why = match class {
                    Class::Differs(d) => format!("its trace differs: {d}"),
                    _ => "its depHash differs".to_owned(),
                };
                if let Some((dep, _)) = job.filter(|(_, j)| !j.up_to_date) {
                    why.push_str("; ");
                    why.push_str(&dep.runs_note());
                }
                for note in notes {
                    why.push_str("; ");
                    why.push_str(note);
                }
                why
            };
            let mut fetched = fetch::fetch(item, cache, t.hash, saved, differs)
                .unwrap_or_else(|why| Fetched::of(Action::Unknown(why)));
            // A restore from the cache confirms the hash. Only a build can
            // hide an error of zan.
            if let (Some((dep, j)), Action::Builds(_)) = (job, &fetched.action)
                && j.up_to_date
                && notes.is_empty()
                && let Some(why) = mismatch(dep, class, saved)
            {
                fetched.action = Action::Mismatch(why);
            }
            (fetched, Some(info))
        }
        Ok((Outcome::Recorded(t), info)) => {
            // The importers are recorded too, so they ask Lake as well.
            let what = lib.custom_deps.clone().unwrap_or_default();
            let ask = Action::Unknown(Unknown::CustomTarget(what));
            let action = match own {
                Some(_) => no_hash(cx, pi, item, saved, own, ask),
                None => ask,
            };
            let fetched = fetch::fetch(item, cache, t.hash, saved, String::new).map_or_else(
                |why| Fetched::of(Action::Unknown(why)),
                |f| Fetched { action, ..f },
            );
            (fetched, Some(info))
        }
        Ok((Outcome::Unknown(why), _)) | Err(Blocked::Unknown(why)) => {
            let action = if builds_without_hash(&why) {
                no_hash(cx, pi, item, saved, own, Action::Unknown(why))
            } else {
                Action::Unknown(why)
            };
            (Fetched::of(action), None)
        }
        Err(Blocked::Pending(names, _)) => (
            Fetched::of(no_hash(cx, pi, item, saved, own, Action::MayBuild(names))),
            None,
        ),
    }
}

/// Why a module that builds has a [`Action::Mismatch`], if it has one: Lake
/// replays the job of the known target, and the saved trace has only the
/// `depHash`, or its first difference is in the `extraDep` input.
fn mismatch(dep: &KnownDep, class: &Class, saved: &Saved) -> Option<String> {
    let Class::Differs(d) = class else {
        return None;
    };
    let target = dep.target();
    if saved.file().is_some_and(|f| f.inputs.is_empty()) {
        return Some(format!(
            "the saved trace has only a hash, and zan computes another one. A file of \
             ProofWidgets changed, or zan computes the hash of {target} wrongly. If a file \
             changed, Lake builds the module"
        ));
    }
    let in_extra_dep = d.path.first().is_some_and(|c| c == "deps")
        && d.path.get(1).is_some_and(|c| c.ends_with(":extraDep"));
    in_extra_dep
        .then(|| format!("the computed hash of {target} does not give the saved depHash: {d}"))
}

impl Export {
    /// The export information of a module with no known artifacts.
    fn of(action: &Action) -> Export {
        match action {
            Action::Mismatch(_) => Export::Unknown("has a mismatch".to_owned()),
            Action::Builds(_) => Export::Pending("builds"),
            Action::MayBuild(_) => Export::Pending("may build"),
            Action::Restores(Restore::Archive(..)) => Export::Pending("unpacks an archive"),
            Action::Unknown(why) => Export::Unknown(format!("is unknown ({})", why.kind())),
            Action::UpToDate | Action::Restores(Restore::Cache(..)) => {
                Export::Unknown("has no artifacts".to_owned())
            }
        }
    }
}

/// Whether Lake builds a module with this reason when it has no trace. A
/// module whose source Lake cannot load fails instead.
fn builds_without_hash(why: &Unknown) -> bool {
    matches!(
        why,
        Unknown::CustomTarget(_)
            | Unknown::NativeLibs(_)
            | Unknown::PostponeCompile(_)
            | Unknown::PlatformTarget
            | Unknown::MissingArtifact(_)
            | Unknown::Import(_)
            | Unknown::Config(_)
    )
}

/// What Lake does with a module whose input hash zan does not know. If
/// the trace is not valid, an input of the module itself changed (`own`) or
/// an artifact is missing, and Lake cannot find the outputs in its cache,
/// Lake builds the module whatever the hash is.
fn no_hash(
    cx: &Context<'_>,
    p: usize,
    m: &fetch::Item<'_>,
    saved: &Saved,
    own: Option<&Difference>,
    otherwise: Action,
) -> Action {
    // The outputs that the trace names are only for the hash in the trace.
    if cx.may_restore(p, saved, own.is_some()) {
        return otherwise;
    }
    if saved.file().is_none() {
        return Action::Builds(saved.why_not());
    }
    if let Some(d) = own {
        return Action::Builds(format!("its trace differs: {d}"));
    }
    match fetch::stale(m) {
        Some(why) => Action::Builds(why),
        None => otherwise,
    }
}

impl Done {
    fn unknown(why: Unknown, native: bool) -> Done {
        let export = Export::Unknown(format!("is unknown ({})", why.kind()));
        Done {
            class: Class::Unknown(why.clone()),
            action: Action::Unknown(why),
            export,
            native,
            note: None,
            saved_log: Some(Vec::new()),
        }
    }
}

/// Whether a module that no library has now can be in a library after Lake
/// changes the files of a package. The modules of the toolchain cannot.
fn may_come(ws: &Workspace, module: &Name) -> bool {
    let toolchain = ["Init", "Std", "Lean", "Lake"];
    ws.packages
        .iter()
        .flat_map(|p| &p.libs)
        .any(|l| l.checkout.is_some())
        && !matches!(module.parts().first(), Some(Part::Str(s)) if toolchain.contains(&s.as_str()))
}

/// The trace of a module. `file` is the trace on the disk, if Lake can
/// read it.
fn compute(
    cx: &Context<'_>,
    id: usize,
    (pi, lib): (usize, &Library),
    file: Option<&TraceFile>,
    done: &[Option<Done>],
) -> Result<(Outcome, ImportInfo), Blocked> {
    let nodes = cx.nodes;
    let node = &nodes[id];
    let pkg = &cx.ws.packages[pi];
    // This comes before a missing source and a bad header: the new files
    // can repair them.
    if let Some(why) = &lib.checkout {
        return Err(Blocked::Unknown(Unknown::Checkout(why.clone())));
    }
    if let Some(why) = &node.problem {
        return Err(Blocked::Unknown(why.clone()));
    }
    let epoch = cx
        .epoch
        .ok_or_else(|| Blocked::Unknown(Unknown::UntestedLake(cx.ws.tag.clone())))?;
    if let Some(what) = &lib.hidden {
        return Err(Blocked::Unknown(Unknown::Hidden(what.clone())));
    }
    if let Some(what) = &lib.unknown {
        return Err(Blocked::Unknown(Unknown::Config(what.clone())));
    }
    let indexed = indexed_exports(nodes, node, done);
    let mut resolved = Vec::new();
    let mut unknown = None;
    let mut pending: Vec<Name> = Vec::new();
    let mut first_how = "";
    for ((import, imp), from_index) in node.header.imports.iter().zip(&node.imports).zip(&indexed) {
        let Some(imp) = *imp else {
            if may_come(cx.ws, &import.module) {
                unknown.get_or_insert_with(|| {
                    Unknown::Checkout(format!(
                        "the import {} is in no package now, and Lake changes the files of a package before it builds",
                        import.module
                    ))
                });
            }
            continue;
        };
        if let Some(export) = from_index {
            resolved.push(ResolvedImport { import, export });
            continue;
        }
        let d = done[imp]
            .as_ref()
            .ok_or_else(|| Blocked::Unknown(Unknown::Cycle(nodes[imp].name.to_string())))?;
        match &d.export {
            Export::Ready(export) => resolved.push(ResolvedImport {
                import,
                export: export.as_ref(),
            }),
            Export::Pending(how) => {
                if pending.is_empty() {
                    first_how = how;
                }
                if !pending.contains(&import.module) {
                    pending.push(import.module.clone());
                }
            }
            Export::Unknown(why) => {
                unknown.get_or_insert_with(|| Unknown::Import(format!("{} {why}", import.module)));
            }
            Export::Indexed(..) => {}
        }
    }
    if let Some(why) = unknown {
        return Err(Blocked::Unknown(why));
    }
    if !pending.is_empty() {
        return Err(Blocked::Pending(pending, first_how));
    }
    let native = native_libs(nodes, id, pkg, lib, done);
    let source = source_bytes(node).map_err(Blocked::Unknown)?;
    let extra_dep = extra_dep(cx, (pi, lib), epoch, file).map_err(Blocked::Unknown)?;
    let info = ImportInfo::new(&node.name, node.header.is_module, &resolved);
    let input = ModuleInput {
        name: &node.name,
        source_path: &node.source_path,
        source: &source,
        is_module: node.header.is_module,
        imports: &info,
        package: &pkg.name,
        package_id: pkg.id.as_deref(),
        library: &lib.name,
        extra_dep,
        options: &lib.options,
        lean_args: &lib.lean_args,
        platform_independent: lib.platform_independent,
        platform_target: cx.ws.platform_target.as_deref(),
        native_libs: native.as_deref(),
        toolchain: &cx.ws.toolchain,
    };
    Ok((module_trace(epoch, &input), info))
}

/// The `extraDep` part of the trace of a module: from the known custom
/// target of the library, or else from the trace on the disk.
fn extra_dep(
    cx: &Context<'_>,
    (pi, lib): (usize, &Library),
    epoch: Epoch,
    file: Option<&TraceFile>,
) -> Result<ExtraDep, Unknown> {
    Ok(match (&lib.known_dep, &lib.custom_deps) {
        (Some(dep), _) => match cx.job(pi, dep) {
            // Lake registers the target, so its job is one leaf.
            Ok(job) => ExtraDep::Computed(BuildTrace::of_hash(job.hash, "<nil>")),
            Err(why) => {
                return Err(Unknown::CustomTarget(format!(
                    "{}, and zan does not know its job: {why}",
                    dep.target()
                )));
            }
        },
        (None, None) => ExtraDep::Plain,
        (None, Some(what)) => ExtraDep::Recorded(
            file.and_then(|f| recorded_extra_dep(epoch, f))
                .ok_or_else(|| {
                    // The `.ltar` files of a cache keep only the hash of the
                    // trace, so a trace from them has no tree.
                    let what = match file {
                        Some(f) if f.inputs.is_empty() => format!(
                            "{what}, and its trace has only the depHash, so zan cannot \
                             read the hash of {what}"
                        ),
                        _ => what.clone(),
                    };
                    Unknown::CustomTarget(what)
                })?,
        ),
    })
}

/// For each import of the node, its export information if it came from
/// the index.
fn indexed_exports(nodes: &[Node], node: &Node, done: &[Option<Done>]) -> Vec<Option<ExportInfo>> {
    node.imports
        .iter()
        .map(|imp| {
            let i = (*imp)?;
            match &done[i].as_ref()?.export {
                Export::Indexed(hashes, recorded) => {
                    Some(ExportInfo::from_hashes(&nodes[i].name, *hashes, *recorded))
                }
                _ => None,
            }
        })
        .collect()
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

/// The first input of the module itself that has another hash than in the
/// trace on the disk, with the toolchain first. The imports and the targets
/// of the library do not count: they come before the toolchain in the tree,
/// and Lake v4.32 to v4.38 write them in different forms. Without
/// `settings`, only the toolchain and the source count.
fn own_difference(
    ours: &BuildTrace,
    file: &TraceFile,
    source_path: &str,
    settings: bool,
) -> Option<Difference> {
    let ours = ours.to_inputs();
    let disk = &file.inputs;
    let lean = |inputs: &[Input]| {
        inputs
            .iter()
            .position(|i| i.caption.starts_with("Lean ") && i.caption.contains(", commit "))
    };
    let (a, b) = (lean(&ours)?, lean(disk)?);
    let differs = |x: Option<&Input>, y: Option<&Input>| {
        let (x, y) = (x?, y?);
        if BuildTrace::from_input(x)?.hash == BuildTrace::from_input(y)?.hash {
            return None;
        }
        let (x, y) = (std::slice::from_ref(x), std::slice::from_ref(y));
        first_difference(x, y, source_path, &mut Vec::new())
    };
    if let Some(d) = differs(ours.get(a), disk.get(b)) {
        return Some(d);
    }
    // The source is between the toolchain and the options. Its caption is a
    // path, which can be another one.
    let options = disk.get(b + 2).filter(|i| i.caption == "options")?;
    if let Some(d) = differs(ours.get(a + 1), disk.get(b + 1)) {
        return Some(d);
    }
    if !settings {
        return None;
    }
    if let Some(d) = differs(ours.get(a + 2), Some(options)) {
        return Some(d);
    }
    let setting = ours.iter().skip(a + 3).find_map(|x| {
        let key = x.caption.split_once(": ")?.0;
        let same = |y: &&Input| y.caption.split_once(": ").is_some_and(|(k, _)| k == key);
        differs(Some(x), disk.iter().skip(b + 3).find(same))
    });
    // The platform is before the toolchain, if the module depends on it.
    let platform = |inputs: &[Input], lean: usize| {
        let input = inputs.get(lean.checked_sub(1)?)?;
        let other = input.caption == "libs" || input.caption.ends_with("deps");
        (!other).then(|| input.caption.clone())
    };
    setting.or_else(|| {
        let (x, y) = (platform(&ours, a), platform(disk, b));
        let say = |c: &Option<String>| {
            c.as_ref()
                .map_or("no input".to_owned(), |c| format!("{c:?}"))
        };
        (x != y).then(|| Difference {
            path: Vec::new(),
            ours: say(&x),
            disk: say(&y),
        })
    })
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
pub(crate) fn module_path(base: &Path, module: &Name, ext: Option<&str>) -> PathBuf {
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
///
/// The type of an entry comes from the listing, as `Path::is_dir` gives
/// it. Only a symbolic link is followed, with its own fact.
fn walk(dir: &Path, prefix: &Name, out: &mut Vec<Name>) {
    let Ok(entries) = probe::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(file_name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let is_dir = match probe::file_type(&entry) {
            Ok(t) if !t.is_symlink() => t.is_dir(),
            _ => probe::follow(&path).is_ok_and(|m| m.is_dir()),
        };
        let mut name = prefix.clone();
        if is_dir {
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
    fn the_outputs_in_the_artifact_cache() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path();
        assert!(!cache_may_have_outputs(cache, "mathlib"));
        let outputs = cache.join("outputs");
        std::fs::create_dir_all(outputs.join("mathlib")).unwrap();
        assert!(!cache_may_have_outputs(cache, "mathlib"));
        std::fs::write(outputs.join("mathlib/0123.json"), "{}").unwrap();
        assert!(cache_may_have_outputs(cache, "mathlib"));
        assert!(!cache_may_have_outputs(cache, "batteries"));
        // zan cannot read it as a directory, so it can have outputs.
        std::fs::write(outputs.join("batteries"), "").unwrap();
        assert!(cache_may_have_outputs(cache, "batteries"));
    }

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
