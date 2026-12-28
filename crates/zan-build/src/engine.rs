//! The build of the modules: the import graph, the jobs and the order.
//!
//! The engine first reads the source of each module of the build and the
//! headers, as Lake does when it starts the job of a module. Then it runs
//! a job for each module when all of its imports are done:
//!
//! 1. It computes the trace of the module ([`zan_trace::module_trace`]).
//! 2. If the `.trace` file has the same hash and the artifacts are there,
//!    the module is up to date. The engine gives its log again, as Lake
//!    replays it.
//! 3. Else it builds the module as `Module.buildLean` does: it removes the
//!    old artifacts, writes the setup file, runs `lean`, and on success
//!    writes the `.hash` files and the `.trace` file.
//!
//! A module that fails does not stop the build. Its importers are not
//! built, and the other modules go on, as in Lake. With
//! [`Config::fail_fast`] the first failure stops the build, also the
//! modules that build at this time. The engine removes what they wrote.
//!
//! When the engine meets a case that it does not model, it starts no new
//! job, waits for the running ones, and gives [`Outcome::Fallback`]. The
//! caller then runs Lake, which finds the modules that the engine built up
//! to date. Each case is in the reason: an archive (`.ltar`), a trace that
//! zan cannot compute, a file that it cannot read or write, and others.
//!
//! The engine does not call `fsync`. After a power loss the files are as
//! after a power loss in a Lake build. If the process is killed, each
//! `.trace` and `.hash` file is the old one or the new one, never a part.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::ffi::{OsStr, OsString};
use std::path::{MAIN_SEPARATOR, Path};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;
use zan_imports::{Header, Name};
use zan_trace::setup::{Found, ModuleOutputs, Outputs};
use zan_trace::{
    BuildTrace, ExportInfo, ExtraDep, Form, ImportInfo, ModuleArtifacts, ModuleInput,
    Outcome as Trace, ResolvedImport, SCHEMA_VERSION, TraceFile, import_warning, module_trace,
    postpones_compile,
};

use crate::admission::{Admission, FILES_OF_LEAN, Imports, Permit, Request};
use crate::children::{Children, Usage};
use crate::config::module_path;
use crate::history::{Cost, History};
use crate::lean::{self, Files, Level, LogEntry};
use crate::outputs::{self, OldTrace, Paths};
use crate::setup::setup_file;
use crate::warnings::Warnings;
use crate::{Config, Package};

/// The time between two looks at the memory of the processes.
const LOOK: Duration = Duration::from_millis(200);

/// After so many looks the engine also reads the memory of the system.
const LOOKS_OF_SYSTEM: u32 = 5;

/// The estimate of the private memory of a `lean` that no build has run
/// yet is `MEMORY_OF_LEAN` plus one byte for each `IMPORTS_FOR_A_BYTE`
/// bytes of `.olean` files that it imports. The numbers come from 300 runs
/// of `lean` on modules of Mathlib with Lean v4.36.0 and v4.37.1. About 9
/// of 10 runs needed less than this.
const MEMORY_OF_LEAN: u64 = 140 << 20;
const IMPORTS_FOR_A_BYTE: u64 = 6;

/// The estimate of the time comes from the same runs. It only sets the
/// order of the modules.
const MS_OF_LEAN: u64 = 800;
const SOURCE_FOR_A_MS: u64 = 11;

/// Look at the memory of the processes until all senders of `workers` are
/// gone.
pub(crate) fn watch(admission: &Admission, workers: &Receiver<()>) {
    let mut looks = 0_u32;
    while workers.recv_timeout(LOOK) == Err(RecvTimeoutError::Timeout) {
        admission.sample();
        looks = looks.wrapping_add(1);
        if looks.is_multiple_of(LOOKS_OF_SYSTEM) {
            admission.read_system();
        }
    }
}

/// What happened to a module or a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The module was up to date, and the engine gives its log again.
    Replayed,
    /// The engine built the module.
    Built,
    /// The build of the module failed.
    Failed,
}

/// A module or a file that is done, for the output of the caller.
#[derive(Debug, Clone, Copy)]
pub struct Event<'a> {
    /// The module. For an executable, its name in the lakefile.
    pub module: &'a Name,
    /// What of the module: empty for the module itself, `:c.o` for its
    /// object file, and `:exe` for an executable.
    pub facet: &'static str,
    /// What happened to it.
    pub kind: Kind,
    /// Its log. For a module that was built, the first entry is the command
    /// line at the level `trace`. The warnings of [`Outcome::Done`] are not
    /// in it.
    pub log: &'a [LogEntry],
    /// When the module was built.
    pub time: Timing,
    /// The system killed the process that built it.
    pub killed: Option<Killed>,
}

/// The system killed the `lean` of a module. This is what Linux does when
/// it has no memory left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Killed {
    /// The limit of [`Config::memory`] in bytes at that time.
    pub limit: Option<u64>,
}

/// When the engine had a module, and what its `lean` used.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// All the imports were done.
    pub ready: Instant,
    /// The job of the module started. If the job ran `lean`, this is when
    /// it had the memory for it.
    pub start: Instant,
    /// The job ended.
    pub end: Instant,
    /// What `lean` used. Without a run of `lean`, all is `None`.
    pub usage: Usage,
}

/// The counts of a build.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Summary {
    /// Modules that were up to date.
    pub replayed: usize,
    /// Modules that the engine built.
    pub built: usize,
    /// Modules that failed.
    pub failed: usize,
    /// Modules that were not built because an import failed.
    pub blocked: usize,
    /// Modules that were not built because the build stopped at the first
    /// failure ([`Config::fail_fast`]).
    pub stopped: usize,
}

impl Summary {
    /// Whether all the modules are built.
    pub fn is_success(&self) -> bool {
        self.failed == 0 && self.blocked == 0
    }
}

/// The result of [`build`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The engine did the build. Some modules can have failed.
    Done {
        /// The counts.
        summary: Summary,
        /// The warnings about the module system that Lake shows in each
        /// build, also for modules that are up to date.
        warnings: Vec<String>,
    },
    /// The engine stopped. Lake must do the build. The text says why.
    Fallback(String),
}

/// One module of the build, as the engine read it before the jobs.
#[derive(Debug)]
struct Node {
    name: Name,
    package: usize,
    library: usize,
    paths: Paths,
    /// The source file relative to the package directory (`relLeanFile`).
    rel_source: String,
    source: Vec<u8>,
    mtime: SystemTime,
    header: Header,
    /// For each import of the header, the node of the module, or `None`
    /// for a module outside the workspace.
    imports: Vec<Option<usize>>,
}

/// Build the modules of `config.targets` and their imports. `on_event` gets
/// each module that is done, one at a time.
pub fn build(config: &Config, on_event: &(dyn Fn(&Event<'_>) + Sync)) -> Outcome {
    match Ctx::new(config) {
        Ok(ctx) => ctx.run(on_event),
        Err(reason) => Outcome::Fallback(reason),
    }
}

/// What the jobs share.
struct Ctx<'a> {
    config: &'a Config,
    nodes: Vec<Node>,
    /// The importers of each node, each one time.
    importers: Vec<Vec<usize>>,
    /// The number of imports of each node in the build, each one time.
    deps: Vec<usize>,
    found: HashMap<Name, Found>,
    lean: &'a str,
    lean_path: String,
    env: Vec<(OsString, OsString)>,
    exports: Vec<OnceLock<ExportInfo>>,
    /// The run of `lean` for each node.
    runs: Vec<OnceLock<LeanRun>>,
    /// The size of the `.olean` file of each node, when a job asked for it.
    sizes: Vec<OnceLock<u64>>,
    /// For each node, the time of the longest chain of modules that starts
    /// with it, in milliseconds. It is an estimate.
    chains: Vec<u64>,
    history: Mutex<History>,
    admission: Admission,
    warnings: Warnings,
    children: Children,
}

/// The last run of `lean` for a node.
#[derive(Debug, Clone, Copy)]
struct LeanRun {
    start: Instant,
    usage: Usage,
    killed: Option<Killed>,
}

/// How [`Ctx::run_lean`] ends.
enum Ran {
    Exit(lean::Run),
    /// `lean` did not start, for this reason.
    NoStart(String),
    /// The build stopped.
    Stopped,
}

/// The state of the jobs.
#[derive(Debug, Default)]
struct State {
    /// The nodes that can start: the time of the chain, the node, and since
    /// when it can start. The longest chain is first.
    ready: BinaryHeap<(u64, Reverse<usize>, Instant)>,
    waiting: Vec<usize>,
    blocked: Vec<bool>,
    finished: usize,
    /// Why Lake must do the build.
    stop: Option<String>,
    /// A module failed, and the build stops at the first failure.
    halted: bool,
    summary: Summary,
}

/// What a job gives.
enum Done {
    Ok {
        export: Box<ExportInfo>,
        built: bool,
        log: Vec<LogEntry>,
    },
    Failed(Vec<LogEntry>),
    /// The build stopped before the module was done.
    Stopped,
}

/// Stops the build when the worker that holds it panics. Without it the
/// other workers wait for the finished count for ever.
struct StopOnPanic<'s> {
    state: &'s Mutex<State>,
    wake: &'s Condvar,
    admission: &'s Admission,
}

impl Drop for StopOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let mut s = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            s.stop
                .get_or_insert_with(|| "a job of the engine panicked".into());
            drop(s);
            self.wake.notify_all();
            self.admission.stop();
        }
    }
}

/// A path that Lake and the engine write the same: absolute, with no `/`
/// at the end, and no empty, `.` or `..` part. On Windows it starts with
/// the upper case letter of a drive, and has only `\`.
fn is_plain_path(path: &str) -> bool {
    let rest = if cfg!(windows) {
        path.strip_prefix(|c: char| c.is_ascii_uppercase())
            .and_then(|rest| rest.strip_prefix(":\\"))
            .filter(|rest| !rest.contains('/'))
    } else {
        path.strip_prefix('/')
    };
    rest.is_some_and(|rest| {
        rest.split(MAIN_SEPARATOR)
            .all(|part| !part.is_empty() && part != "." && part != "..")
    })
}

/// `relPathFrom dir file`.
fn rel_path_from(dir: &str, file: &str) -> Option<String> {
    let rest = file.strip_prefix(dir)?;
    rest.strip_prefix(MAIN_SEPARATOR).map(str::to_owned)
}

/// Whether `name` is the environment variable `wanted`. On Windows, upper
/// and lower case are the same.
pub fn same_variable(name: &OsStr, wanted: impl AsRef<OsStr>) -> bool {
    let wanted = wanted.as_ref();
    if cfg!(windows) {
        name.eq_ignore_ascii_case(wanted)
    } else {
        name == wanted
    }
}

impl<'a> Ctx<'a> {
    fn new(config: &'a Config) -> Result<Ctx<'a>, String> {
        let lean = config
            .lean
            .to_str()
            .ok_or_else(|| format!("the path of lean is not UTF-8: {}", config.lean.display()))?;
        for package in &config.packages {
            let dirs = [&package.dir, &package.lib_dir, &package.ir_dir];
            let libs = package.libs.iter().map(|l| &l.src_dir);
            for dir in dirs.into_iter().chain(libs) {
                if !is_plain_path(dir) {
                    return Err(format!("the engine does not take the path {dir}"));
                }
            }
            for lib in &package.libs {
                if postpones_compile(&lib.options) {
                    return Err(format!("the library {} postpones the compile", lib.name));
                }
            }
        }
        let nodes = graph(config)?;
        let mut importers = vec![Vec::new(); nodes.len()];
        let mut deps = vec![0; nodes.len()];
        for (i, node) in nodes.iter().enumerate() {
            let mut seen: Vec<usize> = node.imports.iter().flatten().copied().collect();
            seen.sort_unstable();
            seen.dedup();
            deps[i] = seen.len();
            for j in seen {
                importers[j].push(i);
            }
        }
        let order = import_order(&deps, &importers)?;
        let history = config.history.as_deref().map(History::read);
        let history = history.unwrap_or_default();
        let times = nodes.iter().map(|n| estimated_ms(config, n, &history));
        let chains = chains(&times.collect::<Vec<_>>(), &importers, &order);
        let own = nodes.iter().map(|n| own_warnings(config, &nodes, n));
        let imports = nodes
            .iter()
            .map(|n| n.imports.iter().flatten().copied().collect());
        let warnings = Warnings::new(own.collect(), imports.collect(), &order);
        let found = nodes
            .iter()
            .map(|node| {
                let p = &node.paths;
                let module = node.header.is_module.then(|| ModuleOutputs {
                    olean_server: p.olean_server.clone(),
                    olean_private: p.olean_private.clone(),
                    ir_sig: p.ir_sig.clone(),
                    ir: p.ir.clone(),
                });
                let outputs = Outputs {
                    olean: p.olean.clone(),
                    module,
                };
                (node.name.clone(), Found::One(node.header.clone(), outputs))
            })
            .collect();
        let lean_path = config.lean_path();
        let mut env: Vec<(OsString, OsString)> = config
            .env
            .iter()
            .filter(|(k, _)| !same_variable(k, "LEAN_PATH"))
            .cloned()
            .collect();
        env.push(("LEAN_PATH".into(), lean_path.clone().into()));
        let exports = nodes.iter().map(|_| OnceLock::new()).collect();
        let runs = nodes.iter().map(|_| OnceLock::new()).collect();
        let sizes = nodes.iter().map(|_| OnceLock::new()).collect();
        Ok(Ctx {
            config,
            nodes,
            importers,
            deps,
            found,
            lean,
            lean_path,
            env,
            exports,
            runs,
            sizes,
            chains,
            history: Mutex::new(history),
            admission: Admission::new(config.memory, FILES_OF_LEAN),
            warnings,
            children: Children::default(),
        })
    }

    fn run(&self, on_event: &(dyn Fn(&Event<'_>) + Sync)) -> Outcome {
        let n = self.nodes.len();
        let now = Instant::now();
        let state = State {
            ready: (0..n)
                .filter(|&i| self.deps[i] == 0)
                .map(|i| (self.chains[i], Reverse(i), now))
                .collect(),
            waiting: self.deps.clone(),
            blocked: vec![false; n],
            ..State::default()
        };
        let state = Mutex::new(state);
        let wake = Condvar::new();
        let (state_ref, wake_ref) = (&state, &wake);
        std::thread::scope(|scope| {
            // Each worker has a sender, so the channel closes when all of
            // them are done, also after a panic.
            let (alive, workers) = channel::<()>();
            for _ in 0..self.config.jobs.clamp(1, n.max(1)) {
                let alive = alive.clone();
                scope.spawn(move || {
                    let _alive = alive;
                    self.worker(state_ref, wake_ref, on_event);
                });
            }
            drop(alive);
            watch(&self.admission, &workers);
        });
        if let Some(path) = &self.config.history
            && self.runs.iter().any(|run| run.get().is_some())
        {
            let history = self.history.lock().unwrap_or_else(PoisonError::into_inner);
            history.write(path);
        }
        let mut state = state
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.halted {
            state.summary.stopped = n - state.finished;
        }
        match state.stop {
            // With `halted`, a module failed, so Lake would fail too.
            Some(reason) if !state.halted => Outcome::Fallback(reason),
            _ => Outcome::Done {
                summary: state.summary,
                warnings: self.warnings.all().map(|w| w.message.clone()).collect(),
            },
        }
    }

    fn worker(&self, state: &Mutex<State>, wake: &Condvar, on_event: &(dyn Fn(&Event<'_>) + Sync)) {
        let n = self.nodes.len();
        let lock = || {
            state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        // If a job or `on_event` panics, the other workers must stop, so
        // that `thread::scope` returns and gives the panic to the caller.
        let _guard = StopOnPanic {
            state,
            wake,
            admission: &self.admission,
        };
        loop {
            let (_, Reverse(i), ready) = {
                let mut s = lock();
                loop {
                    if s.stop.is_some() || s.halted || s.finished == n {
                        return;
                    }
                    if let Some(next) = s.ready.pop() {
                        break next;
                    }
                    s = wake
                        .wait(s)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            };
            let start = Instant::now();
            let result = self.job(i);
            let run = self.runs[i].get();
            let time = Timing {
                ready,
                start: run.map_or(start, |run| run.start),
                end: Instant::now(),
                usage: run.map_or_default(|run| run.usage),
            };
            let killed = run.and_then(|run| run.killed);
            let mut s = lock();
            let node = &self.nodes[i];
            match result {
                Err(reason) => {
                    s.stop.get_or_insert(format!("{}: {reason}", node.name));
                    self.admission.stop();
                }
                Ok(Done::Ok { export, built, log }) => {
                    let kind = if built { Kind::Built } else { Kind::Replayed };
                    on_event(&Event {
                        module: &node.name,
                        facet: "",
                        kind,
                        log: &log,
                        time,
                        killed,
                    });
                    // Each node has one job, so the cell is empty here.
                    let _ = self.exports[i].set(*export);
                    if built {
                        s.summary.built += 1;
                    } else {
                        s.summary.replayed += 1;
                    }
                    s.finished += 1;
                    for &j in &self.importers[i] {
                        s.waiting[j] -= 1;
                        if s.waiting[j] == 0 && !s.blocked[j] {
                            s.ready.push((self.chains[j], Reverse(j), time.end));
                        }
                    }
                }
                Ok(Done::Failed(log)) => {
                    on_event(&Event {
                        module: &node.name,
                        facet: "",
                        kind: Kind::Failed,
                        log: &log,
                        time,
                        killed,
                    });
                    s.summary.failed += 1;
                    s.finished += 1;
                    let mut stack = self.importers[i].clone();
                    while let Some(j) = stack.pop() {
                        if !s.blocked[j] {
                            s.blocked[j] = true;
                            s.summary.blocked += 1;
                            s.finished += 1;
                            stack.extend(&self.importers[j]);
                        }
                    }
                    if self.config.fail_fast {
                        s.halted = true;
                        drop(s);
                        wake.notify_all();
                        self.admission.stop();
                        self.children.stop();
                        return;
                    }
                }
                // The worker that stopped the build set `halted` or `stop`.
                Ok(Done::Stopped) => {}
            }
            wake.notify_all();
        }
    }

    fn package(&self, node: &Node) -> &Package {
        &self.config.packages[node.package]
    }

    /// The job of one module. `Err` is a reason to give the build to Lake.
    fn job(&self, i: usize) -> Result<Done, String> {
        let node = &self.nodes[i];
        let package = self.package(node);
        let lib = &package.libs[node.library];
        let paths = &node.paths;
        let mut resolved = Vec::new();
        for (import, at) in node.header.imports.iter().zip(&node.imports) {
            if let Some(j) = at {
                let export = self.exports[*j]
                    .get()
                    .ok_or("an import has no export information")?;
                resolved.push(ResolvedImport { import, export });
            }
        }
        let info = ImportInfo::new(&node.name, node.header.is_module, &resolved);
        let input = ModuleInput {
            name: &node.name,
            source_path: &paths.source,
            source: &node.source,
            is_module: node.header.is_module,
            imports: &info,
            package: &package.name,
            package_id: package.id.as_deref(),
            library: &lib.name,
            // Lake registers the target, so its job is one leaf.
            extra_dep: lib.extra_dep.map_or(ExtraDep::Plain, |job| {
                ExtraDep::Computed(BuildTrace::of_hash(job, "<nil>"))
            }),
            options: &lib.options,
            lean_args: &lib.lean_args,
            platform_independent: lib.platform_independent,
            platform_target: self.config.platform_target.as_deref(),
            native_libs: None,
            toolchain: &self.config.toolchain,
        };
        let trace = match module_trace(self.config.profile.epoch, &input) {
            Trace::Known(trace) => trace,
            Trace::Recorded(_) => return Err("the trace depends on a custom target".into()),
            Trace::Unknown(why) => return Err(format!("zan cannot compute the trace: {why}")),
        };
        if Path::new(&paths.ltar).exists() {
            return Err(format!("{} exists, and Lake can use it", paths.ltar));
        }
        match std::fs::read(&paths.trace) {
            Ok(bytes) => {
                let file = TraceFile::parse(&bytes)
                    .map_err(|e| format!("Lake cannot read {}: {e}", paths.trace))?;
                if file.form != Form::Schema(SCHEMA_VERSION.to_owned()) {
                    return Err(format!("{} has an old form", paths.trace));
                }
                if file.dep_hash == trace.hash {
                    return self.replay(node, &info, &file);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot read {}: {e}", paths.trace)),
        }
        let Some(permit) = self.permit(i, false) else {
            return Ok(Done::Stopped);
        };
        let old = OldTrace::take(&paths.trace, self.config.profile.deletes_trace_first)?;
        let done = self.compile(i, permit, &info, &trace)?;
        if matches!(done, Done::Failed(_)) {
            old.put_back()?;
        }
        Ok(done)
    }

    /// An up-to-date module: the log of the trace, and the hashes of the
    /// artifacts.
    fn replay(&self, node: &Node, info: &ImportInfo, file: &TraceFile) -> Result<Done, String> {
        let needed = node.paths.needed(node.header.is_module);
        if let Some(missing) = needed.iter().find(|f| !Path::new(f).exists()) {
            return Err(format!("{missing} is missing, and Lake would restore it"));
        }
        let mut log = LogEntry::read_log(&file.log)
            .ok_or_else(|| format!("the log of {} is not valid", node.paths.trace))?;
        // The caller shows these at the end of the build.
        log.retain(|entry| !self.warnings.has(entry));
        let (export, _) = self.artifacts(node, info)?;
        Ok(Done::Ok {
            export: Box::new(export),
            built: false,
            log,
        })
    }

    /// The hashes of the artifacts of a module in the order of Lake, its
    /// export information, and the `outputs` of its trace.
    fn artifacts(&self, node: &Node, info: &ImportInfo) -> Result<(ExportInfo, Value), String> {
        let is_module = node.header.is_module;
        let mut hashes = Vec::new();
        for (file, ext) in node.paths.computed(is_module) {
            hashes.push((outputs::fetch_hash(file)?, ext));
        }
        let get = |ext: &str| hashes.iter().find(|(_, e)| *e == ext).map(|(h, _)| *h);
        let arts = ModuleArtifacts {
            is_module,
            olean: get("olean").ok_or("no .olean")?,
            olean_server: get("olean.server"),
            olean_private: get("olean.private"),
            ir: get("ir"),
            ir_sig: get("ir.sig"),
        };
        let export = ExportInfo::new(self.config.profile.epoch, &node.name, info, &arts, false)
            .map_err(|e| e.to_string())?;
        Ok((export, zan_trace::module_outputs(is_module, &hashes)))
    }

    /// Wait until the node `i` can run `lean`. `None` if the build stops.
    fn permit(&self, i: usize, alone: bool) -> Option<Permit<'_>> {
        let imports = self.imports(i);
        self.admission.wait(Request {
            node: i,
            priority: self.chains[i],
            memory: self.estimated_memory(i, &imports),
            imports,
            alone,
        })
    }

    /// All modules that the node `i` imports, also through others. They are
    /// done, so their files have their size.
    fn imports(&self, i: usize) -> Imports {
        let mut seen = vec![false; self.nodes.len()];
        let mut stack = vec![i];
        let mut found = Vec::new();
        while let Some(j) = stack.pop() {
            for &import in self.nodes[j].imports.iter().flatten() {
                if !std::mem::replace(&mut seen[import], true) {
                    let size = self.sizes[import].get_or_init(|| {
                        std::fs::metadata(&self.nodes[import].paths.olean).map_or(0, |m| m.len())
                    });
                    found.push((import, *size));
                    stack.push(import);
                }
            }
        }
        found.into()
    }

    /// The private memory that the `lean` of the node `i` probably needs.
    fn estimated_memory(&self, i: usize, imports: &Imports) -> u64 {
        let node = &self.nodes[i];
        let history = self.history.lock().unwrap_or_else(PoisonError::into_inner);
        let known = history.get(&self.package(node).name.to_string(), &node.name.to_string());
        drop(history);
        known.map_or_else(
            || MEMORY_OF_LEAN + imports.iter().map(|(_, n)| n).sum::<u64>() / IMPORTS_FOR_A_BYTE,
            |cost| cost.memory,
        )
    }

    /// Run `lean` with `args` for the node `i`, and keep what it used. If
    /// the system kills it, it runs one more time when nothing else runs.
    fn run_lean(&self, i: usize, first: Permit<'_>, args: &[String]) -> Result<Ran, String> {
        let config = self.config;
        let node = &self.nodes[i];
        let mut permit = first;
        let mut last = config.fail_fast;
        loop {
            let start = Instant::now();
            let (lean, env) = (&config.lean, &self.env);
            let run = match lean::run(&self.children, &permit, lean, args, env, &config.cwd) {
                Ok(Some(run)) => run,
                Ok(None) => {
                    discard(&node.paths)?;
                    return Ok(Ran::Stopped);
                }
                Err(e) => return Ok(Ran::NoStart(lean::spawn_text(lean, &e))),
            };
            let peak = permit.peak().or(run.usage.peak_memory);
            drop(permit);
            if run.killed {
                // It can leave a part of a file.
                discard(&node.paths)?;
                if !last {
                    last = true;
                    let Some(alone) = self.permit(i, true) else {
                        return Ok(Ran::Stopped);
                    };
                    permit = alone;
                    continue;
                }
            }
            if run.code == 0
                && let Some(memory) = peak
            {
                let ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
                self.history
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .add(
                        &self.package(node).name.to_string(),
                        &node.name.to_string(),
                        Cost { ms, memory },
                    );
            }
            // This is the one place that sets the cell of the node.
            let _ = self.runs[i].set(LeanRun {
                start,
                usage: run.usage,
                killed: run.killed.then(|| Killed {
                    limit: self.admission.budget(),
                }),
            });
            return Ok(Ran::Exit(run));
        }
    }

    /// `Module.buildLean` inside `buildAction`.
    fn compile(
        &self,
        i: usize,
        permit: Permit<'_>,
        info: &ImportInfo,
        trace: &zan_trace::BuildTrace,
    ) -> Result<Done, String> {
        let node = &self.nodes[i];
        let saved = if self.config.profile.saves_import_warnings() {
            self.warnings.saved(i)?
        } else {
            Vec::new()
        };
        let paths = &node.paths;
        let package = self.package(node);
        let lib = &package.libs[node.library];
        let io = |what: &str, path: &str, e: std::io::Error| format!("cannot {what} {path}: {e}");
        let setup = setup_file(
            &node.name,
            package.id.as_deref(),
            &node.header,
            &lib.options,
            &self.found,
            self.config.profile.imports_only_oleans(),
        )?;
        let hashes_last = self.config.profile.clears_hashes_last();
        let old = |e: std::io::Error| format!("cannot remove the old artifacts: {e}");
        paths.clear_artifacts().map_err(old)?;
        if !hashes_last {
            paths.clear_hashes().map_err(old)?;
        }
        for file in [&paths.olean, &paths.ilean, &paths.c, &paths.setup] {
            if let Some(dir) = Path::new(file).parent() {
                std::fs::create_dir_all(dir).map_err(|e| io("create", file, e))?;
            }
        }
        std::fs::write(&paths.setup, setup).map_err(|e| io("write", &paths.setup, e))?;
        let files = Files {
            source: &paths.source,
            olean: &paths.olean,
            ilean: &paths.ilean,
            c: &paths.c,
            setup: &paths.setup,
        };
        let args = lean::args(&lib.weak_lean_args, &lib.lean_args, &files);
        let line = lean::command_line(&self.lean_path, self.lean, &args);
        let mut log = vec![LogEntry::new(Level::Trace, line)];
        match self.run_lean(i, permit, &args)? {
            Ran::NoStart(text) => {
                log.push(LogEntry::new(Level::Error, text));
                return Ok(Done::Failed(log));
            }
            Ran::Stopped => return Ok(Done::Stopped),
            Ran::Exit(run) => {
                let stdout = std::str::from_utf8(&run.stdout);
                let (Ok(stdout), Ok(stderr)) = (stdout, std::str::from_utf8(&run.stderr)) else {
                    let names = self.config.profile.names_output_stream;
                    let text = lean::not_text_error(names, self.lean, stdout.is_ok());
                    log.push(LogEntry::new(Level::Error, text));
                    return Ok(Done::Failed(log));
                };
                // Here Lake writes the path with `/` on each system
                // (`mkRelPathString`).
                let file = node.rel_source.replace(MAIN_SEPARATOR, "/");
                let output = lean::parse_output(stdout, stderr, &file);
                let exit = lean::exit(run.code, &output);
                log.extend(output);
                if let lean::Exit::Failure(entry) = exit {
                    log.extend(entry);
                    return Ok(Done::Failed(log));
                }
            }
        }
        if self.config.profile.checks_source_time {
            let now = std::fs::metadata(&paths.source).and_then(|m| m.modified());
            if now.ok() != Some(node.mtime) {
                log.push(LogEntry::new(
                    Level::Error,
                    lean::changed_text(&paths.source),
                ));
                return Ok(Done::Failed(log));
            }
        }
        if hashes_last {
            paths.clear_hashes().map_err(old)?;
        }
        let (export, outputs) = self.artifacts(node, info)?;
        let entries = saved.iter().chain(&log).map(LogEntry::to_json).collect();
        let file = TraceFile::new(
            trace.hash,
            trace.to_inputs(),
            Some(outputs),
            Value::Array(entries),
        );
        outputs::write_quick(Path::new(&paths.trace), file.write().as_bytes())?;
        let nobuild = format!("{}.nobuild", paths.trace);
        outputs::remove_if_exists(Path::new(&nobuild)).map_err(|e| io("remove", &nobuild, e))?;
        Ok(Done::Ok {
            export: Box::new(export),
            built: true,
            log,
        })
    }
}

/// An estimate of the time that `lean` needs for `node`.
fn estimated_ms(config: &Config, node: &Node, history: &History) -> u64 {
    let package = config.packages[node.package].name.to_string();
    let known = history.get(&package, &node.name.to_string());
    known.map_or_else(
        || {
            let bytes = u64::try_from(node.source.len()).unwrap_or(u64::MAX);
            MS_OF_LEAN + bytes / SOURCE_FOR_A_MS
        },
        |cost| cost.ms,
    )
}

/// For each node, the sum of `times` on the longest chain of importers
/// that starts with the node. `order` has each node after its imports.
fn chains(times: &[u64], importers: &[Vec<usize>], order: &[usize]) -> Vec<u64> {
    let mut chains = vec![0_u64; times.len()];
    for &i in order.iter().rev() {
        let longest = importers[i].iter().map(|&j| chains[j]).max();
        chains[i] = longest.unwrap_or(0).saturating_add(times[i]);
    }
    chains
}

/// Remove what a stopped `lean` wrote. It can leave a part of a file. The
/// old trace can match the source again later, so it must go too.
fn discard(paths: &Paths) -> Result<(), String> {
    paths
        .clear()
        .map_err(|e| format!("cannot remove the new artifacts: {e}"))?;
    outputs::remove_if_exists(Path::new(&paths.trace))
        .map_err(|e| format!("cannot remove {}: {e}", paths.trace))
}

/// The module of the workspace that has `name`: `None` if no library has
/// it, and an error if more than one has it.
fn resolve(config: &Config, name: &Name) -> Result<Option<(usize, usize)>, String> {
    let mut found = None;
    for (p, package) in config.packages.iter().enumerate() {
        for (l, lib) in package.libs.iter().enumerate() {
            if lib.is_buildable(name) {
                if found.is_some() {
                    return Err(format!("more than one library has {name}"));
                }
                found = Some((p, l));
            }
        }
    }
    Ok(found)
}

/// Read a module and its header.
fn read_node(config: &Config, name: &Name, package: usize, library: usize) -> Result<Node, String> {
    let pkg = config
        .packages
        .get(package)
        .ok_or_else(|| format!("{name} has no package"))?;
    let lib = pkg
        .libs
        .get(library)
        .ok_or_else(|| format!("{name} has no library"))?;
    if let Some(why) = &lib.lake_only {
        return Err(format!("{why} (the build needs {name})"));
    }
    let path =
        module_path(name).ok_or_else(|| format!("the engine does not take the name {name}"))?;
    let paths = Paths::new(&lib.src_dir, &pkg.lib_dir, &pkg.ir_dir, &path);
    let rel_source = rel_path_from(&pkg.dir, &paths.source)
        .ok_or_else(|| format!("{} is not under {}", paths.source, pkg.dir))?;
    let read_err = |e: std::io::Error| format!("cannot read {}: {e}", paths.source);
    let mtime = std::fs::metadata(&paths.source)
        .and_then(|m| m.modified())
        .map_err(read_err)?;
    let source = std::fs::read(&paths.source).map_err(read_err)?;
    let text =
        std::str::from_utf8(&source).map_err(|_| format!("{} is not UTF-8", paths.source))?;
    let header = zan_imports::parse(text).map_err(|e| {
        format!(
            "the header of {} has an error at line {}",
            paths.source, e.line
        )
    })?;
    Ok(Node {
        name: name.clone(),
        package,
        library,
        paths,
        rel_source,
        source,
        mtime,
        header,
        imports: Vec::new(),
    })
}

/// Read the modules of the targets and of all their imports in the
/// workspace.
fn graph(config: &Config) -> Result<Vec<Node>, String> {
    let mut nodes: Vec<Node> = Vec::new();
    let mut index: HashMap<Name, usize> = HashMap::new();
    let mut add =
        |nodes: &mut Vec<Node>, name: &Name, p: usize, l: usize| -> Result<usize, String> {
            if let Some(&i) = index.get(name) {
                let node: &Node = &nodes[i];
                if (node.package, node.library) != (p, l) {
                    return Err(format!("{name} is in two libraries"));
                }
                return Ok(i);
            }
            nodes.push(read_node(config, name, p, l)?);
            index.insert(name.clone(), nodes.len() - 1);
            Ok(nodes.len() - 1)
        };
    for target in &config.targets {
        add(&mut nodes, &target.module, target.package, target.library)?;
    }
    let mut i = 0;
    while i < nodes.len() {
        let mut imports = Vec::new();
        let names: Vec<Name> = nodes[i]
            .header
            .imports
            .iter()
            .map(|m| m.module.clone())
            .collect();
        for name in names {
            if name == nodes[i].name {
                return Err(format!("{name} imports itself"));
            }
            imports.push(match resolve(config, &name)? {
                Some((p, l)) => Some(add(&mut nodes, &name, p, l)?),
                None => None,
            });
        }
        nodes[i].imports = imports;
        i += 1;
    }
    Ok(nodes)
}

/// The warnings that Lake gives in each build about the imports of a file
/// with no `module` in its header.
fn own_warnings(config: &Config, nodes: &[Node], node: &Node) -> Vec<LogEntry> {
    let library = |n: &Node| &config.packages[n.package].libs[n.library];
    if node.header.is_module || library(node).allow_non_modules {
        return Vec::new();
    }
    let imports = node.header.imports.iter().zip(&node.imports);
    imports
        .filter_map(|(import, at)| {
            let from = &nodes[(*at)?];
            let package =
                (from.package != node.package).then(|| &config.packages[from.package].name);
            library(from).requires_module_system.then(|| {
                let text = import_warning(&node.rel_source, &import.module, package);
                LogEntry::new(Level::Warning, text)
            })
        })
        .collect()
}

/// The modules in an order in which the imports of a module come before the
/// module. Fail on a cycle of imports. Lake reports it with its own text.
fn import_order(deps: &[usize], importers: &[Vec<usize>]) -> Result<Vec<usize>, String> {
    let mut waiting = deps.to_vec();
    let mut ready: Vec<usize> = (0..deps.len()).filter(|&i| deps[i] == 0).collect();
    let mut order = Vec::with_capacity(deps.len());
    while let Some(i) = ready.pop() {
        order.push(i);
        for &j in &importers[i] {
            waiting[j] -= 1;
            if waiting[j] == 0 {
                ready.push(j);
            }
        }
    }
    if order.len() == deps.len() {
        Ok(order)
    } else {
        Err("the imports have a cycle".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(windows)]
    fn plain_paths_of_windows_have_a_drive() {
        assert!(is_plain_path(r"C:\w\a"));
        for path in [
            r"c:\w", r"C:\", r"C:\w\", r"C:\w/a", r"C:w", r"\w", r"\\s\w", "/w",
        ] {
            assert!(!is_plain_path(path), "{path}");
        }
        assert_eq!(
            rel_path_from(r"C:\w", r"C:\w\A\B.lean").as_deref(),
            Some(r"A\B.lean")
        );
    }

    #[test]
    #[cfg(unix)]
    fn plain_paths_are_absolute_and_normal() {
        assert!(is_plain_path("/w/a"));
        assert!(!is_plain_path("/w/a/"));
        assert!(!is_plain_path("/w/../a"));
        assert!(!is_plain_path("w/a"));
        assert!(!is_plain_path("/w//a"));
    }

    #[test]
    #[cfg(unix)]
    fn the_relative_source_drops_the_package_directory() {
        assert_eq!(
            rel_path_from("/w", "/w/A/B.lean").as_deref(),
            Some("A/B.lean")
        );
        assert_eq!(rel_path_from("/w", "/wa/B.lean"), None);
    }

    #[test]
    fn a_chain_has_the_time_of_its_importers() {
        // 0 <- 1 <- 3 and 0 <- 2 <- 3, and 4 has no imports.
        let importers = [vec![1, 2], vec![3], vec![3], vec![], vec![]];
        let times = [1, 10, 5, 2, 4];
        let order = [0, 4, 1, 2, 3];
        assert_eq!(chains(&times, &importers, &order), [13, 12, 7, 2, 4]);
    }

    #[test]
    fn a_cycle_is_found() {
        let order = import_order(&[1, 0], &[vec![], vec![0]]);
        assert_eq!(order, Ok(vec![1, 0]));
        assert!(import_order(&[1, 1], &[vec![1], vec![0]]).is_err());
    }
}
