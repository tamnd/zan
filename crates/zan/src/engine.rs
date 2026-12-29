//! `zan build --engine auto` and `--engine native`: zan builds the modules itself
//! with the `zan-build` crate, in place of `lake build`. It also compiles
//! and links the executables (see [`crate::executables`]).
//!
//! zan uses the engine only when the plan of the build gate says exactly
//! what Lake does, and Lake would only build and replay modules and
//! executables. Some examples that go to Lake: a module that Lake
//! restores from an archive or from its artifact cache, a package that
//! writes to the artifact cache or has outputs in it, a library with
//! `extraDepTargets`, `needs`, `precompileModules` or native libraries,
//! a static library, a module that two targets have with different settings,
//! a lakefile that zan cannot read in full, and a toolchain that the engine
//! does not know.
//! zan then runs `lake build` as usual. With `--engine native` or
//! `--verbose`, it writes why on stderr. When the engine stops in the middle of a build,
//! Lake finds the modules that the engine built up to date.
//!
//! Lake writes `lake-manifest.json` in the first build of a project. For a
//! project with no `require`, the engine writes the same file. With a
//! `require`, zan has no plan without a manifest, and Lake does the build.
//!
//! The engine takes `.lake/zan/build.lock` exclusive for the whole build.
//! If zan had to wait for the lock, it plans again, because the other
//! build can have changed the files. When the engine gives the build to
//! Lake, it frees the lock first, and the Lake that zan starts takes the
//! lock shared. With `--engine lake`, zan does not touch the lock.
//!
//! With `--verify-with-lake`, zan runs `lake build --no-build` after a
//! build of the engine. If Lake would build a module again, the engine
//! wrote something that Lake does not accept, and zan fails with Z0208.
//!
//! Each library that Lake must build is marked for the engine. If a
//! source changes after the plan and imports a module of such a library,
//! the engine meets it and gives the build to Lake.

use std::collections::HashSet;
use std::ffi::OsString;
use std::io::{self, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::Output as Ended;
use std::sync::{Mutex, PoisonError};

use zan_cli::args::{BuildArgs, EngineArg, GlobalArgs};
use zan_cli::value::MemLimit;
use zan_errors::{Code, Diagnostic, Exit};
use zan_fs::{LockFile, LockOptions};
use zan_imports::Name;
use zan_manifest::{DEFAULT_MANIFEST_FILE, Format};

use crate::Output;
use crate::gate::Planned;
use crate::plan::Project;
use crate::timings::Recorder;

/// The variable that does the same as `--engine`.
const VAR: &str = "ZAN_BUILD_ENGINE";

/// What does the build: `--engine`, else `ZAN_BUILD_ENGINE`, else Lake.
pub(crate) fn chosen(args: &BuildArgs) -> Result<EngineArg, Diagnostic> {
    let engine = match args.engine.engine {
        Some(engine) => engine,
        None => from_variable(&std::env::var_os(VAR).unwrap_or_default().to_string_lossy())?,
    };
    if args.engine.verify_with_lake && engine == EngineArg::Lake {
        return Err(Diagnostic::new(
            Code::SettingInvalid,
            "`--verify-with-lake` checks a build of the engine of zan, but Lake does this build",
        )
        .hint("Add `--engine auto`")
        .exit(Exit::Usage));
    }
    Ok(engine)
}

fn from_variable(value: &str) -> Result<EngineArg, Diagnostic> {
    match value.trim() {
        "" | "lake" => Ok(EngineArg::Lake),
        "auto" => Ok(EngineArg::Auto),
        "native" => Ok(EngineArg::Native),
        other => Err(Diagnostic::new(
            Code::SettingInvalid,
            format!("`{other}` is not a build engine"),
        )
        .detail(format!("The value comes from {VAR}"))
        .hint("Use `auto`, `lake` or `native`")
        .exit(Exit::Usage)),
    }
}

/// Ask Lake if the build is complete: `lake build --no-build` with the
/// same targets and the same environment.
pub(crate) fn verify(
    root: &Path,
    args: &BuildArgs,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    let mut words = vec!["build", "--no-build"];
    words.extend(args.targets.iter().map(String::as_str));
    let vars = crate::build::build_vars(global);
    let ended = crate::proxy::lake_output_in(
        root,
        global.toolchain.as_deref(),
        &words,
        &crate::build::vars_of(&vars),
        global,
    )?;
    if ended.status.success() {
        out.summary("Lake agrees that all is up to date");
        return Ok(());
    }
    Err(disagrees(&ended))
}

/// The error if Lake would build again. It has the lines of Lake.
fn disagrees(ended: &Ended) -> Diagnostic {
    let mut diagnostic = Diagnostic::new(
        Code::TraceMismatch,
        "Lake does not accept the build of zan as up to date",
    )
    .detail(format!(
        "`lake build --no-build` ended with {}",
        ended.status
    ));
    let texts = [&ended.stdout, &ended.stderr].map(|bytes| String::from_utf8_lossy(bytes));
    let lines = texts.iter().flat_map(|text| text.lines());
    for line in lines.filter(|line| !line.trim().is_empty()).take(LINES) {
        diagnostic = diagnostic.detail(line);
    }
    diagnostic
        .hint("Build with `--engine lake`, and report this at https://github.com/tamnd/zan/issues")
}

/// The most lines of Lake in the error of [`verify`].
const LINES: usize = 20;

/// What `zan build` does after [`build`].
#[derive(Debug)]
pub(crate) enum Ran {
    /// The engine did the build. `true` if no module failed.
    Done(bool),
    /// Lake must do the build. zan keeps the lock, if it has one, until
    /// Lake stops.
    Lake(Option<LockFile>),
    /// zan waited for the lock, so the plan can be old. zan must plan
    /// again and call [`build`] again with this lock.
    Again(LockFile),
}

/// Why the engine does not do the build.
enum Why {
    /// Lake does the build. The text says why.
    Lake(String),
    /// An error that would also stop Lake, such as a toolchain that is not
    /// there.
    Error(Diagnostic),
}

impl From<String> for Why {
    fn from(text: String) -> Why {
        Why::Lake(text)
    }
}

/// Do the build `args` of the workspace at `root` with the engine, from the
/// plan that the gate checked. With no plan, Lake does the build. `engine`
/// comes from [`chosen`], and `held` is the lock from a call that gave
/// [`Ran::Again`]. `recorder` gets the time of each module.
pub(crate) fn build(
    root: &Path,
    planned: Option<&mut Planned>,
    (args, engine, held): (&BuildArgs, EngineArg, Option<LockFile>),
    recorder: Option<&Recorder>,
    global: &GlobalArgs,
    out: &Output,
) -> Result<Ran, Diagnostic> {
    // With `auto`, it is normal that Lake does some builds.
    let tell = engine == EngineArg::Native || global.verbose > 0;
    let config = match planned.as_deref() {
        Some(planned) => new_manifest(root, &planned.project)
            .and_then(|manifest| Ok((config(root, planned, args, global)?, manifest))),
        None => Err(Why::Lake("zan has no plan of the build".to_owned())),
    };
    let (config, manifest) = match config {
        Ok(both) => both,
        Err(Why::Error(diagnostic)) => return Err(diagnostic),
        Err(Why::Lake(why)) => {
            drop(held);
            return to_lake(root, &why, tell, out);
        }
    };
    let waited = std::cell::Cell::new(false);
    let lock = match held {
        Some(lock) => Ok(lock),
        None => zan_build::lock::take(root, LockOptions::exclusive(), |pid| {
            waited.set(true);
            wait_line(root, pid, out);
        }),
    };
    let lock = match lock {
        Ok(lock) if waited.get() => return Ok(Ran::Again(lock)),
        Ok(lock) => lock,
        Err(e) => return no_lock(root, &e, tell, out),
    };
    // Lake also writes it before it builds, and keeps it if a module fails.
    let file = root.join(DEFAULT_MANIFEST_FILE);
    if let Some(text) = manifest.filter(|_| !file.exists()) {
        zan_fs::write_atomic(&file, text.as_bytes())
            .map_err(|e| crate::update::fs_error(&e).to_diagnostic())?;
        out.summary(&format!("Wrote {DEFAULT_MANIFEST_FILE}"));
    }
    let printer = Printer::new(global.verbose > 0);
    let killed = Mutex::new(Vec::new());
    let on_event = |event: &zan_build::Event<'_>| {
        if let Some(recorder) = recorder {
            recorder.event(event);
        }
        printer.event(event);
        if let Some(why) = event.killed {
            let program = if event.facet.is_empty() {
                "lean"
            } else {
                "clang"
            };
            let what = (program, target(event));
            let peak = event.time.usage.peak_memory;
            killed
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(killed_error(&what, peak, why, config.fail_fast));
        }
    };
    match zan_build::build(&config, &on_event) {
        zan_build::Outcome::Done { summary, warnings } => {
            let linked = match planned {
                Some(planned)
                    if !planned.plan.links.is_empty()
                        && (summary.is_success() || !config.fail_fast) =>
                {
                    let (what, cx) = ((args, summary.is_success()), (global, out));
                    match crate::executables::build(planned, &config, what, cx, &on_event) {
                        Ok(linked) => Some(linked),
                        Err(why) => {
                            drop(lock);
                            return to_lake(root, &why, tell, out);
                        }
                    }
                }
                _ => None,
            };
            drop(lock);
            for warning in &warnings {
                out.warn(warning);
            }
            for error in &*killed.lock().unwrap_or_else(PoisonError::into_inner) {
                out.warn_diagnostic(error);
            }
            let failed = summary.failed + summary.blocked + summary.stopped;
            out.data(crate::build::data(Some((
                summary.built,
                summary.replayed,
                failed,
            ))));
            Ok(Ran::Done(printer.finish(&summary, linked.as_ref())))
        }
        zan_build::Outcome::Fallback(why) => {
            drop(lock);
            to_lake(root, &why, tell, out)
        }
    }
}

/// Give the build to Lake with no lock if the directory cannot have one.
fn no_lock(
    root: &Path,
    error: &zan_build::Error,
    tell: bool,
    out: &Output,
) -> Result<Ran, Diagnostic> {
    let why = if zan_build::lock::is_unsupported(error) {
        "the file system cannot lock"
    } else if zan_build::lock::is_not_writable(error) {
        "you cannot write in"
    } else {
        return Err(error.to_diagnostic());
    };
    note_lake(&format!("{why} {}", root.display()), tell, out);
    Ok(Ran::Lake(None))
}

/// Take the lock for Lake. If `tell`, first say why Lake does the build.
fn to_lake(root: &Path, why: &str, tell: bool, out: &Output) -> Result<Ran, Diagnostic> {
    note_lake(why, tell, out);
    let lock = zan_build::lock::take(root, LockOptions::shared(), |pid| wait_line(root, pid, out));
    match lock {
        Ok(lock) => Ok(Ran::Lake(Some(lock))),
        Err(e) if zan_build::lock::is_unsupported(&e) || zan_build::lock::is_not_writable(&e) => {
            Ok(Ran::Lake(None))
        }
        Err(e) => Err(e.to_diagnostic()),
    }
}

fn note_lake(why: &str, tell: bool, out: &Output) {
    if tell {
        out.note(&format!(
            "Lake does the build, not the engine of zan: {why}"
        ));
    }
}

fn wait_line(root: &Path, pid: Option<u32>, out: &Output) {
    out.summary(&format!(
        "Waiting for {} to finish the build of {}",
        crate::cache_get::who(pid),
        root.display()
    ));
}

/// Check that the engine can build in the directory `root` of the project
/// as it is now.
fn check_root(root: &Path) -> Result<(), Why> {
    if zan_workspace::canonical(root).ok().as_deref() != Some(root) {
        return Err(format!(
            "{} is not a real path, and Lake writes the real path in its files",
            root.display()
        )
        .into());
    }
    if root.join(zan_cache_mathlib::tree::RECORD).exists() {
        return Err("the project links a Mathlib build tree".to_owned().into());
    }
    if std::env::var_os("LAKE_OVERRIDE_LEAN").is_some_and(|v| !v.is_empty()) {
        return Err("LAKE_OVERRIDE_LEAN is set".to_owned().into());
    }
    Ok(())
}

/// The text of the manifest that Lake writes before its first build of a
/// project, or `None` if the project has a manifest. zan plans no build of a
/// project with `require`s and no manifest, so the new one has no packages.
fn new_manifest(root: &Path, project: &Project) -> Result<Option<String>, Why> {
    if project.ws.manifest.is_some() {
        return Ok(None);
    }
    // Something is there, but it is no file, such as a broken link.
    let odd = root.join(DEFAULT_MANIFEST_FILE).symlink_metadata().is_ok();
    if odd || project.ws.manifest_file != DEFAULT_MANIFEST_FILE {
        return Err("Lake first writes its manifest".to_owned().into());
    }
    if project.ws.config.post_update_hooks != Some(0) {
        return Err("Lake first runs the post_update hooks of the project"
            .to_owned()
            .into());
    }
    let tag = &project.loaded.workspace.tag;
    let format = Format::of_toolchain(tag)
        .ok_or_else(|| format!("zan does not know the manifest that Lake of {tag} writes"))?;
    Ok(Some(project.ws.resolver_root().empty_manifest(format)))
}

/// The configuration of the engine for the plan, or why the engine does
/// not do the build.
fn config(
    root: &Path,
    planned: &Planned,
    args: &BuildArgs,
    global: &GlobalArgs,
) -> Result<zan_build::Config, Why> {
    if let Some(flag) = args.targets.iter().find(|t| t.starts_with('-')) {
        return Err(format!("the engine does not take the Lake option {flag}").into());
    }
    let Planned { project, plan, .. } = planned;
    let ws = &project.loaded.workspace;
    let profile = zan_build::Profile::for_tag(&ws.tag)
        .ok_or_else(|| format!("the engine does not know the Lake of {}", ws.tag))?;
    check_plan(plan)?;
    if let Some(why) = project.loaded.hidden_facets() {
        return Err(why.to_owned().into());
    }
    check_root(root)?;
    let mut packages = Vec::with_capacity(ws.packages.len());
    for (p, (joined, dir)) in package_dirs(project)?.iter().enumerate() {
        packages.push(engine_package(p, (joined, dir), &project.loaded)?);
    }
    // A module that may build is fine: the engine computes its trace when
    // its imports are done, as Lake does.
    let modules = plan
        .builds
        .iter()
        .chain(&plan.may_build)
        .map(|e| &e.module)
        .chain(&plan.up_to_date);
    // The engine gives the build to Lake when it meets a module of a
    // library that Lake must build, also one that is not in the plan.
    for (p, package) in packages.iter_mut().enumerate() {
        let own = &ws.packages[p];
        let every = own.libs.iter().chain(own.exes.iter().map(|exe| &exe.lib));
        for (lib, own) in package.libs.iter_mut().zip(every) {
            match check_library(ws, &project.loaded, profile.epoch, p, own) {
                Ok(job) => lib.extra_dep = job,
                Err(why) => lib.lake_only = Some(why),
            }
        }
    }
    let roots = roots(plan, ws);
    // The targets come first, in the order of Lake.
    let targets = ws.targets.as_deref().unwrap_or_default();
    let named = named(&ws.packages, targets, profile.epoch, &roots);
    let rest = modules.map(|module| (module.clone(), None));
    let mut seen = HashSet::new();
    let mut chosen = Vec::new();
    for (module, first) in named.into_iter().chain(rest) {
        if !seen.insert(module.clone()) {
            continue;
        }
        let (p, l) = find(&packages, &ws.packages, &roots, &module, first)?;
        if let Some(why) = &packages[p].libs[l].lake_only {
            return Err(why.clone().into());
        }
        chosen.push(zan_build::Target {
            module,
            package: p,
            library: l,
        });
    }
    // The `lean` processes get the environment that Lake would give them.
    let vars = crate::build::build_vars(global);
    let (lake, env) = crate::proxy::lake_env(
        root,
        global.toolchain.as_deref(),
        &crate::build::vars_of(&vars),
        global,
    )
    .map_err(Why::Error)?;
    crate::executables::check(plan, ws, &env)?;
    let lean = zan_build::lean::lean_of_lake(&lake)
        .ok()
        .filter(|lean| lean.is_file())
        .ok_or_else(|| format!("zan cannot find the lean of {}", lake.display()))?;
    let jobs = jobs(global.jobs, &env);
    Ok(zan_build::Config {
        profile,
        toolchain: ws.toolchain.clone(),
        platform_target: ws.platform_target.clone(),
        packages,
        targets: chosen,
        lean,
        env,
        cwd: root.to_path_buf(),
        jobs,
        memory: memory(global.mem),
        history: Some(root.join(".lake").join("zan").join("history")),
        fail_fast: args.fail_fast,
    })
}

/// The memory that Lean processes can use: `--mem`, else 80% of the memory that
/// is free.
pub(crate) fn memory(set: Option<MemLimit>) -> zan_build::Limit {
    match set {
        Some(MemLimit::Bytes(bytes)) => zan_build::Limit::Bytes(bytes),
        Some(MemLimit::Percent(percent)) => zan_build::Limit::Percent(percent),
        None => zan_build::Limit::Percent(80),
    }
}

/// The name of a module or a file, as Lake writes it in its log.
fn target(event: &zan_build::Event<'_>) -> String {
    format!("{}{}", event.module, event.facet)
}

/// The error for a target whose program the system killed.
fn killed_error(
    (program, target): &(&str, String),
    peak: Option<u64>,
    killed: zan_build::Killed,
    fail_fast: bool,
) -> Diagnostic {
    use zan_output::format::bytes;
    let mut diagnostic = Diagnostic::new(
        Code::ProcessKilled,
        format!("the system killed the `{program}` that built {target}"),
    )
    .detail("A system does this most often when it has no memory left");
    if let Some(peak) = peak {
        diagnostic = diagnostic.detail(format!("`{program}` used {} of memory", bytes(peak)));
    }
    if let Some(limit) = killed.limit {
        diagnostic = diagnostic.detail(format!("The limit for the build was {}", bytes(limit)));
    }
    if fail_fast {
        // Without `--fail-fast` zan tried it alone too.
        return diagnostic.hint("Run fewer processes at a time, for example with `--jobs 2`");
    }
    diagnostic
        .detail("zan then ran it again with nothing else, and the system killed it again")
        .hint("Close other programs, or build on a computer with more memory")
}

/// The number of `lean` processes that the engine runs at the same time.
///
/// `--jobs` sets it. Else the engine starts no more processes than Lake.
/// Lake runs each job as a task of the Lean runtime, and the runtime has
/// `LEAN_NUM_THREADS` workers, or one for each CPU
/// (`get_lean_num_threads` in `src/runtime/object.cpp`). The runtime reads
/// the value with `atoi`, and with 0 it runs all tasks one after the
/// other. A value that is not a number is 0 for `atoi`. With no value, the
/// engine uses [`std::thread::available_parallelism`]. It obeys CPU quotas
/// of cgroups, but Lake does not, so in such a container the engine runs
/// fewer processes than Lake.
fn jobs(set: Option<std::num::NonZeroUsize>, env: &[(OsString, OsString)]) -> usize {
    if let Some(n) = set {
        return n.get();
    }
    let threads = env
        .iter()
        .find(|(k, _)| zan_build::same_variable(k, "LEAN_NUM_THREADS"))
        .and_then(|(_, v)| atoi(&v.to_string_lossy()));
    match threads {
        Some(n) => usize::try_from(n).unwrap_or(usize::MAX).max(1),
        None => std::thread::available_parallelism().map_or(1, std::num::NonZero::get),
    }
}

/// The number that C's `atoi` reads from `text`, or `None` if it is
/// negative. Lean puts the result in an `unsigned`, so a negative value
/// becomes a very large one, and the engine then counts the CPUs.
fn atoi(text: &str) -> Option<u64> {
    let text = text.trim_start_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let n = digits
        .bytes()
        .take_while(u8::is_ascii_digit)
        .fold(0u64, |n, d| {
            n.saturating_mul(10).saturating_add(u64::from(d - b'0'))
        });
    (!negative || n == 0).then_some(n)
}

/// Fail if Lake would do more with the plan than build and replay modules
/// and executables. [`crate::executables::check`] looks at the executables.
pub(crate) fn check_plan(plan: &zan_plan::Plan) -> Result<(), String> {
    if let Some(why) = plan.why_not_exact() {
        // The count of the parts is the last thing in `why`.
        return Err(match plan.not_planned.first() {
            Some(part) => format!("the plan is not exact: {why}, such as {part}"),
            None => format!("the plan is not exact: {why}"),
        });
    }
    let parts = [
        (
            plan.restores.len(),
            "modules come from an archive or a cache",
        ),
        (plan.half_planned.len(), "packages are only half planned"),
    ];
    for (n, what) in parts {
        if n > 0 {
            return Err(format!("{n} {what}"));
        }
    }
    Ok(())
}

/// The directory of each package of the workspace, as zan joins it and as
/// Lake writes it (see [`lake_dir`]).
pub(crate) fn package_dirs(project: &Project) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    let packages = project.loaded.workspace.packages.iter();
    packages
        .map(|package| Ok((package.dir.clone(), lake_dir(&package.dir)?)))
        .collect()
}

/// The directory of a package as Lake writes it: `joined` with no `.` and
/// no `..` parts. For a symbolic link Lake can write another path, so the
/// directory must be its real path.
fn lake_dir(joined: &Path) -> Result<PathBuf, String> {
    let mut dir = PathBuf::new();
    for part in joined.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                dir.pop();
            }
            other => dir.push(other),
        }
    }
    if zan_workspace::canonical(&dir).ok().as_deref() == Some(dir.as_path()) {
        Ok(dir)
    } else {
        Err(format!(
            "{} is not a real path, and Lake writes the real path in its files",
            joined.display()
        ))
    }
}

/// `path` under `dir` in place of `joined`. zan joins the directories of
/// a package with the directory as the manifest gives it, and Lake with
/// the directory with no `..` part.
pub(crate) fn moved(path: &Path, (joined, dir): (&Path, &Path)) -> PathBuf {
    match path.strip_prefix(joined) {
        Ok(rest) if rest.as_os_str().is_empty() => dir.to_path_buf(),
        Ok(rest) => dir.join(rest),
        Err(_) => path.to_path_buf(),
    }
}

/// The package of the engine for the package `p` of the workspace. zan
/// found the package at `joined`, and Lake writes `dir` for it. After the
/// libraries, the package has one more library for each executable: Lake
/// builds the root module of an executable with the settings of the
/// executable. It has no roots, because no module can import it.
fn engine_package(
    p: usize,
    (joined, dir): (&Path, &Path),
    loaded: &zan_plan::Loaded,
) -> Result<zan_build::Package, String> {
    let package = &loaded.workspace.packages[p];
    let at = |path: &Path| text(&moved(path, (joined, dir)));
    let of_libs = package.libs.iter().enumerate().map(|(l, lib)| {
        let names = (lib.roots.clone(), lib.globs.clone());
        (lib, names, loaded.weak_lean_args(p, l))
    });
    let of_exes = package.exes.iter().enumerate().map(|(e, exe)| {
        let names = (Vec::new(), Vec::new());
        (&exe.lib, names, loaded.exe_weak_lean_args(p, e))
    });
    let libs = of_libs
        .chain(of_exes)
        .map(|(lib, (roots, globs), weak)| {
            let weak = weak.ok_or_else(|| format!("zan has no weakLeanArgs for {}", lib.name))?;
            Ok(zan_build::Library {
                name: lib.name.clone(),
                src_dir: at(&lib.src_dir)?,
                roots,
                globs,
                options: lib.options.clone(),
                lean_args: lib.lean_args.clone(),
                weak_lean_args: weak.to_vec(),
                platform_independent: lib.platform_independent,
                lake_only: None,
                extra_dep: None,
                requires_module_system: lib.requires_module_system,
                allow_non_modules: lib.allow_non_modules,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(zan_build::Package {
        name: package.name.clone(),
        id: package.id.clone(),
        dir: text(dir)?,
        lib_dir: at(&package.lib_dir)?,
        ir_dir: at(&package.ir_dir)?,
        libs,
    })
}

/// The path as text. The engine writes paths in JSON, so it takes only
/// UTF-8 paths. On Windows, Lake writes each `/` of a lakefile as `\`.
pub(crate) fn text(path: &Path) -> Result<String, String> {
    path.to_str()
        .map(|text| {
            if cfg!(windows) {
                text.replace('/', "\\")
            } else {
                text.to_owned()
            }
        })
        .ok_or_else(|| format!("the path {} is not UTF-8", path.display()))
}

/// The root module of each executable of the plan, with the indices of the
/// package and of its library in [`engine_package`].
fn roots<'a>(
    plan: &zan_plan::Plan,
    ws: &'a zan_trace::Workspace,
) -> Vec<(&'a Name, (usize, usize))> {
    let links = plan.links.iter().filter_map(|file| match file.link {
        Some(zan_trace::Link::Exe(p, e)) => Some((p, e)),
        _ => None,
    });
    links
        .map(|(p, e)| {
            let package = &ws.packages[p];
            (&package.exes[e].root, (p, package.libs.len() + e))
        })
        .collect()
}

/// The modules that the targets name, in the order of Lake, each with the
/// package and the library or executable that the target gives it. `None` is
/// the library of an import. `roots` comes from [`roots`].
fn named(
    packages: &[zan_trace::Package],
    targets: &[zan_trace::Target],
    epoch: zan_trace::Epoch,
    roots: &[(&Name, (usize, usize))],
) -> Vec<(Name, Option<(usize, usize)>)> {
    use zan_trace::Target;
    let mut named = Vec::new();
    for target in targets {
        match target {
            Target::Library(p, l) | Target::Shared(p, l) => {
                let modules = packages[*p].libs[*l].modules(Some(epoch));
                named.extend(modules.into_iter().map(|m| (m, Some((*p, *l)))));
            }
            Target::Module(name) => {
                let root = roots.iter().find(|(root, _)| *root == name);
                named.push((name.clone(), root.map(|&(_, at)| at)));
            }
            Target::Executable(p, e) => {
                let package = &packages[*p];
                let at = (*p, package.libs.len() + e);
                named.push((package.exes[*e].root.clone(), Some(at)));
            }
        }
    }
    named
}

/// The package and the library of `module`. `roots` comes from [`roots`]. An
/// executable and a library can both have the module if they are in the
/// same package and build it the same.
///
/// Then the library is `first`, from [`named`]. For a module that is only an
/// import it is the one of [`zan_build::library_of`].
fn find(
    packages: &[zan_build::Package],
    own: &[zan_trace::Package],
    roots: &[(&Name, (usize, usize))],
    module: &Name,
    first: Option<(usize, usize)>,
) -> Result<(usize, usize), String> {
    let mut of_roots = roots.iter().filter(|(root, _)| *root == module);
    let root = of_roots.next().map(|&(_, at)| at);
    if of_roots.next().is_some() {
        return Err(format!("more than one executable has {module}"));
    }
    let last = zan_build::library_of(packages, module)?;
    let (p, l) = first
        .or(last)
        .or(root)
        .ok_or_else(|| format!("no target has {module}"))?;
    let lib = &packages[p].libs[l];
    if let Some((q, e)) = root {
        let exe = &packages[q].libs[e];
        if q != p || !exe.builds_like(lib) {
            return Err(zan_build::different(module, &exe.name, &lib.name));
        }
    }
    // The plan has the object file of the module from one of its targets.
    let own = &own[p];
    let libs = own.libs.iter().filter(|lib| lib.is_buildable(module));
    let exe = root.and_then(|(_, e)| own.exes.get(e.checked_sub(own.libs.len())?));
    let mut targets = libs.chain(exe.map(|exe| &exe.lib));
    if let Some(first) = targets.next()
        && let Some(other) = targets.find(|other| !same_objects(&first.native, &other.native))
    {
        return Err(zan_build::different(module, &first.name, &other.name));
    }
    Ok((p, l))
}

/// Whether Lake compiles the C file of a module the same with the settings
/// of two targets.
fn same_objects(one: &zan_trace::Native, other: &zan_trace::Native) -> bool {
    one.leanc_args == other.leanc_args
        && one.weak_leanc_args == other.weak_leanc_args
        && one.objects == other.objects
        && one.objects_export == other.objects_export
}

/// Fail if Lake does more for a module of the library `lib` of the package
/// `p` than the engine does. `lib` can also be the one of an executable.
/// Else give the hash of the job of the known custom target that the
/// library needs, if it needs one.
fn check_library(
    ws: &zan_trace::Workspace,
    loaded: &zan_plan::Loaded,
    epoch: zan_trace::Epoch,
    p: usize,
    lib: &zan_trace::Library,
) -> Result<Option<zan_hash::Hash>, String> {
    let package = &ws.packages[p];
    if let Some(why) = loaded.hidden(&package.name) {
        return Err(why.to_owned());
    }
    if let Some(why) = loaded.download(&package.name) {
        return Err(why.to_owned());
    }
    // Lake reads its artifact cache by default. With no outputs of the
    // package in the cache, Lake builds as with no cache.
    if package.cache_write {
        return Err(format!(
            "the package {} writes to the artifact cache",
            package.name
        ));
    }
    if package.cache_read
        && zan_trace::cache_may_have_outputs(&ws.lake_cache, &package.name.to_string_unescaped())
    {
        return Err(format!(
            "the artifact cache of Lake may have outputs of the package {}",
            package.name
        ));
    }
    library_job(lib, epoch, package.cache_write)
}

/// Fail if a module of `lib` needs more than its imports, such as a
/// custom target that zan does not know. Else give the hash of the job of
/// the known custom target that the library needs, if it needs one.
fn library_job(
    lib: &zan_trace::Library,
    epoch: zan_trace::Epoch,
    cache_write: bool,
) -> Result<Option<zan_hash::Hash>, String> {
    let name = &lib.name;
    let reasons = [
        lib.custom_deps.as_ref().map(|d| format!("needs {d}")),
        (!lib.needs.is_empty()).then(|| "needs other targets".to_owned()),
        lib.native_libs.as_ref().map(|n| format!("loads {n}")),
        (lib.precompile_imports || lib.should_precompile).then(|| "is precompiled".to_owned()),
        lib.unknown.clone(),
        lib.hidden.clone(),
        lib.checkout.clone(),
    ];
    if let Some(why) = reasons.into_iter().flatten().next() {
        return Err(format!("the library {name}: {why}"));
    }
    lib.known_dep
        .as_ref()
        .map(|dep| known_job(dep, epoch, cache_write))
        .transpose()
        .map_err(|why| format!("the library {name}: {why}"))
}

/// The hash of the job of a known custom target, such as `widgetJsAll` of
/// ProofWidgets, if Lake only checks the job and runs no command for it.
///
/// `Module.recFetchPreSetup` in `src/lake/Lake/Build/Module.lean` waits
/// for the `extraDep` job of the library before each module, also before
/// a module that is up to date. So when Lake must run npm, the whole
/// build goes to Lake.
fn known_job(
    dep: &zan_trace::KnownDep,
    epoch: zan_trace::Epoch,
    cache_write: bool,
) -> Result<zan_hash::Hash, String> {
    let job = dep.job(Some(epoch), cache_write).map_err(|why| {
        format!(
            "needs {}, and zan does not know its job: {why}",
            dep.target()
        )
    })?;
    if job.up_to_date {
        Ok(job.hash)
    } else {
        Err(dep.not_planned())
    }
}

/// Writes the modules of the build to stderr, in the form of Lake.
struct Printer {
    /// Show the entries at the level `trace`, as `lake build -v` does.
    verbose: bool,
    /// The modules and the files that failed, in the order that they failed.
    failed: Mutex<Vec<String>>,
}

impl Printer {
    fn new(verbose: bool) -> Printer {
        Printer {
            verbose,
            failed: Mutex::new(Vec::new()),
        }
    }

    fn event(&self, event: &zan_build::Event<'_>) {
        let shown: Vec<&zan_build::LogEntry> = event
            .log
            .iter()
            .filter(|e| self.verbose || e.level != zan_build::Level::Trace)
            .collect();
        let name = target(event);
        let line = match event.kind {
            zan_build::Kind::Built => format!("✔ Built {name}"),
            zan_build::Kind::Replayed if shown.is_empty() => return,
            zan_build::Kind::Replayed => format!("⚠ Replayed {name}"),
            zan_build::Kind::Failed => {
                let line = format!("✖ Building {name}");
                self.failed
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(name);
                line
            }
        };
        let mut err = io::stderr().lock();
        let _ = writeln!(err, "{line}");
        for entry in shown {
            let _ = writeln!(err, "{}: {}", entry.level.as_str(), entry.message);
        }
    }

    /// Write the end of the build. `linked` has the counts for the
    /// executables, if there are some. `true` if nothing failed.
    fn finish(
        &self,
        summary: &zan_build::Summary,
        linked: Option<&zan_build::NativeSummary>,
    ) -> bool {
        let count = |n: usize, one: &str, more: &str| {
            let n = u64::try_from(n).unwrap_or(u64::MAX);
            zan_output::format::count(n, one, more)
        };
        let modules = |n| count(n, "module", "modules");
        let executables = |n| count(n, "executable", "executables");
        let mut err = io::stderr().lock();
        if summary.is_success() && linked.is_none_or(zan_build::NativeSummary::is_success) {
            let _ = writeln!(
                err,
                "Build completed successfully: zan built {} modules and {} were up to date.",
                summary.built, summary.replayed
            );
            if let Some(linked) = linked.filter(|linked| linked.compiled + linked.linked > 0) {
                let _ = writeln!(
                    err,
                    "It compiled {} and linked {}.",
                    count(linked.compiled, "C file", "C files"),
                    executables(linked.linked)
                );
            }
            return true;
        }
        let failed = self.failed.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = writeln!(err, "Some required targets logged failures:");
        for module in failed.iter() {
            let _ = writeln!(err, "- {module}");
        }
        if summary.stopped > 0 {
            let _ = writeln!(
                err,
                "zan stopped at the first failure. It did not finish {}.",
                modules(summary.blocked + summary.stopped)
            );
        } else if summary.blocked > 0 {
            let _ = writeln!(
                err,
                "zan did not build {}, because an import failed.",
                modules(summary.blocked)
            );
        }
        if let Some(linked) = linked {
            if linked.stopped {
                let _ = writeln!(err, "zan stopped at the first failure.");
            } else if linked.blocked > 0 {
                let _ = writeln!(
                    err,
                    "zan did not link {}, because a part of it failed.",
                    executables(linked.blocked)
                );
            }
        }
        let _ = writeln!(err, "error: build failed");
        false
    }
}

/// `base` with the variables of `set`: a value sets the variable, and
/// `None` removes it. The list is sorted by name. On Windows, `PATH` and
/// `Path` are the same variable.
pub(crate) fn env_list(
    base: impl Iterator<Item = (OsString, OsString)>,
    set: impl Iterator<Item = (OsString, Option<OsString>)>,
) -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = base.collect();
    for (key, value) in set {
        env.retain(|(k, _)| !zan_build::same_variable(k, &key));
        env.extend(value.map(|value| (key, value)));
    }
    env.sort();
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    fn threads(value: &str) -> Vec<(OsString, OsString)> {
        vec![("LEAN_NUM_THREADS".into(), value.into())]
    }

    #[test]
    fn the_engine_runs_as_many_jobs_as_lake() {
        let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        assert_eq!(jobs(None, &[]), cpus);
        assert_eq!(jobs(None, &threads("3")), 3);
        assert_eq!(jobs(None, &threads(" 12abc")), 12);
        // Lake then runs one task after the other.
        assert_eq!(jobs(None, &threads("0")), 1);
        assert_eq!(jobs(None, &threads("many")), 1);
        assert_eq!(jobs(None, &threads("-2")), cpus);
        assert_eq!(jobs(std::num::NonZeroUsize::new(5), &threads("3")), 5);
    }

    #[test]
    fn the_variable_names_an_engine() {
        for (value, engine) in [
            ("", EngineArg::Lake),
            ("lake", EngineArg::Lake),
            ("auto", EngineArg::Auto),
            (" native ", EngineArg::Native),
        ] {
            assert_eq!(from_variable(value).unwrap(), engine, "{value}");
        }
        let error = from_variable("clang").unwrap_err();
        assert_eq!(error.code(), Code::SettingInvalid);
        assert_eq!(error.exit_status(), Exit::Usage);
    }

    #[cfg(unix)]
    #[test]
    fn the_error_of_a_wrong_build_has_the_lines_of_lake() {
        use std::os::unix::process::ExitStatusExt as _;
        let error = disagrees(&Ended {
            status: std::process::ExitStatus::from_raw(3 << 8),
            stdout: b"\n[1/2] Ran A\n".to_vec(),
            stderr: b"error: target is out-of-date\n".to_vec(),
        });
        assert_eq!(error.code(), Code::TraceMismatch);
        assert_eq!(error.exit_status(), Exit::Failure);
        let text = format!("{error:?}");
        for part in ["Ran A", "out-of-date", "exit status: 3"] {
            assert!(text.contains(part), "{part}: {text}");
        }
    }

    #[test]
    fn the_error_of_a_killed_lean_names_the_memory() {
        let killed = zan_build::Killed {
            limit: Some(3 << 30),
        };
        let error = killed_error(&("lean", "A.B".to_owned()), Some(5 << 29), killed, false);
        assert_eq!(error.code(), Code::ProcessKilled);
        assert!(error.message().contains("A.B"));
        let text = format!("{error:?}");
        for part in ["2.5 GiB", "3 GiB", "again"] {
            assert!(text.contains(part), "{part}: {text}");
        }
        let text = format!(
            "{:?}",
            killed_error(&("clang", "A.B:c.o".to_owned()), None, killed, true)
        );
        assert!(
            text.contains("--jobs 2") && !text.contains("again"),
            "{text}"
        );
    }

    #[test]
    fn the_build_uses_most_of_the_free_memory() {
        assert_eq!(memory(None), zan_build::Limit::Percent(80));
        assert_eq!(
            memory(Some(MemLimit::Percent(50))),
            zan_build::Limit::Percent(50)
        );
        assert_eq!(memory(Some(MemLimit::Bytes(7))), zan_build::Limit::Bytes(7));
    }

    #[test]
    fn the_environment_of_lake_adds_and_removes_variables() {
        let base = [("A", "1"), ("B", "2")]
            .into_iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)));
        let set = [("B", None), ("C", Some("3"))]
            .into_iter()
            .map(|(k, v)| (OsString::from(k), v.map(OsString::from)));
        let env = env_list(base, set);
        let pairs: Vec<(&str, &str)> = env
            .iter()
            .map(|(k, v)| (k.to_str().unwrap(), v.to_str().unwrap()))
            .collect();
        assert_eq!(pairs, [("A", "1"), ("C", "3")]);
    }

    #[cfg(windows)]
    #[test]
    fn a_variable_of_windows_has_one_value() {
        let base = [("Path".into(), "old".into())].into_iter();
        let set = [("PATH".into(), Some("new".into()))].into_iter();
        assert_eq!(env_list(base, set), [("PATH".into(), "new".into())]);
    }

    #[cfg(windows)]
    #[test]
    fn a_path_of_a_lakefile_gets_the_separator_of_windows() {
        let path = Path::new(r"C:\w").join("src/lib");
        assert_eq!(text(&path).unwrap(), r"C:\w\src\lib");
    }

    #[test]
    fn the_paths_of_a_package_move_to_the_directory_of_lake() {
        let pair = (Path::new("/w/../dep"), Path::new("/dep"));
        assert_eq!(
            moved(Path::new("/w/../dep/.lake/build"), pair),
            Path::new("/dep/.lake/build")
        );
        assert_eq!(moved(Path::new("/w/../dep"), pair), Path::new("/dep"));
        assert_eq!(moved(Path::new("/other"), pair), Path::new("/other"));
    }

    #[test]
    fn a_package_directory_loses_its_dot_parts() {
        let dir = tempfile::tempdir().unwrap();
        let real = zan_workspace::canonical(dir.path()).unwrap();
        std::fs::create_dir(real.join("dep")).unwrap();
        let joined = real.join("w").join("..").join(".").join("dep");
        assert_eq!(lake_dir(&joined).unwrap(), real.join("dep"));
        assert!(lake_dir(&real.join("missing")).is_err());
    }

    #[test]
    fn a_plan_with_a_restore_goes_to_lake() {
        let mut plan = zan_plan::Plan::default();
        assert!(check_plan(&plan).is_ok());
        plan.restores.push(zan_plan::Entry {
            module: Name::parse("A"),
            package: None,
            reason: "an archive".to_owned(),
            kind: None,
            job: None,
        });
        let why = check_plan(&plan).unwrap_err();
        assert_eq!(why, "1 modules come from an archive or a cache");
    }

    /// The job of `widgetJsAll` for the files of [`widget_package`], from
    /// the tests of `zan-trace`.
    const JOB: zan_hash::Hash = zan_hash::Hash(0x141f_310d_0743_806d);

    /// The `depHash` of `widget/js/lake.trace` that matches [`JOB`].
    const LAKE_TRACE: zan_hash::Hash = zan_hash::Hash(0x3be3_a45a_3080_e1ea);

    fn write(root: &Path, rel: &str, bytes: &[u8]) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn trace(hash: zan_hash::Hash) -> Vec<u8> {
        zan_trace::TraceFile::new(hash, Vec::new(), None, serde_json::json!([]))
            .write()
            .into_bytes()
    }

    /// A ProofWidgets package whose `widgetJsAll` is up to date.
    fn widget_package() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (rel, bytes) in [
            ("widget/src/index.ts", &b"export * from './sub/b'\n"[..]),
            ("widget/src/sub/b.tsx", b"export const b = 2\n"),
            ("widget/src/a.js", b"let a = 1\n"),
            ("widget/rollup.config.js", b"export default {}\n"),
            ("widget/tsconfig.json", b"{}\n"),
            ("widget/package.json", b"{\"name\": \"w\"}\n"),
            ("widget/package-lock.json", b"{\"lockfileVersion\": 3}\n"),
        ] {
            write(root, rel, bytes);
        }
        let lock = zan_hash::Hash(0x402a_1a5d_7ea1_1a7f);
        write(root, "widget/package-lock.json.trace", &trace(lock));
        write(root, "widget/js/lake.trace", &trace(LAKE_TRACE));
        dir
    }

    /// A library that needs only `widgetJsAll` of the package in `dir`.
    fn widget_library(dir: &Path) -> zan_trace::Library {
        zan_trace::Library {
            name: Name::parse("ProofWidgets"),
            src_dir: dir.to_path_buf(),
            roots: Vec::new(),
            globs: Vec::new(),
            options: zan_trace::LeanOptions::default(),
            lean_args: Vec::new(),
            platform_independent: None,
            precompile_imports: false,
            should_precompile: false,
            native_libs: None,
            custom_deps: None,
            known_dep: Some(zan_trace::KnownDep::WidgetJsAll(dir.to_path_buf())),
            needs: Vec::new(),
            unknown: None,
            hidden: None,
            checkout: None,
            native: zan_trace::Native::of_name("ProofWidgets"),
            requires_module_system: false,
            allow_non_modules: false,
        }
    }

    /// A library with no settings that has the module `root` and those
    /// under it.
    fn plain_library(name: &str, root: Option<&str>) -> zan_trace::Library {
        let root = root.map(Name::parse);
        zan_trace::Library {
            name: Name::parse(name),
            roots: root.iter().cloned().collect(),
            globs: root.into_iter().map(zan_trace::Glob::One).collect(),
            known_dep: None,
            native: zan_trace::Native::of_name(name),
            ..widget_library(Path::new("/w"))
        }
    }

    /// Where [`find`] finds `module` in a package that has two libraries for
    /// the modules under `T`, and the executable `tests` with the root
    /// `T.Main`. `change` can change the settings.
    fn found_in(
        module: &str,
        change: impl Fn(&mut zan_trace::Package),
    ) -> Result<(usize, usize), String> {
        found_for(&[], module, change)
    }

    /// [`found_in`] for a build of `targets`.
    fn found_for(
        targets: &[zan_trace::Target],
        module: &str,
        change: impl Fn(&mut zan_trace::Package),
    ) -> Result<(usize, usize), String> {
        let mut own = zan_trace::Package {
            name: Name::parse("w"),
            id: None,
            dir: "/w".into(),
            lib_dir: "/w/lib".into(),
            ir_dir: "/w/ir".into(),
            native_dir: "/w/native".into(),
            bin_dir: "/w/bin".into(),
            cache_read: false,
            cache_write: false,
            copies: zan_trace::Copies::Needed,
            libs: vec![
                plain_library("T", Some("T")),
                plain_library("Main", Some("T.Main")),
            ],
            exes: vec![zan_trace::Executable {
                root: Name::parse("T.Main"),
                lib: plain_library("tests", None),
                link: zan_trace::ExeLink::of_file("tests"),
            }],
            extern_libs: false,
        };
        change(&mut own);
        let every = own.libs.iter().chain(own.exes.iter().map(|exe| &exe.lib));
        let libs = every.map(|lib| zan_build::Library {
            name: lib.name.clone(),
            src_dir: "/w".into(),
            roots: lib.roots.clone(),
            globs: lib.globs.clone(),
            options: lib.options.clone(),
            lean_args: lib.lean_args.clone(),
            weak_lean_args: Vec::new(),
            platform_independent: lib.platform_independent,
            lake_only: None,
            extra_dep: None,
            requires_module_system: lib.requires_module_system,
            allow_non_modules: lib.allow_non_modules,
        });
        let package = zan_build::Package {
            name: own.name.clone(),
            id: None,
            dir: "/w".into(),
            lib_dir: "/w/lib".into(),
            ir_dir: "/w/ir".into(),
            libs: libs.collect(),
        };
        let root = own.exes[0].root.clone();
        let at = (0, own.libs.len());
        let (own, roots, module) = ([own], [(&root, at)], Name::parse(module));
        let named = named(&own, targets, zan_trace::Epoch::V4_37, &roots);
        let first = named.iter().find(|(name, _)| *name == module);
        find(
            &[package],
            &own,
            &roots,
            &module,
            first.and_then(|(_, at)| *at),
        )
    }

    #[test]
    fn targets_with_the_same_settings_can_share_a_module() {
        assert_eq!(found_in("T.A", |_| {}), Ok((0, 0)));
        assert_eq!(found_in("T.Main", |_| {}), Ok((0, 1)));
        assert_eq!(found_in("T.Main", |own| own.libs.clear()), Ok((0, 0)));
        assert_eq!(
            found_in("X", |_| {}).unwrap_err(),
            "no target has X".to_owned()
        );
        let args = || vec!["-DmaxRecDepth=9".to_owned()];
        assert_eq!(
            found_in("T.Main", |own| own.exes[0].lib.lean_args = args()).unwrap_err(),
            "tests and Main both have T.Main, with different settings"
        );
        // Only the C compiler gets these.
        assert_eq!(
            found_in("T.Main", |own| own.libs[1].native.leanc_args = Ok(args())).unwrap_err(),
            "T and Main both have T.Main, with different settings"
        );
        let other = |own: &mut zan_trace::Package| own.exes[0].lib.native.leanc_args = Ok(args());
        assert_eq!(
            found_in("T.Main", other).unwrap_err(),
            "T and tests both have T.Main, with different settings"
        );
        assert_eq!(found_in("T.A", other), Ok((0, 0)));
    }

    #[test]
    fn the_first_target_that_names_a_module_gives_its_library() {
        use zan_trace::Target;
        let root = || Target::Module(Name::parse("T.Main"));
        let found = |targets: &[Target], module| found_for(targets, module, |_| {}).unwrap();
        assert_eq!(found(&[root(), Target::Library(0, 1)], "T.Main"), (0, 2));
        assert_eq!(found(&[Target::Library(0, 1), root()], "T.Main"), (0, 1));
        // The first library has only `T` in its globs.
        assert_eq!(found(&[Target::Library(0, 0), root()], "T.Main"), (0, 2));
        assert_eq!(found(&[root()], "T.A"), (0, 0));
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "T/Main.lean", b"");
        let globs = |own: &mut zan_trace::Package| {
            own.libs[0].src_dir = dir.path().into();
            own.libs[0].globs = vec![zan_trace::Glob::Submodules(Name::parse("T"))];
        };
        let both = [Target::Library(0, 0), Target::Library(0, 1)];
        assert_eq!(found_for(&both, "T.Main", globs), Ok((0, 0)));
        assert_eq!(found_for(&both[1..], "T.Main", globs), Ok((0, 1)));
    }

    fn job_of(lib: &zan_trace::Library) -> Result<Option<zan_hash::Hash>, String> {
        library_job(lib, zan_trace::Epoch::V4_37, false)
    }

    #[test]
    fn an_up_to_date_widget_job_enters_the_engine() {
        let dir = widget_package();
        let mut lib = widget_library(dir.path());
        for tag in zan_build::Profile::tags() {
            let epoch = zan_build::Profile::for_tag(tag).unwrap().epoch;
            assert_eq!(library_job(&lib, epoch, false), Ok(Some(JOB)));
        }
        lib.known_dep = None;
        assert_eq!(job_of(&lib), Ok(None));
    }

    #[test]
    fn a_widget_job_that_runs_npm_goes_to_lake() {
        let npm = "the library ProofWidgets: widgetJsAll: Lake runs npm \
                   (widget/js/lake.trace does not match)";
        // The trace of another input.
        let dir = widget_package();
        let lib = widget_library(dir.path());
        write(dir.path(), "widget/js/lake.trace", &trace(JOB));
        assert_eq!(job_of(&lib).unwrap_err(), npm);
        // No trace.
        std::fs::remove_file(dir.path().join("widget/js/lake.trace")).unwrap();
        assert_eq!(job_of(&lib).unwrap_err(), npm);
        // A changed widget source.
        let dir = widget_package();
        let lib = widget_library(dir.path());
        write(dir.path(), "widget/src/a.js", b"let a = 3\n");
        assert_eq!(job_of(&lib).unwrap_err(), npm);
    }

    #[test]
    fn an_unknown_widget_job_goes_to_lake() {
        // Lake runs `npm install`.
        let dir = widget_package();
        let lib = widget_library(dir.path());
        write(dir.path(), "widget/package.json", b"{\"name\": \"v\"}\n");
        let why = job_of(&lib).unwrap_err();
        assert!(
            why.starts_with(
                "the library ProofWidgets: needs widgetJsAll, and zan does not know its job: "
            ),
            "{why}"
        );
        assert!(why.contains("npm install"), "{why}");
        // The package writes to the artifact cache.
        let dir = widget_package();
        let lib = widget_library(dir.path());
        assert!(library_job(&lib, zan_trace::Epoch::V4_37, true).is_err());
        // A ProofWidgets commit with a lakefile that zan does not know:
        // the plan keeps the target as a custom target.
        let mut lib = widget_library(dir.path());
        lib.known_dep = None;
        lib.custom_deps = Some(format!(
            "widgetJsAll; {}",
            zan_trace::UNKNOWN_WIDGET_LAKEFILE
        ));
        assert_eq!(
            job_of(&lib).unwrap_err(),
            format!(
                "the library ProofWidgets: needs widgetJsAll; {}",
                zan_trace::UNKNOWN_WIDGET_LAKEFILE
            )
        );
    }

    #[test]
    fn the_note_names_a_part_that_zan_does_not_plan() {
        let plan = zan_plan::Plan {
            not_planned: vec!["the shared library of Pre of w".to_owned(), "b".to_owned()],
            ..zan_plan::Plan::default()
        };
        assert_eq!(
            check_plan(&plan).unwrap_err(),
            "the plan is not exact: zan does not plan 2 parts of the targets, \
             such as the shared library of Pre of w"
        );
    }
}
