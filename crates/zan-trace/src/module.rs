//! The trace of one Lean module, as `lake build` computes it.
//!
//! The source is `Module.recFetchSetup` and `Module.recBuildLean` in
//! v4.32, and `Module.recFetchPreSetup` from v4.36, in
//! `src/lake/Lake/Build/Module.lean`.

use std::fmt;

use zan_hash::{Hash, bool_hash, option_hash, str_hash};
use zan_imports::Name;

use crate::epoch::Epoch;
use crate::file::{Input, InputValue, TraceFile};
use crate::import::ImportInfo;
use crate::name::name_hash;
use crate::options::{LeanOptions, OptionValue};
use crate::tree::BuildTrace;

/// The result of a trace computation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// zan knows every input, and this is the trace.
    Known(BuildTrace),
    /// The module depends on a custom target. The subtree of the target is
    /// the one in the trace on the disk, so this trace must not decide that
    /// the module is up to date.
    Recorded(BuildTrace),
    /// zan cannot know the trace. Ask Lake.
    Unknown(Unknown),
}

/// Why zan cannot know a trace.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Unknown {
    /// The Lake version was not compared with real traces.
    UntestedLake(String),
    /// The module depends on a custom target, a `needs` entry or a script,
    /// and there is no trace on the disk to take its subtree from, or the
    /// trace has only the `depHash`.
    CustomTarget(String),
    /// Native libraries enter the trace: precompiled imports, `extern_lib`
    /// targets, `dynlibs` or `plugins`.
    NativeLibs(String),
    /// A module sets `compiler.postponeCompile`.
    PostponeCompile(String),
    /// The library is not platform independent, and the platform of the
    /// toolchain is not known.
    PlatformTarget,
    /// The source file is not UTF-8.
    NotUtf8(String),
    /// A module imports itself.
    ImportsItself(String),
    /// An artifact of an imported module is not in its trace.
    MissingArtifact(String),
    /// An import is not known to be up to date: it has no trace, its trace
    /// differs, or it is unknown itself.
    Import(String),
    /// More than one package or library of the workspace has the module.
    Ambiguous(String),
    /// The source file of the module cannot be read.
    MissingSource(String),
    /// The import header of the module has an error.
    Header(String),
    /// The module is in a cycle of imports, or of imports and `needs`, or it
    /// imports a module of one.
    Cycle(String),
    /// The trace on the disk cannot be read.
    Trace(String),
    /// A value of the configuration that zan does not compute, such as an
    /// option with a value that Lake does not accept.
    Config(String),
    /// An artifact, its `.hash` file or a file of Lake's artifact cache
    /// cannot be read.
    Artifact(String),
    /// Lake downloads an artifact from a cache service, so the result
    /// depends on the network.
    CacheService(String),
    /// Lake changes the files of the package before it builds, for example
    /// with a checkout of the commit of the manifest.
    Checkout(String),
    /// Lake may build the module in a way that zan does not see, for
    /// example with a facet that a lakefile declares and that zan cannot
    /// read. Unlike [`Unknown::Config`], zan does not know that Lake builds
    /// a module with no trace.
    Hidden(String),
}

impl Unknown {
    /// A short name of the reason, the same for all modules with this
    /// reason, such as `native-libs`.
    pub fn kind(&self) -> &'static str {
        match self {
            Unknown::UntestedLake(_) => "untested-lake",
            Unknown::CustomTarget(_) => "custom-target",
            Unknown::NativeLibs(_) => "native-libs",
            Unknown::PostponeCompile(_) => "postpone-compile",
            Unknown::PlatformTarget => "platform-target",
            Unknown::NotUtf8(_) => "not-utf8",
            Unknown::ImportsItself(_) => "imports-itself",
            Unknown::MissingArtifact(_) => "missing-artifact",
            Unknown::Import(_) => "import",
            Unknown::Ambiguous(_) => "ambiguous",
            Unknown::MissingSource(_) => "missing-source",
            Unknown::Header(_) => "header",
            Unknown::Cycle(_) => "cycle",
            Unknown::Trace(_) => "trace",
            Unknown::Config(_) => "config",
            Unknown::Artifact(_) => "artifact",
            Unknown::CacheService(_) => "cache-service",
            Unknown::Checkout(_) => "checkout",
            Unknown::Hidden(_) => "hidden",
        }
    }
}

impl fmt::Display for Unknown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Unknown::UntestedLake(tag) => {
                write!(f, "zan does not compute traces for Lake {tag}")
            }
            Unknown::CustomTarget(what) => write!(f, "the module depends on {what}"),
            Unknown::NativeLibs(what) => write!(f, "native libraries enter the trace: {what}"),
            Unknown::PostponeCompile(m) => write!(f, "{m} sets `compiler.postponeCompile`"),
            Unknown::PlatformTarget => f.write_str("the platform of the toolchain is not known"),
            Unknown::NotUtf8(path) => write!(f, "{path} is not UTF-8"),
            Unknown::ImportsItself(m) => write!(f, "{m} imports itself"),
            Unknown::MissingArtifact(what) => write!(f, "an artifact is not known: {what}"),
            Unknown::Import(what) => write!(f, "the import {what}"),
            Unknown::Ambiguous(what) => write!(f, "the module is in {what}"),
            Unknown::MissingSource(path) => write!(f, "{path} cannot be read"),
            Unknown::Header(what) => write!(f, "the import header has an error: {what}"),
            Unknown::Cycle(m) => write!(f, "{m} is in a build cycle or imports a module of one"),
            Unknown::Trace(what) => write!(f, "the trace cannot be read: {what}"),
            Unknown::Config(what) => write!(f, "zan does not compute {what}"),
            Unknown::Artifact(what) => write!(f, "{what} cannot be read"),
            Unknown::CacheService(what) => {
                write!(f, "Lake downloads {what} from a cache service")
            }
            Unknown::Checkout(what) => f.write_str(what),
            Unknown::Hidden(what) => {
                write!(
                    f,
                    "Lake may build the module in a way that zan does not see: {what}"
                )
            }
        }
    }
}

/// The toolchain part of a module trace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toolchain {
    /// `Lean.versionStringCore`: `major.minor.patch`, with no `-rc2`.
    pub version_core: String,
    /// The commit of the toolchain, or the value of `LEAN_GITHASH` if it is
    /// set and not empty.
    pub githash: String,
}

/// The `extraDep` input of the library of a module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtraDep {
    /// The package has no `extraDepTargets`, and the library has no
    /// `extraDepTargets` and no `needs`.
    Plain,
    /// The subtree from the trace on the disk, for a module whose library
    /// or package depends on a custom target. See [`recorded_extra_dep`].
    Recorded(BuildTrace),
    /// The library needs one custom target whose job zan computes (see
    /// [`crate::KnownDep`]). The value is the trace of the job.
    Computed(BuildTrace),
}

/// The inputs of a module trace that come from the workspace.
#[derive(Debug, Clone)]
pub struct ModuleInput<'a> {
    /// The module name.
    pub name: &'a Name,
    /// The absolute path of the source file, as Lake writes it in the
    /// caption of the source input.
    pub source_path: &'a str,
    /// The bytes of the source file.
    pub source: &'a [u8],
    /// Whether the header starts with `module`.
    pub is_module: bool,
    /// The import traces of the module.
    pub imports: &'a ImportInfo,
    /// `Package.baseName`.
    pub package: &'a Name,
    /// `Package.id?`: the original package name with no escapes, or `None`
    /// for a bootstrap package.
    pub package_id: Option<&'a str>,
    /// The name of the library of the module.
    pub library: &'a Name,
    /// The `extraDep` input of the library.
    pub extra_dep: ExtraDep,
    /// `LeanLib.leanOptions`: the options of the build type, then of the
    /// package, then of the library.
    pub options: &'a LeanOptions,
    /// `LeanLib.leanArgs`: the `moreLeanArgs` of the package, then of the
    /// library. `weakLeanArgs` do not enter the trace.
    pub lean_args: &'a [String],
    /// `platformIndependent` of the library, or else of the package.
    pub platform_independent: Option<bool>,
    /// `System.Platform.target` of the toolchain, such as
    /// `x86_64-unknown-linux-gnu`.
    pub platform_target: Option<&'a str>,
    /// What native libraries the module has, if any: dynlibs of
    /// precompiled imports, `extern_lib` targets with precompiled modules,
    /// `dynlibs` or `plugins`. Any value gives
    /// [`Unknown::NativeLibs`], also with `platformIndependent = true`.
    pub native_libs: Option<&'a str>,
    /// The toolchain.
    pub toolchain: &'a Toolchain,
}

/// The name of the option that postpones code generation.
const POSTPONE_COMPILE: &str = "compiler.postponeCompile";

/// The trace that `lake build` computes for a module.
pub fn module_trace(epoch: Epoch, input: &ModuleInput<'_>) -> Outcome {
    match trace(epoch, input) {
        Ok(t) if matches!(input.extra_dep, ExtraDep::Recorded(_)) || input.imports.recorded => {
            Outcome::Recorded(t)
        }
        Ok(t) => Outcome::Known(t),
        Err(why) => Outcome::Unknown(why),
    }
}

/// Whether the options set `compiler.postponeCompile`.
pub fn postpones_compile(options: &LeanOptions) -> bool {
    matches!(
        options.get(&Name::parse(POSTPONE_COMPILE)),
        Some(OptionValue::Bool(true))
    )
}

fn trace(epoch: Epoch, input: &ModuleInput<'_>) -> Result<BuildTrace, Unknown> {
    let name = input.name;
    if postpones_compile(input.options) {
        return Err(Unknown::PostponeCompile(name.to_string()));
    }
    let text = std::str::from_utf8(input.source)
        .map_err(|_| Unknown::NotUtf8(input.source_path.to_owned()))?;
    let mut deps = BuildTrace::nil("deps")
        .mix(extra_dep(epoch, input))
        .mix(input.imports.trace.clone());
    if epoch.has_ir_sig_imports() && input.is_module {
        deps = deps.mix(input.imports.ir_sig.clone());
    }
    let mut setup = vec![deps];
    // The source says that with `platformIndependent = true` Lake leaves the
    // native libraries out of the trace, but no real trace shows it yet.
    if let Some(what) = input.native_libs {
        return Err(Unknown::NativeLibs(what.to_owned()));
    }
    if input.platform_independent != Some(true) || epoch != Epoch::V4_32 {
        setup.push(libs());
    }
    if input.platform_independent == Some(false) {
        let target = input.platform_target.ok_or(Unknown::PlatformTarget)?;
        setup.push(BuildTrace::of_hash(Hash::of_str(target), target));
    }
    let mut top = BuildTrace::nil(name.to_string());
    if epoch == Epoch::V4_32 {
        let node = setup
            .into_iter()
            .fold(BuildTrace::nil(format!("{name}:deps")), BuildTrace::mix);
        top = top.mix(node);
    } else {
        top = setup.into_iter().fold(top, BuildTrace::mix);
    }
    let tc = input.toolchain;
    let lean_args = input
        .lean_args
        .iter()
        .fold(Hash::NIL, |h, arg| h.mix(Hash::of_hashable(str_hash(arg))));
    let package_id = match input.package_id {
        Some(id) => some(id),
        None => "none".to_owned(),
    };
    Ok(top
        .mix(BuildTrace::of_hash(
            Hash::of_str(&tc.githash),
            format!("Lean {}, commit {}", tc.version_core, tc.githash),
        ))
        .mix(BuildTrace::of_hash(
            Hash::of_text(text.as_bytes()),
            input.source_path,
        ))
        .mix(input.options.trace("options"))
        .mix(BuildTrace::of_hash(
            Hash::of_hashable(bool_hash(input.is_module)),
            format!("isModule: {}", input.is_module),
        ))
        .mix(BuildTrace::of_hash(
            Hash::of_hashable(name_hash(name)),
            format!("Module.name: {name}"),
        ))
        .mix(BuildTrace::of_hash(
            Hash::of_hashable(option_hash(input.package_id.map(str_hash))),
            format!("Package.id?: {package_id}"),
        ))
        .mix(BuildTrace::of_hash(
            lean_args,
            format!("Module.leanArgs: #[{}]", input.lean_args.join(", ")),
        )))
}

/// `toString (some text)`. Lean puts a text with white space in parentheses,
/// if it does not start with a bracket (`addParenHeuristic`).
fn some(text: &str) -> String {
    let bracket = text.starts_with(['(', '[', '{']) || text.starts_with("#[");
    if !bracket && text.contains([' ', '\t', '\r', '\n']) {
        format!("(some ({text}))")
    } else {
        format!("(some {text})")
    }
}

/// The `libs` input with no native libraries.
fn libs() -> BuildTrace {
    [
        "import dynlibs",
        "package external libraries",
        "module dynlibs",
        "module plugins",
    ]
    .into_iter()
    .fold(BuildTrace::nil("libs"), |t, c| t.mix(BuildTrace::nil(c)))
}

/// `LeanLib.recBuildExtraDepTargets` with no targets and no `needs`, or
/// with one target whose job zan computes.
///
/// Lake registers the job of the package, so its trace is a leaf. From
/// v4.37, Lake registers the job of the library too.
fn extra_dep(epoch: Epoch, input: &ModuleInput<'_>) -> BuildTrace {
    match &input.extra_dep {
        ExtraDep::Recorded(t) => t.clone(),
        ExtraDep::Plain | ExtraDep::Computed(_) => {
            let package = BuildTrace::nil(format!("@{}:extraDep", input.package));
            let mut lib = BuildTrace::nil(format!("{}/{}:extraDep", input.package, input.library))
                .mix(package);
            if let ExtraDep::Computed(job) = &input.extra_dep {
                lib = lib.mix(job.clone());
            }
            if epoch.lib_extra_dep_is_leaf() {
                lib.without_inputs()
            } else {
                lib
            }
        }
    }
}

/// The `extraDep` subtree of a module trace on the disk, or `None` if the
/// trace has no such subtree.
///
/// It is the first input of `deps`. In v4.32, `deps` is inside the
/// `{module}:deps` input.
pub fn recorded_extra_dep(epoch: Epoch, file: &TraceFile) -> Option<BuildTrace> {
    let first = |inputs: &[Input]| -> Option<Vec<Input>> {
        match &inputs.first()?.value {
            InputValue::Inputs(inner) => Some(inner.clone()),
            _ => None,
        }
    };
    let mut inputs = file.inputs.clone();
    if epoch == Epoch::V4_32 {
        inputs = first(&inputs)?;
    }
    let deps = inputs.first().filter(|i| i.caption == "deps")?;
    let InputValue::Inputs(deps) = &deps.value else {
        return None;
    };
    let extra = deps.first().filter(|i| i.caption.ends_with(":extraDep"))?;
    BuildTrace::from_input(extra)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn some_puts_parentheses_as_lean_does() {
        for (text, caption) in [
            ("w", "(some w)"),
            ("a-name.b", "(some a-name.b)"),
            ("a name", "(some (a name))"),
            ("(a name", "(some (a name)"),
            ("#a name", "(some (#a name))"),
            ("#[a name", "(some #[a name)"),
            // Lean knows only four white space characters.
            ("a\u{a0}name", "(some a\u{a0}name)"),
        ] {
            assert_eq!(some(text), caption);
        }
    }

    #[test]
    fn native_libs_are_unknown_also_when_platform_independent() {
        let name = Name::parse("A");
        let package = Name::parse("p");
        let imports = ImportInfo::new(&name, false, &[]);
        let options = LeanOptions::new();
        let toolchain = Toolchain {
            version_core: "4.36.0".to_owned(),
            githash: "0".repeat(40),
        };
        let input = ModuleInput {
            name: &name,
            source_path: "/p/A.lean",
            source: b"def a := 1\n",
            is_module: false,
            imports: &imports,
            package: &package,
            package_id: Some("p"),
            library: &package,
            extra_dep: ExtraDep::Plain,
            options: &options,
            lean_args: &[],
            platform_independent: Some(true),
            platform_target: Some("x86_64-unknown-linux-gnu"),
            native_libs: Some("module dynlibs: d"),
            toolchain: &toolchain,
        };
        for epoch in [
            Epoch::V4_32,
            Epoch::V4_33,
            Epoch::V4_36,
            Epoch::V4_37,
            Epoch::V4_38,
        ] {
            let outcome = module_trace(epoch, &input);
            assert!(
                matches!(outcome, Outcome::Unknown(Unknown::NativeLibs(_))),
                "{epoch:?}: {outcome:?}"
            );
            let plain = ModuleInput {
                native_libs: None,
                ..input.clone()
            };
            let outcome = module_trace(epoch, &plain);
            assert!(
                matches!(outcome, Outcome::Known(_)),
                "{epoch:?}: {outcome:?}"
            );
        }
    }
}
