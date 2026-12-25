//! `zan cache get`, and `lake exe cache get` in the `lake` proxy.
//!
//! The command has one backend for each cache protocol. `--lake` selects
//! the Lake cache (`zan-cache-lake`, in [`crate::cache`]). `--mathlib`
//! selects the Mathlib cache (`zan-cache-mathlib`), and so does a project
//! that depends on Mathlib. To add a backend, add a variant to [`Backend`]
//! and a branch in [`get`].

use std::borrow::Cow;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::{self, ScopedJoinHandle};
use std::time::{Duration, Instant, SystemTime};

use zan_cache_mathlib::location::{DEFAULT_BASE_URL, Settings as MathlibSettings};
use zan_cache_mathlib::{
    Context as MathlibContext, Error as MathlibError, Event as MathlibEvent, Leantar, Options,
    Project, Shared, tree,
};
use zan_cli::args::{CacheGetArgs, GlobalArgs, LinkModeArg};
use zan_errors::{Code, Diagnostic};
use zan_fs::{LockFile, LockOptions};
use zan_output::{Event, Mode, Style, format};
use zan_store::Store;
use zan_toolchain::{GcRequest, Settings, projects};
use zan_version::{LeanRelease, Pre, ToolchainName};

use crate::Output;
use crate::active;
use crate::leantar::{self, Failure, Fork, Plan};
use crate::toolchain::Context;

/// The shortest time between two progress updates.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

/// The directory of the Mathlib cache in the store (spec 9.2.2).
pub(crate) const MATHLIB_DIR: &str = zan_store::MATHLIB;

/// A cache protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backend {
    /// The `.ltar` files of `lake exe cache get`.
    Mathlib,
    /// The cache services of `lake cache get`.
    Lake,
}

impl Backend {
    /// The backend for the arguments and the project in `root`.
    fn choose(args: &CacheGetArgs, root: &Path) -> Result<Backend, Diagnostic> {
        if args.lake {
            return Ok(Backend::Lake);
        }
        if args.mathlib || depends_on_mathlib(root) {
            return Ok(Backend::Mathlib);
        }
        Err(Diagnostic::new(
            Code::UnknownPackage,
            "zan cache get only knows the Mathlib cache, and this project does not use Mathlib",
        )
        .hint("Run `zan cache get --lake` to get the Lake cache of the dependencies"))
    }
}

/// The manifest has a package with the name `mathlib`, or the project is
/// Mathlib.
pub(crate) fn depends_on_mathlib(root: &Path) -> bool {
    if root.join("Mathlib.lean").is_file() {
        return true;
    }
    fs::read(root.join("lake-manifest.json"))
        .ok()
        .and_then(|bytes| zan_manifest_names(&bytes))
        .is_some_and(|names| names.iter().any(|n| n.eq_ignore_ascii_case("mathlib")))
}

/// The package names in a manifest.
fn zan_manifest_names(bytes: &[u8]) -> Option<Vec<String>> {
    let json: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let packages = json.get("packages")?.as_array()?;
    Some(
        packages
            .iter()
            .filter_map(|p| p.get("name")?.as_str().map(str::to_owned))
            .collect(),
    )
}

/// `zan cache get`.
pub(crate) fn get(
    args: &CacheGetArgs,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    let cx = Context::new(global)?;
    let started = Instant::now();
    let got = get_with(&cx, args, None, &[], global, out)?;
    // Mathlib's own `lake exe cache get` has no `--needed`.
    if cfg!(windows)
        && !in_ci()
        && matches!(got, Got::Done)
        && !cx.cwd.join("Mathlib.lean").is_file()
        && slow_full_get(args, started.elapsed())
    {
        out.note(NEEDED_HINT);
    }
    Ok(())
}

/// Whether zan runs in CI: `CI` is set, and not to `false`.
pub(crate) fn in_ci() -> bool {
    std::env::var_os("CI").is_some_and(|v| !v.is_empty() && v != "false")
}

/// A `zan cache get` for all of Mathlib that takes this time or longer is
/// slow. On a Windows Server 2025 runner with 4 processors it takes about
/// 1 minute with Defender off, and more than 5 minutes with Defender on.
const SLOW_GET: Duration = Duration::from_secs(120);

/// The hint after a slow get on Windows, and what the user pays for it.
const NEEDED_HINT: &str = "`zan cache get --needed` is faster, because it gets only the Mathlib modules that the project imports. After a new import, run it again, or Lake builds these modules from source";

/// Whether `args` asked for all of Mathlib and that took a long time.
/// `--lake` gets other files, and has no `--needed`.
fn slow_full_get(args: &CacheGetArgs, elapsed: Duration) -> bool {
    !args.needed && !args.lake && args.items.is_empty() && elapsed >= SLOW_GET
}

/// `zan cache get` in the project in `dir`. `zan new` and `zan init` use
/// it for a Mathlib project. `running` is the name and the install of a
/// toolchain that the caller installs now. If the project has that
/// toolchain, the get uses that install and does not start one. `clean`
/// has the directory and the commit of each package clone that zan made or
/// found clean in this run (see `zan_cache_mathlib::Options::clean`).
pub(crate) fn get_in(
    dir: &Path,
    args: &CacheGetArgs,
    running: Option<(&str, &Install<'_>)>,
    clean: &[(String, String)],
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    let mut cx = Context::new(global)?;
    cx.cwd = dir.to_path_buf();
    get_with(&cx, args, running, clean, global, out).map(|_| ())
}

/// `zan cache get` in `cx.cwd`.
fn get_with(
    cx: &Context,
    args: &CacheGetArgs,
    running: Option<(&str, &Install<'_>)>,
    clean: &[(String, String)],
    global: &GlobalArgs,
    out: &Output,
) -> Result<Got, Diagnostic> {
    match Backend::choose(args, &cx.cwd)? {
        Backend::Mathlib => {
            if args.service.is_some() || args.rev.is_some() {
                return Err(Diagnostic::new(
                    Code::SettingInvalid,
                    "the Mathlib cache has no `--service` or `--rev`",
                )
                .hint("Set MATHLIB_CACHE_GET_URL to use another cache server"));
            }
            let options = Options {
                items: args.items.clone(),
                needed: args.needed,
                force_download: args.force,
                force_unpack: args.force,
                unpack: true,
                repo: None,
                clean: clean
                    .iter()
                    .map(|(dir, commit)| (PathBuf::from(dir), commit.clone()))
                    .collect(),
            };
            let settings = Settings::load(&cx.dirs).map_err(|e| e.to_diagnostic())?;
            let found = active::find(cx, global.toolchain.as_deref(), &settings)?;
            let name = found.name.to_string();
            if let Some((dir, _)) = &found.location {
                let toolchain = Toolchain::Ready(dir);
                return get_mathlib(
                    &cx.cwd,
                    &toolchain,
                    &name,
                    &cx.dirs.cache,
                    &options,
                    global,
                    out,
                );
            }
            if let Some((running, install)) = running
                && running == name
            {
                let toolchain = Toolchain::Installing(install);
                return get_mathlib(
                    &cx.cwd,
                    &toolchain,
                    &name,
                    &cx.dirs.cache,
                    &options,
                    global,
                    out,
                );
            }
            // Only the unpack needs the toolchain. zan installs it while it
            // clones the packages, hashes and downloads.
            thread::scope(|scope| {
                let install = Install::start(scope, cx, global, &found);
                let toolchain = Toolchain::Installing(&install);
                let result = get_mathlib(
                    &cx.cwd,
                    &toolchain,
                    &name,
                    &cx.dirs.cache,
                    &options,
                    global,
                    out,
                );
                install.end(&name, result, out)
            })
        }
        Backend::Lake => crate::cache::get(args, global, out).map(|()| Got::Done),
    }
}

/// The toolchain of a Mathlib `get`.
enum Toolchain<'a, 's> {
    /// The `lake` proxy runs, with the toolchain in this directory. Lake
    /// clones missing packages.
    #[cfg_attr(
        not(unix),
        allow(dead_code, reason = "the `lake` proxy runs only on Unix")
    )]
    Lake(&'a Path),
    /// The toolchain is installed in this directory.
    Ready(&'a Path),
    /// zan installs the toolchain on another thread.
    Installing(&'a Install<'s>),
}

impl Toolchain<'_, '_> {
    /// The directory, if zan knows it now.
    fn known(&self) -> Option<&Path> {
        match self {
            Toolchain::Lake(dir) | Toolchain::Ready(dir) => Some(*dir),
            Toolchain::Installing(install) => install.done(),
        }
    }

    /// The directory. This waits for the install.
    fn dir(&self) -> Result<&Path, Diagnostic> {
        match self {
            Toolchain::Lake(dir) | Toolchain::Ready(dir) => Ok(*dir),
            Toolchain::Installing(install) => install.wait().as_deref().map_err(Clone::clone),
        }
    }

    /// The `leantar` of the toolchain, for the unpack.
    fn leantar(&self) -> Leantar<'_> {
        match self {
            Toolchain::Lake(dir) | Toolchain::Ready(dir) => Leantar::at(leantar_in(dir)),
            Toolchain::Installing(_) => {
                Leantar::later(move || self.wait_leantar(), move || self.leantar_failed())
            }
        }
    }

    /// The path of the `leantar` of the toolchain. This waits for the
    /// install.
    fn wait_leantar(&self) -> Option<PathBuf> {
        match self {
            Toolchain::Lake(dir) | Toolchain::Ready(dir) => Some(leantar_in(dir)),
            Toolchain::Installing(install) => install.wait().as_deref().ok().map(leantar_in),
        }
    }

    /// The install failed, so the toolchain has no `leantar`. This does
    /// not wait.
    fn leantar_failed(&self) -> bool {
        matches!(self, Toolchain::Installing(install) if matches!(install.poll(), Some(Err(_))))
    }

    /// The `leantar` for the unpack: the fork if zan has it or gets it in
    /// time, else the one of the toolchain. When the fork does not start
    /// or fails on a batch, the one of the toolchain unpacks that batch
    /// again and the rest of the `get`.
    fn leantar_with<'f>(&'f self, fork: &'f Fork) -> Leantar<'f> {
        if fork.off() {
            return self.leantar();
        }
        let own = match fork.ready() {
            Some(path) => Leantar::at(path.to_path_buf()),
            None => Leantar::later(
                move || fork.wait().map(Path::to_path_buf),
                move || fork.failed(),
            ),
        };
        own.or_else(self.leantar())
    }
}

/// The path of `leantar` in the toolchain directory `dir`.
pub(crate) fn leantar_in(dir: &Path) -> PathBuf {
    dir.join("bin")
        .join(format!("leantar{}", std::env::consts::EXE_SUFFIX))
}

/// The install of a toolchain on another thread.
pub(crate) struct Install<'s> {
    handle: Mutex<Option<ScopedJoinHandle<'s, Result<PathBuf, Diagnostic>>>>,
    result: OnceLock<Result<PathBuf, Diagnostic>>,
    /// The thread of the install has ended, so a join does not wait.
    finished: Arc<AtomicBool>,
    /// The install stops when this becomes true.
    stop: Arc<AtomicBool>,
}

/// Sets the flag when it drops, also when the install panics.
struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

impl<'s> Install<'s> {
    /// Start the install of `found`. The install shows no progress and no
    /// summary lines, so that they do not mix with the progress of the
    /// download. In JSON mode it still writes its events.
    fn start<'e>(
        scope: &'s thread::Scope<'s, 'e>,
        cx: &'s Context,
        global: &GlobalArgs,
        found: &'s active::Found,
    ) -> Self {
        let mut quiet = global.clone();
        quiet.no_progress = true;
        if !quiet.json {
            quiet.quiet = quiet.quiet.max(1);
        }
        Install::spawn(scope, move |stop| {
            crate::proxy::install(cx, &quiet, found, stop)
        })
    }

    /// Run `install` on another thread. The install must stop soon when
    /// its flag becomes true.
    pub(crate) fn spawn<'e>(
        scope: &'s thread::Scope<'s, 'e>,
        install: impl FnOnce(&AtomicBool) -> Result<PathBuf, Diagnostic> + Send + 's,
    ) -> Self {
        let finished = Arc::new(AtomicBool::new(false));
        let flag = SetOnDrop(Arc::clone(&finished));
        let stop = Arc::new(AtomicBool::new(false));
        let asked = Arc::clone(&stop);
        let handle = scope.spawn(move || {
            let _flag = flag;
            install(&asked)
        });
        Install {
            handle: Mutex::new(Some(handle)),
            result: OnceLock::new(),
            finished,
            stop,
        }
    }

    /// Ask the install to stop. It deletes its files and frees its lock,
    /// or it stops its wait for the lock of another process.
    pub(crate) fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    /// Finish the work that ran next to the install of `name`, with its
    /// `result`. After a failure, zan stops the install, so that it exits
    /// at once with the error. Else zan waits for the install, and says
    /// why it does not exit yet. A failed install is a warning then.
    pub(crate) fn end<T>(
        &self,
        name: &str,
        result: Result<T, Diagnostic>,
        out: &Output,
    ) -> Result<T, Diagnostic> {
        if result.is_err() {
            self.stop();
        }
        if self.stop.load(Ordering::Acquire) {
            return result;
        }
        if self.poll().is_none() {
            out.note(&format!("waiting for the install of {name} to finish"));
        }
        if result.is_ok()
            && let Err(e) = self.wait()
        {
            out.warn_diagnostic(e);
        }
        result
    }

    /// The result, if the install is over. This does not wait.
    pub(crate) fn poll(&self) -> Option<&Result<PathBuf, Diagnostic>> {
        if self.result.get().is_none() && !self.finished.load(Ordering::Acquire) {
            return None;
        }
        Some(self.wait())
    }

    /// The directory, if the install is done and it worked.
    fn done(&self) -> Option<&Path> {
        self.result.get()?.as_deref().ok()
    }

    /// Wait for the install, and give its result.
    pub(crate) fn wait(&self) -> &Result<PathBuf, Diagnostic> {
        self.result.get_or_init(|| {
            let handle = self
                .handle
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            handle.map_or_else(
                || {
                    Err(Diagnostic::new(
                        Code::Internal,
                        "the toolchain install has no result",
                    ))
                },
                |handle| {
                    handle
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                },
            )
        })
    }
}

/// The lock file in the directory of the `.ltar` files of the store. A
/// `get` holds it shared, and `zan gc` takes it exclusively before it
/// removes files. So gc never removes a file that a running `get` found
/// in the cache and has not unpacked yet.
pub(crate) const USE_LOCK: &str = "use.lock";

/// The directory of the `.ltar` files of Mathlib that the user set.
/// `MATHLIB_CACHE_DIR` is the directory of `lake exe cache`. zan uses it
/// if the user set it, so that both programs share the files. An empty
/// value is not set.
pub(crate) fn user_cache_dir() -> Option<PathBuf> {
    std::env::var_os("MATHLIB_CACHE_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// The directory of the `.ltar` files of Mathlib: the one that the user
/// set, else [`MATHLIB_DIR`] in the store at `store_root`.
pub(crate) fn cache_dir(store_root: &Path) -> PathBuf {
    user_cache_dir().unwrap_or_else(|| store_root.join(MATHLIB_DIR))
}

/// What a Mathlib [`mathlib`] did.
enum Got {
    /// zan did the work.
    Done,
    /// zan cannot compute the names of the `.ltar` files, for the reason
    /// in the text. Mathlib's own `lake exe cache get` must do the work.
    Mathlib(String),
}

/// [`mathlib`], and Mathlib's own `lake exe cache get` when zan cannot
/// compute the names of the files. The result says which of the two did
/// the work.
fn get_mathlib(
    root: &Path,
    toolchain: &Toolchain<'_, '_>,
    name: &str,
    store_root: &Path,
    options: &Options,
    global: &GlobalArgs,
    out: &Output,
) -> Result<Got, Diagnostic> {
    let got = mathlib(root, toolchain, name, store_root, options, global, out)?;
    let Got::Mathlib(why) = &got else {
        return Ok(got);
    };
    out.warn(&format!(
        "{why}. zan runs Mathlib's own `lake exe cache get`"
    ));
    // Lake needs the toolchain, so this waits for the install.
    toolchain.dir()?;
    let command = if options.force_download {
        "get!"
    } else {
        "get"
    };
    let mut args = vec!["exe", "cache", command];
    // Mathlib's `get` has no `--needed`: with no items it gets all.
    if !options.needed {
        args.extend(options.items.iter().map(String::as_str));
    }
    let status = crate::proxy::lake_in(root, global.toolchain.as_deref(), &args, global)?;
    if status.success() {
        Ok(got)
    } else {
        Err(Diagnostic::new(
            Code::ArtifactMissing,
            format!("Mathlib's `lake exe cache get` failed ({status})"),
        ))
    }
}

/// The text of [`Got::Mathlib`] when the default cache server has none of
/// the `n` files that zan asked for. The network works, as the server
/// answered each request, so the names are wrong.
fn none_on_server(n: usize) -> String {
    format!(
        "the cache server has none of the {} that zan asked for, which is the sign of a wrong name",
        files(n)
    )
}

/// Get the Mathlib cache for the project in `root`.
///
/// If zan cannot compute the names of the files, it gives
/// [`Got::Mathlib`], and nothing is done. It gives the same when the
/// default cache server has none of the files: the names are wrong. With
/// another server or a mirror, a get of no file is an error.
fn mathlib(
    root: &Path,
    toolchain: &Toolchain<'_, '_>,
    name: &str,
    store_root: &Path,
    options: &Options,
    global: &GlobalArgs,
    out: &Output,
) -> Result<Got, Diagnostic> {
    let lookup = |name: &str| std::env::var(name).ok();
    let (settings, warnings) =
        MathlibSettings::from_lookup(lookup).map_err(|e| e.to_diagnostic())?;
    let project = open_project(root, toolchain, store_root, global, out)?;
    let options: &Options = &all_in_mathlib(&project, options, out);

    let (cache_dir, staging, store) = if let Some(dir) = user_cache_dir() {
        (dir, None, None)
    } else {
        let store = Store::open(store_root).map_err(|e| e.to_diagnostic())?;
        (
            cache_dir(store.root()),
            Some(store.tmp().to_path_buf()),
            Some(store),
        )
    };

    let display = Display::new(out, name);
    for warning in &warnings {
        display.warning(warning);
    }
    // With `--link-mode copy`, a project that links a tree gets its own
    // build files back. This needs no network. With no link mode, zan
    // keeps the links, so a shell without `ZAN_LINK_MODE` copies nothing.
    if global.link_mode == Some(LinkModeArg::Copy) {
        copy_links(project.root(), &display)?;
    }
    let shared = shared(global, store.as_ref(), name, &display);
    let started = Instant::now();
    let mirrored = has_mirrors(global);
    // The record of the last `get` says if anything changed. If nothing
    // did, zan needs no HTTP client and reads no file of the cache.
    let home = zan_self::zan_home(|name| std::env::var_os(name)).ok();
    let now = SystemTime::now();
    let record = projects::Use {
        project: project.root(),
        toolchain: name,
        now,
    };
    let plan = Plan::new(name, store_root, global)?;
    // A project that links a build tree for the first time needs the full
    // `get`.
    let linked = shared.is_none() || tree::record(project.root()).is_some();
    if let Some(summary) = linked
        .then(|| fresh(&project, toolchain, &plan, options, &cache_dir))
        .flatten()
    {
        if let Some(home) = &home {
            projects::note_use(home, record);
        }
        let used = plan.installed().is_some();
        report(
            out,
            &display,
            &summary,
            options.needed,
            started,
            mirrored,
            used,
        );
        save_record(&project, name, &summary, options);
        return finish(&project, toolchain, name, store_root, global, out);
    }
    let fork = start_fork(plan, global, toolchain, &display);
    let leantar = unpacker(toolchain, &fork, name, options, global.offline)
        .inspect_err(|_| display.clear())?;

    let own_server = own_server(&settings, mirrored, global.offline);
    let client = crate::net::client(global)?;
    let cx = MathlibContext {
        client: &client,
        cache_dir,
        staging,
        leantar,
        settings,
        hash_dir: Some(
            store_root
                .join(zan_store::INDEX)
                .join(zan_cache_mathlib::hash_list::DIR),
        ),
        shared,
    };

    let _use_lock = use_lock(&cx, out)?;
    let result = zan_cache_mathlib::get(&project, options, &cx, &|event| display.event(event));
    display.clear();
    fork_failed(&display, &fork, &cx.leantar);
    let summary = match checked(result, toolchain, global.offline, own_server, mirrored)? {
        Ok(summary) => summary,
        Err(got) => return Ok(got),
    };
    if let Some(home) = &home {
        // The record of projects tells `zan gc` that this project uses the
        // `.ltar` files of its list.
        let keep = GcRequest::days(zan_toolchain::KEEP_DAYS);
        if let Err(e) = projects::update(home, keep, now, Some(record)) {
            display.warning(&e.to_string());
        }
    }
    report(
        out,
        &display,
        &summary,
        options.needed,
        started,
        mirrored,
        fork.used(),
    );
    save_record(&project, name, &summary, options);
    finish(&project, toolchain, name, store_root, global, out)
}

/// The end of a get that zan did: the probe and the cloud release of
/// ProofWidgets.
fn finish(
    project: &Project,
    toolchain: &Toolchain<'_, '_>,
    name: &str,
    store_root: &Path,
    global: &GlobalArgs,
    out: &Output,
) -> Result<Got, Diagnostic> {
    build_probe(project, toolchain, name, store_root, out);
    proofwidgets(project, toolchain, global, out)?;
    Ok(Got::Done)
}

/// The Lake target of the cloud release of ProofWidgets.
const PROOFWIDGETS_RELEASE: &str = "proofwidgets:release";

/// Get the cloud release of ProofWidgets, as the `get` of Mathlib
/// v4.25.0-rc2 to v4.29.x does (`getProofWidgets` in its
/// `Cache/Requests.lean`). The release has the `.js` files of ProofWidgets.
/// The Mathlib cache does not have them, so without the release Lake wants
/// to build them with npm. Later Mathlib versions do not do this, and then
/// zan does nothing.
///
/// As Mathlib, zan first asks Lake if the release is up to date
/// (`lake build --no-build`, which exits with 3 if not), and only then
/// gets it.
fn proofwidgets(
    project: &Project,
    toolchain: &Toolchain<'_, '_>,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    let mathlib = project.root().join(project.mathlib_dir());
    if !zan_cache_mathlib::location::requests_has(&mathlib, PROOFWIDGETS_RELEASE) {
        return Ok(());
    }
    toolchain.dir()?;
    let lake = |args: &[&str]| {
        crate::proxy::lake_output_in(project.root(), global.toolchain.as_deref(), args, global)
    };
    let check = lake(&["build", "--no-build", PROOFWIDGETS_RELEASE])?;
    match check.status.code() {
        Some(0) => return Ok(()),
        Some(3) => {}
        _ => {
            return Err(lake_failed(
                "check the cloud release of ProofWidgets",
                &check,
            ));
        }
    }
    if global.offline {
        out.warn(
            "zan is offline, so it did not get the cloud release of ProofWidgets, \
             and Lake will build its .js files with npm",
        );
        return Ok(());
    }
    out.summary("Getting the cloud release of ProofWidgets");
    let fetch = lake(&["build", PROOFWIDGETS_RELEASE])?;
    if fetch.status.success() {
        Ok(())
    } else {
        Err(lake_failed("get the cloud release of ProofWidgets", &fetch))
    }
}

/// The error when Lake could not do `what` for [`proofwidgets`], with the
/// end of its output.
fn lake_failed(what: &str, output: &std::process::Output) -> Diagnostic {
    let text = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let mut diagnostic = Diagnostic::new(
        Code::ArtifactMissing,
        format!("Lake could not {what} ({})", output.status),
    );
    for line in &lines[lines.len().saturating_sub(20)..] {
        diagnostic = diagnostic.detail(*line);
    }
    diagnostic.hint(format!(
        "Run `lake build {PROOFWIDGETS_RELEASE}` to see the full output of Lake"
    ))
}

/// After the summary of a get, build the probe that `lake setup-file`
/// needs for the answer of zan (see `setup::native::build_probe`). This
/// waits for the toolchain install of `name`, as [`Install::end`] does
/// after the get. If the install failed, zan builds nothing, and
/// [`Install::end`] gives the warning.
#[cfg_attr(not(unix), allow(unused_variables))]
fn build_probe(
    project: &Project,
    toolchain: &Toolchain<'_, '_>,
    name: &str,
    store_root: &Path,
    out: &Output,
) {
    #[cfg(unix)]
    {
        if !crate::setup::native::may_build_probe(out) {
            return;
        }
        if toolchain.known().is_none() {
            out.note(&format!("waiting for the install of {name} to finish"));
        }
        if let Ok(dir) = toolchain.dir() {
            crate::setup::native::build_probe(project.root(), dir, store_root, out);
        }
    }
}

/// The shared lock on the Mathlib archives of the store, which the get
/// holds until its end.
///
/// Only the store has a lock file, because only gc removes files. The
/// get holds it until the end, also while it waits for the toolchain
/// install. That install can wait for the store lock of a gc, but gc
/// only tries this lock and does not wait for it, so the two cannot
/// wait for each other.
fn use_lock(cx: &MathlibContext<'_>, out: &Output) -> Result<Option<LockFile>, Diagnostic> {
    if cx.staging.is_none() {
        return Ok(None);
    }
    // If zan cannot make the directory, the lock gives the error.
    let _ = fs::create_dir_all(&cx.cache_dir);
    archives_lock(&cx.cache_dir, out).map(Some)
}

/// The shared lock on the `.ltar` files in the directory `dir` of the
/// store, which keeps `zan gc` from them.
pub(crate) fn archives_lock(dir: &Path, out: &Output) -> Result<LockFile, Diagnostic> {
    LockOptions::shared()
        .lock(&dir.join(USE_LOCK), |pid| {
            out.summary(&format!(
                "Waiting for {} to finish with the Mathlib archives",
                who(pid)
            ));
        })
        .map_err(|e| zan_toolchain::Error::store_lock(e).to_diagnostic())
}

/// The summary of a get, or what [`mathlib`] gives in its place: Mathlib's
/// own `get` when zan cannot compute the names, or an error.
fn checked(
    result: Result<zan_cache_mathlib::Summary, MathlibError>,
    toolchain: &Toolchain<'_, '_>,
    offline: bool,
    own_server: bool,
    mirrored: bool,
) -> Result<Result<zan_cache_mathlib::Summary, Got>, Diagnostic> {
    let summary = match result {
        Ok(summary) => summary,
        Err(e @ MathlibError::CacheKey { .. }) if !offline => {
            return Ok(Err(Got::Mathlib(e.to_string())));
        }
        Err(e @ MathlibError::CacheKey { .. }) => {
            return Err(e
                .to_diagnostic()
                .hint("Run `zan cache get` without `--offline`, so that Mathlib's own `lake exe cache get` gets the files"));
        }
        // The install failed. Its error says why.
        Err(MathlibError::NoToolchain) => {
            return Err(toolchain
                .dir()
                .err()
                .unwrap_or_else(|| MathlibError::NoToolchain.to_diagnostic()));
        }
        Err(e) => return Err(e.to_diagnostic()),
    };
    // Each request had an answer, and no answer had a file. Mathlib's CI
    // uploads the files of a release, so the names of zan are wrong.
    if summary.modules > 0 && summary.missing == summary.modules {
        if own_server {
            return Ok(Err(Got::Mathlib(none_on_server(summary.missing))));
        }
        let server = if mirrored {
            "the cache server, or its mirror,"
        } else {
            "the cache server"
        };
        return Err(Diagnostic::new(
            Code::ArtifactMissing,
            format!(
                "{server} does not have any of the {}, so zan got no file",
                files(summary.missing)
            ),
        )
        .hint("Check MATHLIB_CACHE_GET_URL, MATHLIB_CACHE_BASE_URL, MATHLIB_CACHE_FROM and the mirrors, or unset them to use the cache server of Mathlib"));
    }
    Ok(Ok(summary))
}

/// The `leantar` for the unpack. A toolchain of [`leantar::needs_fork`]
/// has none, so the fork is the only program there, and the `get` fails
/// without it.
fn unpacker<'f>(
    toolchain: &'f Toolchain<'_, '_>,
    fork: &'f Fork,
    name: &str,
    options: &Options,
    offline: bool,
) -> Result<Leantar<'f>, Diagnostic> {
    if !(options.unpack && leantar::needs_fork(name)) {
        return Ok(toolchain.leantar_with(fork));
    }
    let path = fork
        .wait()
        .ok_or_else(|| leantar::not_got(name, fork.failure(), offline))?;
    Ok(Leantar::at(path.to_path_buf()))
}

/// Start to get the fork with `plan`. When zan knows the toolchain, the
/// wait for `leantar` is the wait for this download.
fn start_fork(
    plan: Plan,
    global: &GlobalArgs,
    toolchain: &Toolchain<'_, '_>,
    display: &Display<'_>,
) -> Fork {
    let fork = plan.start(global);
    if fork.fetching() && toolchain.known().is_some() {
        display.wait_for(format!("the download of leantar {}", leantar::TAG));
    }
    fork
}

/// Mathlib's own `get` reads the same servers as zan with `settings`. It
/// does not know the mirrors of zan, and offline it cannot work.
fn own_server(settings: &MathlibSettings, mirrored: bool, offline: bool) -> bool {
    settings.get_url.is_none()
        && settings.cache_from.is_none()
        && settings.base_url == DEFAULT_BASE_URL
        && !mirrored
        && !offline
}

/// The options for `project`. In Mathlib itself, each module is a module
/// of the project, so `--needed` gets all of the cache.
fn all_in_mathlib<'o>(project: &Project, options: &'o Options, out: &Output) -> Cow<'o, Options> {
    if options.needed && project.is_mathlib() {
        out.summary("This project is Mathlib, so zan gets all of the Mathlib cache");
        Cow::Owned(Options {
            needed: false,
            ..options.clone()
        })
    } else {
        Cow::Borrowed(options)
    }
}

/// The summary of the last `get`, if its record says that nothing changed.
/// The key of the record has the path of the `leantar` that the last `get`
/// used. A toolchain that is not installed yet had no record.
fn fresh(
    project: &Project,
    toolchain: &Toolchain<'_, '_>,
    plan: &Plan,
    options: &Options,
    cache_dir: &Path,
) -> Option<zan_cache_mathlib::Summary> {
    let dir = toolchain.known()?;
    let program = plan
        .installed()
        .map_or_else(|| leantar_in(dir), Path::to_path_buf);
    zan_cache_mathlib::fresh(project, options, cache_dir, &program)
}

/// Replace each build file of the project at `root` that a Mathlib build
/// tree links by a copy of its own, and remove the record of the tree. A
/// project with no record costs one check for a file.
fn copy_links(root: &Path, display: &Display<'_>) -> Result<(), Diagnostic> {
    let copied = tree::unshare(root, |pid| {
        display.event(MathlibEvent::WaitingForProject { pid });
    })
    .map_err(|e| e.to_diagnostic())?;
    if let Some(files) = copied {
        let out = display.out;
        out.event(&Event::new("cache.copied_links", out.elapsed_ms()).field("files", files));
        out.summary(&format!(
            "Copied {} that a Mathlib build tree linked into the project",
            format::count(files as u64, "build file", "build files")
        ));
    }
    Ok(())
}

/// The process `pid` that holds a lock, for a message.
pub(crate) fn who(pid: Option<u32>) -> String {
    pid.map_or_else(|| "another process".to_owned(), |p| format!("process {p}"))
}

/// Tell the build gate what this get did: the commit of Mathlib, the
/// toolchain, and the files that the server did not have. Only a get of
/// all the modules, with the files unpacked, makes a record. The gate
/// works without a record, so an error here is not an error of the get.
fn save_record(
    project: &Project,
    toolchain: &str,
    summary: &zan_cache_mathlib::Summary,
    options: &Options,
) {
    if !options.items.is_empty() || !options.unpack {
        return;
    }
    let rev = if project.is_mathlib() {
        None
    } else {
        crate::gate::mathlib_rev(project.manifest())
    };
    let record = crate::gate::Record {
        rev,
        toolchain: toolchain.to_owned(),
        missing: summary.missing,
        needed: options.needed,
    };
    let _ = crate::gate::save_record(project.root(), &record);
}

/// Whether `--mirror` or `ZAN_MIRROR` gives a mirror.
fn has_mirrors(global: &GlobalArgs) -> bool {
    global.mirrors().next().is_some()
}

/// The settings to link the build files from a tree in the store, when
/// the user asks for hard links with `--link-mode hardlink` or
/// `ZAN_LINK_MODE=hardlink`. Other link modes, and a toolchain whose Lake
/// may write into the links (see [`links_safely`]), unpack into the
/// project.
///
/// On Windows zan never links. `rmdir /s /q` and other tools cannot delete
/// a project with links to read-only files, and with writable files each
/// write in place, also one of Lake, changes the store.
fn shared<'s>(
    global: &GlobalArgs,
    store: Option<&'s Store>,
    toolchain: &str,
    display: &Display<'_>,
) -> Option<Shared<'s>> {
    let mode = global.link_mode?;
    // The user asks for links, so this line does not need `-v`.
    if cfg!(windows) && matches!(mode, LinkModeArg::Hardlink | LinkModeArg::Clone) {
        display.say("zan does not link the Mathlib build files on Windows, so it unpacks them");
        return None;
    }
    if mode != LinkModeArg::Hardlink {
        return None;
    }
    if !cfg!(target_os = "linux") {
        display.note("zan links Mathlib build trees only on Linux, so it unpacks into the project");
        return None;
    }
    if !links_safely(toolchain) {
        display.note(&format!(
            "zan links Mathlib build trees only for leanprover/lean4 v4.29.0-rc1 or later, so it unpacks {toolchain} into the project"
        ));
        return None;
    }
    let Some(store) = store else {
        display.note("MATHLIB_CACHE_DIR is set, so the cache is not in the store and zan unpacks into the project");
        return None;
    };
    Some(Shared {
        store,
        toolchain: toolchain.to_owned(),
    })
}

/// The Lake of the toolchain `name` leaves linked build files alone: the
/// name is `leanprover/lean4:vX.Y.Z` or `leanprover/lean4:vX.Y.Z-rcN`
/// with X.Y at least 4.29. Lake v4.29.0-rc1 and later removes the build
/// files of a module before Lean writes them. An older Lake writes the
/// `.ilean` and `.c` files in place. zan does not know what a nightly, a
/// fork, a linked toolchain or a path gives, so these do not link.
pub(crate) fn links_safely(name: &str) -> bool {
    let Ok(ToolchainName::Remote(remote)) = zan_version::parse_resolved(name) else {
        return false;
    };
    if remote.origin != zan_version::DEFAULT_ORIGIN {
        return false;
    }
    match LeanRelease::parse(&remote.release) {
        LeanRelease::Version {
            major, minor, pre, ..
        } => matches!(pre, Pre::Rc(_) | Pre::Release) && (major, minor) >= (4, 29),
        _ => false,
    }
}

/// The process runs as root, which can write into a read-only file.
#[cfg(unix)]
pub(crate) fn is_root() -> bool {
    #[allow(unsafe_code, reason = "libc has no safe wrapper for geteuid")]
    // SAFETY: geteuid has no arguments and cannot fail.
    let euid = unsafe { libc::geteuid() };
    euid == 0
}

/// Tell why zan did not use the `leantar` of tamnd/leantar. A wrong
/// SHA-256 is a warning, because the release or the download is bad.
///
/// When the fork did not start, zan removes it from the store, so that
/// the next `get` downloads it again. A file that a power loss left
/// empty would else stay there, and each `get` would fall back.
fn fork_failed(display: &Display<'_>, fork: &Fork, leantar: &Leantar<'_>) {
    if let Some(failure) = fork.failure() {
        let line = format!("{failure}. zan used the `leantar` of the toolchain");
        match failure {
            Failure::Hash { .. } => display.warning(&line),
            _ => display.event(MathlibEvent::Detail(line)),
        }
    }
    if leantar.not_started()
        && let Some(path) = fork.forget()
    {
        display.event(MathlibEvent::Detail(format!(
            "zan removed `{}`, because it did not start, so the next `get` downloads it again",
            path.display()
        )));
    }
}

/// Print what a `get` did. `fork` tells if it used the `leantar` of
/// tamnd/leantar.
fn report(
    out: &Output,
    display: &Display<'_>,
    summary: &zan_cache_mathlib::Summary,
    needed: bool,
    started: Instant,
    mirrored: bool,
    fork: bool,
) {
    let elapsed = started.elapsed();
    let mut event = Event::new("cache.got", out.elapsed_ms())
        .field("backend", "mathlib")
        .field("needed", needed)
        .field("leantar", if fork { "fork" } else { "toolchain" })
        .field("leantar_failures", summary.leantar_failures);
    if let Some(closure) = summary.closure {
        event = event.field("closure", format!("{closure:016x}"));
    }
    out.event(
        &event
            .field("modules", summary.modules)
            .field("cached", summary.cached)
            .field("downloaded", summary.downloaded)
            .field("bytes", summary.bytes)
            .field("missing", summary.missing)
            .field("unpacked", summary.unpacked)
            .field("up_to_date", summary.up_to_date)
            .field("linked", summary.linked)
            .field("seconds", elapsed.as_secs_f64()),
    );
    let mut parts = Vec::new();
    if summary.downloaded > 0 {
        parts.push(format!(
            "downloaded {} ({})",
            files(summary.downloaded),
            format::bytes(summary.bytes)
        ));
    }
    if summary.unpacked > 0 {
        parts.push(format!("unpacked {}", files(summary.unpacked)));
    }
    if summary.linked > 0 {
        parts.push(format!(
            "linked {} from the store",
            format::count(summary.linked as u64, "module", "modules")
        ));
    }
    if summary.up_to_date > 0 {
        parts.push(format!("{} up to date", files(summary.up_to_date)));
    }
    let detail = if parts.is_empty() {
        String::new()
    } else {
        format!(": {}", parts.join(", "))
    };
    // The modules that have their files now. A missing file is a module
    // that zan did not get.
    let got = format::thousands(summary.modules.saturating_sub(summary.missing) as u64);
    let modules = format::thousands(summary.modules as u64);
    let elapsed_text = format::duration(elapsed);
    match (needed, summary.missing > 0) {
        (true, _) if summary.closure.is_none() => out.summary(
            "No file of the project imports a module of the Mathlib cache, so zan got nothing",
        ),
        (true, true) => out.summary(&format!(
            "Got {got} of the {modules} modules that the project needs in {elapsed_text}{detail}"
        )),
        (true, false) => out.summary(&format!(
            "Got the {} that the project needs in {elapsed_text}{detail}. Run `zan cache get` to get all",
            format::count(summary.modules as u64, "module", "modules"),
        )),
        (false, true) => out.summary(&format!(
            "Got the Mathlib cache for {got} of {modules} modules in {elapsed_text}{detail}"
        )),
        (false, false) => out.summary(&format!(
            "Got the Mathlib cache for {} in {elapsed_text}{detail}",
            format::count(summary.modules as u64, "module", "modules"),
        )),
    }
    if summary.missing > 0 {
        let server = if mirrored {
            "the cache server, or its mirror,"
        } else {
            "the cache server"
        };
        display.warning(&format!(
            "{server} does not have {}. `lake build` builds these modules, or run `zan cache get` again later to try once more",
            files(summary.missing)
        ));
    }
}

/// Open the project in `root`.
///
/// In a fresh clone, or after `rm -rf .lake`, the packages of the manifest
/// are not on disk. Then they must be cloned first, at the commits of the
/// manifest. Nothing is built, and no package moves to a new commit.
///
/// `zan cache get` makes the clones itself, so it does not wait for the
/// toolchain. The `lake` proxy has the toolchain already, and runs
/// `lake env`: Lake loads the workspace as it does before each command,
/// and zan keeps a record of that run (see [`remember_workspace`]).
///
/// Lake downloads when it clones. So an offline zan makes the clones
/// itself, from its Git store, also in the `lake` proxy. If only Lake can
/// make them, zan gives Z0101 and does not start Lake.
///
/// Lake does not know the mirrors of zan, so zan also makes the clones
/// itself when there is a mirror.
fn open_project(
    root: &Path,
    toolchain: &Toolchain<'_, '_>,
    store_root: &Path,
    global: &GlobalArgs,
    out: &Output,
) -> Result<Project, Diagnostic> {
    let missing = match Project::open(root) {
        Err(missing @ MathlibError::PackageMissing { .. }) => missing,
        result => return result.map_err(|e| e.to_diagnostic()),
    };
    let in_lake = matches!(toolchain, Toolchain::Lake(_));
    let toolchain = match toolchain {
        _ if (global.offline || has_mirrors(global) || !in_lake) && zan_can_clone(root) => {
            out.note(&format!("{missing}, so zan clones the packages first"));
            let store = Store::open(store_root).map_err(|e| e.to_diagnostic())?;
            crate::update::clone_missing(root, &store, global, out)?;
            return Project::open(root).map_err(|e| e.to_diagnostic());
        }
        _ if global.offline => return Err(offline_missing(root, &missing)),
        // Lake needs the toolchain, so this waits for the install.
        _ => toolchain.dir()?,
    };
    out.note(&format!("{missing}, so Lake clones the packages first"));
    let before = workspace_hash(root, toolchain);
    let status = crate::proxy::lake_quiet_in(root, global.toolchain.as_deref(), &["env"], global)?;
    remember_workspace(root, toolchain, before.filter(|_| status.success()));
    if !status.success() {
        return Err(missing
            .to_diagnostic()
            .cause(format!("`lake env` failed ({status})")));
    }
    Project::open(root).map_err(|e| e.to_diagnostic())
}

/// The error of an offline zan for the package of `missing`, which only
/// Lake can clone.
fn offline_missing(root: &Path, missing: &MathlibError) -> Diagnostic {
    let diagnostic = Diagnostic::new(
        Code::OfflineMissing,
        format!("{missing}, and offline mode is on"),
    );
    let MathlibError::PackageMissing { name, .. } = missing else {
        return diagnostic;
    };
    let url = fs::read(root.join(zan_manifest::DEFAULT_MANIFEST_FILE))
        .ok()
        .and_then(|bytes| zan_manifest::parse(&bytes).ok())
        .and_then(|manifest| {
            manifest.packages.into_iter().find_map(|entry| {
                let same = entry.name.to_string_unescaped() == *name;
                match entry.source {
                    zan_manifest::Source::Git { url, .. } if same => Some(url),
                    _ => None,
                }
            })
        });
    let diagnostic = match url {
        Some(url) => diagnostic.detail(format!(
            "`lake env` clones it from its URL in the manifest: {}",
            zan_git::redact(&url)
        )),
        None => diagnostic,
    };
    diagnostic.hint("Run the same command once without --offline")
}

/// The oldest manifest version that zan clones from. Lake reads older
/// files too, and changes them as it reads them.
const CLONE_MANIFEST: (u64, u64, u64) = (1, 1, 0);

/// zan can clone the missing packages of the project in `root` from its
/// manifest alone, as `lake env` would. Else Lake must do it:
/// - The manifest is older than version 1.1.0, or zan cannot read it.
/// - A missing package is a directory, not a Git repository.
/// - `.lake/package-overrides.json` or `LAKE_PKG_URL_MAP` changes the
///   sources.
///
/// zan clones only the packages that are not on disk. It never changes a
/// checkout that is there.
fn zan_can_clone(root: &Path) -> bool {
    if root.join(".lake/package-overrides.json").exists()
        || std::env::var_os("LAKE_PKG_URL_MAP").is_some_and(|v| !v.is_empty())
    {
        return false;
    }
    let Ok(bytes) = fs::read(root.join(zan_manifest::DEFAULT_MANIFEST_FILE)) else {
        return false;
    };
    let Ok(manifest) = zan_manifest::parse(&bytes) else {
        return false;
    };
    if manifest.version.core() < CLONE_MANIFEST {
        return false;
    }
    manifest.packages.iter().all(|entry| match &entry.source {
        zan_manifest::Source::Git { .. } => true,
        zan_manifest::Source::Path { dir, .. } => root.join(dir).exists(),
    })
}

/// The record of the last Lake run that loaded the workspace, exited with
/// status 0 and did not change the files of [`WORKSPACE_FILES`].
const WORKSPACE_RECORD: &str = ".lake/zan/lake-workspace-v1";

/// The files that Lake reads when it loads a workspace and its packages
/// from the manifest.
const WORKSPACE_FILES: [&str; 5] = [
    "lakefile.lean",
    "lakefile.toml",
    "lake-manifest.json",
    "lean-toolchain",
    ".lake/package-overrides.json",
];

/// A hash of the contents of the [`WORKSPACE_FILES`] in `root` and of the
/// directory of the toolchain. A missing file counts as missing. `None`
/// if zan cannot read a file.
fn workspace_hash(root: &Path, toolchain: &Path) -> Option<String> {
    fn put(hasher: &mut blake3::Hasher, bytes: &[u8]) {
        hasher.update(&(bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    }
    let mut hasher = blake3::Hasher::new();
    put(&mut hasher, b"zan lake workspace v1");
    put(&mut hasher, toolchain.as_os_str().as_encoded_bytes());
    for name in WORKSPACE_FILES {
        put(&mut hasher, name.as_bytes());
        match fs::read(root.join(name)) {
            Ok(bytes) => {
                hasher.update(b"+");
                put(&mut hasher, &bytes);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                hasher.update(b"-");
            }
            Err(_) => return None,
        }
    }
    Some(hasher.finalize().to_hex().to_string())
}

/// Write the record after a Lake run that loaded the workspace in `root`.
/// `before` is the [`workspace_hash`] from before the run, or `None` if
/// Lake failed. zan removes the record if Lake failed, or if Lake or
/// another program changed a file during the run. Then the next
/// `lake exe cache get` runs Lake again.
fn remember_workspace(root: &Path, toolchain: &Path, before: Option<String>) {
    let file = root.join(WORKSPACE_RECORD);
    match before.filter(|before| workspace_hash(root, toolchain).as_ref() == Some(before)) {
        Some(hash) => {
            if let Some(dir) = file.parent() {
                let _ = fs::create_dir_all(dir);
            }
            let _ = zan_fs::write_atomic(&file, hash.as_bytes());
        }
        None => {
            zan_fs::clean_file(&file);
        }
    }
}

/// Lake loaded the workspace in `root` with the toolchain `toolchain`
/// before, exited with status 0, and the files that it read have the same
/// contents now.
#[cfg(unix)]
fn workspace_known(root: &Path, toolchain: &Path) -> bool {
    let Ok(record) = fs::read_to_string(root.join(WORKSPACE_RECORD)) else {
        return false;
    };
    workspace_hash(root, toolchain).is_some_and(|hash| hash == record)
}

fn files(n: usize) -> String {
    format::count(n as u64, "file", "files")
}

/// The progress line on a terminal, or progress events in JSON mode.
struct Display<'a> {
    out: &'a Output,
    /// The name of the toolchain, for the line of the wait for its install.
    toolchain: &'a str,
    /// What the `get` waits for when it needs `leantar`, if it is not the
    /// install of the toolchain.
    waits_for: OnceLock<String>,
    started: Instant,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    last: Option<Instant>,
    drawn: bool,
    unpacked: usize,
    /// Downloads run: the last progress event had files to go.
    downloading: bool,
    /// The unpack waits for the install of the toolchain.
    waiting: bool,
}

impl<'a> Display<'a> {
    fn new(out: &'a Output, toolchain: &'a str) -> Self {
        Self {
            out,
            toolchain,
            waits_for: OnceLock::new(),
            started: Instant::now(),
            state: Mutex::new(State::default()),
        }
    }

    fn warning(&self, message: &str) {
        match self.out.mode() {
            Mode::Json => self
                .out
                .event(&Event::new("warning", self.out.elapsed_ms()).field("message", message)),
            Mode::Silent => {}
            _ => {
                self.clear();
                let label = self.out.painter.paint(Style::Warning, "warning");
                let text = self.out.painter.paint_code_spans(message);
                let _ = writeln!(io::stderr().lock(), "{label}: {text}");
            }
        }
    }

    fn event(&self, event: MathlibEvent) {
        match event {
            MathlibEvent::Warning(message) => self.warning(&message),
            MathlibEvent::Detail(message) => match self.out.mode() {
                Mode::Json => self.out.event(
                    &Event::new("cache.detail", self.out.elapsed_ms()).field("message", message),
                ),
                Mode::Verbose => {
                    self.clear();
                    self.out.summary(&message);
                }
                _ => {}
            },
            MathlibEvent::Hashed {
                modules,
                cached,
                to_download,
            } => self.out.event(
                &Event::new("cache.hashed", self.out.elapsed_ms())
                    .field("modules", modules)
                    .field("cached", cached)
                    .field("to_download", to_download),
            ),
            MathlibEvent::Downloading { from } => self
                .out
                .event(&Event::new("cache.download", self.out.elapsed_ms()).field("from", from)),
            MathlibEvent::Progress { done, total, bytes } => self.progress(done, total, bytes),
            MathlibEvent::WaitingForToolchain => {
                self.out.event(
                    &Event::new("cache.waiting", self.out.elapsed_ms())
                        .field("toolchain", self.toolchain),
                );
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                state.waiting = true;
                if !state.downloading {
                    self.draw_wait(&mut state);
                }
            }
            MathlibEvent::ToolchainDone => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                state.waiting = false;
                if state.drawn && !state.downloading {
                    let _ = write!(io::stderr().lock(), "\r\x1b[2K");
                    state.drawn = false;
                }
            }
            MathlibEvent::Unpacked { files } => {
                self.state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .unpacked += files;
                self.out.event(
                    &Event::new("cache.unpacked", self.out.elapsed_ms()).field("files", files),
                );
            }
            MathlibEvent::Note(message) => self.note(&message),
            MathlibEvent::WaitingForTree { pid } => {
                self.waiting(
                    "cache.waiting_for_tree",
                    pid,
                    "finish the Mathlib build tree",
                );
            }
            MathlibEvent::WaitingForProject { pid } => {
                self.waiting(
                    "cache.waiting_for_project",
                    pid,
                    "finish with the build files of the project",
                );
            }
            _ => {}
        }
    }

    /// Say that zan waits for the process `pid`, which holds a lock, to do
    /// `what`. The JSON event has the type `kind`.
    fn waiting(&self, kind: &str, pid: Option<u32>, what: &str) {
        self.out
            .event(&Event::new(kind, self.out.elapsed_ms()).field("pid", pid.map(u64::from)));
        if self.out.mode() != Mode::Json {
            self.clear();
            self.out
                .summary(&format!("Waiting for {} to {what}", who(pid)));
        }
    }

    /// Write a detail, such as why zan does not link a build tree. Only
    /// `-v` shows it.
    fn note(&self, message: &str) {
        match self.out.mode() {
            Mode::Json => self
                .out
                .event(&Event::new("cache.note", self.out.elapsed_ms()).field("message", message)),
            Mode::Verbose => {
                self.clear();
                self.out.note(message);
            }
            _ => {}
        }
    }

    /// Write a note that also shows without `-v`.
    fn say(&self, message: &str) {
        if self.out.mode() == Mode::Json {
            self.note(message);
        } else {
            self.clear();
            self.out.note(message);
        }
    }

    fn progress(&self, done: usize, total: usize, bytes: u64) {
        let now = Instant::now();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.downloading = done < total;
        if done < total && state.last.is_some_and(|t| now - t < PROGRESS_INTERVAL) {
            return;
        }
        state.last = Some(now);
        if self.out.mode() == Mode::Json {
            self.out.event(
                &Event::new("cache.download.progress", self.out.elapsed_ms())
                    .field("done", done)
                    .field("total", total)
                    .field("bytes", bytes),
            );
        } else if self.out.progress {
            let seconds = (now - self.started).as_secs_f64();
            #[allow(
                clippy::cast_precision_loss,
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "the rate is for display only"
            )]
            let rate = if seconds > 0.0 {
                (bytes as f64 / seconds) as u64
            } else {
                0
            };
            let _ = write!(
                io::stderr().lock(),
                "\r\x1b[2KDownloading {} / {} files ({}, {}), unpacked {}",
                format::thousands(done as u64),
                format::thousands(total as u64),
                format::bytes(bytes),
                format::rate(rate),
                format::thousands(state.unpacked as u64),
            );
            state.drawn = true;
        }
        if !state.downloading && state.waiting {
            self.draw_wait(&mut state);
        }
    }

    /// Say that the `get` waits for `what`, not for the install of the
    /// toolchain, when it needs `leantar`.
    fn wait_for(&self, what: String) {
        let _ = self.waits_for.set(what);
    }

    /// The downloads are done, and the unpack waits for the install. The
    /// install shows no progress, so without this line zan looks stuck.
    fn draw_wait(&self, state: &mut State) {
        if self.out.progress {
            let what = self.waits_for.get().map_or_else(
                || format!("the install of {}", self.toolchain),
                Clone::clone,
            );
            let _ = write!(io::stderr().lock(), "\r\x1b[2KWaiting for {what} to finish");
            state.drawn = true;
        }
    }

    fn clear(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.drawn {
            let _ = write!(io::stderr().lock(), "\r\x1b[2K");
            state.drawn = false;
        }
    }
}

/// `lake exe cache get`, `get!` and `get-` in the `lake` proxy.
///
/// zan does the work itself when the workspace is ready: each package is
/// at the commit of the manifest, and Lake would not change the manifest.
/// Then Lake would only build and run the `cache` program of Mathlib. zan
/// also does the work when a package is not on disk, as in a fresh clone:
/// it lets Lake clone the packages first, but not build `cache`. Otherwise
/// zan runs Lake.
#[cfg(unix)]
pub(crate) fn from_lake(
    lake: crate::proxy::Prepared,
    args: &[std::ffi::OsString],
) -> Result<crate::lake::Ran, Diagnostic> {
    use crate::lake::Ran;

    // Lake runs the command as the user gave it.
    let run_lake = |lake: crate::proxy::Prepared| -> Result<Ran, Diagnostic> {
        let before = workspace_hash(&lake.cwd, &lake.dir);
        let mut command = lake.command;
        command.args(args.iter().skip(1));
        let status = crate::proxy::wait(command)?;
        remember_workspace(&lake.cwd, &lake.dir, before.filter(|_| status.success()));
        Ok(Ran::Lake(status))
    };
    let words: Option<Vec<&str>> = args.iter().skip(3).map(|a| a.to_str()).collect();
    let (true, Some(words)) = (ready(&lake.cwd, &lake.dir), words) else {
        return run_lake(lake);
    };
    let (command, items) = words
        .split_first()
        .map_or(("get", &[][..]), |(c, i)| (*c, i));
    let options = Options {
        items: items.iter().map(|s| (*s).to_owned()).collect(),
        needed: false,
        force_download: command == "get!",
        force_unpack: command == "get!",
        unpack: command != "get-",
        repo: None,
        clean: Vec::new(),
    };
    let mut global = GlobalArgs::from_env();
    global.link_mode = link_mode_from_env();
    let out = Output::new(&global);
    let toolchain = Toolchain::Lake(&lake.dir);
    let result = mathlib(
        &lake.cwd,
        &toolchain,
        &lake.name,
        &lake.cache,
        &options,
        &global,
        &out,
    );
    match result {
        Ok(Got::Mathlib(why)) => {
            out.warn(&format!("{why}. zan runs Mathlib's own `lake exe cache`"));
            run_lake(lake)
        }
        Ok(Got::Done) => Ok(Ran::Done(out.finish(Ok(())))),
        Err(e) => Ok(Ran::Done(out.finish(Err(e)))),
    }
}

/// The link mode in `ZAN_LINK_MODE`, for the `lake` proxy, which has no
/// command line of zan. A value that zan does not know is not set.
#[cfg(unix)]
fn link_mode_from_env() -> Option<LinkModeArg> {
    let value = std::env::var("ZAN_LINK_MODE").ok()?;
    match value.trim().to_ascii_lowercase().as_str() {
        "clone" => Some(LinkModeArg::Clone),
        "hardlink" => Some(LinkModeArg::Hardlink),
        "copy" => Some(LinkModeArg::Copy),
        "symlink" => Some(LinkModeArg::Symlink),
        _ => None,
    }
}

/// Lake would not change the workspace in `root` before it runs
/// `cache get`, or a package is not on disk and zan lets Lake clone it.
///
/// With a manifest, `lake exe` never writes the manifest: it clones or
/// checks out each package at the commit of the manifest, and it stops
/// with an error if a `require` of the lakefile is not in the manifest.
/// So zan needs each package at its commit, and a lakefile that Lake has
/// read with this manifest. That is true if the manifest is newer than
/// the lakefile, or if a Lake run with the same files and toolchain
/// exited with status 0 (see [`workspace_known`]). In a git clone the
/// lakefile is often newer, because git writes the files in order.
#[cfg(unix)]
fn ready(root: &Path, toolchain: &Path) -> bool {
    let project = match Project::open(root) {
        Err(MathlibError::PackageMissing { .. }) => return true,
        Err(_) => return false,
        Ok(project) => project,
    };
    if !project.checked_out() {
        return false;
    }
    let modified = |name: &str| {
        fs::metadata(root.join(name))
            .and_then(|m| m.modified())
            .ok()
    };
    let manifest = modified("lake-manifest.json");
    let lakefile = modified("lakefile.lean").or_else(|| modified("lakefile.toml"));
    let older = matches!((lakefile, manifest), (Some(l), Some(m)) if l <= m);
    older || workspace_known(root, toolchain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    #[test]
    fn only_a_slow_get_of_all_modules_gives_the_hint() {
        let all = CacheGetArgs {
            items: Vec::new(),
            service: None,
            rev: None,
            mathlib: false,
            lake: false,
            force: false,
            needed: false,
        };
        assert!(slow_full_get(&all, SLOW_GET));
        assert!(!slow_full_get(
            &all,
            SLOW_GET.saturating_sub(Duration::from_millis(1))
        ));
        for args in [
            CacheGetArgs {
                needed: true,
                ..all.clone()
            },
            CacheGetArgs {
                lake: true,
                ..all.clone()
            },
            CacheGetArgs {
                items: vec!["Mathlib.Tactic".to_owned()],
                ..all
            },
        ] {
            assert!(!slow_full_get(&args, SLOW_GET * 10), "{args:?}");
        }
    }

    #[test]
    fn only_lean_4_29_and_later_links() {
        for name in [
            "leanprover/lean4:v4.29.0-rc1",
            "leanprover/lean4:v4.29.0",
            "leanprover/lean4:v4.37.1",
            "leanprover/lean4:v4.100.0",
            "leanprover/lean4:v5.0.0",
        ] {
            assert!(links_safely(name), "{name}");
        }
        for name in [
            "leanprover/lean4:v4.28.1",
            "leanprover/lean4:v4.24.0",
            "leanprover/lean4:v4.9.0",
            "leanprover/lean4:v5.0.0-m1",
            "leanprover/lean4:nightly-2026-12-20",
            "leanprover/lean4:pr-release-12345",
            "leanprover/lean4-nightly:nightly-2026-12-20",
            "leanprover/lean4-pr-releases:pr-release-12345",
            "someone/lean4:v4.37.1",
            "my-local-build",
            "/opt/lean",
            "",
        ] {
            assert!(!links_safely(name), "{name}");
        }
    }

    #[test]
    fn a_failed_install_gives_its_error_and_no_leantar() {
        thread::scope(|scope| {
            let install = Install::spawn(scope, |_| {
                Err(Diagnostic::new(Code::RequestFailed, "the download failed"))
            });
            let toolchain = Toolchain::Installing(&install);
            // The downloads ask without a wait, until the end of the
            // install shows.
            let leantar = toolchain.leantar();
            while install.poll().is_none() {
                thread::sleep(Duration::from_millis(1));
            }
            assert!(leantar.failed());
            assert!(leantar.path().is_none());
            let error = toolchain.dir().unwrap_err();
            assert_eq!(error.code(), Code::RequestFailed);
            assert_eq!(error.message(), "the download failed");
            // The result stays, and no second wait blocks.
            assert!(toolchain.dir().is_err());
            assert!(toolchain.known().is_none());
        });
    }

    // A failed get does not wait for the end of the install. It asks the
    // install to stop, and gives its own error.
    #[test]
    fn a_failed_get_stops_the_install() {
        let out = Output::new(&GlobalArgs::default());
        let start = Instant::now();
        thread::scope(|scope| {
            let install = Install::spawn(scope, |stop| {
                while !stop.load(Ordering::Acquire) {
                    assert!(start.elapsed() < Duration::from_secs(60), "no stop");
                    thread::sleep(Duration::from_millis(1));
                }
                Err(Diagnostic::new(Code::Internal, "the install stopped"))
            });
            let failed = Err::<(), _>(Diagnostic::new(Code::AuthRequired, "403 Forbidden"));
            let error = install.end("v4.37.1", failed, &out).unwrap_err();
            assert_eq!(error.code(), Code::AuthRequired);
        });
        assert!(start.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn the_unpack_waits_for_the_install_once() {
        let runs = AtomicUsize::new(0);
        let counter = &runs;
        let (go, wait) = mpsc::channel::<()>();
        thread::scope(|scope| {
            let install = Install::spawn(scope, move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
                wait.recv().unwrap();
                Ok(PathBuf::from("/tc"))
            });
            let toolchain = Toolchain::Installing(&install);
            // Before the install is done, zan does not know the directory.
            assert!(toolchain.known().is_none());
            let leantar = toolchain.leantar();
            assert!(leantar.known().is_none());
            assert!(install.poll().is_none());
            assert!(!leantar.failed());
            go.send(()).unwrap();
            assert_eq!(leantar.path(), Some(leantar_in(Path::new("/tc")).as_path()));
            assert_eq!(toolchain.dir().unwrap(), Path::new("/tc"));
            assert_eq!(toolchain.known(), Some(Path::new("/tc")));
        });
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn zan_clones_only_from_a_new_manifest_of_git_packages() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let git = r#"{"url": "https://example.invalid/m", "type": "git", "subDir": null, "scope": "", "rev": "1111111111111111111111111111111111111111", "name": "mathlib", "manifestFile": "lake-manifest.json", "inputRev": "master", "inherited": false, "configFile": "lakefile.lean"}"#;
        let path = r#"{"type": "path", "scope": "", "name": "local", "manifestFile": "lake-manifest.json", "inherited": false, "dir": "./local", "configFile": "lakefile.lean"}"#;
        let manifest = |version: &str, packages: &[&str]| {
            format!(
                r#"{{"version": {version}, "packagesDir": ".lake/packages", "packages": [{}], "name": "p", "lakeDir": ".lake"}}"#,
                packages.join(", ")
            )
        };
        let write = |text: &str| fs::write(root.join("lake-manifest.json"), text).unwrap();

        assert!(!zan_can_clone(root), "no manifest");
        write(&manifest("\"1.1.0\"", &[git]));
        assert!(zan_can_clone(root));
        write("{");
        assert!(!zan_can_clone(root), "a manifest zan cannot read");
        write(&manifest("7", &[git]));
        assert!(!zan_can_clone(root), "an old manifest");

        // A missing directory package: only Lake can say what to do.
        write(&manifest("\"1.1.0\"", &[git, path]));
        assert!(!zan_can_clone(root));
        fs::create_dir(root.join("local")).unwrap();
        assert!(zan_can_clone(root));

        let overrides = root.join(".lake/package-overrides.json");
        fs::create_dir_all(overrides.parent().unwrap()).unwrap();
        fs::write(&overrides, "{}").unwrap();
        assert!(!zan_can_clone(root), "overrides");
    }
}
