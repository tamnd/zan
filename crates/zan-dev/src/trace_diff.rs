//! `zan-dev trace-diff`: compute the trace of each module of a workspace
//! with `zan-trace` and compare it with the `.trace` file that Lake wrote.
//!
//! The command reads each lakefile of the workspace with the probe of
//! `zan-probe`, which loads it with the Lake of the toolchain, for a
//! `lakefile.toml` too. The probe keeps its programs and its outputs in a
//! temporary directory, or its programs in `--tools DIR`, so the command
//! writes nothing in the workspace.
//!
//! It prints the number of modules in each class and one line for each
//! module that differs from its trace, with the first input that differs:
//!
//! ```text
//! Mathlib.Logic.Basic: lean > Mathlib/Logic/Basic.lean: zan 1a2b..., disk 3c4d...
//! ```
//!
//! `--json` prints the same as one JSON object. The command fails if a
//! module differs from its trace. An unknown module is not a failure: zan
//! does not compute its trace, and says why.
//!
//! Lake writes the commit of the toolchain in each trace, or the value of
//! `LEAN_GITHASH` if it is set and not empty. The command does the same,
//! so run it with the environment of the build.

use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use zan_imports::Name;
use zan_probe::{Probe, ProbeOutput, Request};
use zan_trace::{
    Class, Glob, LeanOptions, Library, OptionValue, Package, Report, Toolchain, Workspace,
    trace_workspace,
};
use zan_workspace::{ConfigAt, ConfigReader, PackageConfig, PackageState, ReadError};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const USAGE: &str = "usage: zan-dev trace-diff WORKSPACE --toolchain DIR [--tools DIR] [--platform TARGET] [--json]";

/// The `buildDir` of a package that does not set it.
const BUILD_DIR: &str = ".lake/build";

/// The `leanLibDir` of a package that does not set it.
const LEAN_LIB_DIR: &str = "lib/lean";

#[derive(Debug)]
struct Options {
    workspace: PathBuf,
    toolchain: PathBuf,
    tools: Option<PathBuf>,
    platform: Option<String>,
    json: bool,
}

fn parse_options(args: &[String]) -> Result<Options> {
    let mut workspace = None;
    let mut toolchain = None;
    let mut tools = None;
    let mut platform = None;
    let mut json = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--toolchain" => toolchain = Some(PathBuf::from(value()?)),
            "--tools" => tools = Some(PathBuf::from(value()?)),
            "--platform" => platform = Some(value()?.clone()),
            "--json" => json = true,
            other if other.starts_with('-') => {
                return Err(format!("unknown option `{other}`\n{USAGE}").into());
            }
            other if workspace.is_none() => workspace = Some(PathBuf::from(other)),
            other => return Err(format!("unexpected argument `{other}`\n{USAGE}").into()),
        }
    }
    Ok(Options {
        workspace: workspace.ok_or(USAGE)?,
        toolchain: toolchain.ok_or(USAGE)?,
        tools,
        platform,
        json,
    })
}

pub(crate) fn run(args: &[String]) -> Result<()> {
    let opts = parse_options(args)?;
    let toolchain = zan_probe::Toolchain::open(&opts.toolchain)?;
    let tag = toolchain
        .release()
        .map(ToString::to_string)
        .ok_or("the toolchain has no release version")?;
    let githash = match std::env::var("LEAN_GITHASH") {
        Ok(v) if !v.is_empty() => v,
        _ => toolchain.githash().to_owned(),
    };
    let scratch = tempfile::tempdir()?;
    let tools = opts
        .tools
        .clone()
        .unwrap_or_else(|| scratch.path().join("tools"));
    let probe = Probe::new(tools, scratch.path().join("probe"));
    let mut reader = Reader {
        probe: &probe,
        toolchain: &toolchain,
        outputs: HashMap::new(),
    };
    let found = zan_workspace::find_root(&opts.workspace, None)?;
    let loaded = zan_workspace::Workspace::load(&found, &mut reader)?;
    let ws = workspace(&loaded, &reader.outputs, &tag, &githash, opts.platform)?;
    let reports = trace_workspace(&ws);
    let summary = Summary::of(&reports);
    if opts.json {
        println!("{}", report_json(&tag, &githash, &summary, &reports));
    } else {
        print_text(&tag, &githash, &summary, &reports);
    }
    if summary.failures > 0 {
        return Err(format!("{} modules differ from their traces", summary.failures).into());
    }
    Ok(())
}

/// Reads each lakefile with the probe and keeps the output, by the
/// package directory relative to the root.
struct Reader<'a> {
    probe: &'a Probe,
    toolchain: &'a zan_probe::Toolchain,
    outputs: HashMap<String, ProbeOutput>,
}

impl ConfigReader for Reader<'_> {
    fn read(&mut self, at: &ConfigAt<'_>) -> std::result::Result<PackageConfig, ReadError> {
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

/// The workspace of `zan-trace`: the root first, then the packages of the
/// manifest, as Lake orders them from v4.36.0. The order only changes the
/// order of the output.
fn workspace(
    loaded: &zan_workspace::Workspace,
    outputs: &HashMap<String, ProbeOutput>,
    tag: &str,
    githash: &str,
    platform: Option<String>,
) -> Result<Workspace> {
    let root = outputs.get(".").ok_or("the probe did not read the root")?;
    let mut packages = vec![package(&loaded.dir, &loaded.config.name, root)?];
    for pkg in &loaded.packages {
        let name = &pkg.entry.name;
        if !matches!(pkg.state, PackageState::Read { .. }) {
            return Err(format!("the package {name} is not there or zan cannot read it").into());
        }
        let output = outputs
            .get(&pkg.rel_dir)
            .ok_or_else(|| format!("the probe did not read the package {name}"))?;
        packages.push(package(&loaded.dir.join(&pkg.rel_dir), name, output)?);
    }
    let platform_target = platform.or_else(|| {
        root.json()
            .get("probe")
            .and_then(|p| p.get("platform"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    let version_core = tag
        .trim_start_matches('v')
        .split('-')
        .next()
        .unwrap_or_default()
        .to_owned();
    Ok(Workspace {
        packages,
        tag: tag.to_owned(),
        toolchain: Toolchain {
            version_core,
            githash: githash.to_owned(),
        },
        platform_target,
    })
}

/// A package from the output of the probe. `base` is the name that the
/// workspace gives the package (`Package.baseName`).
fn package(dir: &Path, base: &Name, output: &ProbeOutput) -> Result<Package> {
    let config = output.package();
    let orig = config
        .get("name")
        .and_then(Value::as_str)
        .map(Name::parse)
        .ok_or("the probe output has no package name")?;
    let id = (!flag(config, "bootstrap")).then(|| orig.to_string_unescaped());
    let lib_dir = join(
        &join(dir, text(config, "buildDir").unwrap_or(BUILD_DIR)),
        text(config, "leanLibDir").unwrap_or(LEAN_LIB_DIR),
    );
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
    let libs = output
        .lean_libs()
        .iter()
        .filter_map(Value::as_object)
        .map(|lib| library(config, lib, &src_dir, partial))
        .collect::<Result<Vec<_>>>()?;
    Ok(Package {
        name: base.clone(),
        id,
        lib_dir,
        libs,
        extern_libs,
    })
}

/// A library from the output of the probe, with the settings that it
/// takes from the package.
fn library(
    pkg: &Map<String, Value>,
    lib: &Map<String, Value>,
    pkg_src: &Path,
    partial: bool,
) -> Result<Library> {
    let name = lib
        .get("name")
        .and_then(Value::as_str)
        .map(Name::parse)
        .ok_or("a library in the probe output has no name")?;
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
        custom_deps: (!custom.is_empty()).then(|| custom.join(", ")),
        unknown: (!unknown.is_empty()).then(|| unknown.join("; ")),
        name,
    })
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

/// The number of modules in each class.
#[derive(Debug, Default)]
struct Summary {
    same_tree: usize,
    same_dep_hash: usize,
    differs: usize,
    unknown: BTreeMap<&'static str, usize>,
    recorded: usize,
    recorded_differs: usize,
    no_trace: usize,
    /// The modules that differ, and the recorded modules that differ.
    failures: usize,
}

impl Summary {
    fn of(reports: &[Report]) -> Summary {
        let mut s = Summary::default();
        for r in reports {
            match &r.class {
                Class::SameTree => s.same_tree += 1,
                Class::SameDepHash => s.same_dep_hash += 1,
                Class::Differs(_) => s.differs += 1,
                Class::Unknown(u) => *s.unknown.entry(u.kind()).or_default() += 1,
                Class::Recorded(None) => s.recorded += 1,
                Class::Recorded(Some(_)) => s.recorded_differs += 1,
                Class::NoTrace => s.no_trace += 1,
            }
        }
        s.failures = s.differs + s.recorded_differs;
        s
    }

    fn unknown_total(&self) -> usize {
        self.unknown.values().sum()
    }
}

fn print_text(tag: &str, githash: &str, s: &Summary, reports: &[Report]) {
    println!("toolchain {tag} ({githash}), {} modules", reports.len());
    println!("{:>8}  same tree", s.same_tree);
    println!("{:>8}  same depHash, no tree on the disk", s.same_dep_hash);
    println!("{:>8}  differs", s.differs);
    println!("{:>8}  unknown", s.unknown_total());
    for (kind, n) in &s.unknown {
        println!("{n:>8}    {kind}");
    }
    println!("{:>8}  recorded, the same", s.recorded);
    println!("{:>8}  recorded, differs", s.recorded_differs);
    println!("{:>8}  no trace", s.no_trace);
    for r in reports {
        match &r.class {
            Class::Differs(d) => println!("differs: {}: {d}", r.module),
            Class::Recorded(Some(d)) => println!("recorded, differs: {}: {d}", r.module),
            // An unknown import only repeats the reason of the import.
            Class::Unknown(u) if u.kind() != "import" => {
                println!("unknown: {}: {u}", r.module);
            }
            _ => {}
        }
    }
}

fn report_json(tag: &str, githash: &str, s: &Summary, reports: &[Report]) -> Value {
    let modules: Vec<Value> = reports.iter().map(module_json).collect();
    json!({
        "tag": tag,
        "githash": githash,
        "counts": {
            "same_tree": s.same_tree,
            "same_dep_hash": s.same_dep_hash,
            "differs": s.differs,
            "unknown": s.unknown_total(),
            "unknown_by_kind": s.unknown,
            "recorded": s.recorded,
            "recorded_differs": s.recorded_differs,
            "no_trace": s.no_trace,
        },
        "modules": modules,
    })
}

fn module_json(r: &Report) -> Value {
    let (class, reason, difference) = match &r.class {
        Class::SameTree => ("same_tree", None, None),
        Class::SameDepHash => ("same_dep_hash", None, None),
        Class::Differs(d) => ("differs", None, Some(d)),
        Class::Unknown(u) => ("unknown", Some(u), None),
        Class::Recorded(d) => ("recorded", None, d.as_ref()),
        Class::NoTrace => ("no_trace", None, None),
    };
    json!({
        "module": r.module.to_string(),
        "package": r.package.as_ref().map(ToString::to_string),
        "library": r.library.as_ref().map(ToString::to_string),
        "trace": r.trace.as_ref().map(|p| p.display().to_string()),
        "class": class,
        "reason_kind": reason.map(zan_trace::Unknown::kind),
        "reason": reason.map(ToString::to_string),
        "difference": difference.map(|d| json!({"path": d.path, "zan": d.ours, "disk": d.disk})),
    })
}

#[cfg(test)]
mod tests {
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
        let l = library(&pkg, &lib, Path::new("/w/src"), false).unwrap_or_else(|e| panic!("{e}"));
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
    fn what_zan_does_not_compute_is_unknown() {
        let pkg = object(r#"{"name": "demo", "buildType": "debug", "extraDepTargets": ["t"]}"#);
        let lib = object(
            r#"{"name": "L", "needs": ["+L.X"], "plugins": ["p"], "leanOptions": {"x": 1.5}}"#,
        );
        let l = library(&pkg, &lib, Path::new("/w"), true).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(l.globs, vec![Glob::One(Name::parse("L"))]);
        assert_eq!(l.custom_deps.as_deref(), Some("t, +L.X"));
        assert_eq!(l.native_libs.as_deref(), Some("the dynlibs and plugins p"));
        assert_eq!(
            l.unknown.as_deref(),
            Some("the targets of a partial probe output; buildType debug; the option x = 1.5")
        );
    }

    #[test]
    fn the_options_need_a_workspace_and_a_toolchain() {
        let args = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert!(parse_options(&args(&["ws"])).is_err());
        let opts = parse_options(&args(&["ws", "--toolchain", "t", "--json"]))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(opts.workspace, Path::new("ws"));
        assert!(opts.json);
        assert!(parse_options(&args(&["ws", "--toolchain", "t", "--nope"])).is_err());
    }
}
