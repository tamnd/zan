//! Read a `lakefile.lean` with the Lake library of its own toolchain.
//!
//! A `lakefile.lean` is a Lean program, so only Lean can read it. zan builds
//! a small Lean program, the probe, once for each toolchain. The probe links
//! the toolchain's Lake, loads one package configuration as Lake does, and
//! writes it as `zan-probe/1` JSON. zan keeps the JSON in a cache, so the
//! next load of an unchanged lakefile reads one small file and runs no Lean
//! (spec 8.6).
//!
//! ```no_run
//! use zan_probe::{Probe, Request, Toolchain};
//!
//! let toolchain = Toolchain::open("/home/me/.elan/toolchains/leanprover--lean4---v4.38.0-rc2")?;
//! let probe = Probe::new("/home/me/.cache/zan/tools-v1", "/work/proj/.lake/zan/probe");
//! let loaded = probe.load(&toolchain, &Request::new("/work/proj", "lakefile.lean"))?;
//! for r in loaded.output.requires() {
//!     println!("{} {:?}", r.name, r.source);
//! }
//! # Ok::<(), zan_probe::Error>(())
//! ```
//!
//! The probe never writes into Lake's `.lake/config`. It writes one file
//! only, its output, which zan names in the `run` directory of its cache.
//!
//! zan has a probe source, an epoch, for each range of Lake versions, and a
//! table of the toolchains that it tested. For a toolchain that is not in
//! the table, zan tries the epoch of the nearest older toolchain in the
//! table. If that probe does not compile, or zan cannot build or start a
//! probe, zan asks the toolchain's own Lake with
//! `lake translate-config toml` (spec 8.6.6). That answer is partial: it has
//! no scripts, custom targets, facets or hooks.
//!
//! With `LAKE_SANDBOX=1`, zan does not run the code of a `lakefile.lean`
//! at all: it has no sandbox. See [`check_unsandboxed`].

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

mod cache;
mod compile;
mod epoch;
mod error;
mod key;
mod lake;
mod output;
mod run;
mod sandbox;
mod toolchain;

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

pub use epoch::{EPOCHS, Epoch, KNOWN, Known, for_githash, nearest_older};
pub use error::{Error, Limit};
pub use output::{ProbeOutput, Require, Source, Version};
pub use run::Limits;
pub use sandbox::{
    LAKE_INADVISABLY_NO_SANDBOX, LAKE_SANDBOX, SandboxAsk, Unsandboxed, check_unsandboxed,
    lake_has_sandbox,
};
pub use toolchain::{Toolchain, platform};

use cache::Cache;
use epoch::LAKE;
use key::KeyInputs;

/// The output schema of the probe.
pub const SCHEMA: &str = "zan-probe/1";

/// One package configuration to load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// The workspace root directory.
    pub ws_dir: PathBuf,
    /// The package directory, relative to the workspace root.
    pub rel_dir: PathBuf,
    /// The configuration file, relative to the package directory.
    pub file: PathBuf,
    /// The package's index in the workspace. The root package is 0.
    pub idx: u32,
    /// The package name that the workspace gives it. The root package has
    /// none, so this is empty for it. The probe reads it with Lean's
    /// `String.toName`, so give it with escapes, as the probe writes names:
    /// `«Http.lean»` is one part, and `Http.lean` is the two parts `Http` and
    /// `lean`.
    pub name: String,
    /// The `-K` options, by name.
    pub options: BTreeMap<String, String>,
    /// Directories with the `.olean` files of local lakefile imports. zan
    /// gives them to the probe in `LEAN_PATH`. Most lakefiles import Lake
    /// only and need none.
    pub lean_path: Vec<PathBuf>,
}

impl Request {
    /// Load `file` of the root package in `ws_dir`.
    pub fn new(ws_dir: impl Into<PathBuf>, file: impl Into<PathBuf>) -> Self {
        Self {
            ws_dir: ws_dir.into(),
            rel_dir: PathBuf::from("."),
            file: file.into(),
            idx: 0,
            name: String::new(),
            options: BTreeMap::new(),
            lean_path: Vec::new(),
        }
    }

    /// The same request with the workspace directory free of symbolic
    /// links. The probe resolves them for `__dir__`, so the key must use the
    /// same path.
    fn resolved(&self) -> Result<Self, Error> {
        let ws_dir =
            std::fs::canonicalize(&self.ws_dir).map_err(Error::io("find", &self.ws_dir))?;
        Ok(Self {
            ws_dir,
            ..self.clone()
        })
    }

    /// The package directory.
    pub fn package_dir(&self) -> PathBuf {
        if self.rel_dir == Path::new(".") {
            self.ws_dir.clone()
        } else {
            self.ws_dir.join(&self.rel_dir)
        }
    }

    /// The configuration file.
    pub fn config_file(&self) -> PathBuf {
        self.package_dir().join(&self.file)
    }
}

/// The result of a load.
#[derive(Debug, Clone)]
pub struct Loaded {
    /// The configuration.
    pub output: ProbeOutput,
    /// The cache key, 64 hex digits.
    pub key: String,
    /// `true` if the probe ran, `false` if the output came from the cache.
    pub fresh: bool,
    /// Lean's messages about the lakefile, for example warnings, then
    /// anything that the lakefile wrote to standard output. This is empty
    /// for a cache hit.
    pub messages: String,
}

/// What the probe does, for a progress line. The probe builds and runs
/// only on a cache miss, so a cache hit gives no steps.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum Step<'a> {
    /// Another zan holds the lock of the probe build, and zan waits for it.
    Wait {
        /// The process that holds the lock, if the lock file names it.
        holder: Option<u32>,
    },
    /// zan builds the probe for the toolchain with this Lean commit. This
    /// takes about 10 seconds of CPU time, once for each toolchain.
    Build {
        /// The Lean commit of the toolchain.
        githash: &'a str,
    },
    /// The probe reads this configuration file, for example
    /// "Reading lakefile.lean".
    Read {
        /// The configuration file.
        file: &'a Path,
    },
    /// The probe or Lake has read this configuration file for
    /// [`Limits::slow`] (10 seconds), and it goes on. This comes at most
    /// once for each run. The command tells the user once, for example
    /// "Reading lakefile.lean with Lean, this can take a while on a busy
    /// disk". Most of a slow run is often the wait for the toolchain's
    /// `.olean` files on a busy disk, and that wait does not count in the
    /// CPU time limit.
    Slow {
        /// The configuration file.
        file: &'a Path,
    },
    /// zan asks the toolchain's Lake to read this configuration file,
    /// because the probe cannot do it.
    Lake {
        /// The configuration file.
        file: &'a Path,
        /// Why the probe cannot read it, for example
        /// [`Error::UnknownToolchain`].
        why: &'a Error,
    },
}

/// How zan reads a configuration with one toolchain.
#[derive(Debug)]
enum Plan {
    /// Run the probe of this epoch.
    Probe {
        /// The epoch.
        epoch: &'static Epoch,
        /// `true` if zan does not know the toolchain and tries the epoch of
        /// the nearest older one.
        nearest: bool,
    },
    /// Ask Lake, because the probe cannot run.
    Lake(Error),
}

/// The probe, with its tool directory, its cache and its limits.
#[derive(Debug, Clone)]
pub struct Probe {
    tools: PathBuf,
    cache: Cache,
    limits: Limits,
    reconfigure: bool,
    sandbox: SandboxAsk,
    command: Option<(String, PathBuf)>,
}

impl Probe {
    /// A probe that builds its programs in `tools` and keeps its outputs in
    /// `cache`.
    ///
    /// For the project, `cache` is `.lake/zan/probe`. For dependencies it is
    /// `index-v1/probe` in zan's cache.
    pub fn new(tools: impl Into<PathBuf>, cache: impl Into<PathBuf>) -> Self {
        Self {
            tools: tools.into(),
            cache: Cache::new(cache),
            limits: Limits::default(),
            reconfigure: false,
            sandbox: SandboxAsk::from_env(),
            command: None,
        }
    }

    /// Use other limits for each probe run.
    #[must_use]
    pub fn limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Run the probe even if the cache has the output, as `-R` does.
    #[must_use]
    pub fn reconfigure(mut self, reconfigure: bool) -> Self {
        self.reconfigure = reconfigure;
        self
    }

    /// Use this answer to `LAKE_SANDBOX` in place of the environment of
    /// this process. [`Probe::new`] reads the environment.
    #[must_use]
    pub fn sandbox(mut self, sandbox: SandboxAsk) -> Self {
        self.sandbox = sandbox;
        self
    }

    /// The Lake command that does the work of the zan command, for example
    /// `update` for `zan update`, and the workspace where the user runs
    /// it. With `LAKE_SANDBOX=1`, the error tells the user to run
    /// `lake --sandbox update` there.
    #[must_use]
    pub fn command(mut self, command: impl Into<String>, dir: impl Into<PathBuf>) -> Self {
        self.command = Some((command.into(), dir.into()));
        self
    }

    /// The output from the cache, if the cache has a valid one. This runs no
    /// Lean.
    pub fn cached(&self, toolchain: &Toolchain, req: &Request) -> Result<Option<Loaded>, Error> {
        let epoch = match self.plan(toolchain) {
            Plan::Probe { epoch, .. } => epoch,
            Plan::Lake(_) => &LAKE,
        };
        let req = &req.resolved()?;
        let config_file = req.config_file();
        let lakefile = read(&config_file)?;
        let imports = self.cache.imports(&config_file)?;
        let Some(imports) = read_imports(&imports) else {
            return Ok(None);
        };
        let key = key_of(epoch, toolchain, req, &lakefile, &imports);
        let Some(bytes) = self.cache.output(&key)? else {
            return Ok(None);
        };
        // A broken entry is a miss. The next run writes a good one.
        Ok(
            ProbeOutput::parse(&bytes, epoch.number, toolchain.githash())
                .ok()
                .map(|output| Loaded {
                    output,
                    key,
                    fresh: false,
                    messages: String::new(),
                }),
        )
    }

    /// Load the configuration: from the cache if it can, else with the probe.
    /// If the probe cannot run, zan asks Lake, and the output is partial.
    ///
    /// The first load for a toolchain builds the probe. This takes about
    /// 10 seconds on a quiet machine.
    pub fn load(&self, toolchain: &Toolchain, req: &Request) -> Result<Loaded, Error> {
        self.load_with_progress(toolchain, req, &mut |_| {})
    }

    /// [`Probe::load`], and tell `progress` each step before zan does it.
    pub fn load_with_progress(
        &self,
        toolchain: &Toolchain,
        req: &Request,
        progress: &mut dyn FnMut(Step<'_>),
    ) -> Result<Loaded, Error> {
        if !self.reconfigure
            && let Some(hit) = self.cached(toolchain, req)?
        {
            return Ok(hit);
        }
        self.run(toolchain, &req.resolved()?, progress)
    }

    /// Ask the toolchain's Lake for the configuration, as zan does when the
    /// probe cannot run. This reads no cache. The output is partial.
    ///
    /// zan uses it to compare the probe with Lake.
    pub fn ask_lake(&self, toolchain: &Toolchain, req: &Request) -> Result<Loaded, Error> {
        self.check_sandbox(toolchain, req)?;
        self.run_lake(toolchain, &req.resolved()?, &mut |_| {})
    }

    /// The probe program for a toolchain. zan builds it if it is not there.
    pub fn program(&self, toolchain: &Toolchain) -> Result<PathBuf, Error> {
        self.program_with_progress(toolchain, &mut |_| {})
    }

    /// [`Probe::program`], and tell `progress` each step before zan does it.
    ///
    /// The error is the reason that zan uses Lake for this toolchain, if
    /// it has no probe for it.
    pub fn program_with_progress(
        &self,
        toolchain: &Toolchain,
        progress: &mut dyn FnMut(Step<'_>),
    ) -> Result<PathBuf, Error> {
        match self.plan(toolchain) {
            Plan::Probe { epoch, nearest } => self.ensure(epoch, nearest, toolchain, progress),
            Plan::Lake(why) => Err(why),
        }
    }

    /// Whether the probe program for `toolchain` is there, so that a load
    /// runs it and compiles nothing. A toolchain with no probe, for which
    /// zan asks Lake, gives `false`.
    pub fn is_built(&self, toolchain: &Toolchain) -> bool {
        match self.plan(toolchain) {
            Plan::Probe { epoch, .. } => compile::built(&self.tools, epoch, toolchain).is_some(),
            Plan::Lake(_) => false,
        }
    }

    /// Choose the probe epoch for a toolchain, or Lake (spec 8.6.6). On
    /// Windows, Lake answers for one hour after zan could not build or start
    /// the probe.
    fn plan(&self, toolchain: &Toolchain) -> Plan {
        match self.choose(toolchain) {
            Plan::Probe { epoch, .. }
                if cfg!(windows)
                    && let Some(why) = compile::failed_recently(&self.tools, epoch, toolchain) =>
            {
                Plan::Lake(why)
            }
            plan => plan,
        }
    }

    fn choose(&self, toolchain: &Toolchain) -> Plan {
        if let Some(epoch) = for_githash(toolchain.githash()) {
            return Plan::Probe {
                epoch,
                nearest: false,
            };
        }
        let release = toolchain.release();
        let Some(epoch) = release
            .and_then(nearest_older)
            .and_then(|k| epoch::get(k.epoch))
        else {
            return Plan::Lake(Error::UnknownToolchain {
                githash: toolchain.githash().to_owned(),
                release: release.map(ToString::to_string),
            });
        };
        match compile::failed(&self.tools, epoch, toolchain) {
            Some(e) => Plan::Lake(e),
            None => Plan::Probe {
                epoch,
                nearest: true,
            },
        }
    }

    /// Build the probe if it is not there. If the epoch is a guess and its
    /// source does not compile, record that, so that the next load goes to
    /// Lake at once.
    fn ensure(
        &self,
        epoch: &Epoch,
        nearest: bool,
        toolchain: &Toolchain,
        progress: &mut dyn FnMut(Step<'_>),
    ) -> Result<PathBuf, Error> {
        let result = compile::ensure(&self.tools, epoch, toolchain, progress);
        if nearest && let Err(e) = &result {
            compile::remember_failure(&self.tools, epoch, toolchain, e)?;
        }
        if cfg!(windows)
            && let Err(e) = &result
        {
            compile::remember_for_later(&self.tools, epoch, toolchain, e);
        }
        result
    }

    fn run(
        &self,
        toolchain: &Toolchain,
        req: &Request,
        progress: &mut dyn FnMut(Step<'_>),
    ) -> Result<Loaded, Error> {
        self.check_sandbox(toolchain, req)?;
        let why = match self.plan(toolchain) {
            Plan::Probe { epoch, nearest } => {
                match self.ensure(epoch, nearest, toolchain, progress) {
                    Ok(program) => {
                        match self.run_probe(epoch, &program, toolchain, req, progress) {
                            Err(e) if probe_cannot_run(&e) => {
                                if cfg!(windows) {
                                    compile::remember_for_later(&self.tools, epoch, toolchain, &e);
                                }
                                e
                            }
                            other => return other,
                        }
                    }
                    // On Windows, another program can hold a file of the
                    // build, for example a virus scanner. The user can do
                    // nothing about that, and Lake can still answer.
                    Err(e) if cfg!(windows) || probe_cannot_run(&e) => e,
                    Err(e) => return Err(e),
                }
            }
            Plan::Lake(why) => why,
        };
        progress(Step::Lake {
            file: &req.config_file(),
            why: &why,
        });
        self.run_lake(toolchain, req, progress)
    }

    /// Stop if the user asks for a sandbox and the configuration is a
    /// `lakefile.lean`. The probe and Lake both run its code. A
    /// `lakefile.toml` has no code.
    fn check_sandbox(&self, toolchain: &Toolchain, req: &Request) -> Result<(), Error> {
        if req.file.extension() == Some(OsStr::new("toml")) {
            return Ok(());
        }
        // The path in the package: for a dependency, `ws_dir` can be a
        // directory that zan made for the read.
        let package = if req.rel_dir == Path::new(".") {
            req.file.display().to_string()
        } else {
            req.rel_dir.join(&req.file).display().to_string()
        };
        let (command, dir) = match &self.command {
            Some((command, dir)) => (command.as_str(), dir.as_path()),
            None => ("", req.ws_dir.as_path()),
        };
        check_unsandboxed(
            self.sandbox,
            toolchain,
            &Unsandboxed {
                package: &package,
                dir,
                command,
            },
        )
    }

    /// Ask Lake, and cache its answer if zan can see each input.
    fn run_lake(
        &self,
        toolchain: &Toolchain,
        req: &Request,
        progress: &mut dyn FnMut(Step<'_>),
    ) -> Result<Loaded, Error> {
        let config_file = req.config_file();
        let lakefile = read(&config_file)?;
        let slow = &mut || progress(Step::Slow { file: &config_file });
        let translated = lake::translate(toolchain, req, &self.cache, self.limits, slow)?;
        let json = lake::to_json(&translated.toml, toolchain.githash(), req)?;
        let output = ProbeOutput::parse(&json, LAKE.number, toolchain.githash())?;
        let key = key_of(&LAKE, toolchain, req, &lakefile, &[]);
        if lake::imports_in_toolchain(req, &lakefile, toolchain) && read(&config_file)? == lakefile
        {
            self.cache.put_output(&key, &json)?;
            self.cache.put_imports(&config_file, &[])?;
        }
        Ok(Loaded {
            output,
            key,
            fresh: true,
            messages: translated.messages,
        })
    }

    fn run_probe(
        &self,
        epoch: &Epoch,
        program: &Path,
        toolchain: &Toolchain,
        req: &Request,
        progress: &mut dyn FnMut(Step<'_>),
    ) -> Result<Loaded, Error> {
        let config_file = req.config_file();
        let lakefile = read(&config_file)?;
        progress(Step::Read { file: &config_file });

        let out = RunFile(self.cache.run_file()?);
        let mut cmd = Command::new(program);
        cmd.arg("--out")
            .arg(&out.0)
            .arg("--sysroot")
            .arg(toolchain.dir())
            .arg("--ws")
            .arg(&req.ws_dir)
            .arg("--rel-dir")
            .arg(&req.rel_dir)
            .arg("--file")
            .arg(&req.file)
            .arg("--idx")
            .arg(req.idx.to_string());
        if !req.name.is_empty() {
            cmd.arg("--name").arg(&req.name);
        }
        for (k, v) in &req.options {
            cmd.arg("-K").arg(format!("{k}={v}"));
        }
        if req.lean_path.is_empty() {
            cmd.env_remove("LEAN_PATH");
        } else {
            cmd.env("LEAN_PATH", lean_path(&req.lean_path)?);
        }
        if let Some(path) = toolchain.path_env() {
            cmd.env("PATH", path);
        }

        let slow = &mut || progress(Step::Slow { file: &config_file });
        let finished = run::run(cmd, self.limits, slow).map_err(|s| match s {
            // Windows can refuse to start the program, for example by a
            // rule for new programs.
            run::Stopped::Spawn(e) if cfg!(windows) => Error::Start {
                program: program.to_owned(),
                status: None,
                stderr: e.to_string(),
            },
            s => run::stopped_error(s, program, &config_file),
        })?;
        let json = match std::fs::read(&out.0) {
            Ok(json) => json,
            // The probe makes the file before it does anything else.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(Error::Start {
                    program: program.to_owned(),
                    status: finished.status.code(),
                    stderr: error::tail(&finished.stderr),
                });
            }
            Err(e) => return Err(Error::io("read", &out.0)(e)),
        };
        drop(out);
        let mut messages = error::tail(&finished.stderr);
        messages.push_str(&String::from_utf8_lossy(&finished.stdout));
        if !finished.status.success() {
            return Err(Error::Eval {
                file: config_file,
                status: finished.status.code(),
                stderr: messages,
            });
        }
        let output = ProbeOutput::parse(&json, epoch.number, toolchain.githash())?;

        // Cache the output only if the inputs did not change during the run.
        let import_paths = output.imports();
        let imports = read_imports(&import_paths);
        let key = key_of(
            epoch,
            toolchain,
            req,
            &lakefile,
            imports.as_deref().unwrap_or(&[]),
        );
        if imports.is_some() && read(&config_file)? == lakefile {
            self.cache.put_output(&key, &json)?;
            self.cache.put_imports(&config_file, &import_paths)?;
        }
        Ok(Loaded {
            output,
            key,
            fresh: true,
            messages,
        })
    }
}

/// `true` if the error says that the probe could not build or start. zan
/// then asks Lake. An error in the lakefile is not one of them: Lake would
/// give the same error.
fn probe_cannot_run(e: &Error) -> bool {
    matches!(e, Error::Compile { .. } | Error::Start { .. })
}

fn read(path: &Path) -> Result<Vec<u8>, Error> {
    std::fs::read(path).map_err(Error::io("read", path))
}

/// The output file of one probe run. zan removes it when it has read it,
/// or when the run fails.
pub(crate) struct RunFile(pub(crate) PathBuf);

impl Drop for RunFile {
    fn drop(&mut self) {
        zan_fs::clean_file(&self.0);
    }
}

/// The other files of a module that Lean can read when it imports the
/// module: the parts of a module with the module system, and the IR.
/// With `false` the suffix goes after the `.olean` name, with `true` it
/// replaces the `.olean` extension.
const IMPORT_PARTS: [(&str, bool); 3] = [(".server", false), (".private", false), (".ir", true)];

/// Hash each file of each import: the `.olean`, and each other part that
/// exists. A missing `.olean`, or a file that zan cannot read, gives
/// `None`: the key cannot match.
fn read_imports(oleans: &[String]) -> Option<Vec<(String, Option<blake3::Hash>)>> {
    let mut out = Vec::with_capacity(oleans.len() * (IMPORT_PARTS.len() + 1));
    for olean in oleans {
        out.push((olean.clone(), Some(hash_file(Path::new(olean)).ok()?)));
        for (suffix, replace) in IMPORT_PARTS {
            let path = if replace {
                format!("{}{suffix}", olean.strip_suffix(".olean").unwrap_or(olean))
            } else {
                format!("{olean}{suffix}")
            };
            let hash = match hash_file(Path::new(&path)) {
                Ok(hash) => Some(hash),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(_) => return None,
            };
            out.push((path, hash));
        }
    }
    Some(out)
}

fn hash_file(path: &Path) -> io::Result<blake3::Hash> {
    std::fs::read(path).map(|bytes| blake3::hash(&bytes))
}

fn key_of(
    epoch: &Epoch,
    toolchain: &Toolchain,
    req: &Request,
    lakefile: &[u8],
    imports: &[(String, Option<blake3::Hash>)],
) -> String {
    let lean_path = lean_path(&req.lean_path).unwrap_or_default();
    KeyInputs {
        epoch: epoch.number,
        source_hash: epoch.source_hash(),
        githash: toolchain.githash(),
        platform: &platform(),
        package_dir: &req.package_dir(),
        idx: req.idx,
        name: &req.name,
        lakefile,
        imports,
        options: &req.options,
        lean_path: &lean_path.to_string_lossy(),
    }
    .key()
}

pub(crate) fn lean_path(dirs: &[PathBuf]) -> Result<OsString, Error> {
    std::env::join_paths(dirs).map_err(|e| Error::Request {
        message: format!("cannot put the import directories in `LEAN_PATH`: {e}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new zan with a new probe source does not use the output that an
    /// older zan saved: the key of the output is another one.
    #[test]
    fn a_new_probe_source_has_its_own_key() {
        let toolchain = Toolchain::with_githash("/toolchain", "0");
        let req = Request::new("/ws", "lakefile.lean");
        let key = |epoch: &Epoch| key_of(epoch, &toolchain, &req, b"import Lake", &[]);
        for epoch in EPOCHS {
            let older = Epoch {
                source: &epoch.source[..epoch.source.len() - 1],
                ..*epoch
            };
            assert_eq!(key(epoch), key(epoch));
            assert_ne!(key(epoch), key(&older), "epoch {}", epoch.number);
        }
    }

    #[test]
    fn each_part_of_an_import_is_in_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let olean = dir.path().join("A.olean");
        std::fs::write(&olean, b"olean").unwrap();
        std::fs::write(dir.path().join("A.ir"), b"ir").unwrap();
        let olean = olean.to_str().unwrap().to_owned();
        let files = read_imports(std::slice::from_ref(&olean)).unwrap();
        let names: Vec<(String, bool)> = files
            .iter()
            .map(|(p, h)| {
                let name = Path::new(p).file_name().unwrap().to_str().unwrap();
                (name.to_owned(), h.is_some())
            })
            .collect();
        assert_eq!(
            names,
            [
                ("A.olean".to_owned(), true),
                ("A.olean.server".to_owned(), false),
                ("A.olean.private".to_owned(), false),
                ("A.ir".to_owned(), true),
            ]
        );

        std::fs::remove_file(dir.path().join("A.olean")).unwrap();
        assert_eq!(read_imports(&[olean]), None);
    }
}
