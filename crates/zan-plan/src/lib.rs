//! What `lake build` would do, without Lake: `zan plan`.
//!
//! The plan reads the lakefiles with the probe of `zan-probe`, computes
//! the trace of each module of the targets and of their imports with
//! `zan-trace`, and follows what Lake does with each module. It reads the
//! disk only: it uses no network, runs no Lean and writes nothing in the
//! build directories.
//!
//! # The lists
//!
//! Each module is in exactly one list:
//!
//! - **build**: Lake builds the module. The reason says why: no trace, a
//!   trace that Lake cannot read, a trace that differs (with the first
//!   input that differs), or a missing artifact.
//! - **restore**: Lake does not build the module. It unpacks the `.ltar`
//!   archive of the build directory, or takes the artifacts from its
//!   artifact cache.
//! - **may build**: zan cannot compute the trace before the named imports
//!   have their artifacts. Lake builds the module if one of them gets
//!   other artifacts. Each named import builds, unpacks an archive or may
//!   build. If the toolchain, the source, the options or another setting
//!   of the module itself changed, the module is under "build", because no
//!   artifact of an import can give the old `depHash` back. It stays here
//!   only if Lake's artifact cache has outputs of its package.
//! - **mismatch**: zan computes the hash of a custom target (rule 10),
//!   and the saved trace of the module has another one. A file of the
//!   target changed, and Lake builds the module, or zan computes the hash
//!   wrongly. zan does not try to tell the two cases apart. An importer
//!   of such a module is unknown, with the kind `import`.
//! - **unknown**: zan does not know what Lake does. Lake decides.
//! - **up to date**: the trace is the same and the artifacts are there.
//!
//! If the targets have static libraries or executables, the plan also says
//! what Lake does with each object file (`objects`), and with each static
//! library and each executable (`links`): Lake makes it, may make it, restores it from its artifact
//! cache, or it is up to date (rule 11).
//!
//! The plan is exact if no module has a mismatch, nothing is unknown, and
//! zan plans each target.
//! The text and the JSON say if it is not, and why.
//!
//! # The rules
//!
//! The rules are those of the Lake source in `src/lake/Lake` of each tag
//! from v4.32.0 to v4.38.0-rc2 that zan-trace tested. The `fetch` module of
//! `zan-trace` has the rules for one module, with the functions:
//!
//! 1. `Build/Common.lean` (`readTraceFile`): a missing trace builds; a
//!    trace that Lake cannot parse gives a warning and builds; a trace that
//!    Lake cannot read for another reason, such as a directory, is a Lake
//!    error, so it is unknown.
//! 2. `Build/Module.lean` (`fetchCore`, `checkHashUpToDate'`,
//!    `Module.checkArtifactsExist`): the module is up to date if the
//!    `depHash` of the trace is the input hash and the artifacts are
//!    there. An `.ltar` archive in the IR directory counts as "there"; if
//!    an artifact is missing, Lake unpacks the archive (restore).
//! 3. `Build/Common.lean` (`fetchFileHash`): the importers get the hash in
//!    `<artifact>.hash`, also if it does not match the outputs of the
//!    trace. Then the importers differ and build, and the reason says
//!    that the `.hash` file does not match the trace. If the `.hash` file
//!    is missing or `Hash.load?` cannot read it (it is not exactly 16
//!    lowercase hexadecimal digits), Lake hashes the bytes of the artifact
//!    (`Hash.ofByteArray`, binary for each kind). zan does the same in
//!    memory and writes nothing. Only an artifact that zan cannot read is
//!    unknown.
//! 4. `Build/Module.lean` (`fetchFromCache?`, `resolveModuleOutputs`) and
//!    `Build/Common.lean` (`getArtifacts?`, `resolveArtifact`): if the
//!    package reads Lake's artifact cache, a module that is not up to
//!    date restores if an outputs file for its input hash is there
//!    (`outputs` of the trace, or `outputs/<scope>/<hash>.json` in the
//!    cache), Lake can parse it, and each artifact that it names is in
//!    `artifacts/` of the cache. If an artifact is missing, Lake builds,
//!    except for an outputs file with an `.ltar` archive that is in the
//!    cache: Lake unpacks it. An outputs file that names a cache service
//!    downloads the missing artifact, so it is unknown. The importers of a
//!    restored module take the hashes of the outputs file.
//! 5. `Config/Monad.lean` (`Package.isArtifactCacheReadable`,
//!    `isArtifactCacheWritable`) and `Config/Workspace.lean`
//!    (`Workspace.enableArtifactCache?`): the package option
//!    `enableArtifactCache`, else `LAKE_ARTIFACT_CACHE`, else the option of
//!    the root. Lake reads the cache if the value is not `false`, and
//!    writes to it (and looks there first) only if it is `true`. In the
//!    same way, `restoreAllArtifacts` and `LAKE_RESTORE_ARTIFACTS` say
//!    whether Lake copies each artifact to the build directory
//!    (`Package.restoreAllArtifacts`).
//! 6. `Config/Env.lean` and `Config/Workspace.lean` (`computeLakeCache`):
//!    the cache is in `LAKE_CACHE_DIR`; an empty value means
//!    `.lake/cache` in the root. The plan uses the value that the `lake`
//!    started by zan gets ([`LakeEnv`]), not the value of the shell.
//! 7. `Build/Package.lean` (`Package.maybeFetchBuildCache`): before Lake
//!    builds a dependency whose build directory is not there, it can
//!    download a build of it (Reservoir or a GitHub release). zan does not
//!    use the network, so the modules of such a package that are not up
//!    to date are unknown.
//! 8. `CLI/Build.lean` (`parseTargetSpecs`): with no target, Lake builds
//!    the default targets of the root. A name is a target of a package,
//!    then a package, then a module. zan plans libraries, their `static` and
//!    `static.export` facets, executables and modules. The link of a shared
//!    library, other facets and custom targets are not planned.
//! 9. `Config/LeanExe.lean` (`LeanExe.root`, `LeanExe.toLeanLib`,
//!    `LeanExeConfig.toLeanLibConfig`): the root module of an executable
//!    belongs to a library that Lake makes from the configuration of the
//!    executable, with no roots. zan plans the root and its imports with
//!    this library. If a library also has the root, the build key of the
//!    module is the same, so zan plans it only if that library is in the
//!    same package and builds it the same. Else the plan names the root,
//!    and has no link of the executable.
//! 10. The ProofWidgets lakefile (`widgetJsAll`) and `Build/Common.lean`:
//!     the libraries of ProofWidgets need the custom target `widgetJsAll`.
//!     zan computes its job for the lakefiles that it knows (the SHA-256 of
//!     `lakefile.lean`, see `zan_trace::KnownDep`), with Lake v4.36.0,
//!     v4.37.0 or v4.38.0-rc2. For another lakefile, the plan says so in
//!     one line, and the modules stay unknown. If `widget/js/lake.trace`
//!     does not match the job, Lake runs npm: the plan says so, and is not
//!     exact. zan assumes no `--rehash` and no `--old`.
//! 11. `Build/Library.lean` (`LeanLib.recBuildStatic`), `Build/Module.lean`
//!     (`Module.coFacetConfig`) and `Build/Common.lean` (`buildLeanO`,
//!     `buildArtifactUnlessUpToDate`): a static library has the object
//!     files of its modules, and an object file comes from the `.c` file of
//!     its module. The `native` module of `zan-trace` has the rules. If a
//!     module builds, its `.c` file can stay the same, so Lake may compile
//!     and may link. The settings are those that Lake computes in the probe
//!     (`nativeFacets`, `moreLeancArgs`, `libName`).
//! 12. `Build/Executable.lean` (`LeanExe.recBuildExe`), `Build/Module.lean`
//!     (`Module.recComputeModuleLinkInfo`) and `Build/Common.lean`
//!     (`buildLeanExe`): an executable has the object files of its root and
//!     of all modules that the root imports, also those of other packages.
//!     Its trace has them, `moreLinkArgs`, `supportInterpreter` and, on
//!     macOS from v4.34.0, `MACOSX_DEPLOYMENT_TARGET`. An executable with
//!     `moreLinkObjs`, `moreLinkLibs` or an `extern_lib` target is unknown,
//!     and the plan says why.
//!
//! The verbs in the output of `lake build -v` (`JobAction.verb` in
//! `Build/Job/Basic.lean`) are what the real-build check in the
//! `trace-diff` workflow compares with the plan: `Built` for a module that
//! Lake built. For a restored module, the plan gives the verb (`job`):
//! `Replayed` for the `.ltar` archive of the build directory
//! (`replayIfUpToDate'`), `Unpacked` for an archive in the cache, and
//! `Replayed` or `Reused` for the artifacts of the cache
//! (`replayCachedIfUpToDate`).

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

mod config;
pub mod env;
mod facets;
mod hidden;
mod needs;
mod plan;

use std::fmt;

pub use config::{Loaded, Reader, Setup, load};
pub use env::LakeEnv;
pub use plan::{
    Entry, File, IndexLater, Plan, plan, plan_later, plan_timed, plan_with, plan_with_reports,
};
pub use zan_trace::{IndexConfig, IndexStats, Make};

/// An error of the plan, with a message for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(String);

impl Error {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Error(message.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}
