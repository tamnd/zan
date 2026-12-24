//! What `lake build` does with the object files and the static library of
//! a library.
//!
//! The sources are `LeanLib.recCollectLocalModules` and
//! `LeanLib.recBuildStatic` in `src/lake/Lake/Build/Library.lean`,
//! `Module.cFacetConfig`, `Module.recBuildLeanCToOExport` and
//! `Module.recBuildLeanCToONoExport` in `Build/Module.lean`, and
//! `buildLeanO` and `buildArtifactUnlessUpToDate` in `Build/Common.lean`,
//! of each tag in [`Epoch::tested_tags`]. The rules are the same in each
//! tag, except where this text says so.
//!
//! # The rules
//!
//! 1. The static library of a library has the object files of the modules
//!    of its globs and of the modules that they import from the same
//!    library, an import before its importer. Lake compares the libraries by
//!    name. From v4.38, Lake first sorts the modules of the globs by name.
//! 2. An object file comes from the `.c` file of its module. Its trace has
//!    the hash of the `.c` file, the toolchain (two times), the arguments of
//!    `leanc`, and the platform. The trace of the module does not enter: a
//!    module that builds and gives the same `.c` file does not compile
//!    again.
//! 3. The trace of a static library has only the hashes of its object
//!    files.
//! 4. A file is up to date if the `depHash` of its trace is the input hash
//!    and the file is there. Else Lake looks in its artifact cache, if the
//!    package can read it, and else makes the file. A package that can write
//!    to the cache looks there first.
//!
//! So zan knows what Lake does only if it knows the hashes. If a module
//! builds, or may build, its `.c` file can change or not, and the object
//! file only may compile. It surely compiles if it is not there, has no
//! trace, or has another input that changed. The same holds for the static
//! library and its object files.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use zan_hash::{Hash, str_hash};
use zan_imports::{Header, Name, Part};

use crate::ahead;
use crate::epoch::Epoch;
use crate::fetch::{self, Action, Item, Restore, Saved};
use crate::file::parse_hash;
use crate::module::{Toolchain, Unknown};
use crate::probe;
use crate::tree::BuildTrace;
use crate::workspace::{Report, Workspace, cache_may_have_outputs, find, module_path, read_source};

/// The settings of a library that enter its object files and its static
/// library. A setting that zan does not compute is an error with the
/// reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Native {
    /// `LeanLib.libName`.
    pub lib_name: String,
    /// `LeanLib.leancArgs`: the arguments of the build type, then
    /// `moreLeancArgs` of the package, then those of the library.
    pub leanc_args: Result<Vec<String>, String>,
    /// `LeanLib.nativeFacets` for the `static` facet: for each object file
    /// of a module, whether it exports the Lean symbols.
    pub objects: Result<Vec<bool>, String>,
    /// `LeanLib.nativeFacets` for the `static.export` facet.
    pub objects_export: Result<Vec<bool>, String>,
    /// Why zan does not know what else is in the static library, such as
    /// `moreLinkObjs`.
    pub other_objects: Option<String>,
}

impl Native {
    /// The settings of a library that sets none, with this name.
    pub fn of_name(lib_name: impl Into<String>) -> Native {
        Native {
            lib_name: lib_name.into(),
            leanc_args: Ok(vec!["-O3".to_owned(), "-DNDEBUG".to_owned()]),
            objects: Ok(vec![!cfg!(windows)]),
            objects_export: Ok(vec![true]),
            other_objects: None,
        }
    }

    fn facets(&self, export: bool) -> &Result<Vec<bool>, String> {
        if export {
            &self.objects_export
        } else {
            &self.objects
        }
    }
}

/// A static library that `lake build` makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StaticLib {
    /// The index of the package.
    pub package: usize,
    /// The index of the library in the package.
    pub library: usize,
    /// The `static.export` facet, and not the `static` facet.
    pub export: bool,
}

/// What Lake does with a file that it compiles or links.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Make {
    /// The file is up to date.
    UpToDate,
    /// Lake takes the file from its artifact cache.
    Restores,
    /// Lake makes the file. The value says why.
    Makes(String),
    /// Lake makes the file if an input gets another hash, or if the cache
    /// does not have it from another file with the same inputs. The value
    /// says why.
    MayMake(String),
    /// zan does not know what Lake does. The value says why.
    Unknown(String),
}

impl Make {
    /// Another file with the same inputs can put this one in the cache
    /// before Lake makes it.
    fn may_come_from_cache(&mut self) {
        if let Make::Makes(why) = self {
            let why = std::mem::take(why);
            *self = Make::MayMake(format!("{why}, and another file has the same inputs"));
        }
    }
}

/// An object file.
#[derive(Debug, Clone)]
pub struct ObjectReport {
    /// The module.
    pub module: Name,
    /// The index of the package of the module.
    pub package: usize,
    /// Whether the file exports the Lean symbols (`.c.o.export`).
    pub export: bool,
    /// The file.
    pub file: PathBuf,
    /// What Lake does.
    pub make: Make,
}

/// A static library.
#[derive(Debug, Clone)]
pub struct StaticReport {
    /// The library.
    pub wanted: StaticLib,
    /// The file.
    pub file: PathBuf,
    /// What Lake does.
    pub make: Make,
}

/// The object files and the static libraries.
#[derive(Debug, Clone, Default)]
pub struct NativeReports {
    /// Each object file one time, in the order in which Lake asks for them.
    pub objects: Vec<ObjectReport>,
    /// The static libraries, in the order of the request.
    pub libs: Vec<StaticReport>,
}

/// The caption of a trace with no name in Lake. No trace file has it.
const NEW: &str = "<nil>";

/// The trace of an object file. `c` is the hash and the path of the `.c`
/// file, and `args` are all arguments of `leanc` that enter the trace.
pub fn object_trace(
    module: &Name,
    c: (Hash, &str),
    toolchain: &Toolchain,
    args: &[String],
    platform: &str,
) -> BuildTrace {
    let lean = BuildTrace::of_hash(
        Hash::of_str(&toolchain.githash),
        format!(
            "Lean {}, commit {}",
            toolchain.version_core, toolchain.githash
        ),
    );
    let hash = args
        .iter()
        .fold(Hash::NIL, |h, a| h.mix(Hash::of_hashable(str_hash(a))));
    let c = BuildTrace::nil(format!("{module}:c"))
        .mix(BuildTrace::of_hash(c.0, c.1))
        .mix(lean.clone());
    // `Job.mapM` starts with a new trace and adds the one of the job.
    BuildTrace::nil(NEW)
        .mix(c)
        .mix(lean)
        .mix(BuildTrace::of_hash(
            hash,
            format!("traceArgs: #[{}]", args.join(", ")),
        ))
        .mix(BuildTrace::of_hash(Hash::of_str(platform), platform))
}

/// The trace of a static library with these object files.
pub fn static_trace(objects: impl IntoIterator<Item = (Hash, String)>) -> BuildTrace {
    let objects = objects
        .into_iter()
        .fold(BuildTrace::nil("objs"), |t, (hash, path)| {
            t.mix(BuildTrace::of_hash(hash, path))
        });
    BuildTrace::nil(NEW).mix(objects)
}

/// What Lake does with the static libraries `wanted` and their object
/// files. `reports` are the reports of [`crate::trace_workspace`] for
/// targets with these libraries.
pub fn trace_native(ws: &Workspace, reports: &[Report], wanted: &[StaticLib]) -> NativeReports {
    let mut cx = Context {
        ws,
        epoch: Epoch::for_tag(&ws.tag),
        reports: HashMap::new(),
        headers: HashMap::new(),
        restorable: (0..ws.packages.len()).map(|_| OnceCell::new()).collect(),
        ids: HashMap::new(),
        objects: Vec::new(),
    };
    if !wanted.is_empty() {
        cx.reports = reports.iter().map(|r| (&r.module, r)).collect();
    }
    let parts: Vec<_> = wanted.iter().map(|&lib| cx.parts(lib)).collect();
    cx.same_objects();
    let mut libs: Vec<StaticReport> = wanted
        .iter()
        .zip(&parts)
        .map(|(&lib, parts)| cx.static_lib(lib, parts.as_deref()))
        .collect();
    cx.same_libs(&mut libs, &parts);
    NativeReports {
        objects: cx.objects.into_iter().map(|o| o.report).collect(),
        libs,
    }
}

/// An object file.
struct Object {
    report: ObjectReport,
    /// The hash of the file, if zan knows it.
    hash: Option<Hash>,
    /// The hash of its inputs. If zan does not know the `.c` file, this is
    /// the hash with the `.c` file of the last build.
    input: Option<Hash>,
}

/// What zan knows of the `.c` file of a module before Lake runs.
enum CFile {
    Known(Hash),
    /// It can change. The value says why.
    MayChange(String),
    Unknown(String),
}

/// A file that Lake makes, with its trace on the disk.
struct Output<'a> {
    package: usize,
    file: &'a Path,
    trace: PathBuf,
    saved: Saved,
    there: bool,
    /// `restore := true`: Lake copies the file from the cache.
    restore: bool,
}

struct Context<'a> {
    ws: &'a Workspace,
    epoch: Option<Epoch>,
    reports: HashMap<&'a Name, &'a Report>,
    headers: HashMap<Name, Result<Header, Unknown>>,
    restorable: Vec<OnceCell<bool>>,
    /// The object files so far, by module and `export`.
    ids: HashMap<(Name, bool), usize>,
    objects: Vec<Object>,
}

impl Context<'_> {
    /// A package that writes to Lake's artifact cache puts each file there
    /// under the hash of its inputs, also a file that is up to date. So if
    /// two files of the package have the same inputs, Lake can take one of
    /// them from the cache after it has the other one: two `.c` files with
    /// the same bytes, for example.
    fn same_objects(&mut self) {
        let mut count: HashMap<(usize, Hash), usize> = HashMap::new();
        let key = |o: &Object| Some((o.report.package, o.input?));
        for key in self.objects.iter().filter_map(key) {
            *count.entry(key).or_default() += 1;
        }
        for o in &mut self.objects {
            if self.ws.packages[o.report.package].cache_write
                && key(o).is_some_and(|key| count[&key] > 1)
            {
                o.report.make.may_come_from_cache();
            }
        }
    }

    /// [`Context::same_objects`] for static libraries, such as the `static`
    /// and the `static.export` facet of a library with the same object
    /// files in both.
    fn same_libs(&self, libs: &mut [StaticReport], parts: &[Result<Vec<usize>, String>]) {
        let same = |a: &[usize], b: &[usize]| {
            let hash = |id: usize| self.objects[id].hash;
            a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|(&a, &b)| a == b || (hash(a).is_some() && hash(a) == hash(b)))
        };
        let packages: Vec<usize> = libs.iter().map(|l| l.wanted.package).collect();
        for (i, lib) in libs.iter_mut().enumerate() {
            let Ok(mine) = &parts[i] else { continue };
            let other = parts.iter().enumerate().any(|(j, other)| {
                i != j
                    && packages[i] == packages[j]
                    && other.as_ref().is_ok_and(|other| same(mine, other))
            });
            if other && self.ws.packages[packages[i]].cache_write {
                lib.make.may_come_from_cache();
            }
        }
    }

    fn static_lib(&self, wanted: StaticLib, parts: Result<&[usize], &String>) -> StaticReport {
        let ws = self.ws;
        let pkg = &ws.packages[wanted.package];
        let lib = &pkg.libs[wanted.library];
        let mut name = if self.windows() {
            format!("{}.a", lib.native.lib_name)
        } else {
            format!("lib{}.a", lib.native.lib_name)
        };
        if wanted.export {
            name.push_str(".export");
        }
        let file = pkg.native_dir.join(name);
        let make = parts
            .map_err(Clone::clone)
            .and_then(|parts| self.static_make(wanted, parts, &file))
            .unwrap_or_else(Make::Unknown);
        StaticReport { wanted, file, make }
    }

    fn windows(&self) -> bool {
        self.ws
            .platform_target
            .as_ref()
            .map_or(cfg!(windows), |t| t.contains("windows"))
    }

    /// The object files of a static library, as indices in
    /// [`Context::objects`].
    fn parts(&mut self, wanted: StaticLib) -> Result<Vec<usize>, String> {
        let ws = self.ws;
        let mut ids = Vec::new();
        for (module, (p, l)) in self.local_modules((wanted.package, wanted.library))? {
            let native = &ws.packages[p].libs[l].native;
            for &export in native
                .facets(wanted.export)
                .as_ref()
                .map_err(Clone::clone)?
            {
                ids.push(self.object(&module, (p, l), export));
            }
        }
        Ok(ids)
    }

    fn static_make(&self, wanted: StaticLib, parts: &[usize], file: &Path) -> Result<Make, String> {
        let ws = self.ws;
        let lib = &ws.packages[wanted.package].libs[wanted.library];
        if let Some(why) = &lib.native.other_objects {
            return Err(why.clone());
        }
        if let Some(why) = &lib.checkout {
            return Err(why.clone());
        }
        let out = Output::read(wanted.package, file, true)?;
        let objects: Vec<&Object> = parts.iter().map(|&id| &self.objects[id]).collect();
        let known: Option<Vec<(Hash, String)>> = objects
            .iter()
            .map(|o| Some((o.hash?, o.report.file.display().to_string())))
            .collect();
        if let Some(known) = known {
            let trace = static_trace(known);
            return Ok(self.decide(&out, &trace)?.0);
        }
        // Not all hashes are known. The library is surely out of date if a
        // hash that is known is not the one of the trace.
        let old = out.inputs();
        let old = old.as_ref().and_then(|old| old.inputs.first());
        let other = old.is_some_and(|old| {
            old.inputs.len() != objects.len()
                || objects
                    .iter()
                    .zip(&old.inputs)
                    .any(|(o, old)| o.hash.is_some_and(|h| h != old.hash))
        });
        if let Some(why) = self.surely(&out, || other.then(|| "its object files differ".into())) {
            return Ok(Make::Makes(why));
        }
        let what = |o: &&Object, does: &str, why: &str| {
            format!("the object file of {} {does}: {why}", o.report.module)
        };
        let unknown = objects.iter().find_map(|o| match &o.report.make {
            Make::Unknown(why) => Some(what(o, "is unknown", why)),
            _ => None,
        });
        if let Some(why) = unknown {
            return Err(why);
        }
        let first = objects.iter().find_map(|o| match &o.report.make {
            Make::Makes(why) => Some(what(o, "compiles", why)),
            Make::MayMake(why) => Some(what(o, "may compile", why)),
            _ => None,
        });
        Ok(Make::MayMake(first.unwrap_or_default()))
    }

    /// The object file of a module, as its index in [`Context::objects`].
    fn object(&mut self, module: &Name, (p, l): (usize, usize), export: bool) -> usize {
        if let Some(&id) = self.ids.get(&(module.clone(), export)) {
            return id;
        }
        let ext = if export { "c.o.export" } else { "c.o.noexport" };
        let file = module_path(&self.ws.packages[p].ir_dir, module, Some(ext));
        let (make, hash, input) = self
            .object_make(module, (p, l), export, &file)
            .unwrap_or_else(|why| (Make::Unknown(why), None, None));
        let id = self.objects.len();
        self.objects.push(Object {
            report: ObjectReport {
                module: module.clone(),
                package: p,
                export,
                file,
                make,
            },
            hash,
            input,
        });
        self.ids.insert((module.clone(), export), id);
        id
    }

    /// What Lake does with an object file, its hash and the hash of its
    /// inputs, as in [`Object`].
    fn object_make(
        &self,
        module: &Name,
        (p, l): (usize, usize),
        export: bool,
        file: &Path,
    ) -> Result<(Make, Option<Hash>, Option<Hash>), String> {
        let ws = self.ws;
        let lib = &ws.packages[p].libs[l];
        if let Some(why) = &lib.checkout {
            return Err(why.clone());
        }
        let mut args = lib.native.leanc_args.clone()?;
        if export {
            args.push("-DLEAN_EXPORTING".to_owned());
        }
        if self.epoch.is_none() {
            return Err(Unknown::UntestedLake(ws.tag.clone()).to_string());
        }
        let platform = ws
            .platform_target
            .as_deref()
            .ok_or_else(|| Unknown::PlatformTarget.to_string())?;
        let c_path = module_path(&ws.packages[p].ir_dir, module, Some("c"));
        let c_path = c_path.to_string_lossy();
        let trace = |c| object_trace(module, (c, c_path.as_ref()), &ws.toolchain, &args, platform);
        let out = Output::read(p, file, false)?;
        let c = self.c_file(module, p)?;
        if let CFile::Known(c) = c {
            let trace = trace(c);
            let (make, hash) = self.decide(&out, &trace)?;
            return Ok((make, hash, Some(trace.hash)));
        }
        let old = out.inputs();
        let old_c = old.as_ref().and_then(|old| old.inputs.first());
        let input = old_c.map(|c| trace(c.hash).hash);
        let own = || {
            let old = old.as_ref()?;
            let ours = trace(Hash::NIL);
            if old.inputs.len() != ours.inputs.len() {
                return Some("it has other inputs".to_owned());
            }
            let mut pairs = ours.inputs.iter().zip(&old.inputs).skip(1);
            let (ours, old) = pairs.find(|(ours, old)| ours.hash != old.hash)?;
            Some(differs(ours, old))
        };
        if let Some(why) = self.surely(&out, own) {
            return Ok((Make::Makes(why), None, input));
        }
        match c {
            CFile::MayChange(why) => Ok((Make::MayMake(why), None, input)),
            CFile::Unknown(why) => Err(why),
            CFile::Known(_) => unreachable!("the hash is known above"),
        }
    }

    /// The `.c` file of a module, from what Lake does with the module.
    fn c_file(&self, module: &Name, p: usize) -> Result<CFile, String> {
        let pkg = &self.ws.packages[p];
        let Some(report) = self.reports.get(module) else {
            return Ok(CFile::Unknown(format!("zan has no report of {module}")));
        };
        let changes = |does: &str| Ok(CFile::MayChange(format!("the module {does}")));
        let from = match &report.action {
            Action::UpToDate => None,
            Action::Restores(Restore::Cache(from, _)) => Some(from),
            Action::Restores(Restore::Archive(..)) => return changes("comes from an archive"),
            Action::Builds(_) => return changes("builds"),
            Action::MayBuild(_) => return changes("may build"),
            Action::Mismatch(_) => return Ok(CFile::Unknown("the module has a mismatch".into())),
            Action::Unknown(why) => {
                return Ok(CFile::Unknown(format!("the module is unknown: {why}")));
            }
        };
        let text = |why: Unknown| why.to_string();
        let trace = module_path(&pkg.lib_dir, module, Some("trace"));
        if pkg.cache_write || from.is_some() {
            let saved = Saved::read(&trace).map_err(text)?;
            // An outputs file of the cache has the input hash as its name.
            let input_hash = match from.filter(|f| **f != trace) {
                Some(f) => f.file_stem().and_then(|s| s.to_str()).and_then(parse_hash),
                None => saved.file().map(|f| f.dep_hash),
            };
            let item = Item {
                name: module,
                is_module: false,
                pkg,
                epoch: self.epoch.unwrap_or(Epoch::V4_36),
                trace: &trace,
            };
            if let Some(input_hash) = input_hash
                && let Some(c) = fetch::c_in_cache(&item, &self.ws.lake_cache, input_hash, &saved)
                    .map_err(text)?
            {
                return Ok(CFile::Known(c));
            }
            if from.is_some() {
                return Ok(CFile::Unknown("the cache has no `.c` file".to_owned()));
            }
        }
        let c = module_path(&pkg.ir_dir, module, Some("c"));
        let (hash, _) = fetch::file_hash(&c, !pkg.cache_write).map_err(text)?;
        Ok(CFile::Known(hash))
    }

    /// `buildArtifactUnlessUpToDate` for a file with a known trace: what
    /// Lake does, and the hash of the file if Lake does not make it.
    fn decide(&self, out: &Output<'_>, trace: &BuildTrace) -> Result<(Make, Option<Hash>), String> {
        let pkg = &self.ws.packages[out.package];
        let same = out.saved.file().is_some_and(|f| f.dep_hash == trace.hash);
        let cached = || {
            fetch::one_in_cache(
                (&self.ws.lake_cache, pkg, &out.trace),
                trace.hash,
                &out.saved,
            )
            .map_err(|why| why.to_string())
        };
        if pkg.cache_write
            && let Some(hash) = cached()?
        {
            let make = if same && (out.there || !out.restore) {
                Make::UpToDate
            } else {
                Make::Restores
            };
            return Ok((make, Some(hash)));
        }
        if same && out.there {
            let (hash, _) =
                fetch::file_hash(out.file, !pkg.cache_write).map_err(|why| why.to_string())?;
            return Ok((Make::UpToDate, Some(hash)));
        }
        if pkg.cache_read
            && !pkg.cache_write
            && let Some(hash) = cached()?
        {
            return Ok((Make::Restores, Some(hash)));
        }
        let why = out
            .not_there()
            .or_else(|| difference(trace, &out.inputs()?));
        let why = why.unwrap_or_else(|| "its trace differs".to_owned());
        Ok((Make::Makes(why), None))
    }

    /// Why Lake makes a file whatever the unknown part of its trace is:
    /// the file or its trace is not there, or `changed` gives an input that
    /// changed, and Lake's artifact cache cannot have the file.
    fn surely(&self, out: &Output<'_>, changed: impl FnOnce() -> Option<String>) -> Option<String> {
        let changed = changed();
        let pkg = &self.ws.packages[out.package];
        // The outputs in the trace are for the hash in the trace.
        let recorded = changed.is_none() && out.saved.file().is_some_and(|f| f.outputs.is_some());
        let may_restore = pkg.cache_read
            && (recorded
                || *self.restorable[out.package].get_or_init(|| {
                    cache_may_have_outputs(&self.ws.lake_cache, &pkg.name.to_string_unescaped())
                }));
        if may_restore {
            return None;
        }
        out.not_there().or(changed)
    }

    /// `LeanLib.recCollectLocalModules`: the modules of the library in the
    /// order of Lake, each with its package and its library.
    fn local_modules(&mut self, (p, l): (usize, usize)) -> Result<Vec<Placed>, String> {
        let ws = self.ws;
        let lib = &ws.packages[p].libs[l];
        let mut roots = Vec::new();
        for glob in &lib.globs {
            glob.modules(&lib.src_dir, &mut roots);
        }
        if self.epoch == Some(Epoch::V4_38) {
            roots.sort_by(name_cmp);
        }
        for root in &roots {
            if find(ws, root) != [(p, l)] {
                return Err(format!("another library has the module {root} too"));
            }
        }
        // All headers first, one level of the imports at a time.
        let mut level: Vec<Placed> = roots.iter().map(|r| (r.clone(), (p, l))).collect();
        let mut locals: HashMap<Name, Vec<Placed>> = HashMap::new();
        while !level.is_empty() {
            self.load_headers(&level);
            let mut next = Vec::new();
            for (module, _) in level {
                if locals.contains_key(&module) {
                    continue;
                }
                let header = self.headers[&module]
                    .as_ref()
                    .map_err(ToString::to_string)?;
                let mut mine = Vec::new();
                for import in &header.imports {
                    let at = match find(ws, &import.module).as_slice() {
                        [] => continue,
                        [at] => *at,
                        _ => {
                            let why = "is in more than one package";
                            return Err(format!("the import {} {why}", import.module));
                        }
                    };
                    if import.module == module {
                        return Err(Unknown::ImportsItself(module.to_string()).to_string());
                    }
                    if ws.packages[at.0].libs[at.1].name == lib.name {
                        mine.push((import.module.clone(), at));
                    }
                }
                next.extend(mine.iter().cloned());
                locals.insert(module, mine);
            }
            level = next;
        }
        // Depth first, without recursion: a chain of imports can be long.
        let mut out = Vec::with_capacity(locals.len());
        let mut seen = HashSet::new();
        for root in &roots {
            let mut stack = Vec::new();
            if seen.insert(root) {
                stack.push((root, (p, l), 0));
            }
            while let Some((module, at, i)) = stack.pop() {
                if let Some((next, next_at)) = locals[module].get(i) {
                    stack.push((module, at, i + 1));
                    if seen.insert(next) {
                        stack.push((next, *next_at, 0));
                    }
                } else {
                    out.push((module.clone(), at));
                }
            }
        }
        Ok(out)
    }

    /// Read the headers that are not there yet.
    fn load_headers(&mut self, modules: &[Placed]) {
        let new: Vec<(Name, PathBuf)> = modules
            .iter()
            .filter(|(m, _)| !self.headers.contains_key(m))
            .map(|(m, (p, l))| {
                let src_dir = &self.ws.packages[*p].libs[*l].src_dir;
                (m.clone(), module_path(src_dir, m, Some("lean")))
            })
            .collect();
        let headers = ahead::map_each(&new, |(_, path)| read_source(path).1);
        let names = new.into_iter().map(|(m, _)| m);
        self.headers.extend(names.zip(headers));
    }
}

impl Output<'_> {
    fn read(package: usize, file: &Path, restore: bool) -> Result<Output<'_>, String> {
        let mut trace = file.as_os_str().to_owned();
        trace.push(".trace");
        let trace = PathBuf::from(trace);
        Ok(Output {
            package,
            file,
            saved: Saved::read(&trace).map_err(|why| why.to_string())?,
            trace,
            there: probe::exists(file),
            restore,
        })
    }

    /// Why the file is out of date whatever its input hash is.
    fn not_there(&self) -> Option<String> {
        if self.saved.file().is_none() {
            Some(self.saved.why_not())
        } else {
            (!self.there).then(|| format!("{} is missing", self.file.display()))
        }
    }

    /// The inputs of the trace on the disk, if it has them.
    fn inputs(&self) -> Option<BuildTrace> {
        let file = self.saved.file().filter(|f| !f.inputs.is_empty())?;
        BuildTrace::from_inputs("", &file.inputs)
    }
}

/// A module with its package and its library.
type Placed = (Name, (usize, usize));

/// The first input that differs from the one on the disk.
fn difference(ours: &BuildTrace, old: &BuildTrace) -> Option<String> {
    let mut pairs = ours.inputs.iter().zip(&old.inputs);
    let (ours, old) = pairs.find(|(ours, old)| ours.hash != old.hash)?;
    difference(ours, old).or_else(|| Some(differs(ours, old)))
}

/// How an input differs from the one on the disk.
fn differs(ours: &BuildTrace, old: &BuildTrace) -> String {
    // A project that moved has the same files at other paths.
    let file = |t: &BuildTrace| Path::new(&t.caption).file_name().map(ToOwned::to_owned);
    let moved = Path::new(&ours.caption).is_absolute() && file(ours) == file(old);
    if ours.caption == old.caption || moved {
        format!("{} changed", ours.caption)
    } else {
        format!("`{}` was `{}`", ours.caption, old.caption)
    }
}

/// `Name.cmp`: the parts from the root, a number before a string.
fn name_cmp(a: &Name, b: &Name) -> std::cmp::Ordering {
    let key = |part: &Part| match part {
        Part::Num(n) => (0, n.len(), n.clone()),
        Part::Str(s) => (1, 0, s.clone()),
    };
    a.parts().iter().map(key).cmp(b.parts().iter().map(key))
}
