//! `zan cache dir`, `size`, `clean`, `prune` and `verify`, and `zan gc`: the
//! commands that read and maintain the store.
//!
//! The commands that remove data open the store with
//! [`Store::open_existing`], so they never remove data in a directory that
//! is not a store. They take the store lock, so that two of them never run
//! at the same time. Other zan processes can read and write the store
//! during the run.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use zan_cli::args::{GcArgs, GlobalArgs};
use zan_errors::{Code, Diagnostic};
use zan_output::path::display_path;
use zan_output::{Event, Mode, format};
use zan_store::{ObjectId, PruneOptions, Pruned, Store, StoreLock, Tree, TreeId};
use zan_toolchain::{
    Candidate, Decision, Dirs, GcRequest, Owner, Plan, RootKind, Settings, projects,
};

use crate::gc_data::IndexFiles;
use crate::toolchain::Context;
use crate::{Output, gc_data, tool};

/// The buckets that `zan cache prune --ci` clears, because zan can download
/// or make their data again.
const CI_BUCKETS: [&str; 6] = [
    "git-v1",
    zan_store::LAKE_PROXY,
    zan_store::MATHLIB,
    zan_store::MATHLIB_CLONE_TREES,
    zan_store::MATHLIB_TREES,
    "sources-v1",
];

/// `zan cache dir`: write the path of the store to stdout.
pub(crate) fn dir(global: &GlobalArgs, out: &Output) -> Result<(), Diagnostic> {
    let cx = Context::new(global)?;
    let path = cx.dirs.cache.display().to_string();
    if out.mode() == Mode::Json {
        out.done(&Event::new("cache.dir", out.elapsed_ms()).field("path", path));
    } else {
        let _ = writeln!(io::stdout().lock(), "{path}");
    }
    Ok(())
}

/// `zan cache size`: the disk use of the store, of each bucket and of each
/// project in the record of zan. The text shows the store before zan
/// measures the projects, because a large project can take seconds.
pub(crate) fn size(global: &GlobalArgs, out: &Output) -> Result<(), Diagnostic> {
    let cx = Context::new(global)?;
    let recorded = recorded_projects(&cx, out);
    let paths: Vec<PathBuf> = recorded.iter().map(|p| p.path.clone()).collect();
    let store = zan_store::store_usage(&cx.dirs.cache).map_err(|e| e.to_diagnostic())?;
    let sizes = |dirs: Vec<zan_store::DirUsage>| -> Vec<ProjectSize> {
        recorded
            .iter()
            .zip(dirs)
            .map(|(project, dir)| ProjectSize::new(&cx.dirs.cache, project, dir))
            .collect()
    };
    let usage = &store.usage;
    if out.mode() == Mode::Json {
        let projects = sizes(store.measure(&paths, &|_| {}));
        size_event(out, usage, &projects);
        return Ok(());
    }
    let rows: Vec<(String, String, u64)> = usage
        .buckets
        .iter()
        .filter(|b| b.files > 0 || b.dirs > 0)
        .map(|b| {
            (
                bucket_label(&b.name, b.files, b.dirs),
                format::bytes(b.bytes),
                b.shared,
            )
        })
        .collect();
    let head = format!("Store {}", show(&cx, &usage.root));
    let total = if !usage.exists {
        "not created yet".to_owned()
    } else if usage.shared > 0 {
        format!(
            "{} on disk, {} of it shared with files outside the store",
            format::bytes(usage.bytes),
            format::bytes(usage.shared)
        )
    } else {
        format!("{} on disk", format::bytes(usage.bytes))
    };
    let shown: Vec<String> = paths.iter().map(|path| show(&cx, path)).collect();
    let width = rows
        .iter()
        .map(|(label, _, _)| label.len() + 2)
        .chain(shown.iter().map(|path| path.len() + 2))
        .chain([head.len()])
        .max()
        .unwrap_or(0);
    let mut stdout = io::stdout().lock();
    let _ = writeln!(stdout, "{head:width$}  {total}");
    for (label, bytes, shared) in rows {
        let label = format!("  {label}");
        if shared > 0 {
            let _ = writeln!(
                stdout,
                "{label:width$}  {bytes:>9}  ({} shared with files outside the store)",
                format::bytes(shared)
            );
        } else {
            let _ = writeln!(stdout, "{label:width$}  {bytes:>9}");
        }
    }
    let _ = stdout.flush();
    if paths.is_empty() {
        return Ok(());
    }
    let projects = sizes(measure_projects(out, &store, &paths));
    let _ = writeln!(stdout, "Projects ({})", projects.len());
    for (path, project) in shown.iter().zip(&projects) {
        let path = format!("  {path}");
        let _ = writeln!(stdout, "{path:width$}  {}", project.text());
    }
    Ok(())
}

/// The `cache.size` event of `zan cache size --json`.
fn size_event(out: &Output, usage: &zan_store::Usage, projects: &[ProjectSize]) {
    let buckets: Vec<Value> = usage
        .buckets
        .iter()
        .map(|b| {
            json!({
                "name": b.name,
                "bytes": b.bytes,
                "shared": b.shared,
                "files": b.files,
                "dirs": b.dirs,
            })
        })
        .collect();
    let projects: Vec<Value> = projects.iter().map(ProjectSize::json).collect();
    out.done(
        &Event::new("cache.size", out.elapsed_ms())
            .field("path", usage.root.display().to_string())
            .field("exists", usage.exists)
            .field("bytes", usage.bytes)
            .field("shared", usage.shared)
            .field("buckets", buckets)
            .field("projects", projects),
    );
}

/// Measure the projects in text mode. On a terminal, a line on stderr
/// shows how many projects are done, and goes away at the end.
fn measure_projects(
    out: &Output,
    store: &zan_store::StoreUsage,
    paths: &[PathBuf],
) -> Vec<zan_store::DirUsage> {
    let progress = out.progress;
    let total = paths.len();
    // Two threads can report out of order. The check and the write are in
    // one lock, so the number on the line never goes back.
    let drawn = Mutex::new(None::<usize>);
    let draw = |done: usize| {
        let mut drawn = drawn.lock().unwrap_or_else(PoisonError::into_inner);
        if progress && drawn.is_none_or(|last| done > last) {
            *drawn = Some(done);
            let _ = write!(
                io::stderr().lock(),
                "\r\x1b[2KMeasuring the projects: {done} / {total}"
            );
        }
    };
    draw(0);
    let dirs = store.measure(paths, &draw);
    if progress {
        let _ = write!(io::stderr().lock(), "\r\x1b[2K");
    }
    dirs
}

/// The projects in the record of zan. When zan cannot read the record,
/// this warns and gives no projects.
fn recorded_projects(cx: &Context, out: &Output) -> Vec<projects::Project> {
    let Some(home) = &cx.home else {
        return Vec::new();
    };
    let keep = GcRequest::days(zan_toolchain::KEEP_DAYS);
    projects::load(home, keep, SystemTime::now()).unwrap_or_else(|e| {
        let diagnostic = e.to_diagnostic();
        out.warn(&format!(
            "{} ({}), so zan shows no projects",
            diagnostic.message(),
            diagnostic.code().as_str()
        ));
        Vec::new()
    })
}

/// The disk use of one project in the record, for `zan cache size`.
#[derive(Debug)]
struct ProjectSize {
    /// The files of the project.
    dir: zan_store::DirUsage,
    /// The toolchain of the last use.
    toolchain: String,
    /// The Mathlib archives in the store that the list of the project
    /// names.
    archives: u64,
    /// Their disk bytes.
    archive_bytes: u64,
}

impl ProjectSize {
    fn new(store: &Path, project: &projects::Project, dir: zan_store::DirUsage) -> Self {
        let bucket = store.join(zan_store::MATHLIB);
        let mut size = Self {
            dir,
            toolchain: project.toolchain.clone(),
            archives: 0,
            archive_bytes: 0,
        };
        for name in zan_cache_mathlib::archives::read(&project.path) {
            if let Ok(meta) = fs::metadata(bucket.join(name)) {
                size.archives += 1;
                size.archive_bytes += zan_store::disk_bytes(&meta);
            }
        }
        size
    }

    /// The line of the project, for example
    /// `6.9 GiB own · 2.1 MiB shared · 5 Mathlib archives (412 MiB)`.
    fn text(&self) -> String {
        if !self.dir.exists {
            return "directory missing".to_owned();
        }
        let mut text = format!(
            "{} own · {} shared",
            format::bytes(self.dir.own),
            format::bytes(self.dir.shared)
        );
        if self.archives > 0 {
            let _ = write!(
                text,
                " · {} ({})",
                format::count(self.archives, "Mathlib archive", "Mathlib archives"),
                format::bytes(self.archive_bytes)
            );
        }
        text
    }

    fn json(&self) -> Value {
        json!({
            "path": self.dir.path.display().to_string(),
            "exists": self.dir.exists,
            "toolchain": self.toolchain,
            "own_bytes": self.dir.own,
            "shared_bytes": self.dir.shared,
            "archives": self.archives,
            "archive_bytes": self.archive_bytes,
        })
    }
}

/// The label of a bucket in `zan cache size`.
fn bucket_label(name: &str, files: u64, dirs: u64) -> String {
    let files_label = |noun: &str| format!("{noun} ({})", format::count(files, "file", "files"));
    match name {
        "toolchains-v1" => format!("toolchains ({dirs})"),
        "objects-v1" => format!("other objects ({})", format::thousands(files)),
        "trees-v1" => format!("trees ({})", format::thousands(files)),
        "mathlib-v1" => files_label("mathlib archives"),
        "mathlib-trees-v1" => files_label("mathlib build trees"),
        "mathlib-clone-trees-v1" => files_label("mathlib clone trees"),
        "lake-v1" => files_label("lake cache"),
        "lake-proxy-v1" => files_label("lake proxy answers"),
        "sources-v1" => files_label("sources"),
        "builds-v1" => files_label("local builds"),
        "git-v1" => files_label("git"),
        "tools-v1" => format!("tools ({dirs})"),
        "index-v1" => files_label("index"),
        "catalogue-v1" => files_label("catalogue"),
        "cc-objects-v1" => files_label("compiled objects"),
        "tmp" => files_label("temporary"),
        other => files_label(other),
    }
}

/// `zan cache verify`: hash the files of each complete Mathlib build tree
/// again and compare them with the traces. This covers the trees of hard
/// links and the trees that projects clone.
///
/// A file can change if a tool writes into a linked file in a project, for
/// example `lean -o` by hand, or any tool that runs as root, or into the
/// store itself. zan removes the marker of a damaged tree, so the next
/// `zan cache get` builds it again and links or clones the new files. The
/// result is an error if a tree was damaged.
pub(crate) fn verify(global: &GlobalArgs, out: &Output) -> Result<(), Diagnostic> {
    let cx = Context::new(global)?;
    let Some(store) = Store::open_existing(&cx.dirs.cache).map_err(|e| e.to_diagnostic())? else {
        out.summary("The store is empty. Nothing to check");
        return Ok(());
    };
    let jobs = global.jobs.map_or_else(
        || std::thread::available_parallelism().map_or(4, std::num::NonZero::get),
        std::num::NonZero::get,
    );
    let mut checked: u64 = 0;
    let mut modules: u64 = 0;
    let mut damaged: u64 = 0;
    let mut dirs = store
        .shared_dirs(zan_store::MATHLIB_TREES)
        .map_err(|e| e.to_diagnostic())?;
    dirs.extend(
        store
            .shared_dirs(zan_store::MATHLIB_CLONE_TREES)
            .map_err(|e| e.to_diagnostic())?,
    );
    for dir in dirs
        .iter()
        .filter(|d| zan_cache_mathlib::tree::is_id(d.name()))
    {
        // The shared lock lets `get` link from the tree, but not build it
        // again while zan reads it.
        let _lock = dir
            .lock_shared(|pid| {
                let who =
                    pid.map_or_else(|| "another process".to_owned(), |p| format!("process {p}"));
                out.summary(&format!("Waiting for {who} to finish a Mathlib build tree"));
            })
            .map_err(|e| e.to_diagnostic())?;
        let Some(marker) = dir.marker().filter(|_| dir.is_complete()) else {
            continue;
        };
        let short = dir.name().get(..12).unwrap_or(dir.name());
        let reports = zan_cache_mathlib::tree::verify_tree(dir.path(), &marker, jobs)
            .map_err(|e| gc_data::io_error("check", dir.path(), e))?;
        let bad = reports
            .iter()
            .map(|r| r.report.bad.len() as u64)
            .sum::<u64>();
        let count = reports.iter().map(|r| r.report.checked as u64).sum::<u64>();
        checked += 1;
        modules += count;
        out.event(
            &Event::new("cache.verify.tree", out.elapsed_ms())
                .field("id", dir.name())
                .field("modules", count)
                .field("bad", bad),
        );
        if bad > 0 {
            damaged += 1;
            dir.invalidate().map_err(|e| e.to_diagnostic())?;
            out.warn(&format!(
                "the Mathlib build tree {} has {} that changed: {}. zan removed its marker, so the next `zan cache get` builds it again",
                short,
                format::count(bad, "file", "files"),
                zan_cache_mathlib::tree::describe(&reports),
            ));
        }
    }
    out.done(
        &Event::new("cache.verified", out.elapsed_ms())
            .field("trees", checked)
            .field("modules", modules)
            .field("damaged", damaged),
    );
    if damaged > 0 {
        return Err(Diagnostic::new(
            Code::VerifyFailed,
            format!(
                "{} of {} changed",
                damaged,
                format::count(checked, "Mathlib build tree", "Mathlib build trees")
            ),
        )
        .hint("Run `zan cache get` in each project that uses Mathlib to link the new files"));
    }
    out.summary(&format!(
        "Checked {} ({}) in {}: no file changed",
        format::count(checked, "Mathlib build tree", "Mathlib build trees"),
        format::count(modules, "module", "modules"),
        elapsed(out)
    ));
    Ok(())
}

/// `zan cache clean`: remove all cached data.
pub(crate) fn clean(
    packages: &[String],
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    if let Some(package) = packages.first() {
        return Err(Diagnostic::new(
            Code::UnknownPackage,
            format!("the store has no data for the package `{package}`"),
        )
        .cause("this zan does not keep the data of each package apart yet")
        .hint("Run `zan cache clean` without a package to remove all cached data"));
    }
    let cx = Context::new(global)?;
    let Some((store, lock)) = open_and_lock(&cx, out)? else {
        return Ok(());
    };
    let cleaned = store.clean(&lock).map_err(|e| e.to_diagnostic())?;
    let busy: Vec<String> = cleaned
        .busy
        .iter()
        .map(|p| p.display().to_string())
        .collect();
    out.done(
        &Event::new("cache.cleaned", out.elapsed_ms())
            .field("path", cx.dirs.cache.display().to_string())
            .field("entries", cleaned.entries)
            .field("bytes", cleaned.bytes)
            .field("busy", busy),
    );
    for path in &cleaned.busy {
        // On Windows a temporary file that another process deleted but
        // still has open stays until the next clean or prune.
        if path.starts_with(store.tmp()) {
            if global.verbose > 0 {
                out.summary(&format!(
                    "Kept {}, because another process still has it open",
                    show(&cx, path)
                ));
            }
            continue;
        }
        out.summary(&format!(
            "Kept {}, because another zan process uses it",
            show(&cx, path)
        ));
    }
    out.summary(&format!(
        "Removed {} and freed {} in {}",
        format::count(cleaned.entries, "entry", "entries"),
        format::bytes(cleaned.bytes),
        elapsed(out)
    ));
    Ok(())
}

/// `zan cache prune`: remove the data that no toolchain uses. With `--ci`,
/// also remove the toolchains and the data that zan can download again.
/// With `--dry-run`, only show what zan would remove.
pub(crate) fn prune(
    ci: bool,
    dry_run: bool,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    let cx = Context::new(global)?;
    let Some((store, lock)) = open_and_lock(&cx, out)? else {
        return Ok(());
    };
    let mut toolchains = 0;
    let mut cleared = 0;
    let mut cleared_bytes = 0;
    let mut freed_now = 0;
    let mut released = Vec::new();
    if ci {
        for toolchain in zan_toolchain::installed(&cx.dirs).map_err(|e| e.to_diagnostic())? {
            if toolchain.source != zan_toolchain::Source::Zan {
                continue;
            }
            if dry_run {
                toolchains += 1;
                released.push(toolchain.path);
                continue;
            }
            match zan_toolchain::remove(&store, &lock, &toolchain.path)
                .map_err(|e| e.to_diagnostic())?
            {
                Some(bytes) => {
                    toolchains += 1;
                    freed_now += bytes;
                }
                None => out.summary(&format!(
                    "Kept {}, because another zan process uses it",
                    toolchain.name
                )),
            }
        }
        for bucket in CI_BUCKETS {
            let (entries, bytes) = if dry_run {
                bucket_size(&store, bucket)?
            } else {
                let done = store
                    .clear_bucket(&lock, bucket)
                    .map_err(|e| e.to_diagnostic())?;
                (done.entries, done.bytes)
            };
            cleared += entries;
            cleared_bytes += bytes;
        }
    }
    if !dry_run {
        zan_toolchain::remove_stale_stamps(&cx.dirs, &lock).map_err(|e| e.to_diagnostic())?;
    }
    let roots = if dry_run && ci {
        Vec::new()
    } else {
        installed_trees(&cx.dirs)?
    };
    let mut options = PruneOptions::new(roots);
    options.released = released;
    options.dry_run = dry_run;
    let pruned = store
        .prune(&lock, &options)
        .map_err(|e| e.to_diagnostic())?;
    let bytes = pruned.bytes() + freed_now + cleared_bytes;
    out.done(
        &pruned_event("cache.pruned", out, &pruned)
            .field("dry_run", dry_run)
            .field("toolchains", toolchains)
            .field("entries", cleared)
            .field("entry_bytes", cleared_bytes)
            .field("bytes", bytes),
    );
    let mut parts = Vec::new();
    if toolchains > 0 {
        parts.push(format::count(toolchains, "toolchain", "toolchains"));
    }
    if cleared > 0 {
        parts.push(format::count(
            cleared,
            "downloaded entry",
            "downloaded entries",
        ));
    }
    parts.extend(pruned_parts(&pruned));
    if parts.is_empty() {
        out.summary(&format!("Nothing to remove ({})", elapsed(out)));
    } else if dry_run {
        out.summary(&format!(
            "Would remove {} ({})",
            join(&parts),
            format::bytes(bytes)
        ));
    } else {
        out.summary(&format!(
            "Removed {} ({}) in {}",
            join(&parts),
            format::bytes(bytes),
            elapsed(out)
        ));
    }
    report_kept(out, global, &pruned, "zan cache prune", dry_run);
    Ok(())
}

/// The entries of a bucket that `zan cache prune --ci` would remove, and
/// their disk bytes. The lock files stay, so they do not count.
fn bucket_size(store: &Store, bucket: &str) -> Result<(u64, u64), Diagnostic> {
    let dir = store.root().join(bucket);
    let Ok(list) = fs::read_dir(&dir) else {
        return Ok((0, 0));
    };
    let paths: Vec<PathBuf> = list
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_none_or(|e| e != "lock"))
        .collect();
    let bytes = zan_store::own_bytes(&paths).map_err(|e| e.to_diagnostic())?;
    Ok((paths.len() as u64, bytes))
}

/// `zan gc`: remove the toolchains that no root names and that nobody used
/// in the last days, then the data that no toolchain uses, then the
/// Mathlib archives and the git packs that no project uses.
///
/// zan first releases the toolchains into the trash and then prunes, so the
/// prune frees their objects in the same run. A dry run counts the same
/// objects, so it shows the bytes that a real run frees.
///
/// zan reads the record of projects first. If it cannot read it, gc
/// removes nothing.
pub(crate) fn gc(args: &GcArgs, global: &GlobalArgs, out: &Output) -> Result<(), Diagnostic> {
    let cx = Context::new(global)?;
    let Some((store, lock)) = open_and_lock(&cx, out)? else {
        return Ok(());
    };
    let settings = Settings::load(&cx.dirs).map_err(|e| e.to_diagnostic())?;
    let keep_days = args.keep_days.unwrap_or(zan_toolchain::KEEP_DAYS);
    let keep = GcRequest::days(keep_days);
    let now = SystemTime::now();
    let recorded = read_projects(&cx, args.dry_run, keep, now)?;
    let zan_toolchain = std::env::var("ZAN_TOOLCHAIN").ok();
    let elan_toolchain = std::env::var("ELAN_TOOLCHAIN").ok();
    let request = GcRequest {
        argument: global.toolchain.as_deref(),
        zan_toolchain: zan_toolchain.as_deref(),
        elan_toolchain: elan_toolchain.as_deref(),
        cwd: &cx.cwd,
        keep,
        now,
        offline: cx.offline,
        projects: &recorded,
    };
    let plan = make_plan(&cx, &settings, &request)?;
    // Read the trees and the bytes of the files that are not objects
    // before the removal.
    let trees: Vec<Option<Tree>> = plan
        .removals()
        .map(|c| c.receipt.as_ref().and_then(|r| store.tree(&r.tree).ok()))
        .collect();
    let own = plan
        .removals()
        .map(|c| zan_store::own_bytes(std::slice::from_ref(&c.path)))
        .collect::<Result<Vec<u64>, _>>()
        .map_err(|e| e.to_diagnostic())?;

    if args.dry_run {
        let mut options = PruneOptions::new(receipt_trees(plan.kept()));
        options.released = plan.removals().map(|c| c.path.clone()).collect();
        options.dry_run = true;
        let pruned = store
            .prune(&lock, &options)
            .map_err(|e| e.to_diagnostic())?;
        let freed = freed_bytes(&trees, &pruned, &own);
        let mut data = ProjectData::collect(&store, &lock, &cx, &recorded, keep, now, true)?;
        let installed = installed_names(&cx.dirs, &options.released)?;
        data.tools = tool::sweep(&store, &lock, &installed, (keep, now), true)?;
        report_plan(
            &cx,
            out,
            &plan,
            &freed,
            keep_days,
            &pruned,
            &data,
            global.verbose > 0,
        );
        return Ok(());
    }

    let mut released = Vec::new();
    for candidate in plan.removals() {
        released.push(
            zan_toolchain::remove(&store, &lock, &candidate.path).map_err(|e| e.to_diagnostic())?,
        );
    }
    zan_toolchain::remove_stale_stamps(&cx.dirs, &lock).map_err(|e| e.to_diagnostic())?;
    let roots = installed_trees(&cx.dirs)?;
    let pruned = store
        .prune(&lock, &PruneOptions::new(roots))
        .map_err(|e| e.to_diagnostic())?;
    let own: Vec<u64> = own
        .iter()
        .zip(&released)
        .map(|(own, done)| if done.is_some() { *own } else { 0 })
        .collect();
    let freed = freed_bytes(&trees, &pruned, &own);
    let mut data = ProjectData::collect(&store, &lock, &cx, &recorded, keep, now, false)?;
    let installed = installed_names(&cx.dirs, &[])?;
    data.tools = tool::sweep(&store, &lock, &installed, (keep, now), false)?;

    let removed = report_removed(&cx, out, &plan, &released, &freed.each, keep_days);
    let bytes = pruned.bytes() + released.iter().flatten().sum::<u64>() + data.bytes();
    out.done(
        &data.fields(
            pruned_event("gc.done", out, &pruned)
                .field("object_trees", pruned.trees)
                .field("toolchains", removed)
                .field("bytes", bytes),
        ),
    );
    report_done(out, removed, &pruned, &data, bytes);
    report_kept(out, global, &pruned, "zan gc", false);
    for line in data.lines(keep_days, false, global.verbose > 0) {
        out.summary(&line);
    }
    Ok(())
}

/// Report each toolchain that `zan gc` wanted to remove, and count those that
/// it removed. `released` has `None` for a toolchain in use, and `freed` has
/// the bytes, both in the order of [`Plan::removals`].
fn report_removed(
    cx: &Context,
    out: &Output,
    plan: &Plan,
    released: &[Option<u64>],
    freed: &[u64],
    keep_days: u32,
) -> u64 {
    let mut removed = 0;
    for ((candidate, done), bytes) in plan.removals().zip(released).zip(freed) {
        out.event(
            &toolchain_event(cx, out, candidate, keep_days, Some(*bytes))
                .field("action", if done.is_some() { "removed" } else { "busy" }),
        );
        if done.is_some() {
            removed += 1;
            out.summary(&format!("Removed {}", candidate.name));
        } else {
            out.summary(&format!(
                "Kept {}, because another zan process uses it",
                candidate.name
            ));
        }
    }
    removed
}

/// Decide which toolchains `zan gc` removes.
fn make_plan(
    cx: &Context,
    settings: &Settings,
    request: &GcRequest<'_>,
) -> Result<Plan, Diagnostic> {
    let read_file = |origin: &str| cx.channel_file(origin);
    zan_toolchain::plan(&cx.dirs, settings, cx.channels(&read_file), request)
        .map_err(|e| e.to_diagnostic())
}

/// The names of the installed toolchains, also those of elan, without the
/// ones in the directories `released`.
fn installed_names(
    dirs: &zan_toolchain::Dirs,
    released: &[PathBuf],
) -> Result<HashSet<String>, Diagnostic> {
    Ok(zan_toolchain::installed(dirs)
        .map_err(|e| e.to_diagnostic())?
        .into_iter()
        .filter(|t| !released.contains(&t.path))
        .map(|t| t.name)
        .collect())
}

/// Read the record of projects, and fold the journal into it if this is
/// not a dry run. With no `$ZAN_HOME`, the record is empty.
fn read_projects(
    cx: &Context,
    dry_run: bool,
    keep: Duration,
    now: SystemTime,
) -> Result<Vec<projects::Project>, Diagnostic> {
    match &cx.home {
        Some(home) if dry_run => projects::load(home, keep, now),
        Some(home) => projects::update(home, keep, now, None),
        None => Ok(Vec::new()),
    }
    .map_err(|e| e.to_diagnostic())
}

/// What `zan gc` found in the data of projects, after the toolchains.
#[derive(Debug)]
struct ProjectData {
    /// The Mathlib archives that gc removed, or would remove.
    archives: gc_data::Swept,
    /// The Mathlib build trees that gc removed, or would remove.
    trees: zan_store::SharedSweep,
    /// The git packs and the store trees of their revisions that gc
    /// removed, or would remove.
    packs: zan_git::RemovedPacks,
    /// The lists of Mathlib module hashes that gc removed, or would remove.
    hash_lists: gc_data::SweptFiles,
    /// The saved `lean-toolchain` files of commits that gc removed, or
    /// would remove.
    toolchain_files: gc_data::SweptFiles,
    /// The built tools of `zan tool run` that gc removed, or would remove.
    tools: zan_store::SharedSweep,
    /// The size of the Lake cache, which gc keeps.
    lake: gc_data::LakeCache,
    /// The projects in the record.
    recorded: u64,
    /// The recorded projects whose directory is missing.
    missing: u64,
}

impl ProjectData {
    /// Sweep the archives, the build trees and the packs, or count them in
    /// a dry run, and measure the Lake cache.
    fn collect(
        store: &Store,
        lock: &StoreLock,
        cx: &Context,
        recorded: &[projects::Project],
        keep: Duration,
        now: SystemTime,
        dry_run: bool,
    ) -> Result<Self, Diagnostic> {
        // The sweep reads the record again after it takes its lock, so
        // that it sees each `get` that ended before.
        let users = || {
            let elan: Vec<PathBuf> = zan_toolchain::known_projects(&cx.dirs)
                .map_err(|e| e.to_diagnostic())?
                .into_iter()
                .map(PathBuf::from)
                .collect();
            gc_data::read_users(cx.home.as_deref(), &elan, keep, now)
        };
        Ok(Self {
            archives: gc_data::sweep_archives(store, users, keep, now, dry_run)?,
            trees: gc_data::sweep_trees(store, lock, &users()?, keep, now, dry_run)?,
            packs: gc_data::sweep_packs(store, dry_run)?,
            hash_lists: gc_data::sweep_index(store, IndexFiles::HashLists, keep, now, dry_run)?,
            toolchain_files: gc_data::sweep_index(
                store,
                IndexFiles::ToolchainFiles,
                keep,
                now,
                dry_run,
            )?,
            // The caller sets it, with the toolchains that stay.
            tools: zan_store::SharedSweep::default(),
            lake: gc_data::lake_cache(store, keep, now),
            recorded: recorded.len() as u64,
            missing: recorded.iter().filter(|p| !p.present()).count() as u64,
        })
    }

    /// The bytes of the archives, the trees, the packs, the store trees of
    /// the packs, the hash lists, the saved toolchain files and the tools
    /// that gc removed, or would remove.
    fn bytes(&self) -> u64 {
        self.archives.bytes
            + self.trees.bytes
            + self.packs.bytes
            + self.packs.tree_bytes
            + self.hash_lists.bytes
            + self.toolchain_files.bytes
            + self.tools.bytes
    }

    /// Add the fields of the data to an event.
    fn fields(&self, event: Event) -> Event {
        event
            .field("archives", self.archives.removed)
            .field("archive_bytes", self.archives.bytes)
            .field("archives_kept_unknown", self.archives.unlisted)
            .field("archives_kept_unknown_bytes", self.archives.unlisted_bytes)
            .field("archives_busy", self.archives.busy)
            .field("trees", self.trees.removed)
            .field("tree_bytes", self.trees.bytes)
            .field("trees_kept_unused", self.trees.unused)
            .field("trees_kept_unused_bytes", self.trees.unused_bytes)
            .field("trees_busy", self.trees.busy)
            .field("packs", self.packs.packs)
            .field("pack_bytes", self.packs.bytes)
            .field("package_trees", self.packs.trees)
            .field("package_tree_bytes", self.packs.tree_bytes)
            .field("hash_lists", self.hash_lists.removed)
            .field("hash_list_bytes", self.hash_lists.bytes)
            .field("toolchain_files", self.toolchain_files.removed)
            .field("toolchain_file_bytes", self.toolchain_files.bytes)
            .field("tools", self.tools.removed)
            .field("tool_bytes", self.tools.bytes)
            .field("tools_kept_unused", self.tools.unused)
            .field("tools_kept_unused_bytes", self.tools.unused_bytes)
            .field("tools_busy", self.tools.busy)
            .field("lake_bytes", self.lake.bytes)
            .field("lake_old_bytes", self.lake.old_bytes)
            .field("projects", self.recorded)
            .field("projects_missing", self.missing)
    }

    /// The parts of a summary line, for example `3 Mathlib archives`.
    fn parts(&self) -> Vec<String> {
        let mut parts = Vec::new();
        if self.archives.removed > 0 {
            parts.push(format::count(
                self.archives.removed,
                "Mathlib archive",
                "Mathlib archives",
            ));
        }
        if self.trees.removed > 0 {
            parts.push(format::count(
                self.trees.removed,
                "Mathlib build tree",
                "Mathlib build trees",
            ));
        }
        if self.packs.packs > 0 {
            parts.push(format::count(self.packs.packs, "git pack", "git packs"));
        }
        if self.packs.trees > 0 {
            parts.push(format::count(
                self.packs.trees,
                "package tree",
                "package trees",
            ));
        }
        if self.hash_lists.removed > 0 {
            parts.push(format::count(
                self.hash_lists.removed,
                "Mathlib hash list",
                "Mathlib hash lists",
            ));
        }
        if self.toolchain_files.removed > 0 {
            parts.push(format::count(
                self.toolchain_files.removed,
                "saved lean-toolchain file",
                "saved lean-toolchain files",
            ));
        }
        if self.tools.removed > 0 {
            parts.push(format::count(
                self.tools.removed,
                "built tool",
                "built tools",
            ));
        }
        parts
    }

    /// The lines about the data that gc keeps. With `verbose`, also the
    /// projects in the record.
    fn lines(&self, keep_days: u32, dry_run: bool, verbose: bool) -> Vec<String> {
        let mut lines = Vec::new();
        let would = if dry_run { "Would keep" } else { "Kept" };
        if self.archives.busy {
            lines.push(format!(
                "{would} the Mathlib archives, because `zan cache get` is running. Run `zan gc` again after it ends."
            ));
        }
        if self.archives.unlisted > 0 {
            lines.push(format!(
                "{would} {} ({}) that no project lists, because they are newer than {}. `zan gc --keep-days 0` removes them.",
                format::count(self.archives.unlisted, "Mathlib archive", "Mathlib archives"),
                format::bytes(self.archives.unlisted_bytes),
                format::count(u64::from(keep_days), "day", "days"),
            ));
        }
        if self.trees.busy > 0 {
            lines.push(format!(
                "{would} {}, because a `zan cache get` uses them.",
                format::count(self.trees.busy, "Mathlib build tree", "Mathlib build trees"),
            ));
        }
        if self.trees.unused > 0 {
            lines.push(format!(
                "{would} {} ({}) that no project links, because a `get` used them in the last {}. `zan gc --keep-days 0` removes them.",
                format::count(self.trees.unused, "Mathlib build tree", "Mathlib build trees"),
                format::bytes(self.trees.unused_bytes),
                format::count(u64::from(keep_days), "day", "days"),
            ));
        }
        if self.tools.busy > 0 {
            lines.push(format!(
                "{would} {}, because a process uses them.",
                format::count(self.tools.busy, "built tool", "built tools"),
            ));
        }
        if self.tools.unused > 0 {
            lines.push(format!(
                "{would} {} ({}) that `zan tool run` used in the last {}. `zan gc --keep-days 0` removes them.",
                format::count(self.tools.unused, "built tool", "built tools"),
                format::bytes(self.tools.unused_bytes),
                format::count(u64::from(keep_days), "day", "days"),
            ));
        }
        if self.lake.bytes > 0 {
            let old = if self.lake.old_bytes > 0 {
                format!(
                    ", and {} of it did not change in {}",
                    format::bytes(self.lake.old_bytes),
                    format::count(u64::from(keep_days), "day", "days")
                )
            } else {
                String::new()
            };
            lines.push(format!(
                "The Lake cache uses {}{old}. zan gc does not remove it, because zan cannot tell which project uses it.",
                format::bytes(self.lake.bytes)
            ));
        }
        if !verbose {
            return lines;
        }
        lines.push(format!(
            "Projects in the record of zan: {}, {} of them with a missing directory.",
            self.recorded, self.missing
        ));
        if self.archives.young > 0 {
            lines.push(format!(
                "{would} {} that are less than 1 hour old.",
                format::count(self.archives.young, "Mathlib archive", "Mathlib archives")
            ));
        }
        lines
    }
}

/// The last line of a real `zan gc`: what it removed and the bytes it
/// freed, or that it found nothing to remove.
fn report_done(out: &Output, removed: u64, pruned: &Pruned, data: &ProjectData, bytes: u64) {
    let mut parts = Vec::new();
    if removed > 0 {
        parts.push(format::count(removed, "toolchain", "toolchains"));
    }
    parts.extend(pruned_parts(pruned));
    parts.extend(data.parts());
    if parts.is_empty() {
        out.summary(&format!("Nothing to remove ({})", elapsed(out)));
    } else {
        out.summary(&format!(
            "Removed {}, freed {} in {}",
            join(&parts),
            format::bytes(bytes),
            elapsed(out)
        ));
    }
}

/// The bytes that the removal of each toolchain frees: the disk bytes of
/// its objects that the prune removed, and the bytes of its other files
/// (`own`, see [`zan_store::own_bytes`]). An object that two removed
/// toolchains use counts for the first one.
#[derive(Debug, Default)]
struct Freed {
    /// The bytes of each removal, in the order of [`Plan::removals`].
    each: Vec<u64>,
    /// The number of these objects.
    objects: u64,
}

/// Estimate the bytes that `zan gc` frees for `plan`, without a lock
/// and without a prune. `zan doctor` uses this. The estimate counts
/// each object of a removed toolchain once, if no kept toolchain uses
/// it.
pub(crate) fn estimate_freed(store: &Store, plan: &Plan) -> u64 {
    let mut seen: HashSet<(ObjectId, bool)> = HashSet::new();
    for id in receipt_trees(plan.kept()) {
        if let Ok(tree) = store.tree(&id) {
            seen.extend(tree.objects());
        }
    }
    let mut bytes = 0;
    for candidate in plan.removals() {
        let tree = candidate
            .receipt
            .as_ref()
            .and_then(|r| store.tree(&r.tree).ok());
        let Some(tree) = tree else {
            bytes += candidate.receipt.as_ref().map_or(0, |r| r.bytes);
            continue;
        };
        for (id, exec) in tree.objects() {
            if seen.insert((id, exec))
                && let Ok(meta) = fs::symlink_metadata(store.object_path(&id, exec))
            {
                bytes += zan_store::disk_bytes(&meta);
            }
        }
        bytes += zan_store::own_bytes(std::slice::from_ref(&candidate.path)).unwrap_or(0);
    }
    bytes
}

/// Split the bytes that the prune freed over the removed toolchains.
fn freed_bytes(trees: &[Option<Tree>], pruned: &Pruned, own: &[u64]) -> Freed {
    let mut seen: HashSet<(ObjectId, bool)> = HashSet::new();
    let mut freed = Freed::default();
    for (tree, own) in trees.iter().zip(own) {
        let mut bytes = *own;
        for key in tree.iter().flat_map(Tree::objects) {
            if seen.insert(key)
                && let Some(object_bytes) = pruned.removed.get(&key)
            {
                bytes += object_bytes;
                freed.objects += 1;
            }
        }
        freed.each.push(bytes);
    }
    freed
}

/// Write the plan of `zan gc --dry-run` to stdout, or as JSON events.
#[allow(
    clippy::too_many_arguments,
    reason = "each argument is one part of the plan"
)]
fn report_plan(
    cx: &Context,
    out: &Output,
    plan: &Plan,
    freed: &Freed,
    keep_days: u32,
    pruned: &Pruned,
    data: &ProjectData,
    verbose: bool,
) {
    let removals: Vec<(&Candidate, u64)> = plan.removals().zip(freed.each.clone()).collect();
    let toolchain_bytes: u64 = freed.each.iter().sum();
    let other_objects = pruned.objects.saturating_sub(freed.objects);
    let other_bytes = pruned.bytes().saturating_sub(toolchain_bytes);
    if out.mode() == Mode::Json {
        for (candidate, bytes) in &removals {
            out.event(
                &toolchain_event(cx, out, candidate, keep_days, Some(*bytes))
                    .field("action", "remove"),
            );
        }
        for candidate in plan.kept() {
            out.event(
                &toolchain_event(cx, out, candidate, keep_days, None).field("action", "keep"),
            );
        }
        for toolchain in &plan.external {
            out.event(
                &Event::new("gc.toolchain", out.elapsed_ms())
                    .field("name", toolchain.name.as_str())
                    .field("path", toolchain.path.display().to_string())
                    .field("action", "external"),
            );
        }
        out.done(
            &data.fields(
                pruned_event("gc.plan", out, pruned)
                    .field("object_trees", pruned.trees)
                    .field("toolchains", removals.len() as u64)
                    .field("toolchain_bytes", toolchain_bytes),
            ),
        );
        return;
    }

    let mut lines = Vec::new();
    let width = plan
        .toolchains
        .iter()
        .map(|c| c.name.len())
        .max()
        .unwrap_or(0);
    if removals.is_empty() {
        lines.push("No toolchain to remove.".to_owned());
    } else {
        lines.push(format!(
            "Would remove {}, freeing {}:",
            format::count(removals.len() as u64, "toolchain", "toolchains"),
            format::bytes(toolchain_bytes)
        ));
        for (candidate, bytes) in &removals {
            lines.push(format!(
                "  {:width$}  {:>9}   {}",
                candidate.name,
                format::bytes(*bytes),
                reason(cx, candidate, keep_days)
            ));
        }
    }
    let kept: Vec<&Candidate> = plan.kept().collect();
    if !kept.is_empty() {
        lines.push("Keeping:".to_owned());
        for candidate in kept {
            lines.push(format!(
                "  {:width$}  {}",
                candidate.name,
                reason(cx, candidate, keep_days)
            ));
        }
    }
    if !plan.external.is_empty() {
        let names: Vec<&str> = plan.external.iter().map(|t| t.name.as_str()).collect();
        lines.push(format!(
            "External (elan, never removed by zan): {}",
            names.join(", ")
        ));
    }
    lines.push(other_data_line(pruned, other_objects, other_bytes));
    let parts = data.parts();
    if !parts.is_empty() {
        lines.push(format!(
            "Would also remove {} that no project uses ({})",
            join(&parts),
            format::bytes(data.bytes())
        ));
    }
    lines.extend(young_line(pruned, "zan gc", true));
    if verbose {
        lines.extend(kept_counts(pruned));
        lines.extend(busy_line(pruned, true));
    }
    lines.extend(data.lines(keep_days, true, verbose));
    let mut stdout = io::stdout().lock();
    for line in lines {
        let _ = writeln!(stdout, "{line}");
    }
}

/// Why `zan gc` removes or keeps a toolchain, for a person.
fn reason(cx: &Context, candidate: &Candidate, keep_days: u32) -> String {
    let unused = match candidate.unused_days {
        Some(1) => "unused for 1 day".to_owned(),
        Some(days) => format!("unused for {days} days"),
        None => "never used".to_owned(),
    };
    match &candidate.decision {
        Decision::Remove => unused,
        Decision::Recent => format!("{unused} (< {keep_days})"),
        Decision::InUse(users) => {
            let users: Vec<String> = users.iter().map(|kind| user(cx, kind)).collect();
            format!("used by {}", users.join(", "))
        }
    }
}

/// The line of a dry run about the store data that no toolchain uses:
/// `other_objects` objects of `other_bytes` bytes, and the rest of
/// `pruned`.
fn other_data_line(pruned: &Pruned, other_objects: u64, other_bytes: u64) -> String {
    let mut parts = Vec::new();
    if other_objects > 0 {
        parts.push(format::count(other_objects, "object", "objects"));
    }
    let rest = Pruned {
        objects: 0,
        ..pruned.clone()
    };
    parts.extend(pruned_parts(&rest));
    if parts.is_empty() {
        "No other store data to remove.".to_owned()
    } else {
        format!(
            "Would also remove {} that no toolchain uses ({})",
            join(&parts),
            format::bytes(other_bytes)
        )
    }
}

/// A root, for a person.
fn user(cx: &Context, kind: &RootKind) -> String {
    match kind {
        RootKind::Argument => "--toolchain".to_owned(),
        RootKind::Environment(var) => (*var).to_owned(),
        RootKind::Default(Owner::Zan) => "the zan default".to_owned(),
        RootKind::Default(Owner::Elan) => "the elan default".to_owned(),
        RootKind::Override {
            dir,
            owner: Owner::Zan,
        } => format!("the override for {}", show(cx, dir)),
        RootKind::Override {
            dir,
            owner: Owner::Elan,
        } => format!("the elan override for {}", show(cx, dir)),
        RootKind::Current(path) => format!("the current directory ({})", show(cx, path)),
        RootKind::Project(dir) => show(cx, dir),
        RootKind::MissingProject(dir) => format!("{} (directory missing)", show(cx, dir)),
        RootKind::Link(link) => format!("the elan link {}", show(cx, link)),
    }
}

/// The `gc.toolchain` event of a toolchain.
fn toolchain_event(
    cx: &Context,
    out: &Output,
    candidate: &Candidate,
    keep_days: u32,
    bytes: Option<u64>,
) -> Event {
    let (reason_kind, users) = match &candidate.decision {
        Decision::Remove => ("unused", Vec::new()),
        Decision::Recent => ("recent", Vec::new()),
        Decision::InUse(users) => ("in-use", users.iter().map(|k| user(cx, k)).collect()),
    };
    let mut event = Event::new("gc.toolchain", out.elapsed_ms())
        .field("name", candidate.name.as_str())
        .field("path", candidate.path.display().to_string())
        .field("reason", reason_kind)
        .field("users", users)
        .field("keep_days", keep_days);
    if let Some(days) = candidate.unused_days {
        event = event.field("unused_days", days);
    }
    if let Some(bytes) = bytes {
        event = event.field("bytes", bytes);
    }
    event
}

/// An event with the counts of a prune. `young_until_ms` is the time in
/// milliseconds after the Unix epoch when the young data gets old, or
/// `null` if nothing is young.
fn pruned_event(kind: &str, out: &Output, pruned: &Pruned) -> Event {
    let until = pruned.young_until.map(|time| {
        time.duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    });
    Event::new(kind, out.elapsed_ms())
        .field("objects", pruned.objects)
        .field("trees", pruned.trees)
        .field("tmp", pruned.tmp)
        .field("compiled", pruned.compiled)
        .field("buckets", pruned.buckets.clone())
        .field("bytes", pruned.bytes())
        .field("linked", pruned.linked)
        .field("young", pruned.young)
        .field("young_bytes", pruned.young_bytes)
        .field("young_until_ms", until)
        .field("busy", pruned.busy.len())
}

/// Write the lines about the data that a prune kept: the young data, and
/// with `-v` the counts.
fn report_kept(out: &Output, global: &GlobalArgs, pruned: &Pruned, command: &str, dry_run: bool) {
    if let Some(line) = young_line(pruned, command, dry_run) {
        out.summary(&line);
    }
    if global.verbose > 0 {
        for line in kept_counts(pruned)
            .into_iter()
            .chain(busy_line(pruned, dry_run))
        {
            out.summary(&line);
        }
    }
}

/// The line about the data that a prune keeps because it is new, for
/// example "Kept 3 GiB of data that is less than 1 hour old. Run `zan gc`
/// again after 09:58 to remove it." A running install can own such data,
/// so the prune keeps it for the grace period. `None` if nothing is young.
fn young_line(pruned: &Pruned, command: &str, dry_run: bool) -> Option<String> {
    let until = pruned.young_until?;
    let hours = zan_store::GRACE.as_secs() / 3600;
    let age = if zan_store::GRACE.as_secs().is_multiple_of(3600) {
        format::count(hours, "hour", "hours")
    } else {
        format::count(zan_store::GRACE.as_secs().div_ceil(60), "minute", "minutes")
    };
    let bytes = format::bytes(pruned.young_bytes);
    let at = crate::clock::minute_after(until);
    Some(if dry_run {
        format!(
            "Would keep {bytes} of data that is less than {age} old. Run `{command}` after {at} to remove it."
        )
    } else {
        format!(
            "Kept {bytes} of data that is less than {age} old. Run `{command}` again after {at} to remove it."
        )
    })
}

/// The counts of the objects and trees that a prune keeps although no
/// toolchain uses them, for `-v`. `None` if there are none.
fn kept_counts(pruned: &Pruned) -> Option<String> {
    if pruned.young == 0 && pruned.linked == 0 {
        return None;
    }
    Some(format!(
        "Young objects and trees: {}. Objects with another hard link or a clone, for example in a project: {}.",
        format::thousands(pruned.young),
        format::thousands(pruned.linked)
    ))
}

/// The line about the temporary files that another process still had open
/// on Windows, for `-v`, for example "Kept 2 temporary files that another
/// process still has open. The next prune tries again." `None` if there
/// are none.
fn busy_line(pruned: &Pruned, dry_run: bool) -> Option<String> {
    if pruned.busy.is_empty() {
        return None;
    }
    let files = format::count(
        pruned.busy.len() as u64,
        "temporary file",
        "temporary files",
    );
    Some(if dry_run {
        format!("Would keep {files} that another process still has open.")
    } else {
        format!("Kept {files} that another process still has open. The next prune tries again.")
    })
}

/// The parts of a prune for a summary line, for example `3 trees`.
fn pruned_parts(pruned: &Pruned) -> Vec<String> {
    let mut parts = Vec::new();
    if pruned.objects > 0 {
        parts.push(format::count(pruned.objects, "object", "objects"));
    }
    if pruned.trees > 0 {
        parts.push(format::count(pruned.trees, "tree", "trees"));
    }
    if pruned.tmp > 0 {
        parts.push(format::count(
            pruned.tmp,
            "temporary entry",
            "temporary entries",
        ));
    }
    if pruned.compiled > 0 {
        parts.push(format::count(
            pruned.compiled,
            "compiled object",
            "compiled objects",
        ));
    }
    if !pruned.buckets.is_empty() {
        parts.push(format!(
            "{} ({})",
            format::count(pruned.buckets.len() as u64, "old bucket", "old buckets"),
            pruned.buckets.join(", ")
        ));
    }
    parts
}

/// Join parts as `a, b and c`.
fn join(parts: &[String]) -> String {
    match parts {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// The trees of the toolchains in a list.
fn receipt_trees<'a>(candidates: impl Iterator<Item = &'a Candidate>) -> Vec<TreeId> {
    candidates
        .filter_map(|c| c.receipt.as_ref().map(|r| r.tree))
        .collect()
}

/// The trees of the installed toolchains of zan.
fn installed_trees(dirs: &Dirs) -> Result<Vec<TreeId>, Diagnostic> {
    Ok(zan_toolchain::installed(dirs)
        .map_err(|e| e.to_diagnostic())?
        .into_iter()
        .filter(|t| t.source == zan_toolchain::Source::Zan)
        .filter_map(|t| t.receipt.map(|r| r.tree))
        .collect())
}

/// Open the store and take its lock. If the store does not exist, tell the
/// user that there is nothing to remove and give `None`.
fn open_and_lock(cx: &Context, out: &Output) -> Result<Option<(Store, StoreLock)>, Diagnostic> {
    let Some(store) = Store::open_existing(&cx.dirs.cache).map_err(|e| e.to_diagnostic())? else {
        out.event(
            &Event::new("cache.missing", out.elapsed_ms())
                .field("path", cx.dirs.cache.display().to_string()),
        );
        out.summary(&format!(
            "Nothing to remove: {} does not exist",
            show(cx, &cx.dirs.cache)
        ));
        return Ok(None);
    };
    let lock = store
        .lock(|pid| {
            let who = pid.map_or_else(|| "another process".to_owned(), |p| format!("process {p}"));
            out.summary(&format!("Waiting for {who} to finish with the store"));
        })
        .map_err(|e| e.to_diagnostic())?;
    Ok(Some((store, lock)))
}

/// A path for a person: relative to the current directory, or with `~`.
fn show(cx: &Context, path: &Path) -> String {
    let home = home();
    display_path(path, Some(&cx.cwd), home.as_deref())
}

fn home() -> Option<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn elapsed(out: &Output) -> String {
    format::duration(Duration::from_millis(out.elapsed_ms()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_bucket_has_a_label() {
        for bucket in zan_store::BUCKETS {
            let label = bucket_label(bucket, 1, 1);
            assert!(!label.starts_with(bucket), "{label}");
        }
    }

    #[test]
    fn prune_for_ci_clears_only_known_buckets() {
        for bucket in CI_BUCKETS {
            assert!(zan_store::BUCKETS.contains(&bucket), "{bucket}");
        }
    }
}
