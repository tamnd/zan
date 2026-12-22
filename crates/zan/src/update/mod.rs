//! `zan update --lake-compat`: choose the dependencies as `lake update`
//! does, change the packages directory, and write the manifest and
//! `lean-toolchain`.
//!
//! The resolver of `zan-resolver` makes the choices. This module gives it
//! the real world through [`source::RealSource`], runs the steps of the
//! result with [`steps::Runner`], and writes the files with
//! [`commit::write_files`]. The new `lean-toolchain` and the manifest are
//! written together at the end, so a failure leaves the old files or the
//! new files.
//!
//! When Lake changes the toolchain, it writes `lean-toolchain` and runs
//! again with the new toolchain. zan does the same rounds in one process:
//! it keeps the new toolchain in memory until the last round is done.
//!
//! zan holds the lock of the workspace, [`lock_workspace`], for the whole
//! run. zan does not run the `post_update` hooks of packages yet. It says
//! so after an update that changed the manifest.

mod commit;
mod source;
mod steps;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use zan_cli::args::{GlobalArgs, UpdateArgs};
use zan_errors::{Code, Diagnostic, Exit};
use zan_fs::{LockError, LockFile, LockOptions};
use zan_git::Rev;
use zan_imports::Name;
use zan_output::Event as OutEvent;
use zan_reservoir::Reservoir;
use zan_resolver::{
    ConfigLang, ExistingClone, Input, Level, Outcome, Require, RequireSource, Root, Step,
    UpdateEpoch,
};
use zan_store::Store;
use zan_toolchain::Settings;
use zan_version::lake::ToolchainVer;
use zan_workspace::{
    ConfigAt, ConfigReader, DEFAULT_PACKAGES_DIR, Lakefiles, PackageConfig, ProbeReader, lake_name,
};

use crate::Output;
use crate::active::{self, Found as Active};
use crate::toolchain::Context;
use commit::{NewFile, Snapshot, native};
use source::{LazyGit, Prober, RealSource};
use steps::Runner;

/// The newest release of Lean whose `lake update` zan knows, as
/// (major, minor).
const NEWEST_KNOWN: (u64, u64) = (4, 38);

/// How many times zan runs the resolver after a change of the toolchain.
/// Lake runs again after each change, so more rounds mean a loop.
const MAX_ROUNDS: usize = 4;

/// The `lean-toolchain` file, relative to the workspace.
const TOOLCHAIN_FILE: &str = "lean-toolchain";

/// The lock of the workspace, relative to it.
const LOCK: [&str; 3] = [".lake", "zan", "lock"];

/// An error of `zan update` that is not an error of a crate below.
#[derive(Debug)]
pub(crate) enum Error {
    /// `zan update` without `--lake-compat`.
    NeedsLakeCompat,
    /// `LAKE_PKG_URL_MAP` is not a JSON object of strings.
    UrlMap {
        /// What is wrong.
        reason: String,
    },
    /// A file operation failed.
    Io {
        /// The operation, for example `rename`.
        op: &'static str,
        /// The path.
        path: PathBuf,
        /// The error of the operating system.
        source: io::Error,
    },
    /// A path of a step leaves its directory on the disk.
    Unsafe {
        /// The path.
        path: PathBuf,
        /// Why zan refuses it, as a part of a sentence.
        reason: String,
    },
    /// A Git operation failed.
    Git(zan_git::Error),
    /// The toolchain changed in each round.
    TooManyRestarts {
        /// The last toolchain.
        toolchain: String,
    },
    /// zan must run the real `lake update`, and `--dry-run` is set.
    DryRunDelegated {
        /// The toolchain.
        toolchain: String,
    },
    /// The plan of an earlier `zan update` is not valid, or a file of the
    /// plan changed after the earlier run stopped.
    Plan {
        /// The plan file.
        path: PathBuf,
        /// What is wrong.
        reason: String,
    },
    /// A file that zan must write changed while zan ran.
    Changed {
        /// The file.
        path: PathBuf,
    },
    /// zan cannot take the lock of the workspace.
    Lock(LockError),
}

impl Error {
    /// The zan code of the error.
    pub(crate) fn code(&self) -> Code {
        match self {
            Error::NeedsLakeCompat | Error::UrlMap { .. } | Error::DryRunDelegated { .. } => {
                Code::SettingInvalid
            }
            Error::Io { source, .. } => match source.kind() {
                io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
                    Code::PermissionDenied
                }
                io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Code::DiskFull,
                _ => Code::Internal,
            },
            Error::Unsafe { .. } => Code::UnsafePackagePath,
            Error::Git(e) => e.code(),
            Error::TooManyRestarts { .. } => Code::ToolchainConflict,
            Error::Plan { .. } | Error::Changed { .. } => Code::Invariant,
            Error::Lock(LockError::Io(e)) => match e.kind() {
                io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
                    Code::PermissionDenied
                }
                io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Code::DiskFull,
                _ => Code::Internal,
            },
            Error::Lock(_) => Code::LockTimeout,
        }
    }

    /// Make a diagnostic for the error.
    pub(crate) fn to_diagnostic(&self) -> Diagnostic {
        match self {
            Error::Git(e) => e.to_diagnostic(),
            Error::NeedsLakeCompat => Diagnostic::new(self.code(), self.to_string())
                .exit(Exit::Usage)
                .hint("Run `zan update --lake-compat`, which chooses as `lake update` does"),
            Error::Io { source, .. } => {
                Diagnostic::new(self.code(), self.to_string()).cause(source.to_string())
            }
            Error::DryRunDelegated { .. } => Diagnostic::new(self.code(), self.to_string())
                .hint("Run `zan update --lake-compat` with no `--dry-run`"),
            Error::Plan { path, .. } => {
                Diagnostic::new(self.code(), self.to_string()).hint(format!(
                    "Check `lake-manifest.json` and `lean-toolchain`, then remove {}",
                    path.display()
                ))
            }
            Error::Changed { .. } => Diagnostic::new(self.code(), self.to_string())
                .hint("Run `zan update --lake-compat` again"),
            Error::Lock(LockError::Io(_)) => Diagnostic::new(self.code(), self.to_string()),
            Error::Lock(_) => Diagnostic::new(self.code(), self.to_string())
                .hint("Wait for the other zan to stop, or set `ZAN_LOCK_TIMEOUT` to wait longer"),
            _ => Diagnostic::new(self.code(), self.to_string()),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NeedsLakeCompat => f.write_str(
                "this version of `zan update` needs `--lake-compat`: zan has no resolver of its own yet",
            ),
            Error::UrlMap { reason } => write!(f, "'LAKE_PKG_URL_MAP' has invalid JSON: {reason}"),
            Error::Io { op, path, .. } => write!(f, "cannot {op} {}", path.display()),
            Error::Unsafe { path, reason } => {
                write!(f, "zan refuses the path {}: {reason}", path.display())
            }
            Error::Git(e) => e.fmt(f),
            Error::TooManyRestarts { toolchain } => write!(
                f,
                "the toolchain changed {MAX_ROUNDS} times; the last one is {toolchain}"
            ),
            Error::DryRunDelegated { toolchain } => write!(
                f,
                "zan cannot show the changes of `lake update` for {toolchain}: only the real `lake update` can update it"
            ),
            Error::Plan { path, reason } => {
                write!(f, "the plan {} is not valid: {reason}", path.display())
            }
            Error::Changed { path } => write!(
                f,
                "{} changed while zan ran, so zan did not write `lake-manifest.json` and \
                 `lean-toolchain`; `.lake/packages` can already have the new revisions",
                path.display()
            ),
            Error::Lock(e) => write!(f, "cannot lock the workspace: {e}"),
        }
    }
}

impl From<Error> for Diagnostic {
    fn from(e: Error) -> Diagnostic {
        e.to_diagnostic()
    }
}

/// How the rules for a toolchain come.
enum Rules {
    /// zan knows the `lake update` of the toolchain.
    Known(UpdateEpoch),
    /// The toolchain is a release after the newest one that zan knows.
    /// zan uses its newest rules.
    Newer(UpdateEpoch),
    /// zan does not know the toolchain. The real `lake update` runs.
    Unknown,
}

impl Rules {
    fn of(name: &str) -> Rules {
        let ver = ToolchainVer::parse(name);
        if let Some(epoch) = UpdateEpoch::of_toolchain(&ver) {
            return Rules::Known(epoch);
        }
        match &ver {
            ToolchainVer::Release(v) if (v.core.major, v.core.minor) > NEWEST_KNOWN => {
                Rules::Newer(UpdateEpoch::LATEST)
            }
            _ => Rules::Unknown,
        }
    }
}

/// `zan update`.
pub(crate) fn run(args: &UpdateArgs, global: &GlobalArgs, out: &Output) -> ExitCode {
    match update(args, global, out) {
        Ok(Ended::Done) => out.finish(Ok(())),
        Ok(Ended::Lake(status)) => crate::proxy::exit(status),
        Err(diagnostic) => out.finish(Err(diagnostic)),
    }
}

/// How `zan update` ended.
enum Ended {
    /// zan made the update.
    Done,
    /// The real `lake update` ran and gave this status.
    Lake(std::process::ExitStatus),
}

fn update(args: &UpdateArgs, global: &GlobalArgs, out: &Output) -> Result<Ended, Diagnostic> {
    if !args.lake_compat {
        return Err(Error::NeedsLakeCompat.into());
    }
    let cx = Context::new(global)?;
    let found = zan_workspace::find_root(&cx.cwd, global.project.as_deref())
        .map_err(|e| e.to_diagnostic())?;
    let ws = found.dir.clone();
    // A dry run writes nothing, so it does not take the lock.
    let _lock = if args.dry_run {
        None
    } else {
        let lock = lock_workspace(&ws, out)?;
        recover(&ws, out)?;
        Some(lock)
    };
    let settings = Settings::load(&cx.dirs).map_err(|e| e.to_diagnostic())?;
    let url_map = url_map()?;
    let store = Store::open(&cx.dirs.cache).map_err(|e| e.to_diagnostic())?;
    let client = crate::net::client(global)?;
    let reservoir = Reservoir::new(
        &client,
        zan_reservoir::api_url(|name| std::env::var(name).ok()),
        &store,
    )
    .refresh(true);
    let run = Run {
        args,
        global,
        cx: &cx,
        found: &found,
        store: &store,
        reservoir: &reservoir,
        url_map: &url_map,
        out,
    };
    let mut git = LazyGit::new(&store);
    let mut active: Active = active::find(&cx, global.toolchain.as_deref(), &settings)?;
    let original = active.name.to_string();
    // The text of `lean-toolchain` after a change that zan did not write
    // yet.
    let mut toolchain_file: Option<String> = None;
    let mut start: Option<Start> = None;
    for _ in 0..MAX_ROUNDS {
        let Some(epoch) = epoch_of(&active.name.to_string(), out) else {
            return delegate(&ws, &original, args, global, out);
        };
        let round = run.round(
            &active,
            epoch,
            toolchain_file.as_deref(),
            &mut git,
            &mut start,
        )?;
        let disk = Disk {
            ws: &ws,
            root: &round.input.root,
            user_urls: &round.user_urls,
            start: start.as_ref().ok_or_else(|| invariant("no first round"))?,
        };
        match round.outcome {
            Outcome::Done(resolution) => {
                let new = toolchain_file.as_deref();
                finish(
                    &disk,
                    new,
                    &resolution,
                    &round.hooks,
                    &mut git,
                    args.dry_run,
                    out,
                )?;
                return Ok(Ended::Done);
            }
            Outcome::Restart { toolchain, steps } => {
                let new = toolchain.to_string();
                if args.dry_run {
                    show_plan(&steps, out);
                    out.summary(&format!(
                        "would write {new} to {TOOLCHAIN_FILE}; Lake then runs again with it, so the rest is not known"
                    ));
                    return Ok(Ended::Done);
                }
                run_steps(&disk, &mut git, &steps, out)?;
                if matches!(Rules::of(&new), Rules::Unknown) {
                    // zan wrote no file yet, so the real Lake starts from
                    // the old toolchain.
                    return delegate(&ws, &original, args, global, out);
                }
                out.note(&format!(
                    "the toolchain is now {new}, so zan runs the update again"
                ));
                active = active::find_with(&cx, Some(&new), None, None, &settings)?;
                toolchain_file = Some(new);
            }
        }
    }
    Err(Error::TooManyRestarts {
        toolchain: active.name.to_string(),
    }
    .into())
}

/// An internal error: a check in zan failed.
fn invariant(what: &str) -> Diagnostic {
    Diagnostic::new(Code::Invariant, format!("zan update: {what}"))
}

/// Take the lock of the workspace `ws`, `.lake/zan/lock`. Each command
/// that writes the manifest or `lean-toolchain` holds it until it ends:
/// `zan update`, `zan add` and `zan remove`. If another zan holds it, zan
/// says so and waits, up to `ZAN_LOCK_TIMEOUT`.
pub(crate) fn lock_workspace(ws: &Path, out: &Output) -> Result<LockFile, Diagnostic> {
    let path = LOCK
        .iter()
        .fold(ws.to_path_buf(), |path, part| path.join(part));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(commit::io_error("create", dir))?;
    }
    LockOptions::exclusive()
        .lock(&path, |holder| {
            let who = holder.map_or_else(String::new, |pid| format!(" (process {pid})"));
            out.note(&format!(
                "another zan{who} changes this workspace; zan waits for it"
            ));
        })
        .map_err(|e| Error::Lock(e).into())
}

/// What stays the same in each round.
struct Run<'r, 'a> {
    args: &'r UpdateArgs,
    global: &'r GlobalArgs,
    cx: &'r Context,
    found: &'r zan_workspace::Found,
    store: &'r Store,
    reservoir: &'r Reservoir<'a>,
    url_map: &'r BTreeMap<Name, String>,
    out: &'r Output,
}

/// What one round gives.
struct Round {
    /// The input of the resolver.
    input: Input,
    /// The URLs that the user wrote.
    user_urls: BTreeSet<String>,
    /// The packages with `post_update` hooks.
    hooks: BTreeSet<String>,
    /// The result of the resolver.
    outcome: Outcome,
}

/// What zan read at the start of the run, before it changed anything.
struct Start {
    /// The manifest of the root.
    manifest: Snapshot,
    /// `lean-toolchain`.
    toolchain: Snapshot,
}

impl<'a> Run<'_, 'a> {
    /// Read the root and run the resolver with the toolchain `active`.
    /// The first round also reads the files at the start, and cleans the
    /// packages directory after a kill.
    fn round(
        &self,
        active: &Active,
        epoch: UpdateEpoch,
        toolchain_file: Option<&str>,
        git: &mut LazyGit<'a>,
        start: &mut Option<Start>,
    ) -> Result<Round, Diagnostic> {
        let ws = &self.found.dir;
        let name = active.name.to_string();
        // One prober for the round, so zan probes the root once.
        let mut prober = Prober::new(self.store, ws, || {
            crate::proxy::toolchain_dir(self.cx, self.global, active)
        });
        let first = start.is_none();
        let config = read_root(ws, self.found, &name, &mut prober, first, self.out)?;
        let root_hooks = config.post_update_hooks > 0;
        let root = root_of(config, self.found);
        if first {
            *start = Some(self.start(&root)?);
        }
        let user_urls = user_urls(&root.requires, self.url_map);
        let input = input_of(self.args, ws, root, self.url_map, epoch, git)?;
        let mut events = Vec::new();
        let mut source = RealSource::new(
            ws,
            self.store,
            git,
            self.reservoir,
            &mut prober,
            &name,
            user_urls.clone(),
            toolchain_file.map(str::to_owned),
        );
        let result = zan_resolver::resolve(&input, epoch, &mut source, &mut events);
        let mut hooks = source.hooks;
        if root_hooks {
            hooks.insert(input.root.name.to_string_unescaped());
        }
        for event in &events {
            show_event(event, self.out);
        }
        Ok(Round {
            outcome: result.map_err(|e| e.to_diagnostic())?,
            input,
            user_urls,
            hooks,
        })
    }

    /// Read the files at the start of the run. Without `--dry-run`, also
    /// clean the packages directory after a kill.
    fn start(&self, root: &Root) -> Result<Start, Diagnostic> {
        let ws = &self.found.dir;
        if !self.args.dry_run {
            for warning in steps::tidy(ws, &root.packages_dir)? {
                self.out.warn_diagnostic(&warning);
            }
        }
        Ok(Start {
            manifest: Snapshot::take(ws, &root.manifest_file)?,
            toolchain: Snapshot::take(ws, TOOLCHAIN_FILE)?,
        })
    }
}

/// The rules for the toolchain `name`. `None` if zan does not know them.
fn epoch_of(name: &str, out: &Output) -> Option<UpdateEpoch> {
    match Rules::of(name) {
        Rules::Known(epoch) => Some(epoch),
        Rules::Newer(epoch) => {
            let version = name.rsplit_once(':').map_or(name, |(_, v)| v);
            let (major, minor) = NEWEST_KNOWN;
            out.warn(&format!(
                "zan knows `lake update` up to v{major}.{minor}; it uses that behaviour for {version}"
            ));
            Some(epoch)
        }
        Rules::Unknown => None,
    }
}

/// Finish the write of the files that an earlier `zan update` started.
fn recover(ws: &Path, out: &Output) -> Result<(), Diagnostic> {
    for rel in commit::recover(ws)? {
        out.note(&format!(
            "zan finished the write of {rel} that an earlier `zan update` started"
        ));
    }
    Ok(())
}

/// The input of one round. With the rules of old toolchains, zan also
/// gives the clones that are on disk.
fn input_of(
    args: &UpdateArgs,
    ws: &Path,
    root: Root,
    url_map: &BTreeMap<Name, String>,
    epoch: UpdateEpoch,
    git: &mut LazyGit<'_>,
) -> Result<Input, Diagnostic> {
    let clones = if epoch.fetches_revisions() {
        BTreeMap::new()
    } else {
        existing_clones(ws, &root.packages_dir, git)?
    };
    Ok(Input {
        to_update: args.packages.iter().map(|p| lake_name(p)).collect(),
        update_toolchain: !args.no_toolchain_update,
        url_map: url_map.clone(),
        clones,
        root,
    })
}

/// The root as the resolver takes it.
fn root_of(config: PackageConfig, found: &zan_workspace::Found) -> Root {
    Root {
        name: config.name,
        config_file: found.config_file().to_owned(),
        manifest_file: config
            .manifest_file
            .unwrap_or_else(|| zan_manifest::DEFAULT_MANIFEST_FILE.to_owned()),
        requires: config.requires,
        lake_dir: zan_manifest::DEFAULT_LAKE_DIR.to_owned(),
        packages_dir: zan_resolver::path::normalize(
            config
                .packages_dir
                .as_deref()
                .unwrap_or(DEFAULT_PACKAGES_DIR),
        ),
        fixed_toolchain: config.fixed_toolchain,
    }
}

/// Where the steps and the files of a round go.
struct Disk<'a> {
    ws: &'a Path,
    root: &'a Root,
    /// The URLs that the user wrote.
    user_urls: &'a BTreeSet<String>,
    start: &'a Start,
}

/// The last round: run the steps, then write the manifest and
/// `lean-toolchain` together. `toolchain_file` is the new
/// `lean-toolchain`, if a round changed it. A dry run only shows them.
fn finish(
    disk: &Disk<'_>,
    toolchain_file: Option<&str>,
    resolution: &zan_resolver::Resolution,
    hooks: &BTreeSet<String>,
    git: &mut LazyGit<'_>,
    dry_run: bool,
    out: &Output,
) -> Result<(), Diagnostic> {
    let mut new: Vec<NewFile<'_>> = vec![disk.start.manifest.with(resolution.text.as_bytes())];
    if let Some(text) = toolchain_file {
        new.push(disk.start.toolchain.with(text.as_bytes()));
    }
    if dry_run {
        show_plan(&resolution.steps, out);
        for file in &new {
            out.summary(&format!("would write {}", file.rel));
        }
        return Ok(());
    }
    run_steps(disk, git, &resolution.steps, out)?;
    let written = commit::write_files(disk.ws, &new)?;
    show_written(&written, out);
    if written.contains(&disk.start.manifest.rel) {
        let in_manifest: BTreeSet<String> = resolution
            .manifest
            .packages
            .iter()
            .map(|p| p.name.to_string_unescaped())
            .chain([disk.root.name.to_string_unescaped()])
            .collect();
        let names: Vec<&str> = hooks
            .intersection(&in_manifest)
            .map(String::as_str)
            .collect();
        if let Some(line) = hooks_line(&names) {
            out.warn(&line);
        }
    }
    Ok(())
}

/// The line about the `post_update` hooks that zan did not run, for the
/// packages `names`. `None` if there are none.
fn hooks_line(names: &[&str]) -> Option<String> {
    if names.is_empty() {
        return None;
    }
    let list: Vec<String> = names.iter().map(|n| format!("`{n}`")).collect();
    let mut line = format!(
        "zan did not run the `post_update` hooks of {}; `lake update` runs them",
        list.join(", ")
    );
    if names.contains(&"mathlib") {
        line.push_str("; the hook of `mathlib` only gets the build cache, so run `zan cache get`");
    }
    Some(line)
}

/// The commit of each Git package in the old manifest, by the directory of
/// its clone in `packages_dir`.
fn known_revs(manifest: Option<&[u8]>, packages_dir: &str) -> BTreeMap<String, Rev> {
    let Some(manifest) = manifest.and_then(|bytes| zan_manifest::parse(bytes).ok()) else {
        return BTreeMap::new();
    };
    manifest
        .packages
        .iter()
        .filter_map(|entry| match &entry.source {
            zan_manifest::Source::Git { rev, .. } => Some((
                zan_resolver::path::join(packages_dir, &entry.name.to_string_unescaped()),
                Rev::parse(rev).ok()?,
            )),
            zan_manifest::Source::Path { .. } => None,
        })
        .collect()
}

/// Read the lakefile of the root. With `show`, zan shows the warnings
/// about it. zan shows no warning about the lakefile of a dependency:
/// the user cannot change it.
fn read_root(
    ws: &Path,
    found: &zan_workspace::Found,
    toolchain: &str,
    prober: &mut Prober<'_>,
    show: bool,
    out: &Output,
) -> Result<PackageConfig, Diagnostic> {
    let at = ConfigAt {
        ws_dir: ws,
        rel_dir: ".",
        file: found.config_file(),
        lang: found.lang,
        name: None,
        idx: 0,
    };
    match found.lang {
        ConfigLang::Toml => {
            let mut reader = Lakefiles::new(Some(toolchain));
            let config = reader.read(&at);
            if show {
                for warning in reader.warnings() {
                    out.warn_diagnostic(warning);
                }
            }
            config.map_err(|e| e.to_diagnostic())
        }
        ConfigLang::Lean => {
            let (probe, lean) = prober
                .project()
                .map_err(|e| Diagnostic::new(e.code, e.message.clone()))?;
            let mut reader = ProbeReader::new(probe, lean);
            let config = reader.read(&at);
            if show {
                for (_, messages) in reader.messages() {
                    out.summary(messages.trim_end());
                }
            }
            config.map_err(|e| e.to_diagnostic())
        }
    }
}

/// The URLs that the user wrote: the Git `require`s of the root and the
/// values of `LAKE_PKG_URL_MAP`. Only these can be local paths.
fn user_urls(requires: &[Require], url_map: &BTreeMap<Name, String>) -> BTreeSet<String> {
    let mut urls: BTreeSet<String> = url_map.values().cloned().collect();
    for require in requires {
        if let Some(RequireSource::Git { url, .. }) = &require.source {
            urls.insert(url.clone());
        }
    }
    urls
}

/// The clones in the packages directory, for Lake before v4.35, which
/// looks at them.
fn existing_clones(
    ws: &Path,
    packages_dir: &str,
    git: &mut LazyGit<'_>,
) -> Result<BTreeMap<String, ExistingClone>, Diagnostic> {
    let dir = native(ws, packages_dir);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => {
            return Err(Error::Io {
                op: "read",
                path: dir,
                source: e,
            }
            .into());
        }
    };
    let mut clones = BTreeMap::new();
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        if name.starts_with('.') || !is_dir {
            continue;
        }
        let git = git.git().map_err(|e| e.to_diagnostic())?;
        let state = git
            .clone_state(&entry.path())
            .map_err(|e| e.to_diagnostic())?;
        // A clone with no `origin` does not match any URL, so Lake makes
        // it again. zan leaves it out, which gives the same result.
        if let Some(zan_git::CloneState {
            head,
            origin: Some(url),
        }) = state
        {
            clones.insert(
                zan_resolver::path::join(packages_dir, &name),
                ExistingClone {
                    url,
                    commit: head.map(|h| h.as_str().to_owned()),
                },
            );
        }
    }
    Ok(clones)
}

/// `LAKE_PKG_URL_MAP`: a JSON object from package names to URLs.
fn url_map() -> Result<BTreeMap<Name, String>, Error> {
    let Some(text) = std::env::var_os("LAKE_PKG_URL_MAP") else {
        return Ok(BTreeMap::new());
    };
    let bad = |reason: String| Error::UrlMap { reason };
    let value: serde_json::Value =
        serde_json::from_str(&text.to_string_lossy()).map_err(|e| bad(e.to_string()))?;
    let serde_json::Value::Object(map) = value else {
        return Err(bad("it is not an object".to_owned()));
    };
    map.into_iter()
        .map(|(name, url)| match url {
            serde_json::Value::String(url) => Ok((lake_name(&name), url)),
            _ => Err(bad(format!("the value of `{name}` is not a string"))),
        })
        .collect()
}

/// Run the steps of a round.
fn run_steps(
    disk: &Disk<'_>,
    git: &mut LazyGit<'_>,
    steps: &[Step],
    out: &Output,
) -> Result<(), Diagnostic> {
    let packages_dir = &disk.root.packages_dir;
    let known = known_revs(disk.start.manifest.bytes.as_deref(), packages_dir);
    let mut runner = Runner::new(disk.ws, packages_dir, git, disk.user_urls, &known);
    let result = steps.iter().try_for_each(|step| runner.run(step));
    for warning in &runner.warnings {
        out.warn_diagnostic(warning);
    }
    result.map_err(Diagnostic::from)
}

/// Run the real `lake update` of the toolchain `toolchain`.
fn delegate(
    ws: &Path,
    toolchain: &str,
    args: &UpdateArgs,
    global: &GlobalArgs,
    out: &Output,
) -> Result<Ended, Diagnostic> {
    if args.dry_run {
        return Err(Error::DryRunDelegated {
            toolchain: toolchain.to_owned(),
        }
        .into());
    }
    out.note(&format!(
        "zan does not know the `lake update` of {toolchain}, so it runs the `lake update` of the toolchain"
    ));
    let mut lake_args = vec!["update"];
    lake_args.extend(args.packages.iter().map(String::as_str));
    if args.no_toolchain_update {
        lake_args.push("--keep-toolchain");
    }
    let status = crate::proxy::lake_in(ws, global.toolchain.as_deref(), &lake_args, global)?;
    Ok(Ended::Lake(status))
}

/// Show a message of the resolver as Lake prints it. zan shows only the
/// messages that Lake prints too.
fn show_event(event: &zan_resolver::Event, out: &Output) {
    if !event.from_lake() {
        return;
    }
    let level = match event.level() {
        Level::Info => "info",
        Level::Warning => "warning",
        Level::Note => "note",
    };
    if out.mode() == zan_output::Mode::Json {
        out.event(
            &OutEvent::new("update.message", out.elapsed_ms())
                .field("level", level)
                .field("message", event.to_string()),
        );
        return;
    }
    match event.level() {
        Level::Warning => out.warn(&event.to_string()),
        _ => out.summary(&format!("{level}: {event}")),
    }
}

/// Show the steps that a dry run would run.
fn show_plan(steps: &[Step], out: &Output) {
    for step in steps {
        let line = match step {
            Step::MovePackagesDir { from, to } => format!("would rename {from} to {to}"),
            Step::Checkout { dir, url, commit } => format!(
                "would check out {commit} of {} in {dir}",
                zan_git::redact(url)
            ),
            Step::Copy { from, to } => format!("would copy {from} to {to}"),
        };
        if out.mode() == zan_output::Mode::Json {
            out.event(&OutEvent::new("update.step", out.elapsed_ms()).field("message", line));
        } else {
            out.summary(&line);
        }
    }
}

/// Show the files that zan wrote.
fn show_written(written: &[String], out: &Output) {
    if out.mode() == zan_output::Mode::Json {
        out.event(
            &OutEvent::new("update.done", out.elapsed_ms()).field("written", written.to_vec()),
        );
    } else if written.is_empty() {
        out.summary("the manifest is up to date");
    } else {
        out.summary(&format!("wrote {}", written.join(" and ")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hooks_line_names_the_packages() {
        assert_eq!(hooks_line(&[]), None);
        let line = hooks_line(&["app", "mathlib"]).unwrap();
        assert!(line.contains("`app`, `mathlib`"), "{line}");
        assert!(line.contains("zan cache get"), "{line}");
        assert!(!hooks_line(&["app"]).unwrap().contains("zan cache get"));
    }

    #[test]
    fn known_revs_come_from_the_old_manifest() {
        let rev = "0123456789abcdef0123456789abcdef01234567";
        let text = format!(
            r#"{{"version": "1.1.0", "packagesDir": ".lake/packages", "name": "app", "lakeDir": ".lake",
                "packages": [
                  {{"type": "git", "url": "https://example.invalid/a", "rev": "{rev}", "name": "«a.b»",
                    "manifestFile": "lake-manifest.json", "inputRev": "main", "inherited": false,
                    "configFile": "lakefile.toml", "scope": ""}},
                  {{"type": "path", "dir": "sub", "name": "sub", "manifestFile": "lake-manifest.json",
                    "inherited": false, "configFile": "lakefile.toml", "scope": ""}}]}}"#
        );
        let known = known_revs(Some(text.as_bytes()), ".lake/packages");
        assert_eq!(known.len(), 1);
        assert_eq!(known[".lake/packages/a.b"].as_str(), rev);
        assert!(known_revs(Some(b"not json"), ".lake/packages").is_empty());
        assert!(known_revs(None, ".lake/packages").is_empty());
    }
}
