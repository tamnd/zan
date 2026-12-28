//! What `lake build` does with the object files, the static library of a
//! library and the file of an executable.
//!
//! The sources are `LeanLib.recCollectLocalModules` and
//! `LeanLib.recBuildStatic` in `src/lake/Lake/Build/Library.lean`,
//! `Module.cFacetConfig`, `Module.recBuildLeanCToOExport` and
//! `Module.recBuildLeanCToONoExport` in `Build/Module.lean`,
//! `LeanExe.recBuildExe` in `Build/Executable.lean`, and `buildLeanO`,
//! `buildLeanExe` and `buildArtifactUnlessUpToDate` in
//! `Build/Common.lean`, of each tag in [`Epoch::tested_tags`]. The rules
//! are the same in each tag, except where this text says so.
//!
//! # The rules
//!
//! 1. The static library of a library has the object files of the modules
//!    of its globs and of the modules that they import from the same
//!    library, an import before its importer. Lake compares the libraries by
//!    name. From v4.38, Lake first sorts the modules of the globs with
//!    `Name.lt`, so `A.C` comes before `A.B.D`. Before, they have the order
//!    of the directory entries.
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
//! library or the executable and its object files.
//!
//! zan knows no file of a library that is [`hidden`](crate::Library::hidden),
//! also if the file is not there: a facet that zan does not see can replace
//! the one that makes the file.
//!
//! # Executables
//!
//! 1. An executable has the object files of its root module, then those of
//!    all modules that the root imports, an import before its importer.
//!    These are the modules of all packages, and each one has the settings
//!    of its own library. The root has the settings of the executable
//!    (`LeanExeConfig.toLeanLibConfig`). The object files export the Lean
//!    symbols if the executable has `supportInterpreter`.
//! 2. `moreLinkObjs` and `moreLinkLibs` of the executable and of each
//!    library of the imports come in too, and the `extern_lib` targets of
//!    the package and of all its dependencies. zan does not compute them,
//!    so with one of them the link is unknown.
//! 3. The trace also has `moreLinkArgs` of the package and of the
//!    executable, the arguments that only an executable has, the toolchain
//!    and the platform. The arguments that only an executable has
//!    (`LeanExe.exeOnlyLinkArgs`) are `-rdynamic` for `supportInterpreter`,
//!    and on Windows the three arguments that link the manifest. Up to
//!    v4.32, Lake has all arguments in one input (`LeanExe.linkArgs`).
//!    From v4.33, the object files and `moreLinkArgs` are the link
//!    information of the root (`Module.recComputeModuleLinkInfo` in
//!    `Build/Module.lean`).
//! 4. `weakLinkArgs` do not enter the trace. A shared library of Lean, which
//!    Windows links for `supportInterpreter` (`LeanExe.sharedLean`), does
//!    not enter it either.
//! 5. From v4.34.0, `MACOSX_DEPLOYMENT_TARGET` enters the trace on macOS
//!    (`buildLeanExeSync`), also if it is not set: Lake then takes `99.0`
//!    (`mkBuildContext` in `Build/Run.lean`).

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use zan_hash::{Hash, str_hash};
use zan_imports::{Header, Name};

use crate::ahead;
use crate::epoch::Epoch;
use crate::fetch::{self, Action, Item, Restore, Saved};
use crate::file::{TraceFile, parse_hash};
use crate::module::{Toolchain, Unknown};
use crate::probe;
use crate::tree::BuildTrace;
use crate::workspace::{
    LibId, Report, Workspace, cache_may_have_outputs, find, module_path, read_source,
};

/// The settings of a library that enter its object files, its static
/// library and the executables that use it. A setting that zan does not
/// compute is an error with the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Native {
    /// `LeanLib.libName`.
    pub lib_name: String,
    /// `LeanLib.leancArgs`: the arguments of the build type, then
    /// `moreLeancArgs` of the package, then those of the library.
    pub leanc_args: Result<Vec<String>, String>,
    /// `LeanLib.weakLeancArgs`: arguments that Lake gives to `leanc` too,
    /// but that do not enter the trace of the object file.
    pub weak_leanc_args: Result<Vec<String>, String>,
    /// `LeanLib.nativeFacets` for the `static` facet: for each object file
    /// of a module, whether it exports the Lean symbols.
    pub objects: Result<Vec<bool>, String>,
    /// `LeanLib.nativeFacets` for the `static.export` facet.
    pub objects_export: Result<Vec<bool>, String>,
    /// Why zan does not know what else is in the static library, such as
    /// `moreLinkObjs`.
    pub other_objects: Option<String>,
    /// Why zan does not know the libraries that an executable takes from
    /// this library, such as `moreLinkLibs`.
    pub other_libs: Option<String>,
}

impl Native {
    /// Whether the object files of a module are the same with these
    /// settings and with those of `other`.
    pub(crate) fn compiles_like(&self, other: &Self) -> bool {
        self.leanc_args == other.leanc_args
            && self.weak_leanc_args == other.weak_leanc_args
            && self.objects == other.objects
            && self.objects_export == other.objects_export
    }
}

/// The settings of an executable that enter its link, besides those in the
/// [`Native`] of its library. A setting that zan does not compute is an
/// error with the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExeLink {
    /// `LeanExe.fileName`.
    pub file_name: String,
    /// `LeanExe.supportInterpreter`.
    pub interpreter: bool,
    /// `moreLinkArgs` of the package, then those of the executable.
    pub args: Result<Vec<String>, String>,
    /// `weakLinkArgs` of the package, then those of the executable: Lake
    /// gives them to the linker too, but they do not enter the trace.
    pub weak_args: Result<Vec<String>, String>,
    /// Why zan does not know what else Lake links, such as an `extern_lib`
    /// target.
    pub other: Option<String>,
}

impl ExeLink {
    /// The settings of an executable that sets none, with this file name.
    pub fn of_file(file_name: impl Into<String>) -> ExeLink {
        ExeLink {
            file_name: file_name.into(),
            interpreter: false,
            args: Ok(Vec::new()),
            weak_args: Ok(Vec::new()),
            other: None,
        }
    }
}

impl Native {
    /// The settings of a library that sets none, with this name.
    pub fn of_name(lib_name: impl Into<String>) -> Native {
        Native {
            lib_name: lib_name.into(),
            leanc_args: Ok(vec!["-O3".to_owned(), "-DNDEBUG".to_owned()]),
            weak_leanc_args: Ok(Vec::new()),
            objects: Ok(vec![!cfg!(windows)]),
            objects_export: Ok(vec![true]),
            other_objects: None,
            other_libs: None,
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

/// A file that `lake build` links.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Link {
    /// A static library.
    Static(StaticLib),
    /// An executable, as (package, executable) indices.
    Exe(usize, usize),
}

impl Link {
    fn package(self) -> usize {
        match self {
            Link::Static(lib) => lib.package,
            Link::Exe(package, _) => package,
        }
    }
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

/// How Lake compiles an object file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compile {
    /// The module.
    pub module: Name,
    /// The `.c` file.
    pub c: PathBuf,
    /// The arguments of `leanc` that enter the trace.
    pub args: Vec<String>,
    /// The arguments of `leanc` that do not enter the trace.
    pub weak_args: Vec<String>,
    /// The hash of the inputs (see [`object_trace`]), if zan knows the `.c`
    /// file before Lake runs.
    pub input: Option<Hash>,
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
    /// How Lake compiles the file. `None` if zan does not know it, or if
    /// Lake keeps the files of the package in its artifact cache.
    pub compile: Option<Compile>,
}

/// A static library or an executable.
#[derive(Debug, Clone)]
pub struct LinkReport {
    /// The library or the executable.
    pub wanted: Link,
    /// The file.
    pub file: PathBuf,
    /// What Lake does.
    pub make: Make,
    /// The object files that Lake links, as indices in
    /// [`NativeReports::objects`]. Empty if zan does not know them.
    pub objects: Vec<usize>,
}

/// The object files, the static libraries and the executables.
#[derive(Debug, Clone, Default)]
pub struct NativeReports {
    /// Each object file one time, in the order in which Lake asks for them.
    pub objects: Vec<ObjectReport>,
    /// The static libraries and the executables, in the order of the
    /// request.
    pub links: Vec<LinkReport>,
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
    let lean = lean_trace(toolchain);
    let c = BuildTrace::nil(format!("{module}:c"))
        .mix(BuildTrace::of_hash(c.0, c.1))
        .mix(lean.clone());
    // `Job.mapM` starts with a new trace and adds the one of the job.
    BuildTrace::nil(NEW)
        .mix(c)
        .mix(lean)
        .mix(args_trace("traceArgs", args))
        .mix(BuildTrace::of_hash(Hash::of_str(platform), platform))
}

/// `addLeanTrace`.
fn lean_trace(toolchain: &Toolchain) -> BuildTrace {
    let Toolchain {
        version_core,
        githash,
    } = toolchain;
    let caption = format!("Lean {version_core}, commit {githash}");
    BuildTrace::of_hash(Hash::of_str(githash), caption)
}

/// `addPureTrace` for a list of arguments.
fn args_trace(name: &str, args: &[String]) -> BuildTrace {
    let mix = |hash: Hash, arg: &String| hash.mix(Hash::of_hashable(str_hash(arg)));
    let caption = format!("{name}: #[{}]", args.join(", "));
    BuildTrace::of_hash(args.iter().fold(Hash::NIL, mix), caption)
}

/// The trace of a list of files (`Job.collectArray`).
fn files_trace(name: &str, files: impl IntoIterator<Item = (Hash, String)>) -> BuildTrace {
    let mix = |t: BuildTrace, (hash, path)| t.mix(BuildTrace::of_hash(hash, path));
    files.into_iter().fold(BuildTrace::nil(name), mix)
}

/// The trace of a static library with these object files.
pub fn static_trace(objects: impl IntoIterator<Item = (Hash, String)>) -> BuildTrace {
    BuildTrace::nil(NEW).mix(files_trace("objs", objects))
}

/// What enters the trace of an executable besides its object files.
#[derive(Debug, Clone)]
pub struct ExeInputs<'a> {
    /// The tag of the toolchain, such as `v4.37.0`.
    pub tag: &'a str,
    /// The toolchain part of the traces.
    pub toolchain: &'a Toolchain,
    /// `System.Platform.target` of the toolchain.
    pub platform: &'a str,
    /// The root module.
    pub root: &'a Name,
    /// `LeanExe.supportInterpreter`.
    pub interpreter: bool,
    /// `moreLinkArgs` of the package, then those of the executable.
    pub args: &'a [String],
    /// `MACOSX_DEPLOYMENT_TARGET`, if it is set.
    pub deployment_target: Option<&'a str>,
}

/// `LeanExe.exeOnlyLinkArgs`: the arguments that Lake gives to the linker
/// only for an executable. On Windows they link a manifest, so that the
/// executable can use Unicode paths.
pub fn exe_only_link_args(windows: bool, interpreter: bool) -> &'static [&'static str] {
    if windows {
        &[
            "-Wl,--whole-archive",
            "-lleanmanifest",
            "-Wl,--no-whole-archive",
        ]
    } else if interpreter {
        &["-rdynamic"]
    } else {
        &[]
    }
}

/// The trace of an executable with these object files, or `None` for a tag
/// that zan did not compare with real traces.
pub fn exe_trace(
    inputs: &ExeInputs<'_>,
    objects: impl IntoIterator<Item = (Hash, String)>,
) -> Option<BuildTrace> {
    let windows = inputs.platform.contains("windows");
    let only = exe_only_link_args(windows, inputs.interpreter);
    let only: Vec<String> = only.iter().map(|a| (*a).to_owned()).collect();
    let lean = lean_trace(inputs.toolchain);
    let platform = BuildTrace::of_hash(Hash::of_str(inputs.platform), inputs.platform);
    if Epoch::for_tag(inputs.tag)? == Epoch::V4_32 {
        // `LeanExe.linkArgs`.
        let (first, last) = if windows {
            (inputs.args, only.as_slice())
        } else {
            (only.as_slice(), inputs.args)
        };
        let trace = BuildTrace::nil(NEW)
            .mix(files_trace("linkObjs", objects))
            .mix(BuildTrace::nil("linkLibs"))
            .mix(lean)
            .mix(args_trace("traceArgs", &[first, last].concat()))
            .mix(platform);
        return Some(trace);
    }
    let info = BuildTrace::nil(format!("{}:linkInfo", inputs.root))
        .mix(files_trace("Module.moreLinkObjs", objects))
        .mix(BuildTrace::nil("Module.moreLinkLibs"))
        .mix(args_trace("Module.moreLinkArgs", inputs.args));
    let trace = BuildTrace::nil(NEW)
        .mix(info)
        .mix(args_trace("LeanExe.exeOnlyLinkArgs", &only))
        .mix(lean)
        .mix(platform);
    if !(inputs.platform.contains("darwin") && Epoch::links_have_deployment_target(inputs.tag)) {
        return Some(trace);
    }
    let version = inputs.deployment_target.unwrap_or("99.0");
    let caption = format!("MACOSX_DEPLOYMENT_TARGET: {version}");
    Some(trace.mix(BuildTrace::of_hash(Hash::of_str(version), caption)))
}

/// What Lake does with the static libraries and the executables `wanted`
/// and their object files. `reports` are the reports of
/// [`crate::trace_workspace`] for targets with these libraries and
/// executables.
pub fn trace_native(ws: &Workspace, reports: &[Report], wanted: &[Link]) -> NativeReports {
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
    let parts: Vec<_> = wanted.iter().map(|&link| cx.parts(link)).collect();
    cx.same_objects();
    let mut links: Vec<LinkReport> = wanted
        .iter()
        .zip(&parts)
        .map(|(&link, parts)| cx.link(link, parts.as_ref()))
        .collect();
    cx.same_links(&mut links, &parts);
    NativeReports {
        objects: cx.objects.into_iter().map(|o| o.report).collect(),
        links,
    }
}

/// What Lake links into a file.
struct Parts {
    /// The object files, as indices in [`Context::objects`].
    objects: Vec<usize>,
    /// The library of each module.
    libs: Vec<Owner>,
}

/// What Lake does with an object file, its hash and the hash of its inputs.
type Made = (Make, Option<Hash>, Option<Hash>);

/// An object file.
struct Object {
    report: ObjectReport,
    /// The library of the module.
    owner: Owner,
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

    /// [`Context::same_objects`] for the files that Lake links, such as the
    /// `static` and the `static.export` facet of a library with the same
    /// object files in both, or two executables with the same root.
    fn same_links(&self, links: &mut [LinkReport], parts: &[Result<Parts, String>]) {
        let same = |a: &Parts, b: &Parts| {
            let hash = |id: usize| self.objects[id].hash;
            a.objects.len() == b.objects.len()
                && a.objects
                    .iter()
                    .zip(&b.objects)
                    .all(|(&a, &b)| a == b || (hash(a).is_some() && hash(a) == hash(b)))
        };
        let settings = |link: Link| match link {
            Link::Static(_) => None,
            Link::Exe(p, e) => {
                let link = &self.ws.packages[p].exes[e].link;
                Some((link.interpreter, &link.args))
            }
        };
        let wanted: Vec<Link> = links.iter().map(|l| l.wanted).collect();
        for (i, link) in links.iter_mut().enumerate() {
            let Ok(mine) = &parts[i] else { continue };
            let package = wanted[i].package();
            let other = parts.iter().enumerate().any(|(j, other)| {
                i != j
                    && package == wanted[j].package()
                    && settings(wanted[i]) == settings(wanted[j])
                    && other.as_ref().is_ok_and(|other| same(mine, other))
            });
            if other && self.ws.packages[package].cache_write {
                link.make.may_come_from_cache();
            }
        }
    }

    fn link(&self, wanted: Link, parts: Result<&Parts, &String>) -> LinkReport {
        let pkg = &self.ws.packages[wanted.package()];
        let file = match wanted {
            Link::Static(lib) => {
                let name = &pkg.libs[lib.library].native.lib_name;
                let prefix = if self.windows() { "" } else { "lib" };
                let export = if lib.export { ".export" } else { "" };
                pkg.native_dir.join(format!("{prefix}{name}.a{export}"))
            }
            Link::Exe(_, e) => pkg.bin_dir.join(&pkg.exes[e].link.file_name),
        };
        let objects = parts.map_or_else(|_| Vec::new(), |parts| parts.objects.clone());
        let make = parts
            .map_err(Clone::clone)
            .and_then(|parts| match wanted {
                Link::Static(lib) => self.static_make(lib, parts, &file),
                Link::Exe(p, e) => self.exe_make((p, e), parts, &file),
            })
            .unwrap_or_else(Make::Unknown);
        LinkReport {
            wanted,
            file,
            make,
            objects,
        }
    }

    fn windows(&self) -> bool {
        self.ws
            .platform_target
            .as_ref()
            .map_or(cfg!(windows), |t| t.contains("windows"))
    }

    /// The object files of a static library or of an executable.
    fn parts(&mut self, wanted: Link) -> Result<Parts, String> {
        let ws = self.ws;
        let (modules, export) = match wanted {
            Link::Static(lib) => {
                let modules = self.local_modules((lib.package, lib.library))?;
                (modules, lib.export)
            }
            Link::Exe(p, e) => (
                self.exe_modules((p, e))?,
                ws.packages[p].exes[e].link.interpreter,
            ),
        };
        let mut out = Parts {
            objects: Vec::new(),
            libs: Vec::new(),
        };
        for (module, owner) in modules {
            let lib = ws.packages[owner.0].library(owner.1);
            if let Some(why) = &lib.hidden {
                return Err(format!("{}: {why}", lib.name));
            }
            let native = &lib.native;
            for &export in native.facets(export).as_ref().map_err(Clone::clone)? {
                out.objects.push(self.object(&module, owner, export));
            }
            if !out.libs.contains(&owner) {
                out.libs.push(owner);
            }
        }
        Ok(out)
    }

    fn static_make(&self, wanted: StaticLib, parts: &Parts, file: &Path) -> Result<Make, String> {
        let lib = &self.ws.packages[wanted.package].libs[wanted.library];
        let native = &lib.native;
        let mut unknown = [&lib.hidden, &native.other_objects, &lib.checkout].into_iter();
        if let Some(why) = unknown.find_map(Option::as_ref) {
            return Err(why.clone());
        }
        let out = Output::read(wanted.package, file, true)?;
        let files = |old: &BuildTrace| old.inputs.first().cloned();
        self.link_make(&out, &parts.objects, files, |objects| {
            Some(static_trace(objects))
        })
    }

    fn exe_make(&self, (p, e): (usize, usize), parts: &Parts, file: &Path) -> Result<Make, String> {
        let ws = self.ws;
        let exe = &ws.packages[p].exes[e];
        for &(q, id) in &parts.libs {
            let lib = ws.packages[q].library(id);
            let native = &lib.native;
            let other = native.other_objects.as_ref().or(native.other_libs.as_ref());
            if let Some(why) = other {
                return Err(format!("{}: {why}", lib.name));
            }
            if let Some(why) = &lib.checkout {
                return Err(why.clone());
            }
        }
        if let Some(why) = &exe.link.other {
            return Err(why.clone());
        }
        let untested = || Unknown::UntestedLake(ws.tag.clone()).to_string();
        let epoch = self.epoch.ok_or_else(untested)?;
        let platform = ws.platform_target.as_deref();
        let inputs = ExeInputs {
            tag: &ws.tag,
            toolchain: &ws.toolchain,
            platform: platform.ok_or_else(|| Unknown::PlatformTarget.to_string())?,
            root: &exe.root,
            interpreter: exe.link.interpreter,
            args: exe.link.args.as_ref().map_err(Clone::clone)?,
            deployment_target: ws.deployment_target.as_deref(),
        };
        let out = Output::read(p, file, true)?;
        let files = |old: &BuildTrace| {
            let first = old.inputs.first()?;
            if epoch == Epoch::V4_32 {
                Some(first.clone())
            } else {
                first.inputs.first().cloned()
            }
        };
        self.link_make(&out, &parts.objects, files, |objects| {
            exe_trace(&inputs, objects)
        })
    }

    /// What Lake does with a file that it links from the object files
    /// `parts`. `trace` gives the trace of the file, and `files` the part of
    /// it that has the object files.
    fn link_make(
        &self,
        out: &Output<'_>,
        parts: &[usize],
        files: impl Fn(&BuildTrace) -> Option<BuildTrace>,
        trace: impl Fn(Vec<(Hash, String)>) -> Option<BuildTrace>,
    ) -> Result<Make, String> {
        let objects: Vec<&Object> = parts.iter().map(|&id| &self.objects[id]).collect();
        // The trace, with the hash that `other` gives for each object file
        // whose hash zan does not know.
        let trace = |other: &dyn Fn(usize) -> Option<Hash>| {
            let object = |(i, o): (usize, &&Object)| {
                let hash = o.hash.or_else(|| other(i))?;
                Some((hash, o.report.file.display().to_string()))
            };
            let objects: Option<Vec<_>> = objects.iter().enumerate().map(object).collect();
            trace(objects?)
        };
        if let Some(trace) = trace(&|_| None) {
            return Ok(self.decide(out, &trace)?.0);
        }
        // Not all hashes are known. The file is surely out of date if its
        // trace differs too when each unknown object file is as in the last
        // link.
        let changed = || {
            let old = out.inputs()?;
            if out.saved.file().is_none_or(|f| f.dep_hash != old.hash) {
                return None;
            }
            let files = files(&old).map_or(Vec::new(), |t| t.inputs);
            if files.len() != objects.len() {
                return Some("it has other object files".to_owned());
            }
            let ours = trace(&|i| Some(files[i].hash))?;
            if ours.hash == old.hash {
                return None;
            }
            difference(&ours, &old).or_else(|| Some("its trace differs".to_owned()))
        };
        if let Some(why) = self.surely(out, changed) {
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
    fn object(&mut self, module: &Name, owner: Owner, export: bool) -> usize {
        if let Some(&id) = self.ids.get(&(module.clone(), export)) {
            self.same_owner(id, owner);
            return id;
        }
        let p = owner.0;
        let ext = if export { "c.o.export" } else { "c.o.noexport" };
        let file = module_path(&self.ws.packages[p].ir_dir, module, Some(ext));
        let ((make, hash, input), compile) = self
            .object_make(module, owner, export, &file)
            .unwrap_or_else(|why| ((Make::Unknown(why), None, None), None));
        let id = self.objects.len();
        self.objects.push(Object {
            report: ObjectReport {
                module: module.clone(),
                package: p,
                export,
                file,
                make,
                compile,
            },
            owner,
            hash,
            input,
        });
        self.ids.insert((module.clone(), export), id);
        id
    }

    /// The object file `id` comes in again, for a module of the library
    /// `owner`. The root of an executable has the library of the executable,
    /// also if another library or another executable has the module. Lake
    /// makes one file, with the settings that it takes first, so zan does
    /// not know the file if they are not the same.
    fn same_owner(&mut self, id: usize, owner: Owner) {
        let ws = self.ws;
        let library = |(p, id): Owner| ws.packages[p].library(id);
        let object = &mut self.objects[id];
        let (a, b) = (library(object.owner), library(owner));
        if object.owner.0 == owner.0
            && a.src_dir == b.src_dir
            && a.native.leanc_args == b.native.leanc_args
        {
            if a.native.weak_leanc_args != b.native.weak_leanc_args {
                object.report.compile = None;
            }
            return;
        }
        let why = format!("{} and {} have it with other settings", a.name, b.name);
        object.report.make = Make::Unknown(why);
        object.report.compile = None;
        (object.hash, object.input) = (None, None);
    }

    /// What Lake does with an object file, its hash and the hash of its
    /// inputs, as in [`Object`], and how Lake compiles it.
    fn object_make(
        &self,
        module: &Name,
        (p, id): Owner,
        export: bool,
        file: &Path,
    ) -> Result<(Made, Option<Compile>), String> {
        let ws = self.ws;
        let lib = ws.packages[p].library(id);
        if let Some(why) = lib.hidden.as_ref().or(lib.checkout.as_ref()) {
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
        let c_file = module_path(&ws.packages[p].ir_dir, module, Some("c"));
        let c_path = c_file.to_string_lossy();
        let weak_args = lib.native.weak_leanc_args.as_ref().ok();
        let weak_args = weak_args.filter(|_| !ws.packages[p].cache_write);
        let compile = |input| {
            weak_args.map(|weak_args| Compile {
                module: module.clone(),
                c: c_file.clone(),
                args: args.clone(),
                weak_args: weak_args.clone(),
                input,
            })
        };
        let trace = |c| object_trace(module, (c, c_path.as_ref()), &ws.toolchain, &args, platform);
        let out = Output::read(p, file, false)?;
        let c = self.c_file(module, p)?;
        if let CFile::Known(c) = c {
            let trace = trace(c);
            let (make, hash) = self.decide(&out, &trace)?;
            let input = Some(trace.hash);
            return Ok(((make, hash, input), compile(input)));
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
            return Ok(((Make::Makes(why), None, input), compile(None)));
        }
        match c {
            CFile::MayChange(why) => Ok(((Make::MayMake(why), None, input), compile(None))),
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
        let roots = lib.modules(self.epoch);
        for root in &roots {
            if find(ws, root) != [(p, l)] {
                return Err(format!("another library has the module {root} too"));
            }
        }
        let placed = roots.into_iter().map(|r| (r, (p, LibId::Lib(l))));
        self.imports_first(&placed.collect::<Vec<_>>(), |at| {
            ws.packages[at.0].libs[at.1].name == lib.name
        })
    }

    /// The modules of an executable in the order of `LeanExe.recBuildExe`:
    /// the root, then the modules that it imports.
    fn exe_modules(&mut self, (p, e): (usize, usize)) -> Result<Vec<Placed>, String> {
        let root = self.ws.packages[p].exes[e].root.clone();
        let mut modules = self.imports_first(&[(root, (p, LibId::Exe(e)))], |_| true)?;
        modules.rotate_right(1);
        Ok(modules)
    }

    /// The modules `roots` and the modules that they import from the
    /// libraries that `follow` takes, an import before its importer.
    fn imports_first(
        &mut self,
        roots: &[Placed],
        follow: impl Fn((usize, usize)) -> bool,
    ) -> Result<Vec<Placed>, String> {
        let ws = self.ws;
        // All headers first, one level of the imports at a time.
        let mut level = roots.to_vec();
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
                    if follow(at) {
                        mine.push((import.module.clone(), (at.0, LibId::Lib(at.1))));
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
        for (root, owner) in roots {
            let mut stack = Vec::new();
            if seen.insert(root) {
                stack.push((root, *owner, 0));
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
            .map(|(m, (p, id))| {
                let src_dir = &self.ws.packages[*p].library(*id).src_dir;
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

/// Whether `lake build` shows messages of the last build of `file` again
/// when the file is up to date: an object file, a static library or an
/// executable. If zan cannot read the trace of the file, it says yes.
pub fn made_with_messages(file: &Path) -> bool {
    Output::read(0, file, false)
        .ok()
        .and_then(|out| out.saved.file().map(TraceFile::shows_log))
        .unwrap_or(true)
}

/// A package and a library of it.
type Owner = (usize, LibId);

/// A module with its package and its library.
type Placed = (Name, Owner);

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
