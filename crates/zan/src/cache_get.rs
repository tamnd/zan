//! `zan cache get`, and `lake exe cache get` in the `lake` proxy.
//!
//! The command has one backend for each cache protocol. `--lake` selects
//! the Lake cache (`zan-cache-lake`, in [`crate::cache`]). `--mathlib`
//! selects the Mathlib cache (`zan-cache-mathlib`), and so does a project
//! that depends on Mathlib. To add a backend, add a variant to [`Backend`]
//! and a branch in [`get`].

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::{self, ScopedJoinHandle};
use std::time::{Duration, Instant, SystemTime};

use zan_cache_mathlib::location::Settings as MathlibSettings;
use zan_cache_mathlib::{
    Context as MathlibContext, Error as MathlibError, Event as MathlibEvent, Leantar, Options,
    Project,
};
use zan_cli::args::{CacheGetArgs, GlobalArgs};
use zan_errors::{Code, Diagnostic};
use zan_fs::{LockFile, LockOptions};
use zan_output::{Event, Mode, Style, format};
use zan_store::Store;
use zan_toolchain::{GcRequest, Settings, projects};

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
    get_with(&Context::new(global)?, args, None, global, out)
}

/// `zan cache get` in the project in `dir`. `zan new` and `zan init` use
/// it for a Mathlib project. `running` is the name and the install of a
/// toolchain that the caller installs now. If the project has that
/// toolchain, the get uses that install and does not start one.
pub(crate) fn get_in(
    dir: &Path,
    args: &CacheGetArgs,
    running: Option<(&str, &Install<'_>)>,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    let mut cx = Context::new(global)?;
    cx.cwd = dir.to_path_buf();
    get_with(&cx, args, running, global, out)
}

/// `zan cache get` in `cx.cwd`.
fn get_with(
    cx: &Context,
    args: &CacheGetArgs,
    running: Option<(&str, &Install<'_>)>,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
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
            };
            let settings = Settings::load(&cx.dirs).map_err(|e| e.to_diagnostic())?;
            let found = active::find(cx, global.toolchain.as_deref(), &settings)?;
            let name = found.name.to_string();
            if let Some((dir, _)) = &found.location {
                let toolchain = Toolchain::Ready(dir);
                return mathlib(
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
                return mathlib(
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
                let result = mathlib(
                    &cx.cwd,
                    &toolchain,
                    &name,
                    &cx.dirs.cache,
                    &options,
                    global,
                    out,
                );
                // The install goes on after an early error, or when nothing
                // was to unpack. zan cannot stop it in the middle, so it
                // says why it does not exit yet.
                if install.poll().is_none() {
                    out.note(&format!("waiting for the install of {name} to finish"));
                }
                if result.is_ok()
                    && let Err(e) = install.wait()
                {
                    out.warn_diagnostic(e);
                }
                result
            })
        }
        Backend::Lake => crate::cache::get(args, global, out),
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
    /// time, else the one of the toolchain.
    fn leantar_with<'f>(&'f self, fork: &'f Fork) -> Leantar<'f> {
        if let Some(path) = fork.ready() {
            return Leantar::at(path.to_path_buf());
        }
        if fork.off() {
            return self.leantar();
        }
        Leantar::later(
            move || {
                fork.wait()
                    .map(Path::to_path_buf)
                    .or_else(|| self.wait_leantar())
            },
            move || fork.failed() && self.leantar_failed(),
        )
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
        Install::spawn(scope, move || crate::proxy::install(cx, &quiet, found))
    }

    /// Run `install` on another thread.
    pub(crate) fn spawn<'e>(
        scope: &'s thread::Scope<'s, 'e>,
        install: impl FnOnce() -> Result<PathBuf, Diagnostic> + Send + 's,
    ) -> Self {
        let finished = Arc::new(AtomicBool::new(false));
        let flag = SetOnDrop(Arc::clone(&finished));
        let handle = scope.spawn(move || {
            let _flag = flag;
            install()
        });
        Install {
            handle: Mutex::new(Some(handle)),
            result: OnceLock::new(),
            finished,
        }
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

/// Get the Mathlib cache for the project in `root`.
fn mathlib(
    root: &Path,
    toolchain: &Toolchain<'_, '_>,
    name: &str,
    store_root: &Path,
    options: &Options,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    let lookup = |name: &str| std::env::var(name).ok();
    let (settings, warnings) =
        MathlibSettings::from_lookup(lookup).map_err(|e| e.to_diagnostic())?;
    let project = open_project(root, toolchain, store_root, global, out)?;
    // In Mathlib itself, each module is a module of the project.
    let full;
    let options = if options.needed && project.is_mathlib() {
        out.summary("This project is Mathlib, so zan gets all of the Mathlib cache");
        full = Options {
            needed: false,
            ..options.clone()
        };
        &full
    } else {
        options
    };

    let (cache_dir, staging) = if let Some(dir) = user_cache_dir() {
        (dir, None)
    } else {
        let store = Store::open(store_root).map_err(|e| e.to_diagnostic())?;
        (cache_dir(store.root()), Some(store.tmp().to_path_buf()))
    };

    let display = Display::new(out, name);
    for warning in &warnings {
        display.warning(warning);
    }
    let started = Instant::now();
    // The record of the last `get` says if anything changed. If nothing
    // did, zan needs no HTTP client and reads no file of the cache.
    let home = zan_self::zan_home(|name| std::env::var_os(name)).ok();
    let now = SystemTime::now();
    let record = projects::Use {
        project: project.root(),
        toolchain: name,
        now,
    };
    // The key of the record has the path of the `leantar` that the last
    // `get` used. A toolchain that is not installed yet had no record.
    let plan = Plan::new(name, store_root, global)?;
    if let Some(dir) = toolchain.known() {
        let program = plan
            .installed()
            .map_or_else(|| leantar_in(dir), Path::to_path_buf);
        if let Some(summary) = zan_cache_mathlib::fresh(&project, options, &cache_dir, &program) {
            if let Some(home) = &home {
                projects::note_use(home, record);
            }
            let used = plan.installed().is_some();
            report(
                out,
                &display,
                &summary,
                options.needed,
                started.elapsed(),
                used,
            );
            return Ok(());
        }
    }
    let fork = plan.start(global);
    if fork.fetching() && toolchain.known().is_some() {
        display.wait_for(format!("the download of leantar {}", leantar::TAG));
    }

    let client = crate::net::client(global)?;
    let cx = MathlibContext {
        client: &client,
        cache_dir,
        staging,
        leantar: toolchain.leantar_with(&fork),
        settings,
    };

    // Only the store has a lock file, because only gc removes files. The
    // get holds it until the end, also while it waits for the toolchain
    // install. That install can wait for the store lock of a gc, but gc
    // only tries this lock and does not wait for it, so the two cannot
    // wait for each other.
    let _use_lock = if cx.staging.is_some() {
        Some(use_lock(&cx.cache_dir, out)?)
    } else {
        None
    };
    let result = zan_cache_mathlib::get(&project, options, &cx, &|event| display.event(event));
    display.clear();
    if let Some(failure) = fork.failure() {
        fork_failed(&display, failure);
    }
    let summary = result.map_err(|e| get_error(e, toolchain, &fork))?;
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
        started.elapsed(),
        fork.used(),
    );
    Ok(())
}

/// Take the shared lock of the store's Mathlib archives in `cache_dir`.
fn use_lock(cache_dir: &Path, out: &Output) -> Result<LockFile, Diagnostic> {
    // If zan cannot make the directory, the lock gives the error.
    let _ = fs::create_dir_all(cache_dir);
    LockOptions::shared()
        .lock(&cache_dir.join(USE_LOCK), |pid| {
            let who = pid.map_or_else(|| "another process".to_owned(), |p| format!("process {p}"));
            out.summary(&format!(
                "Waiting for {who} to finish with the Mathlib archives"
            ));
        })
        .map_err(|e| zan_toolchain::Error::Lock(e).to_diagnostic())
}

/// Tell why zan did not use the `leantar` of tamnd/leantar. A wrong
/// SHA-256 is a warning, because the release or the download is bad.
fn fork_failed(display: &Display<'_>, failure: &Failure) {
    let line = format!("{failure}. zan used the `leantar` of the toolchain");
    match failure {
        Failure::Hash { .. } => display.warning(&line),
        _ => display.event(MathlibEvent::Detail(line)),
    }
}

/// The diagnostic for a `get` that failed.
fn get_error(e: MathlibError, toolchain: &Toolchain<'_, '_>, fork: &Fork) -> Diagnostic {
    match e {
        // The install failed. Its error says why.
        MathlibError::NoToolchain => toolchain
            .dir()
            .err()
            .unwrap_or_else(|| MathlibError::NoToolchain.to_diagnostic()),
        // zan does not run the batch again with the other `leantar`: a
        // fault of the fork must be seen.
        e @ MathlibError::Leantar { .. } if fork.used() => e.to_diagnostic().hint(format!(
            "zan unpacked with leantar {}. Set ZAN_LEANTAR=toolchain to unpack with the `leantar` of the toolchain",
            leantar::TAG,
        )),
        e => e.to_diagnostic(),
    }
}

/// Print what a `get` did. `fork` tells if it used the `leantar` of
/// tamnd/leantar.
fn report(
    out: &Output,
    display: &Display<'_>,
    summary: &zan_cache_mathlib::Summary,
    needed: bool,
    elapsed: Duration,
    fork: bool,
) {
    let mut event = Event::new("cache.got", out.elapsed_ms())
        .field("backend", "mathlib")
        .field("needed", needed)
        .field("leantar", if fork { "fork" } else { "toolchain" });
    if let Some(all) = summary.all {
        event = event.field("all", all);
    }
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
    if summary.up_to_date > 0 {
        parts.push(format!("{} up to date", files(summary.up_to_date)));
    }
    let detail = if parts.is_empty() {
        String::new()
    } else {
        format!(": {}", parts.join(", "))
    };
    if needed {
        match summary.all {
            None => out.summary(
                "No file of the project imports a module of the Mathlib cache, so zan got nothing",
            ),
            Some(all) => out.summary(&format!(
                "Got {} of {} modules in {}{detail}. Run `zan cache get` to get all",
                format::thousands(summary.modules as u64),
                format::thousands(all as u64),
                format::duration(elapsed),
            )),
        }
    } else {
        out.summary(&format!(
            "Got the Mathlib cache for {} in {}{detail}",
            format::count(summary.modules as u64, "module", "modules"),
            format::duration(elapsed),
        ));
    }
    if summary.missing > 0 {
        display.warning(&format!(
            "the cache server does not have {}. `lake build` builds these modules",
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
    let toolchain = match toolchain {
        Toolchain::Lake(dir) => *dir,
        _ if zan_can_clone(root) => {
            out.note(&format!("{missing}, so zan clones the packages first"));
            let store = Store::open(store_root).map_err(|e| e.to_diagnostic())?;
            crate::update::clone_missing(root, &store, out)?;
            return Project::open(root).map_err(|e| e.to_diagnostic());
        }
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
            let _ = fs::remove_file(&file);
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
            _ => {}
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

    /// The downloads are done, and the unpack waits for the install. The
    /// install shows no progress, so without this line zan looks stuck.
    /// Say that the `get` waits for `what`, not for the install of the
    /// toolchain, when it needs `leantar`.
    fn wait_for(&self, what: String) {
        let _ = self.waits_for.set(what);
    }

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

    let words: Option<Vec<&str>> = args.iter().skip(3).map(|a| a.to_str()).collect();
    let (true, Some(words)) = (ready(&lake.cwd, &lake.dir), words) else {
        let before = workspace_hash(&lake.cwd, &lake.dir);
        let mut command = lake.command;
        command.args(args.iter().skip(1));
        let status = crate::proxy::wait(command)?;
        remember_workspace(&lake.cwd, &lake.dir, before.filter(|_| status.success()));
        return Ok(Ran::Lake(status));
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
    };
    let global = GlobalArgs::from_env();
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
    Ok(Ran::Done(out.finish(result)))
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
    fn a_failed_install_gives_its_error_and_no_leantar() {
        thread::scope(|scope| {
            let install = Install::spawn(scope, || {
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

    #[test]
    fn the_unpack_waits_for_the_install_once() {
        let runs = AtomicUsize::new(0);
        let counter = &runs;
        let (go, wait) = mpsc::channel::<()>();
        thread::scope(|scope| {
            let install = Install::spawn(scope, move || {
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
