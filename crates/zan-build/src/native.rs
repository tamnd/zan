//! The object files and the executables of a build.
//!
//! [`build_native`] runs after [`crate::build`] built the modules. It
//! compiles the `.c` file of each module that an executable needs, and then
//! links the executables. The rules come from `buildLeanO` and
//! `buildLeanExeSync` in `src/lake/Lake/Build/Common.lean`, and from
//! `compileO` and `compileExe` in `Actions.lean`:
//!
//! - A file is up to date if its `.trace` has the hash of its inputs. zan
//!   then gives the log of the trace again, as Lake replays it.
//! - Else the engine removes the file, runs the `clang` of the toolchain
//!   with the arguments of Lake, and writes the `.hash` and the `.trace`.
//!   The log in the trace is the one of Lake: the command line, and what
//!   `clang` wrote.
//! - The arguments of a link are in the file `<executable>.rsp`.
//!
//! A module or an object file that fails does not stop the other files. Its
//! executables are not linked. With [`NativeConfig::fail_fast`] the first failure stops all.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Instant;

use serde_json::Value;
use zan_hash::Hash;
use zan_imports::Name;
use zan_trace::{
    BuildTrace, ExeInputs, Form, SCHEMA_VERSION, Toolchain, TraceFile, exe_only_link_args,
    exe_trace, object_trace,
};

use crate::admission::{Admission, Imports, Request};
use crate::children::{Children, Usage};
use crate::engine::{Event, Killed, Kind, Timing, watch};
use crate::lean::{self, Level, LogEntry};
use crate::memory::Limit;
use crate::outputs::{self, OldTrace};
use crate::profile::Profile;

/// The estimate of the memory of a `clang` that compiles is
/// `MEMORY_OF_CLANG` and `MEMORY_FOR_A_BYTE` for each byte of the `.c`
/// file. The engine looks at the real memory when the process runs.
const MEMORY_OF_CLANG: u64 = 80 << 20;
const MEMORY_FOR_A_BYTE: u64 = 100;

/// What the engine must know to compile and to link.
#[derive(Debug)]
pub struct NativeConfig<'a> {
    /// The rules of the Lake tag.
    pub profile: Profile,
    /// The toolchain part of the traces.
    pub toolchain: &'a Toolchain,
    /// `System.Platform.target`.
    pub platform: &'a str,
    /// The object files.
    pub objects: Vec<ObjectFile>,
    /// The executables.
    pub executables: Vec<ExecutableFile>,
    /// The environment of Lake.
    pub env: Vec<(OsString, OsString)>,
    /// The directory where Lake runs.
    pub cwd: PathBuf,
    /// The most processes at the same time.
    pub jobs: usize,
    /// The most memory for the processes.
    pub memory: Limit,
    /// Stop at the first failure.
    pub fail_fast: bool,
}

/// The compiler of a toolchain with the arguments of `LeanInstall`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compiler {
    /// `LeanInstall.cc`.
    pub clang: String,
    /// `LeanInstall.includeDir`.
    pub include_dir: String,
    /// `LeanInstall.ccFlags`.
    pub c_flags: Vec<String>,
    /// `LeanInstall.leanLibDir`.
    pub lib_dir: String,
    /// `LeanInstall.ccLinkStaticFlags`.
    pub link_flags: Vec<String>,
    /// `LeanInstall.ccLinkSharedFlags`. Only an executable for Windows with
    /// `supportInterpreter` needs them, so they are empty elsewhere.
    pub shared_link_flags: Vec<String>,
}

/// An object file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectFile {
    /// The module.
    pub module: Name,
    /// The object file.
    pub file: String,
    /// The `.c` file.
    pub c: String,
    /// The arguments that enter the trace.
    pub args: Vec<String>,
    /// The arguments that do not enter the trace.
    pub weak_args: Vec<String>,
    /// The module is built. Else there is no `.c` file, and the executables
    /// that need the object file are not linked.
    pub built: bool,
}

/// An executable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutableFile {
    /// The name in the lakefile.
    pub name: Name,
    /// The root module.
    pub root: Name,
    /// The file.
    pub file: String,
    /// The object files in the order of the link, as indices in
    /// [`NativeConfig::objects`].
    pub objects: Vec<usize>,
    /// `supportInterpreter`.
    pub interpreter: bool,
    /// The arguments that enter the trace: `moreLinkArgs` of the package,
    /// then of the executable.
    pub args: Vec<String>,
    /// The arguments that do not: `weakLinkArgs`.
    pub weak_args: Vec<String>,
}

/// The counts of [`build_native`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NativeSummary {
    /// The object files that the engine compiled.
    pub compiled: usize,
    /// The executables that the engine linked.
    pub linked: usize,
    /// The files that failed.
    pub failed: usize,
    /// The executables that were not linked because a module or an object
    /// file failed.
    pub blocked: usize,
    /// The build stopped at the first failure.
    pub stopped: bool,
}

impl NativeSummary {
    /// All executables are linked.
    pub fn is_success(&self) -> bool {
        self.failed == 0 && self.blocked == 0 && !self.stopped
    }
}

/// Compile the object files and link the executables of `config`.
/// `compiler` gives the compiler. The engine asks for it one time, when it
/// must make the first file. `on_event` gets each file that is done, one at
/// a time. An error says why Lake must do the build.
pub fn build_native(
    config: &NativeConfig<'_>,
    compiler: &(dyn Fn() -> Result<Compiler, String> + Sync),
    on_event: &(dyn Fn(&Event<'_>) + Sync),
) -> Result<NativeSummary, String> {
    let native = Native {
        config,
        ask: compiler,
        compiler: OnceLock::new(),
        admission: Admission::new(config.memory, 0),
        jobs: AtomicUsize::new(0),
        children: Children::default(),
        halted: AtomicBool::new(false),
        ended: Mutex::new(Ended::default()),
        on_event,
    };
    let there: Vec<AtomicBool> = config
        .objects
        .iter()
        .map(|_| AtomicBool::new(false))
        .collect();
    native.each(config.objects.len(), &|i, ready| {
        let object = &config.objects[i];
        if !object.built {
            return;
        }
        let done = native.object(object);
        let ok = native.done((&object.module, ":c.o"), ready, done);
        there[i].store(ok, Ordering::Relaxed);
    });
    native.each(config.executables.len(), &|i, ready| {
        let exe = &config.executables[i];
        if exe
            .objects
            .iter()
            .all(|&o| there[o].load(Ordering::Relaxed))
        {
            let done = native.link(exe);
            native.done((&exe.name, ":exe"), ready, done);
        } else {
            native.lock().summary.blocked += 1;
        }
    });
    let ended = native
        .ended
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    let mut summary = ended.summary;
    summary.stopped = native.halted.into_inner();
    match ended.fallback {
        // With `stopped`, a file failed, so Lake would fail too.
        Some(why) if !summary.stopped => Err(why),
        _ => Ok(summary),
    }
}

/// What the jobs share.
struct Native<'a> {
    config: &'a NativeConfig<'a>,
    ask: &'a (dyn Fn() -> Result<Compiler, String> + Sync),
    compiler: OnceLock<Result<Compiler, String>>,
    admission: Admission,
    /// The number of the next job for `admission`.
    jobs: AtomicUsize,
    children: Children,
    /// A file failed, and the build stops at the first failure.
    halted: AtomicBool,
    ended: Mutex<Ended>,
    on_event: &'a (dyn Fn(&Event<'_>) + Sync),
}

/// The jobs that are done.
#[derive(Debug, Default)]
struct Ended {
    summary: NativeSummary,
    /// Why Lake must do the build.
    fallback: Option<String>,
}

/// A file that a job makes.
struct Output<'a> {
    file: &'a str,
    /// The extension in the `outputs` of the trace.
    ext: &'static str,
    trace: BuildTrace,
    /// The memory that the process probably needs.
    memory: u64,
}

/// The command that makes a file.
struct Command {
    args: Vec<String>,
    /// The file with the arguments of a link, and its text.
    rsp: Option<(String, String)>,
    /// A variable that the command gets besides [`NativeConfig::env`].
    var: Option<(&'static str, String)>,
}

/// What a job gives.
enum Done {
    /// The file is there.
    Ok {
        log: Vec<LogEntry>,
        /// The process that made it. `None` if the file was up to date.
        run: Option<Process>,
    },
    Failed {
        log: Vec<LogEntry>,
        run: Option<Process>,
    },
    /// The build stopped before the file was done.
    Stopped,
}

/// A process that ended.
#[derive(Debug, Clone, Copy)]
struct Process {
    start: Instant,
    usage: Usage,
    killed: Option<Killed>,
}

/// How [`Native::run`] ends.
enum Ran {
    Exit(lean::Run, Process),
    /// The process did not start, for this reason.
    NoStart(String),
    Stopped,
}

impl Native<'_> {
    fn lock(&self) -> MutexGuard<'_, Ended> {
        self.ended.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Run `job` for 0 to `n` on the workers. The job also gets the time
    /// when all of them could start.
    fn each(&self, n: usize, job: &(dyn Fn(usize, Instant) + Sync)) {
        let next = AtomicUsize::new(0);
        let ready = Instant::now();
        let work = || {
            while !self.halted.load(Ordering::Relaxed) && self.lock().fallback.is_none() {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= n {
                    break;
                }
                job(i, ready);
            }
        };
        std::thread::scope(|scope| {
            let (alive, workers) = channel::<()>();
            for _ in 0..self.config.jobs.clamp(1, n.max(1)) {
                let alive = alive.clone();
                scope.spawn(move || {
                    let _alive = alive;
                    work();
                });
            }
            drop(alive);
            watch(&self.admission, &workers);
        });
    }

    /// Keep the end of a job and tell the caller. `true` if the file is
    /// there.
    fn done(
        &self,
        (module, facet): (&Name, &'static str),
        ready: Instant,
        done: Result<Done, String>,
    ) -> bool {
        let end = Instant::now();
        let mut ended = self.lock();
        let (kind, log, run) = match done {
            Ok(Done::Stopped) => return false,
            Err(why) => {
                ended.fallback.get_or_insert(why);
                drop(ended);
                self.admission.stop();
                return false;
            }
            Ok(Done::Ok { log, run }) => {
                let kind = if run.is_none() {
                    Kind::Replayed
                } else if facet == ":exe" {
                    ended.summary.linked += 1;
                    Kind::Built
                } else {
                    ended.summary.compiled += 1;
                    Kind::Built
                };
                (kind, log, run)
            }
            Ok(Done::Failed { log, run }) => {
                ended.summary.failed += 1;
                (Kind::Failed, log, run)
            }
        };
        let time = Timing {
            ready,
            start: run.map_or(end, |run| run.start),
            end,
            usage: run.map_or_default(|run| run.usage),
        };
        (self.on_event)(&Event {
            module,
            facet,
            kind,
            log: &log,
            time,
            killed: run.and_then(|run| run.killed),
        });
        drop(ended);
        if kind == Kind::Failed && self.config.fail_fast {
            self.halted.store(true, Ordering::Relaxed);
            self.admission.stop();
            self.children.stop();
        }
        kind != Kind::Failed
    }

    /// `buildLeanO`.
    fn object(&self, object: &ObjectFile) -> Result<Done, String> {
        let config = self.config;
        let c = (outputs::fetch_hash(&object.c)?, object.c.as_str());
        let trace = object_trace(
            &object.module,
            c,
            config.toolchain,
            &object.args,
            config.platform,
        );
        let size = std::fs::metadata(&object.c).map_or(0, |m| m.len());
        let output = Output {
            file: &object.file,
            ext: ".o",
            trace,
            memory: MEMORY_OF_CLANG + size.saturating_mul(MEMORY_FOR_A_BYTE),
        };
        self.make(&output, &|compiler| Command {
            args: compile_args(compiler, object),
            rsp: None,
            var: None,
        })
    }

    /// `buildLeanExeSync`.
    fn link(&self, exe: &ExecutableFile) -> Result<Done, String> {
        let config = self.config;
        let macos = config.platform.contains("darwin");
        let windows = config.platform.contains("windows");
        let target = macos.then(|| deployment_target(&config.env));
        let files = exe.objects.iter().map(|&o| &config.objects[o].file);
        let mut objects: Vec<(Hash, String)> = Vec::with_capacity(exe.objects.len());
        let mut size = 0;
        for file in files.clone() {
            objects.push((outputs::fetch_hash(file)?, file.clone()));
            size += std::fs::metadata(file).map_or(0, |m| m.len());
        }
        let inputs = ExeInputs {
            tag: config.profile.tag,
            toolchain: config.toolchain,
            platform: config.platform,
            root: &exe.root,
            interpreter: exe.interpreter,
            args: &exe.args,
            deployment_target: target.as_deref(),
        };
        let trace = exe_trace(&inputs, objects)
            .ok_or_else(|| format!("zan cannot compute the trace of {}", exe.file))?;
        let output = Output {
            file: &exe.file,
            ext: if windows { ".exe" } else { "" },
            trace,
            memory: MEMORY_OF_CLANG + size,
        };
        let files: Vec<&str> = files.map(String::as_str).collect();
        self.make(&output, &|compiler| {
            let rsp = format!("{}.rsp", exe.file);
            Command {
                args: vec!["-o".to_owned(), exe.file.clone(), format!("@{rsp}")],
                rsp: Some((rsp, rsp_text(&link_args(compiler, exe, &files, windows)))),
                var: target
                    .clone()
                    .map(|target| ("MACOSX_DEPLOYMENT_TARGET", target)),
            }
        })
    }

    /// `buildArtifactUnlessUpToDate` for a package that does not use the
    /// artifact cache.
    fn make(
        &self,
        output: &Output<'_>,
        command: &dyn Fn(&Compiler) -> Command,
    ) -> Result<Done, String> {
        let file = output.file;
        let trace_file = format!("{file}.trace");
        if let Some(log) = saved_log(&trace_file, output)? {
            outputs::fetch_hash(file)?;
            return Ok(Done::Ok { log, run: None });
        }
        let compiler = self.compiler.get_or_init(self.ask);
        let compiler = compiler.as_ref().map_err(Clone::clone)?;
        let old = OldTrace::take(&trace_file, self.config.profile.deletes_trace_first)?;
        let done = self.write(output, &compiler.clang, &trace_file, &command(compiler))?;
        if matches!(done, Done::Failed { .. }) {
            old.put_back()?;
        }
        Ok(done)
    }

    /// Run the command that writes the file, and write its trace.
    fn write(
        &self,
        output: &Output<'_>,
        clang: &str,
        trace_file: &str,
        command: &Command,
    ) -> Result<Done, String> {
        let file = output.file;
        let io = |what: &str, path: &str, e: std::io::Error| format!("cannot {what} {path}: {e}");
        let remove = |path: &str| {
            outputs::remove_if_exists(Path::new(path)).map_err(|e| io("remove", path, e))
        };
        remove(file)?;
        if let Some(dir) = Path::new(file).parent() {
            std::fs::create_dir_all(dir).map_err(|e| io("create", file, e))?;
        }
        if let Some((rsp, text)) = &command.rsp {
            std::fs::write(rsp, text).map_err(|e| io("write", rsp, e))?;
        }
        let mut log = vec![LogEntry::new(Level::Trace, command_line(clang, command))];
        let (exit, run) = match self.run(output, clang, command)? {
            Ran::Exit(exit, run) => (exit, run),
            Ran::NoStart(text) => {
                log.push(LogEntry::new(Level::Error, text));
                return Ok(Done::Failed { log, run: None });
            }
            Ran::Stopped => return Ok(Done::Stopped),
        };
        let run = Some(run);
        match self.output(clang, &exit) {
            Ok(entries) => log.extend(entries),
            Err(entries) => {
                log.extend(entries);
                return Ok(Done::Failed { log, run });
            }
        }
        remove(&outputs::hash_path(file))?;
        let hash = outputs::fetch_hash(file)?;
        let trace = TraceFile::new(
            output.trace.hash,
            output.trace.to_inputs(),
            Some(Value::String(format!("{hash}{}", output.ext))),
            Value::Array(log.iter().map(LogEntry::to_json).collect()),
        );
        outputs::write_quick(Path::new(trace_file), trace.write().as_bytes())?;
        remove(&format!("{trace_file}.nobuild"))?;
        Ok(Done::Ok { log, run })
    }

    /// What Lake logs for the output of a process (`proc` in
    /// `Lake/Util/Proc.lean`). It is an error if the job fails.
    fn output(&self, clang: &str, run: &lean::Run) -> Result<Vec<LogEntry>, Vec<LogEntry>> {
        let stdout = std::str::from_utf8(&run.stdout);
        let (Ok(stdout), Ok(stderr)) = (stdout, std::str::from_utf8(&run.stderr)) else {
            let names = self.config.profile.names_output_stream;
            let text = lean::not_text_error(names, clang, stdout.is_ok());
            return Err(vec![LogEntry::new(Level::Error, text)]);
        };
        let mut log = Vec::new();
        for (name, text) in [("stdout", stdout), ("stderr", stderr)] {
            if !text.is_empty() {
                let text = format!("{name}:\n{}", lean::trim_ascii(text));
                log.push(LogEntry::new(Level::Info, text));
            }
        }
        if run.code == 0 {
            return Ok(log);
        }
        let code = run.code;
        let text = format!("external command '{clang}' exited with code {code}");
        log.push(LogEntry::new(Level::Error, text));
        Err(log)
    }

    /// Run `clang` for a file. If the system kills it, it runs one more time
    /// when nothing else runs.
    fn run(&self, output: &Output<'_>, clang: &str, command: &Command) -> Result<Ran, String> {
        let config = self.config;
        let mut env = config.env.clone();
        if let Some((name, value)) = &command.var {
            env.retain(|(k, _)| k != name);
            env.push(((*name).into(), value.into()));
        }
        let mut alone = false;
        loop {
            let request = Request {
                node: self.jobs.fetch_add(1, Ordering::Relaxed),
                priority: 0,
                memory: output.memory,
                imports: Imports::default(),
                alone,
            };
            let Some(permit) = self.admission.wait(request) else {
                return Ok(Ran::Stopped);
            };
            let start = Instant::now();
            let program = Path::new(clang);
            let (children, args) = (&self.children, &command.args);
            let run = match lean::run(children, &permit, program, args, &env, &config.cwd) {
                Ok(Some(run)) => run,
                Ok(None) => {
                    discard(output.file)?;
                    return Ok(Ran::Stopped);
                }
                Err(e) => return Ok(Ran::NoStart(lean::spawn_text(program, &e))),
            };
            drop(permit);
            if run.killed {
                // It can leave a part of a file.
                discard(output.file)?;
                if !alone && !config.fail_fast {
                    alone = true;
                    continue;
                }
            }
            let process = Process {
                start,
                usage: run.usage,
                killed: run.killed.then(|| Killed {
                    limit: self.admission.budget(),
                }),
            };
            return Ok(Ran::Exit(run, process));
        }
    }
}

/// Remove what a stopped process left, and the old trace: it can match the
/// inputs again later.
fn discard(file: &str) -> Result<(), String> {
    for path in [file.to_owned(), format!("{file}.trace")] {
        outputs::remove_if_exists(Path::new(&path))
            .map_err(|e| format!("cannot remove {path}: {e}"))?;
    }
    Ok(())
}

/// The log of the trace if the file is up to date, or `None` if the engine
/// must make it.
fn saved_log(trace_file: &str, output: &Output<'_>) -> Result<Option<Vec<LogEntry>>, String> {
    let bytes = match std::fs::read(trace_file) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {trace_file}: {e}")),
    };
    let file =
        TraceFile::parse(&bytes).map_err(|e| format!("Lake cannot read {trace_file}: {e}"))?;
    if file.form != Form::Schema(SCHEMA_VERSION.to_owned()) {
        return Err(format!("{trace_file} has an old form"));
    }
    if file.dep_hash != output.trace.hash || !Path::new(output.file).exists() {
        return Ok(None);
    }
    LogEntry::read_log(&file.log)
        .map(Some)
        .ok_or_else(|| format!("the log of {trace_file} is not valid"))
}

/// The value of `MACOSX_DEPLOYMENT_TARGET` that Lake gives to the linker on
/// macOS (`mkBuildContext` in `Build/Run.lean`).
fn deployment_target(env: &[(OsString, OsString)]) -> String {
    env.iter()
        .find(|(k, _)| k == "MACOSX_DEPLOYMENT_TARGET")
        .map_or_else(
            || "99.0".to_owned(),
            |(_, v)| v.to_string_lossy().into_owned(),
        )
}

/// The arguments of `compileO` with those of `buildLeanO`.
fn compile_args(compiler: &Compiler, object: &ObjectFile) -> Vec<String> {
    let first = ["-c", "-o", &object.file, &object.c, "-I"];
    let mut args: Vec<String> = first.iter().map(|&a| a.to_owned()).collect();
    args.push(compiler.include_dir.clone());
    args.extend_from_slice(&compiler.c_flags);
    args.extend_from_slice(&object.weak_args);
    args.extend_from_slice(&object.args);
    args
}

/// `mkLeanLinkArgs` for an executable with no libraries besides the ones of
/// Lean.
fn link_args(
    compiler: &Compiler,
    exe: &ExecutableFile,
    objects: &[&str],
    windows: bool,
) -> Vec<String> {
    let only = exe_only_link_args(windows, exe.interpreter);
    let args = objects.iter().chain(only);
    let mut args: Vec<String> = args.map(|&a| a.to_owned()).collect();
    args.extend_from_slice(&exe.weak_args);
    args.extend_from_slice(&exe.args);
    args.extend(["-L".to_owned(), compiler.lib_dir.clone()]);
    // `LeanExe.sharedLean`.
    args.extend_from_slice(if windows && exe.interpreter {
        &compiler.shared_link_flags
    } else {
        &compiler.link_flags
    });
    args
}

/// The text of the response file (`mkArgs`): one argument on each line, in
/// double quotes.
fn rsp_text(args: &[String]) -> String {
    let mut text = String::new();
    for arg in args {
        text.push('"');
        for c in arg.chars() {
            if c == '\\' || c == '"' {
                text.push('\\');
            }
            text.push(c);
        }
        text.push_str("\"\n");
    }
    text
}

/// `mkCmdLog` with no working directory.
fn command_line(clang: &str, command: &Command) -> String {
    let mut line = ".> ".to_owned();
    if let Some((name, value)) = &command.var {
        line.extend([name, "=", value.as_str(), " "]);
    }
    line.push_str(clang);
    for arg in &command.args {
        line.push(' ');
        line.push_str(arg);
    }
    line
}
