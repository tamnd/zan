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
    Executable, Glob, KnownDep, LeanOptions, Library, OptionValue, Package, Toolchain,
    UNKNOWN_WIDGET_LAKEFILE, WIDGET_TARGET, Workspace, is_known_widget_lakefile, lakefile_digest,
};
use zan_workspace::{ConfigAt, ConfigReader, PackageConfig, PackageState, ReadError};

use crate::Error;
use crate::env::LakeEnv;
use crate::needs::{Raw, needs};

/// The `buildDir` of a package that does not set it.
const BUILD_DIR: &str = ".lake/build";

/// The `leanLibDir` of a package that does not set it.
const LEAN_LIB_DIR: &str = "lib/lean";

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
    /// What a library or an executable needs and zan does not plan. The
    /// lines belong to the plan if a module of it is in the plan.
    pub(crate) needs: Vec<(Name, Vec<String>)>,
    /// Why Lake may download a build of the package before it builds.
    pub(crate) download: Option<String>,
    /// What the plan says it does not plan when a module of the package
    /// is in the plan.
    pub(crate) not_planned: Vec<String>,
    /// Whether Lake's `translate-config` read the lakefile in place of
    /// the probe. Its output leaves out custom targets, so zan cannot be
    /// sure what Lake builds for the package.
    pub(crate) partial: bool,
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
    let (first, not_planned) = package(&ws.dir, &ws.config.name, root, ws_cache)?;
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
        let (next, not_planned) = package(&dir, name, output, ws_cache)?;
        packages.push(next);
        targets.push(Targets {
            not_planned,
            ..targets_of(output, download)
        });
    }
    let platform_target = setup.platform.clone().or_else(|| {
        root.json()
            .get("probe")
            .and_then(|p| p.get("platform"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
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
        lake_cache: setup.env.lake_cache(&ws.dir),
        targets: None,
    };
    let mut loaded = Loaded { workspace, targets };
    resolve_needs(&mut loaded);
    Ok(loaded)
}

/// Find the targets that each library and each executable needs, now that
/// all packages are there.
fn resolve_needs(loaded: &mut Loaded) {
    let mut all = Vec::new();
    for (p, targets) in loaded.targets.iter().enumerate() {
        let pkg = &loaded.workspace.packages[p];
        let find = |lib: &Library, raw: &Raw| {
            let mut found = needs(loaded, p, &lib.name, raw);
            // The plan has the job of `widgetJsAll`, or its own line for a
            // lakefile that zan does not know.
            if lib.known_dep.is_some() || !targets.not_planned.is_empty() {
                found.not_planned.clear();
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
            if !found.not_planned.is_empty() {
                let line = (lib.name.clone(), found.not_planned);
                loaded.targets[p].needs.push(line);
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
    let partial = output.is_partial() || custom.is_none();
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
        cache_read: cache.unwrap_or(true),
        cache_write: cache.unwrap_or(false),
        libs,
        exes,
        extern_libs,
    };
    Ok((package, not_planned))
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
    if partial {
        unknown.push("the targets of a partial probe output".to_owned());
    }
    for config in [pkg, lib] {
        if let Some(t) = text(config, "buildType").filter(|t| *t != "release") {
            unknown.push(format!("buildType {t}"));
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
    let options = lean_options(pkg, &mut unknown).append(&lean_options(lib, &mut unknown));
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
        checkout: None,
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
    let root = text(exe, "root").map_or(name, Name::parse);
    let mut config = exe.clone();
    config.insert("roots".to_owned(), Value::Array(Vec::new()));
    let lib = library(pkg, &config, pkg_src, partial, None)?;
    Ok(Executable { root, lib })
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
        let (package, _) = package(&dir, &Name::from_strs([*name]), &output, None)
            .unwrap_or_else(|e| panic!("{e}"));
        all.push(package);
        targets.push(targets_of(&output, None));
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
        let pkg = object(r#"{"name": "demo", "buildType": "debug", "extraDepTargets": ["t"]}"#);
        let lib = object(
            r#"{"name": "L", "needs": ["+L.X"], "plugins": ["p"], "leanOptions": {"x": 1.5}}"#,
        );
        let l = library(&pkg, &lib, Path::new("/w"), true, None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(l.globs, vec![Glob::One(Name::parse("L"))]);
        assert_eq!(l.custom_deps.as_deref(), Some("t, +L.X"));
        assert_eq!(l.native_libs.as_deref(), Some("the dynlibs and plugins p"));
        assert_eq!(
            l.unknown.as_deref(),
            Some("the targets of a partial probe output; buildType debug; the option x = 1.5")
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
