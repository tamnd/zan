//! The workspace of `zan-trace`, from the lakefiles that the probe of
//! `zan-probe` read.
//!
//! The probe loads each lakefile with the Lake of the toolchain, a
//! `lakefile.toml` too, and writes the fields with Lake's TOML names. A
//! field with its default value is not there.

use std::collections::HashMap;
use std::hash::BuildHasher;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use zan_imports::Name;
use zan_probe::{Probe, ProbeOutput, Request};
use zan_trace::{
    ExeLink, Executable, Glob, KnownDep, LeanOptions, Library, Native, OptionValue, Package,
    Toolchain, UNKNOWN_WIDGET_LAKEFILE, WIDGET_TARGET, Workspace, is_known_widget_lakefile,
    lakefile_digest,
};
use zan_workspace::{ConfigAt, ConfigReader, PackageConfig, PackageState, ReadError};

use crate::Error;
use crate::env::LakeEnv;
use crate::facets;
use crate::needs::{Raw, Rest, needs};

/// Why zan does not see how Lake builds the modules of a package with a
/// partial probe output, or with an output that does not list the custom
/// targets.
const PARTIAL: &str = "a partial probe output leaves out the custom targets and the facets";

/// The `buildDir` of a package that does not set it.
const BUILD_DIR: &str = ".lake/build";

/// The `leanLibDir` of a package that does not set it.
const LEAN_LIB_DIR: &str = "lib/lean";

/// The `binDir` of a package that does not set it.
const BIN_DIR: &str = "bin";

/// The `nativeLibDir` of a package that does not set it.
const NATIVE_LIB_DIR: &str = "lib";

/// The `irDir` of a package that does not set it.
const IR_DIR: &str = "ir";

/// A reader of the lakefiles of a workspace with the probe. It keeps the
/// output of the probe for each package.
#[derive(Debug)]
pub struct Reader<'a> {
    probe: &'a Probe,
    toolchain: &'a zan_probe::Toolchain,
    outputs: HashMap<String, ProbeOutput>,
}

impl<'a> Reader<'a> {
    /// A reader that runs `probe` with the Lake of `toolchain`.
    pub fn new(probe: &'a Probe, toolchain: &'a zan_probe::Toolchain) -> Self {
        Reader {
            probe,
            toolchain,
            outputs: HashMap::new(),
        }
    }

    /// The output of the probe for each package, by the directory of the
    /// package relative to the root (`.` for the root).
    pub fn outputs(&self) -> &HashMap<String, ProbeOutput> {
        &self.outputs
    }
}

impl ConfigReader for Reader<'_> {
    fn read(&mut self, at: &ConfigAt<'_>) -> Result<PackageConfig, ReadError> {
        let mut request = Request::new(at.ws_dir, at.file);
        request.rel_dir = PathBuf::from(at.rel_dir);
        request.idx = at.idx;
        request.name = at.name.map_or_else(String::new, Name::to_string);
        let loaded = self
            .probe
            .load(self.toolchain, &request)
            .map_err(ReadError::Probe)?;
        let config = zan_workspace::config_of(&loaded.output)?;
        self.outputs.insert(at.rel_dir.to_owned(), loaded.output);
        Ok(config)
    }
}

/// What the plan needs besides the lakefiles.
#[derive(Debug, Clone)]
pub struct Setup {
    /// The tag of the toolchain, such as `v4.36.0`.
    pub tag: String,
    /// The commit that Lake writes in the traces: `LEAN_GITHASH` if it is
    /// set and not empty, else the commit of the toolchain.
    pub githash: String,
    /// `System.Platform.target`, if the caller knows it better than the
    /// probe.
    pub platform: Option<String>,
    /// The environment of the `lake` that runs the build.
    pub env: LakeEnv,
}

/// A workspace that is ready for a plan.
#[derive(Debug, Clone)]
pub struct Loaded {
    /// The workspace of `zan-trace`.
    pub workspace: Workspace,
    /// The targets of each package, in the order of
    /// [`Workspace::packages`].
    pub(crate) targets: Vec<Targets>,
}

impl Loaded {
    /// Why Lake may download a build of the package before it builds, if
    /// it may.
    pub fn download(&self, package: &Name) -> Option<&str> {
        let p = self
            .workspace
            .packages
            .iter()
            .position(|pkg| &pkg.name == package)?;
        self.targets[p].download.as_deref()
    }

    /// Whether Lake's `translate-config` read the lakefile of the package
    /// in place of the probe. Its output leaves out custom targets, so zan
    /// cannot be sure what Lake builds for the package.
    pub fn partial(&self, package: &Name) -> bool {
        self.workspace
            .packages
            .iter()
            .position(|pkg| &pkg.name == package)
            .is_some_and(|p| self.targets[p].partial)
    }
}

/// The targets of a package that `lake build` can name.
#[derive(Debug, Clone, Default)]
pub(crate) struct Targets {
    /// `defaultTargets`.
    pub(crate) defaults: Vec<Name>,
    /// The other targets with a name, and their kind: input files and
    /// directories, custom targets and `extern_lib` targets.
    pub(crate) others: Vec<(Name, String)>,
    /// What the lakefile says that each library needs, in the order of
    /// [`Package::libs`].
    pub(crate) libs: Vec<Raw>,
    /// The same for each executable, in the order of [`Package::exes`].
    pub(crate) exes: Vec<Raw>,
    /// What a library or an executable needs besides modules. It belongs
    /// to the plan if a module of the library is in the plan.
    pub(crate) needs: Vec<(Name, Rest)>,
    /// Why Lake may download a build of the package before it builds.
    pub(crate) download: Option<String>,
    /// What the plan says it does not plan when a module of the package
    /// is in the plan.
    pub(crate) not_planned: Vec<String>,
    /// Whether Lake's `translate-config` read the lakefile in place of
    /// the probe. Its output leaves out custom targets, so zan cannot be
    /// sure what Lake builds for the package.
    pub(crate) partial: bool,
    /// Whether the output leaves out targets or facets ([`PARTIAL`]).
    pub(crate) hidden: bool,
}

/// The workspace of `zan-trace` for the workspace that `ws` loaded, with
/// the root first, then the packages of the manifest, as Lake orders them
/// from v4.36.0. `outputs` are the outputs of the probe ([`Reader`]).
///
/// # Errors
///
/// A package that is not there or that the probe did not read.
pub fn load<S: BuildHasher>(
    ws: &zan_workspace::Workspace,
    outputs: &HashMap<String, ProbeOutput, S>,
    setup: &Setup,
) -> Result<Loaded, Error> {
    let root = outputs
        .get(".")
        .ok_or_else(|| Error::new("the probe did not read the root"))?;
    let ws_cache = setup
        .env
        .artifact_cache
        .or_else(|| option_flag(root.package(), "enableArtifactCache"));
    let platform_target = setup.platform.clone().or_else(|| {
        root.json()
            .get("probe")
            .and_then(|p| p.get("platform"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    let windows = platform_target
        .as_ref()
        .map_or(cfg!(windows), |t| t.contains("windows"));
    let read = |dir: &Path, name: &Name, output: &ProbeOutput| {
        let (mut pkg, not_planned) = package(dir, name, output, ws_cache)?;
        natives(&mut pkg, output, windows);
        Ok::<_, Error>((pkg, not_planned))
    };
    let (first, not_planned) = read(&ws.dir, &ws.config.name, root)?;
    let mut replaced = facets::replaced(&ws.config.name, root, &setup.tag);
    let mut packages = vec![first];
    let mut targets = vec![Targets {
        not_planned,
        ..targets_of(root, None)
    }];
    for pkg in &ws.packages {
        let name = &pkg.entry.name;
        if !matches!(pkg.state, PackageState::Read { .. }) {
            return Err(Error::new(format!(
                "the package {name} is not there or zan cannot read it"
            )));
        }
        let output = outputs
            .get(&pkg.rel_dir)
            .ok_or_else(|| Error::new(format!("the probe did not read the package {name}")))?;
        let dir = ws.dir.join(&pkg.rel_dir);
        let built = dir.join(text(output.package(), "buildDir").unwrap_or(BUILD_DIR));
        let download = download(&setup.env, output.package(), &pkg.entry.scope, &built);
        let (next, not_planned) = read(&dir, name, output)?;
        replaced = replaced.or_else(|| facets::replaced(name, output, &setup.tag));
        packages.push(next);
        targets.push(Targets {
            not_planned,
            ..targets_of(output, download)
        });
    }
    if let Some(why) = &replaced {
        hide_all(&mut packages, why);
    }
    let version_core = setup
        .tag
        .trim_start_matches('v')
        .split('-')
        .next()
        .unwrap_or_default()
        .to_owned();
    let workspace = Workspace {
        packages,
        tag: setup.tag.clone(),
        toolchain: Toolchain {
            version_core,
            githash: setup.githash.clone(),
        },
        platform_target,
        deployment_target: setup.env.deployment_target.clone(),
        lake_cache: setup.env.lake_cache(&ws.dir),
        targets: None,
    };
    let mut loaded = Loaded { workspace, targets };
    resolve_needs(&mut loaded);
    Ok(loaded)
}

/// Make each library and each executable of `packages` unknown for the
/// reason `why`: Lake may build them in a way that zan does not see, so a
/// module with no trace or with a changed source is unknown too.
fn hide_all(packages: &mut [Package], why: &str) {
    let with_old = |old: Option<String>| match old {
        Some(old) => format!("{why}; {old}"),
        None => why.to_owned(),
    };
    for pkg in packages {
        let every = pkg
            .libs
            .iter_mut()
            .chain(pkg.exes.iter_mut().map(|e| &mut e.lib));
        for lib in every {
            lib.hidden = Some(with_old(lib.hidden.take()));
            // The facet can also be one that makes the object files, the
            // static library or the executable, such as `module.c.o`,
            // `lean_lib.static` or `lean_exe.exe`, also for a library with
            // no modules.
            let native = &mut lib.native;
            native.leanc_args = Err(why.to_owned());
            native.objects = Err(why.to_owned());
            native.objects_export = Err(why.to_owned());
            native.other_objects = Some(with_old(native.other_objects.take()));
            native.other_libs = Some(with_old(native.other_libs.take()));
        }
    }
}

/// Find the targets that each library and each executable needs, now that
/// all packages are there.
///
/// Lake links the `extern_lib` targets of the package of an executable and
/// of the packages that it requires (`LeanExe.recBuildExe`). zan does not
/// compute them, so with such a target in any package, the link of an
/// executable is unknown.
fn resolve_needs(loaded: &mut Loaded) {
    let mut packages = loaded.workspace.packages.iter().zip(&loaded.targets);
    let other = packages.find_map(|(pkg, targets)| {
        if pkg.extern_libs {
            Some(format!("the package {} has an `extern_lib`", pkg.name))
        } else if targets.hidden {
            Some(format!("the package {}: {PARTIAL}", pkg.name))
        } else {
            None
        }
    });
    let packages = loaded.workspace.packages.iter_mut();
    for exe in packages.flat_map(|pkg| &mut pkg.exes) {
        exe.link.other.clone_from(&other);
    }
    let mut all = Vec::new();
    for (p, targets) in loaded.targets.iter().enumerate() {
        let pkg = &loaded.workspace.packages[p];
        let find = |lib: &Library, raw: &Raw| {
            let mut found = needs(loaded, p, &lib.name, raw);
            // The plan has the job of `widgetJsAll`, or its own line for a
            // lakefile that zan does not know.
            if lib.known_dep.is_some() || !targets.not_planned.is_empty() {
                found.rest.not_planned.clear();
            }
            found
        };
        let libs: Vec<_> = pkg
            .libs
            .iter()
            .zip(&targets.libs)
            .map(|(l, r)| find(l, r))
            .collect();
        let exes: Vec<_> = pkg
            .exes
            .iter()
            .zip(&targets.exes)
            .map(|(e, r)| find(&e.lib, r))
            .collect();
        all.push((libs, exes));
    }
    for (p, (libs, exes)) in all.into_iter().enumerate() {
        let pkg = &mut loaded.workspace.packages[p];
        let every = pkg
            .libs
            .iter_mut()
            .chain(pkg.exes.iter_mut().map(|e| &mut e.lib));
        for (lib, found) in every.zip(libs.into_iter().chain(exes)) {
            lib.needs = found.targets;
            if found.rest != Rest::default() {
                let needs = (lib.name.clone(), found.rest);
                loaded.targets[p].needs.push(needs);
            }
        }
    }
}

/// `Package.maybeFetchBuildCache` in `src/lake/Lake/Build/Package.lean`:
/// before Lake builds a dependency, it downloads a build of it if
/// `LAKE_NO_CACHE` is not set, the build directory is not there, and the
/// package sets `preferReleaseBuild` (a GitHub release) or its scope is
/// `leanprover` or `leanprover-community` and `ELAN_TOOLCHAIN` is set
/// (Reservoir). zan sets `ELAN_TOOLCHAIN` for each `lake`.
fn download(
    env: &LakeEnv,
    config: &Map<String, Value>,
    scope: &str,
    built: &Path,
) -> Option<String> {
    if env.no_cache || built.exists() {
        return None;
    }
    if flag(config, "preferReleaseBuild") {
        return Some("Lake downloads a GitHub release of the package first".to_owned());
    }
    let reservoir = matches!(scope, "leanprover" | "leanprover-community");
    (reservoir && env.elan_toolchain)
        .then(|| "Lake downloads a Reservoir build of the package first".to_owned())
}

/// Whether the output of the probe leaves out targets or facets ([`PARTIAL`]).
fn hides(output: &ProbeOutput) -> bool {
    let custom = output.json().get("custom_targets");
    output.is_partial() || custom.and_then(Value::as_array).is_none()
}

/// The targets of a package from the output of the probe.
fn targets_of(output: &ProbeOutput, download: Option<String>) -> Targets {
    let defaults = output
        .default_targets()
        .iter()
        .map(|t| spec_name(t))
        .collect();
    let mut others = Vec::new();
    for (key, kind) in [("input_files", "input_file"), ("input_dirs", "input_dir")] {
        for t in output
            .json()
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(name) = t.get("name").and_then(Value::as_str) {
                others.push((Name::parse(name), kind.to_owned()));
            }
        }
    }
    let custom = output
        .json()
        .get("custom_targets")
        .and_then(Value::as_array);
    for t in custom.into_iter().flatten() {
        if let (Some(name), Some(kind)) = (
            t.get("name").and_then(Value::as_str),
            t.get("kind").and_then(Value::as_str),
        ) {
            others.push((Name::parse(name), kind.to_owned()));
        }
    }
    let raw = |target: &Map<String, Value>| Raw {
        extra: [output.package(), target]
            .iter()
            .flat_map(|c| list(c, "extraDepTargets"))
            .collect(),
        needs: list(target, "needs"),
        facets: target.contains_key("defaultFacets").then(|| {
            list(target, "defaultFacets")
                .iter()
                .map(|f| f.strip_prefix("lean_lib.").unwrap_or(f).to_owned())
                .collect()
        }),
    };
    let raws = |targets: &[Value]| {
        let targets = targets.iter().filter_map(Value::as_object);
        targets.map(raw).collect()
    };
    Targets {
        defaults,
        libs: raws(output.lean_libs()),
        exes: raws(output.lean_exes()),
        needs: Vec::new(),
        others,
        download,
        not_planned: Vec::new(),
        partial: output.is_partial(),
        hidden: hides(output),
    }
}

/// Lake's `stringToLegalOrSimpleName`: a name with dots if the text is
/// one, else one part with all the text.
pub(crate) fn spec_name(text: &str) -> Name {
    let name = Name::parse(text);
    if name.is_anonymous() && !text.is_empty() {
        Name::from_strs([text])
    } else {
        name
    }
}

/// A package from the output of the probe, and what the plan does not
/// plan for it. `base` is the name that the workspace gives the package
/// (`Package.baseName`). `ws_cache` is `Workspace.enableArtifactCache?`.
fn package(
    dir: &Path,
    base: &Name,
    output: &ProbeOutput,
    ws_cache: Option<bool>,
) -> Result<(Package, Vec<String>), Error> {
    let config = output.package();
    let orig = config
        .get("name")
        .and_then(Value::as_str)
        .map(Name::parse)
        .ok_or_else(|| Error::new("the probe output has no package name"))?;
    let id = (!flag(config, "bootstrap")).then(|| orig.to_string_unescaped());
    let build_dir = join(dir, text(config, "buildDir").unwrap_or(BUILD_DIR));
    let lib_dir = join(
        &build_dir,
        text(config, "leanLibDir").unwrap_or(LEAN_LIB_DIR),
    );
    let ir_dir = join(&build_dir, text(config, "irDir").unwrap_or(IR_DIR));
    let native_dir = join(
        &build_dir,
        text(config, "nativeLibDir").unwrap_or(NATIVE_LIB_DIR),
    );
    let bin_dir = join(&build_dir, text(config, "binDir").unwrap_or(BIN_DIR));
    let src_dir = join(dir, text(config, "srcDir").unwrap_or("."));
    let custom = output
        .json()
        .get("custom_targets")
        .and_then(Value::as_array);
    let extern_libs = custom.is_some_and(|targets| {
        targets
            .iter()
            .any(|t| t.get("kind").and_then(Value::as_str) == Some("extern_lib"))
    });
    let partial = hides(output);
    let digest = lakefile(dir, output).map(|bytes| lakefile_digest(&bytes));
    let widget = digest
        .as_deref()
        .is_some_and(is_known_widget_lakefile)
        .then_some(dir);
    let mut libs = output
        .lean_libs()
        .iter()
        .filter_map(Value::as_object)
        .map(|lib| library(config, lib, &src_dir, partial, widget))
        .collect::<Result<Vec<_>, Error>>()?;
    let exes = output
        .lean_exes()
        .iter()
        .filter_map(Value::as_object)
        .map(|exe| executable(config, exe, &src_dir, partial))
        .collect::<Result<Vec<_>, Error>>()?;
    // A ProofWidgets lakefile that zan does not know: its modules stay
    // unknown, and the plan says why in one line.
    let mut not_planned = Vec::new();
    if widget.is_none() && orig.to_string_unescaped() == "proofwidgets" {
        for l in &mut libs {
            if let Some(deps) = l.custom_deps.as_mut().filter(|d| needs_widget(d)) {
                deps.push_str("; ");
                deps.push_str(UNKNOWN_WIDGET_LAKEFILE);
                if not_planned.is_empty() {
                    not_planned.push(format!(
                        "the package {base}: {UNKNOWN_WIDGET_LAKEFILE} (sha256 {})",
                        digest.as_deref().unwrap_or("of no lakefile")
                    ));
                }
            }
        }
    }
    // `Package.isArtifactCacheReadable` and `isArtifactCacheWritable` in
    // `src/lake/Lake/Config/Monad.lean`.
    let cache = option_flag(config, "enableArtifactCache").or(ws_cache);
    let package = Package {
        name: base.clone(),
        id,
        lib_dir,
        ir_dir,
        native_dir,
        bin_dir,
        cache_read: cache.unwrap_or(true),
        cache_write: cache.unwrap_or(false),
        libs,
        exes,
        extern_libs,
    };
    Ok((package, not_planned))
}

/// The settings of the object files of a library before zan knows them.
fn unknown_native(name: &Name) -> Native {
    let why = "the probe output has no settings of the object files".to_owned();
    Native {
        leanc_args: Err(why.clone()),
        objects: Err(why.clone()),
        objects_export: Err(why.clone()),
        other_objects: Some(why.clone()),
        other_libs: Some(why),
        ..Native::of_name(name.to_string_unescaped())
    }
}

/// Fill in [`Library::native`] of the libraries and the executables of a
/// package, and [`Executable::link`]. The probe has them in `lib_natives`
/// and `exe_natives`: the values that Lake computes, because `nativeFacets`
/// is a function. An output without them, from an older zan or from `lake
/// translate-config`, leaves the settings unknown. `lake translate-config`
/// leaves out `nativeFacets` with no message, so zan takes no settings from
/// a partial output.
fn natives(pkg: &mut Package, output: &ProbeOutput, windows: bool) {
    if output.is_partial() {
        return;
    }
    let bootstrap = pkg.id.is_none();
    let entries = |key: &str| {
        let list = output.json().get(key).and_then(Value::as_array);
        let list = list.into_iter().flatten().filter_map(Value::as_object);
        list.map(|config| (config, text(config, "name").map(Name::parse)))
    };
    for (config, name) in entries("lib_natives") {
        let lib = pkg.libs.iter_mut().find(|l| Some(&l.name) == name.as_ref());
        if let Some(lib) = lib {
            lib.native = native(config, lib, bootstrap, windows);
        }
    }
    for (config, name) in entries("exe_natives") {
        let mut exes = pkg.exes.iter_mut();
        if let Some(exe) = exes.find(|e| Some(&e.lib.name) == name.as_ref()) {
            exe.lib.native = native(config, &exe.lib, bootstrap, windows);
            if let Some(name) = text(config, "file_name") {
                name.clone_into(&mut exe.link.file_name);
            }
            exe.link.interpreter = flag(config, "interpreter");
            if config.contains_key("link_args") {
                exe.link.args = Ok(list(config, "link_args"));
            }
        }
    }
}

/// The settings of the object files of a library or an executable, from its
/// entry in `lib_natives` or `exe_natives`.
fn native(config: &Map<String, Value>, lib: &Library, bootstrap: bool, windows: bool) -> Native {
    let mut native = unknown_native(&lib.name);
    if let Some(name) = text(config, "lib_name") {
        name.clone_into(&mut native.lib_name);
    }
    if config.contains_key("leanc_args") {
        native.leanc_args = match text(config, "backend") {
            _ if bootstrap => Err("Lake compiles a `bootstrap` package with other files".into()),
            Some("c" | "default") => Ok(list(config, "leanc_args")),
            other => Err(format!("the backend {}", other.unwrap_or("is not known"))),
        };
    }
    for (key, facets) in [
        ("facets", &mut native.objects),
        ("facets_export", &mut native.objects_export),
    ] {
        if config.contains_key(key) {
            *facets = list(config, key)
                .iter()
                .map(|f| object_facet(f, windows))
                .collect();
        }
    }
    for (key, field, other) in [
        ("link_objs", "moreLinkObjs", &mut native.other_objects),
        ("link_libs", "moreLinkLibs", &mut native.other_libs),
    ] {
        *other = match config.get(key).and_then(Value::as_u64) {
            Some(0) => None,
            Some(_) => Some(format!("it has `{field}`")),
            None => Some(format!("the probe output has no `{field}`")),
        };
    }
    native
}

/// Whether the object file of a facet of a module exports the Lean symbols.
/// The rules are those of `Module.coFacetConfig` and the facets beside it in
/// `src/lake/Lake/Build/Module.lean`, for the C backend.
fn object_facet(facet: &str, windows: bool) -> Result<bool, String> {
    match facet.strip_prefix("module.").unwrap_or(facet) {
        "o" | "c.o" => Ok(!windows),
        "o.export" | "c.o.export" => Ok(true),
        "o.noexport" | "c.o.noexport" => Ok(false),
        other => Err(format!("the facet {other} in `nativeFacets`")),
    }
}

/// The bytes of the lakefile that the probe read, as Lake would load it
/// now, or `None` if zan cannot read it.
fn lakefile(dir: &Path, output: &ProbeOutput) -> Option<Vec<u8>> {
    let file = output
        .json()
        .get("inputs")
        .and_then(|i| i.get("lakefile"))
        .and_then(Value::as_str)?;
    std::fs::read(dir.join(file)).ok()
}

/// Whether a list of custom targets names `widgetJsAll`.
fn needs_widget(deps: &str) -> bool {
    deps.split(", ").any(|d| d == WIDGET_TARGET)
}

/// A library from the output of the probe, with the settings that it
/// takes from the package. `widget` is the package directory if the
/// lakefile is a ProofWidgets lakefile that zan knows.
fn library(
    pkg: &Map<String, Value>,
    lib: &Map<String, Value>,
    pkg_src: &Path,
    partial: bool,
    widget: Option<&Path>,
) -> Result<Library, Error> {
    let name = lib
        .get("name")
        .and_then(Value::as_str)
        .map(Name::parse)
        .ok_or_else(|| Error::new("a library in the probe output has no name"))?;
    let mut unknown = Vec::new();
    // A facet that the output leaves out can replace a facet of Lake, so
    // zan does not know if Lake builds a module, also with no trace.
    let hidden = partial.then(|| PARTIAL.to_owned());
    // `LeanLib.buildType` is the lower one of the two, and `debug` is the
    // lowest. It is the only one that sets an option of Lean. The
    // arguments of `leanc` come from the probe.
    let mut options = LeanOptions::new();
    for config in [pkg, lib] {
        match text(config, "buildType") {
            Some("debug") => {
                options.insert(Name::parse("debugAssertions"), OptionValue::Bool(true));
            }
            None | Some("release" | "relWithDebInfo" | "minSizeRel") => {}
            Some(other) => unknown.push(format!("buildType {other}")),
        }
    }
    let roots = if lib.contains_key("roots") {
        names(&list(lib, "roots"), &mut unknown)
    } else {
        vec![name.clone()]
    };
    let globs = if lib.contains_key("globs") {
        list(lib, "globs").iter().map(|g| glob(g)).collect()
    } else {
        roots.iter().cloned().map(Glob::One).collect()
    };
    let options = options
        .append(&lean_options(pkg, &mut unknown))
        .append(&lean_options(lib, &mut unknown));
    let lean_args = [pkg, lib]
        .iter()
        .flat_map(|c| list(c, "moreLeanArgs"))
        .collect();
    let modules = flag(pkg, "precompileModules") || flag(lib, "precompileModules");
    let native: Vec<String> = [
        (pkg, "dynlibs"),
        (pkg, "plugins"),
        (lib, "dynlibs"),
        (lib, "plugins"),
    ]
    .iter()
    .flat_map(|(c, k)| list(c, k))
    .collect();
    let custom: Vec<String> = [
        (pkg, "extraDepTargets"),
        (lib, "extraDepTargets"),
        (lib, "needs"),
    ]
    .iter()
    .flat_map(|(c, k)| list(c, k))
    .collect();
    // zan computes the job only if the library needs `widgetJsAll` and
    // nothing else: the job is then the one leaf of the extra input.
    let known_dep = widget
        .filter(|_| custom == [WIDGET_TARGET] && list(lib, "needs") == [WIDGET_TARGET])
        .map(|dir| KnownDep::WidgetJsAll(dir.to_path_buf()));
    let custom_deps = (known_dep.is_none() && !custom.is_empty()).then(|| custom.join(", "));
    Ok(Library {
        src_dir: join(pkg_src, text(lib, "srcDir").unwrap_or(".")),
        roots,
        globs,
        options,
        lean_args,
        platform_independent: option_flag(lib, "platformIndependent")
            .or_else(|| option_flag(pkg, "platformIndependent")),
        precompile_imports: modules
            || flag(pkg, "precompileImports")
            || flag(lib, "precompileImports"),
        should_precompile: modules || flag(lib, "precompileLibrary"),
        native_libs: (!native.is_empty())
            .then(|| format!("the dynlibs and plugins {}", native.join(", "))),
        custom_deps,
        known_dep,
        needs: Vec::new(),
        unknown: (!unknown.is_empty()).then(|| unknown.join("; ")),
        hidden,
        checkout: None,
        native: unknown_native(&name),
        name,
    })
}

/// An executable from the output of the probe. Its library has the
/// settings of the executable and no roots
/// (`LeanExeConfig.toLeanLibConfig`). The configuration of an executable
/// has no field of a library that this drops.
fn executable(
    pkg: &Map<String, Value>,
    exe: &Map<String, Value>,
    pkg_src: &Path,
    partial: bool,
) -> Result<Executable, Error> {
    let name = text(exe, "name")
        .map(Name::parse)
        .ok_or_else(|| Error::new("an executable in the probe output has no name"))?;
    let file_name = text(exe, "exeName").map_or_else(
        || name.to_string_unescaped().replace('.', "-"),
        str::to_owned,
    );
    let link = ExeLink {
        args: Err("the probe output has no settings of the link".to_owned()),
        ..ExeLink::of_file(file_name)
    };
    let root = text(exe, "root").map_or(name, Name::parse);
    let mut config = exe.clone();
    config.insert("roots".to_owned(), Value::Array(Vec::new()));
    let lib = library(pkg, &config, pkg_src, partial, None)?;
    Ok(Executable { root, lib, link })
}

/// `dir / part`, with no `.` part.
fn join(dir: &Path, part: &str) -> PathBuf {
    if part.is_empty() || part == "." {
        dir.to_path_buf()
    } else {
        dir.join(part)
    }
}

fn text<'a>(config: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    config.get(key).and_then(Value::as_str)
}

fn flag(config: &Map<String, Value>, key: &str) -> bool {
    option_flag(config, key).unwrap_or(false)
}

fn option_flag(config: &Map<String, Value>, key: &str) -> Option<bool> {
    config.get(key).and_then(Value::as_bool)
}

/// The strings of an array.
fn list(config: &Map<String, Value>, key: &str) -> Vec<String> {
    config
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// The names of an array, as Lake writes them, with escapes.
fn names(list: &[String], unknown: &mut Vec<String>) -> Vec<Name> {
    list.iter()
        .filter_map(|s| {
            let name = Name::from_json_str(s);
            if name.is_none() {
                unknown.push(format!("the name `{s}`"));
            }
            name
        })
        .collect()
}

/// A glob as `Glob.toString` writes it: `A.B`, `A.B.+` or `A.B.*`.
fn glob(text: &str) -> Glob {
    if let Some(n) = text.strip_suffix(".+") {
        Glob::Submodules(Name::parse(n))
    } else if let Some(n) = text.strip_suffix(".*") {
        Glob::AndSubmodules(Name::parse(n))
    } else {
        Glob::One(Name::parse(text))
    }
}

/// The `leanOptions` of a configuration. The probe writes each option name
/// with no escapes, as `Name.toString (escape := false)` does.
fn lean_options(config: &Map<String, Value>, unknown: &mut Vec<String>) -> LeanOptions {
    let mut options = LeanOptions::new();
    let Some(map) = config.get("leanOptions").and_then(Value::as_object) else {
        return options;
    };
    for (key, value) in map {
        let value = match value {
            Value::Bool(b) => OptionValue::Bool(*b),
            Value::String(s) => OptionValue::Str(s.clone()),
            Value::Number(n) if n.as_u64().is_some() => {
                OptionValue::Nat(n.as_u64().unwrap_or_default().into())
            }
            other => {
                unknown.push(format!("the option {key} = {other}"));
                continue;
            }
        };
        options.insert(Name::from_strs(key.split('.')), value);
    }
    options
}

/// A workspace for the tests, with the name and the targets of each
/// package as the probe writes them. The first package is the root.
#[cfg(test)]
pub(crate) fn loaded(packages: &[(&str, &str)]) -> Loaded {
    let mut all = Vec::new();
    let mut targets = Vec::new();
    let mut replaced = None;
    for (name, fields) in packages {
        let mut json = serde_json::json!({
            "schema": "zan-probe/1",
            "probe": {"epoch": 1, "lean_githash": "0"},
            "package": {"name": format!("«{name}»")},
            "requires": [], "lean_libs": [], "lean_exes": [], "input_files": [],
            "input_dirs": [], "custom_targets": [], "facets": [], "scripts": [],
            "cache_services": [], "default_targets": [], "post_update_hooks": 0,
        });
        let fields: Value =
            serde_json::from_str(&format!("{{{fields}}}")).unwrap_or_else(|e| panic!("{e}"));
        for (key, value) in fields.as_object().into_iter().flatten() {
            json[key] = value.clone();
        }
        let output = ProbeOutput::parse(json.to_string().as_bytes(), 1, "0")
            .unwrap_or_else(|e| panic!("{e}"));
        let dir = Path::new("/w").join(name);
        let base = Name::from_strs([*name]);
        let (mut package, _) =
            package(&dir, &base, &output, None).unwrap_or_else(|e| panic!("{e}"));
        natives(&mut package, &output, false);
        replaced = replaced.or_else(|| facets::replaced(&base, &output, "v4.37.1"));
        all.push(package);
        targets.push(targets_of(&output, None));
    }
    if let Some(why) = &replaced {
        hide_all(&mut all, why);
    }
    let mut loaded = Loaded {
        workspace: Workspace {
            packages: all,
            tag: "v4.37.1".to_owned(),
            toolchain: Toolchain {
                version_core: "4.37.1".to_owned(),
                githash: "0".to_owned(),
            },
            platform_target: None,
            deployment_target: None,
            lake_cache: PathBuf::from("/w/.lake/cache"),
            targets: None,
        },
        targets,
    };
    resolve_needs(&mut loaded);
    loaded
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;

    fn object(text: &str) -> Map<String, Value> {
        match serde_json::from_str(text) {
            Ok(Value::Object(map)) => map,
            other => panic!("not an object: {other:?}"),
        }
    }

    #[test]
    fn a_library_takes_the_settings_of_its_package() {
        let pkg = object(
            r#"{"name": "demo", "srcDir": "src", "moreLeanArgs": ["-DmaxHeartbeats=1"],
                "leanOptions": {"pp.unicode.fun": true, "maxRecDepth": 700},
                "platformIndependent": true, "precompileModules": false}"#,
        );
        let lib = object(
            r#"{"name": "«my-lib»", "srcDir": "lib", "globs": ["A", "B.+", "C.*"],
                "moreLeanArgs": ["-Dx=1"], "leanOptions": {"maxRecDepth": 800},
                "precompileLibrary": true}"#,
        );
        let l =
            library(&pkg, &lib, Path::new("/w/src"), false, None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(l.name.to_string(), "«my-lib»");
        assert_eq!(l.src_dir, Path::new("/w/src/lib"));
        assert_eq!(l.roots, vec![Name::parse("«my-lib»")]);
        assert_eq!(
            l.globs,
            vec![
                Glob::One(Name::parse("A")),
                Glob::Submodules(Name::parse("B")),
                Glob::AndSubmodules(Name::parse("C")),
            ]
        );
        assert_eq!(l.lean_args, ["-DmaxHeartbeats=1", "-Dx=1"]);
        assert_eq!(
            l.options.get(&Name::parse("maxRecDepth")),
            Some(&OptionValue::Nat(800))
        );
        assert_eq!(
            l.options.get(&Name::parse("pp.unicode.fun")),
            Some(&OptionValue::Bool(true))
        );
        assert_eq!(l.platform_independent, Some(true));
        assert!(!l.precompile_imports);
        assert!(l.should_precompile);
        assert_eq!(l.native_libs, None);
        assert_eq!(l.custom_deps, None);
        assert_eq!(l.unknown, None);
    }

    #[test]
    fn a_package_that_lake_read_is_partial() {
        let loaded = loaded(&[("app", ""), ("mathlib", r#""partial": true"#)]);
        assert!(!loaded.partial(&Name::from_strs(["app"])));
        assert!(loaded.partial(&Name::from_strs(["mathlib"])));
        assert!(!loaded.partial(&Name::from_strs(["other"])));
    }

    #[test]
    fn what_zan_does_not_compute_is_unknown() {
        let pkg = object(r#"{"name": "demo", "buildType": "fast", "extraDepTargets": ["t"]}"#);
        let lib = object(
            r#"{"name": "L", "needs": ["+L.X"], "plugins": ["p"], "leanOptions": {"x": 1.5}}"#,
        );
        let l = library(&pkg, &lib, Path::new("/w"), true, None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(l.globs, vec![Glob::One(Name::parse("L"))]);
        assert_eq!(l.custom_deps.as_deref(), Some("t, +L.X"));
        assert_eq!(l.native_libs.as_deref(), Some("the dynlibs and plugins p"));
        assert_eq!(
            l.unknown.as_deref(),
            Some("buildType fast; the option x = 1.5")
        );
        assert_eq!(l.hidden.as_deref(), Some(PARTIAL));
        let l = library(&pkg, &lib, Path::new("/w"), false, None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(l.hidden, None);
    }

    #[test]
    fn only_the_debug_build_type_sets_an_option() {
        let options = |pkg: &str, lib: &str| {
            let pkg = object(&format!(r#"{{"name": "demo", "buildType": "{pkg}"}}"#));
            let lib = object(&format!(r#"{{"name": "L", "buildType": "{lib}"}}"#));
            let l = library(&pkg, &lib, Path::new("/w"), false, None);
            let l = l.unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(l.unknown, None);
            l.options
        };
        let mut debug = LeanOptions::new();
        debug.insert(Name::parse("debugAssertions"), OptionValue::Bool(true));
        assert_eq!(options("debug", "release"), debug);
        assert_eq!(options("minSizeRel", "debug"), debug);
        assert_eq!(options("relWithDebInfo", "minSizeRel"), LeanOptions::new());
        // The option of the package and of the library come after it.
        let pkg = object(
            r#"{"name": "demo", "buildType": "debug", "leanOptions": {"debugAssertions": false}}"#,
        );
        let lib = object(r#"{"name": "L"}"#);
        let l = library(&pkg, &lib, Path::new("/w"), false, None).unwrap_or_else(|e| panic!("{e}"));
        debug.insert(Name::parse("debugAssertions"), OptionValue::Bool(false));
        assert_eq!(l.options, debug);
    }

    #[test]
    fn a_facet_with_the_name_of_a_facet_of_lake_makes_the_workspace_unknown() {
        let hidden = |loaded: &Loaded| -> Vec<Option<String>> {
            loaded
                .workspace
                .packages
                .iter()
                .flat_map(|p| p.libs.iter().chain(p.exes.iter().map(|e| &e.lib)))
                .map(|l| l.hidden.clone())
                .collect()
        };
        // A facet of its own changes nothing that zan computes.
        let own = loaded(&[
            (
                "app",
                r#""lean_libs": [{"name": "App"}], "lean_exes": [{"name": "app"}]"#,
            ),
            (
                "dep",
                r#""lean_libs": [{"name": "Dep"}],
                   "facets": [{"name": "module.mine", "on": "module"}]"#,
            ),
        ]);
        assert_eq!(hidden(&own), [None, None, None]);
        // The handwritten declaration that replaces `module.olean` in the
        // lakefile of `dep` changes the modules of `app` too.
        let replaced = loaded(&[
            (
                "app",
                r#""lean_libs": [{"name": "App"}], "lean_exes": [{"name": "app"}]"#,
            ),
            (
                "dep",
                r#""lean_libs": [{"name": "Dep"}],
                   "facets": [{"name": "module.mine", "on": "module"},
                              {"name": "module.olean", "on": "module"}]"#,
            ),
        ]);
        let why = "the lakefile of `dep` declares the facet `module.olean`, which replaces the facet of Lake with this name in all packages";
        assert_eq!(
            hidden(&replaced),
            [
                Some(why.to_owned()),
                Some(why.to_owned()),
                Some(why.to_owned())
            ]
        );
    }

    #[test]
    fn an_executable_has_a_library_with_no_roots() {
        let pkg = object(r#"{"name": "demo", "srcDir": "src", "moreLeanArgs": ["-Dp=1"]}"#);
        let exe = object(
            r#"{"name": "«demo-cli»", "root": "Cli.Main", "srcDir": "app",
                "moreLeanArgs": ["-De=1"], "leanOptions": {"maxRecDepth": 800},
                "moreLinkArgs": ["-lm"], "supportInterpreter": true}"#,
        );
        let e =
            executable(&pkg, &exe, Path::new("/w/src"), false).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(e.root, Name::parse("Cli.Main"));
        assert_eq!(e.lib.name, Name::from_strs(["demo-cli"]));
        assert_eq!(e.lib.src_dir, Path::new("/w/src/app"));
        assert_eq!(e.lib.roots, Vec::<Name>::new());
        assert_eq!(e.lib.globs, Vec::<Glob>::new());
        assert!(!e.lib.is_buildable(&e.root));
        assert_eq!(e.lib.lean_args, ["-Dp=1", "-De=1"]);
        assert_eq!(
            e.lib.options.get(&Name::parse("maxRecDepth")),
            Some(&OptionValue::Nat(800))
        );
        assert_eq!(e.lib.unknown, None);
        let plain = object(r#"{"name": "Main"}"#);
        let e = executable(&pkg, &plain, Path::new("/w"), false).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(e.root, Name::parse("Main"));
        assert_eq!(e.lib.src_dir, Path::new("/w"));
        assert!(executable(&pkg, &object("{}"), Path::new("/w"), false).is_err());
    }

    #[test]
    fn a_known_lakefile_gives_the_job_of_widget_js_all() {
        let pkg = object(r#"{"name": "proofwidgets"}"#);
        let dir = Path::new("/w/pw");
        let needs = object(r#"{"name": "ProofWidgets", "needs": ["widgetJsAll"]}"#);
        let l = library(&pkg, &needs, dir, false, Some(dir)).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(l.known_dep, Some(KnownDep::WidgetJsAll(dir.to_path_buf())));
        assert_eq!(l.custom_deps, None);
        let l = library(&pkg, &needs, dir, false, None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(l.known_dep, None);
        assert_eq!(l.custom_deps.as_deref(), Some("widgetJsAll"));
        // Another target, or the target in another place, stays recorded.
        for text in [
            r#"{"name": "test", "needs": ["ProofWidgets.Demos"]}"#,
            r#"{"name": "L", "needs": ["widgetJsAll", "t"]}"#,
            r#"{"name": "L", "extraDepTargets": ["widgetJsAll"]}"#,
        ] {
            let l = library(&pkg, &object(text), dir, false, Some(dir))
                .unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(l.known_dep, None, "{text}");
            assert!(l.custom_deps.is_some(), "{text}");
        }
        let extra = object(r#"{"name": "proofwidgets", "extraDepTargets": ["widgetJsAll"]}"#);
        let l = library(&extra, &needs, dir, false, Some(dir)).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(l.known_dep, None);
        assert!(needs_widget("t, widgetJsAll"));
        assert!(!needs_widget("widgetJsAllX"));
    }

    /// The settings of the object files of the library `L`, from an entry
    /// of `lib_natives`.
    fn native_of(entry: &str) -> Native {
        let fields =
            format!(r#""lean_libs": [{{"name": "L"}}], "lib_natives": [{{"name": "L", {entry}}}]"#);
        let loaded = loaded(&[("app", &fields)]);
        loaded.workspace.packages[0].libs[0].native.clone()
    }

    #[test]
    fn the_probe_gives_the_settings_of_the_object_files() {
        let entry = |backend: &str, facets: &str, objs: u8| {
            format!(
                r#""lib_name": "own", "backend": "{backend}", "link_objs": {objs},
                    "leanc_args": ["-O3", "-DX"], "facets": {facets},
                    "facets_export": ["module.o.export"]"#
            )
        };
        let native = native_of(&entry(
            "default",
            r#"["module.o", "module.c.o.noexport"]"#,
            0,
        ));
        let want = Native {
            lib_name: "own".to_owned(),
            leanc_args: Ok(vec!["-O3".to_owned(), "-DX".to_owned()]),
            objects: Ok(vec![true, false]),
            objects_export: Ok(vec![true]),
            other_objects: None,
            other_libs: Some("the probe output has no `moreLinkLibs`".to_owned()),
        };
        assert_eq!(native, want);
        let native = native_of(&entry("llvm", r#"["module.bc.o", "module.o"]"#, 1));
        assert_eq!(native.leanc_args, Err("the backend llvm".to_owned()));
        let why = "the facet bc.o in `nativeFacets`".to_owned();
        assert_eq!(native.objects, Err(why));
        assert!(native.other_objects.is_some());
    }

    #[test]
    fn an_older_probe_output_has_no_settings_of_the_object_files() {
        let loaded = loaded(&[("app", r#""lean_libs": [{"name": "L"}]"#)]);
        let native = &loaded.workspace.packages[0].libs[0].native;
        assert!(native.leanc_args.is_err());
        assert!(native.objects.is_err());
        assert!(native.objects_export.is_err());
        assert!(native.other_objects.is_some());
    }

    #[test]
    fn the_probe_gives_the_settings_of_an_executable() {
        let loaded = |name: &str, objs: u8, custom: &str| {
            let fields = format!(
                r#""lean_exes": [{{"name": "{name}", "exeName": "own"}}],
                    "custom_targets": [{custom}],
                    "exe_natives": [{{"name": "a.b", "file_name": "own.exe",
                    "backend": "default", "link_objs": {objs}, "link_libs": 0,
                    "leanc_args": ["-O3"], "facets": ["module.o"],
                    "facets_export": ["module.o.export"],
                    "interpreter": true, "link_args": ["-L."]}}]"#
            );
            let loaded = loaded(&[("app", &fields)]);
            loaded.workspace.packages[0].exes[0].clone()
        };
        let exe = loaded("a.b", 0, "");
        let want = ExeLink {
            file_name: "own.exe".to_owned(),
            interpreter: true,
            args: Ok(vec!["-L.".to_owned()]),
            other: None,
        };
        assert_eq!(exe.link, want);
        assert_eq!(exe.lib.native.leanc_args, Ok(vec!["-O3".to_owned()]));
        assert_eq!(exe.lib.native.other_objects, None);
        assert_eq!(exe.lib.native.other_libs, None);
        let why = loaded("a.b", 1, "").lib.native.other_objects;
        assert_eq!(why.as_deref(), Some("it has `moreLinkObjs`"));
        // An `extern_lib` of any package is a part of the link.
        let exe = loaded("a.b", 0, r#"{"name": "x", "kind": "extern_lib"}"#);
        let why = "the package app has an `extern_lib`";
        assert_eq!(exe.link.other.as_deref(), Some(why));
        // An executable without an entry.
        let exe = loaded("other", 0, "");
        assert_eq!(exe.link.file_name, "own");
        assert!(exe.link.args.is_err() && exe.lib.native.leanc_args.is_err());
    }

    #[test]
    fn a_facet_on_windows_does_not_export() {
        for (facet, linux, windows) in [
            ("module.o", true, false),
            ("c.o", true, false),
            ("module.o.export", true, true),
            ("module.c.o.noexport", false, false),
        ] {
            assert_eq!(object_facet(facet, false), Ok(linux), "{facet}");
            assert_eq!(object_facet(facet, true), Ok(windows), "{facet}");
        }
    }

    #[test]
    fn a_spec_name_is_legal_or_simple() {
        assert_eq!(spec_name("Mathlib.Order"), Name::parse("Mathlib.Order"));
        assert_eq!(spec_name("doc-gen4"), Name::from_strs(["doc-gen4"]));
    }

    #[test]
    fn a_dependency_may_download_a_build() {
        let env = |no_cache: bool, elan: bool| LakeEnv {
            cache_dir: OsString::new(),
            artifact_cache: None,
            no_cache,
            elan_toolchain: elan,
            deployment_target: None,
            cwd: PathBuf::from("/"),
        };
        let missing = Path::new("/no/such/dir/.lake/build");
        let plain = object(r#"{"name": "dep"}"#);
        let release = object(r#"{"name": "dep", "preferReleaseBuild": true}"#);
        assert!(download(&env(false, true), &plain, "leanprover-community", missing).is_some());
        assert!(download(&env(false, false), &plain, "leanprover-community", missing).is_none());
        assert!(download(&env(false, true), &plain, "someone", missing).is_none());
        assert!(download(&env(false, false), &release, "someone", missing).is_some());
        assert!(download(&env(true, true), &release, "leanprover", missing).is_none());
        assert!(download(&env(false, true), &release, "leanprover", Path::new("/")).is_none());
    }
}
