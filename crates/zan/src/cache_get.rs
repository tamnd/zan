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
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use zan_cache_mathlib::location::Settings as MathlibSettings;
use zan_cache_mathlib::{
    Context as MathlibContext, Error as MathlibError, Event as MathlibEvent, Options, Project,
};
use zan_cli::args::{CacheGetArgs, GlobalArgs};
use zan_errors::{Code, Diagnostic};
use zan_fs::LockOptions;
use zan_output::{Event, Mode, Style, format};
use zan_store::Store;
use zan_toolchain::{GcRequest, Settings, projects};

use crate::Output;
use crate::active;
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
fn depends_on_mathlib(root: &Path) -> bool {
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
    match Backend::choose(args, &cx.cwd)? {
        Backend::Mathlib => {
            if args.service.is_some() || args.rev.is_some() {
                return Err(Diagnostic::new(
                    Code::SettingInvalid,
                    "the Mathlib cache has no `--service` or `--rev`",
                )
                .hint("Set MATHLIB_CACHE_GET_URL to use another cache server"));
            }
            let (toolchain, name) = toolchain_dir(&cx, global)?;
            let options = Options {
                items: args.items.clone(),
                force_download: args.force,
                force_unpack: args.force,
                unpack: true,
                repo: None,
            };
            let used = Toolchain {
                dir: &toolchain,
                name: &name,
            };
            mathlib(&cx.cwd, used, &cx.dirs.cache, &options, global, out)
        }
        Backend::Lake => crate::cache::get(args, global, out),
    }
}

/// The directory and the name of the active toolchain. zan installs it if
/// it is a release that is not installed.
fn toolchain_dir(cx: &Context, global: &GlobalArgs) -> Result<(PathBuf, String), Diagnostic> {
    let settings = Settings::load(&cx.dirs).map_err(|e| e.to_diagnostic())?;
    let found = active::find(cx, global.toolchain.as_deref(), &settings)?;
    let dir = match &found.location {
        Some((dir, _)) => dir.clone(),
        None => crate::proxy::install(cx, global, &found)?,
    };
    Ok((dir, found.name.to_string()))
}

/// The toolchain of a `get`.
#[derive(Debug, Clone, Copy)]
struct Toolchain<'a> {
    /// The directory.
    dir: &'a Path,
    /// The canonical name.
    name: &'a str,
}

/// The lock file in the directory of the `.ltar` files of the store. A
/// `get` holds it shared, and `zan gc` takes it exclusively before it
/// removes files. So gc never removes a file that a running `get` found
/// in the cache and has not unpacked yet.
pub(crate) const USE_LOCK: &str = "use.lock";

/// Get the Mathlib cache for the project in `root`.
fn mathlib(
    root: &Path,
    used: Toolchain<'_>,
    store_root: &Path,
    options: &Options,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    let lookup = |name: &str| std::env::var(name).ok();
    let (settings, warnings) =
        MathlibSettings::from_lookup(lookup).map_err(|e| e.to_diagnostic())?;
    let toolchain = used.dir;
    let project = open_project(root, toolchain, global, out)?;

    // `MATHLIB_CACHE_DIR` is the directory of `lake exe cache`. zan uses
    // it if the user set it, so that both programs share the files.
    let set = std::env::var_os("MATHLIB_CACHE_DIR").filter(|v| !v.is_empty());
    let (cache_dir, staging) = if let Some(dir) = set {
        (PathBuf::from(dir), None)
    } else {
        let store = Store::open(store_root).map_err(|e| e.to_diagnostic())?;
        let dir = store.root().join(MATHLIB_DIR);
        (dir, Some(store.tmp().to_path_buf()))
    };

    let leantar = toolchain
        .join("bin")
        .join(format!("leantar{}", std::env::consts::EXE_SUFFIX));

    let display = Display::new(out);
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
        toolchain: used.name,
        now,
    };
    if let Some(summary) = zan_cache_mathlib::fresh(&project, options, &cache_dir, &leantar) {
        if let Some(home) = &home {
            projects::note_use(home, record);
        }
        report(out, &display, &summary, started.elapsed());
        return Ok(());
    }

    let client = crate::net::client(global)?;
    let cx = MathlibContext {
        client: &client,
        cache_dir,
        staging,
        leantar,
        settings,
    };

    // Only the store has a lock file, because only gc removes files.
    let _use_lock = if cx.staging.is_some() {
        // If zan cannot make the directory, the lock gives the error.
        let _ = fs::create_dir_all(&cx.cache_dir);
        let lock = LockOptions::shared()
            .lock(&cx.cache_dir.join(USE_LOCK), |pid| {
                let who =
                    pid.map_or_else(|| "another process".to_owned(), |p| format!("process {p}"));
                out.summary(&format!(
                    "Waiting for {who} to finish with the Mathlib archives"
                ));
            })
            .map_err(|e| zan_toolchain::Error::Lock(e).to_diagnostic())?;
        Some(lock)
    } else {
        None
    };
    let result = zan_cache_mathlib::get(&project, options, &cx, &|event| display.event(event));
    display.clear();
    let summary = result.map_err(|e| e.to_diagnostic())?;
    if let Some(home) = &home {
        // The record of projects tells `zan gc` that this project uses the
        // `.ltar` files of its list.
        let keep = GcRequest::days(zan_toolchain::KEEP_DAYS);
        if let Err(e) = projects::update(home, keep, now, Some(record)) {
            display.warning(&e.to_string());
        }
    }
    report(out, &display, &summary, started.elapsed());
    Ok(())
}

/// Print what a `get` did.
fn report(
    out: &Output,
    display: &Display<'_>,
    summary: &zan_cache_mathlib::Summary,
    elapsed: Duration,
) {
    out.event(
        &Event::new("cache.got", out.elapsed_ms())
            .field("backend", "mathlib")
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
    out.summary(&format!(
        "Got the Mathlib cache for {} in {}{detail}",
        format::count(summary.modules as u64, "module", "modules"),
        format::duration(elapsed),
    ));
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
/// are not on disk. Then zan runs `lake env` first. Lake loads the
/// workspace as it does before each command, so it clones each package at
/// the commit of the manifest. It builds nothing, and it does not move a
/// package to a new commit.
fn open_project(
    root: &Path,
    toolchain: &Path,
    global: &GlobalArgs,
    out: &Output,
) -> Result<Project, Diagnostic> {
    let missing = match Project::open(root) {
        Err(missing @ MathlibError::PackageMissing { .. }) => missing,
        result => return result.map_err(|e| e.to_diagnostic()),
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
    started: Instant,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    last: Option<Instant>,
    drawn: bool,
    unpacked: usize,
}

impl<'a> Display<'a> {
    fn new(out: &'a Output) -> Self {
        Self {
            out,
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
        force_download: command == "get!",
        force_unpack: command == "get!",
        unpack: command != "get-",
        repo: None,
    };
    let global = GlobalArgs::from_env();
    let out = Output::new(&global);
    let used = Toolchain {
        dir: &lake.dir,
        name: &lake.name,
    };
    let result = mathlib(&lake.cwd, used, &lake.cache, &options, &global, &out);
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
