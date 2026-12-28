//! The checks of the toolchains, the store, the link mode and the project.

use std::collections::{BTreeSet, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use zan_errors::Code;
use zan_fs::LinkMode;
use zan_manifest::{Manifest, PackageEntry};
use zan_output::format;
use zan_store::{ObjectId, TMP, TMP_AGE, Tree};
use zan_toolchain::{GcRequest, InstalledToolchain, KEEP_DAYS, Source, projects};
use zan_version::ToolchainName;

use super::{Check, Doctor};
use crate::active;

/// The number of objects that a check without `--deep` re-hashes.
const SAMPLE: usize = 1000;

/// Less free space than this is a warning. A Mathlib project needs about
/// 5 GiB for the cache and one toolchain.
const LOW_DISK: u64 = 5 << 30;

/// The trees of the installed toolchains, the active one and the unused
/// ones. The result has the changed source files of Lean, for [`store`].
pub(super) fn toolchains(d: &mut Doctor<'_>) -> Changed {
    let mut changed = Changed::default();
    let Some(cx) = &d.cx else {
        return changed;
    };
    let list = match zan_toolchain::installed(&cx.dirs) {
        Ok(list) => list,
        Err(e) => {
            d.push(Check::fail(
                "toolchains",
                "list",
                e.to_diagnostic().message(),
            ));
            return changed;
        }
    };
    let mut checks = Vec::new();
    let mut count = 0;
    let mut bytes = 0;
    for toolchain in list.iter().filter(|t| t.source == Source::Zan) {
        count += 1;
        let problem = match (&toolchain.receipt, &d.store) {
            (None, _) => Some("it has no receipt".to_owned()),
            (Some(_), None) => Some("the store does not exist".to_owned()),
            (Some(receipt), Some(store)) => {
                bytes += receipt.bytes;
                match store.tree(&receipt.tree) {
                    Ok(tree) => {
                        changed.add(toolchain, &tree);
                        None
                    }
                    Err(e) => Some(e.to_diagnostic().message().to_owned()),
                }
            }
        };
        if cfg!(target_os = "macos") {
            checks.extend(hard_links(d, &toolchain.name, &toolchain.path));
        }
        if let Some(problem) = problem {
            let name = &toolchain.name;
            checks.push(
                Check::fail("toolchains", "verify", format!("{name}: {problem}")).fix(format!(
                    "`zan toolchain uninstall {name}`, then `zan toolchain install {name}`"
                )),
            );
        }
    }
    checks.extend(changed.check(d));
    let elan = list.iter().filter(|t| t.source == Source::Elan).count();
    let mut detail = if count == 0 {
        "no toolchains of zan".to_owned()
    } else if checks.is_empty() {
        format!(
            "{count} installed, all trees valid ({})",
            format::bytes(bytes)
        )
    } else {
        format!(
            "{count} installed, {}",
            format::count(checks.len() as u64, "problem", "problems")
        )
    };
    if elan > 0 {
        let _ = write!(detail, ", {elan} of elan");
    }
    d.push(Check::ok("toolchains", "installed", detail));
    d.checks.extend(checks);
    active_toolchain(d);
    unused(d);
    changed
}

/// The toolchains in which an editor changed source files of Lean.
#[derive(Default)]
pub(super) struct Changed {
    names: Vec<String>,
    files: Vec<PathBuf>,
    objects: HashSet<ObjectId>,
}

impl Changed {
    fn add(&mut self, toolchain: &InstalledToolchain, tree: &Tree) {
        let found = zan_toolchain::changed_sources(&toolchain.path, tree);
        if found.is_empty() {
            return;
        }
        self.names.push(toolchain.name.clone());
        for file in found {
            self.files.push(file.path);
            self.objects.insert(file.object);
        }
    }

    /// The command that puts the right files back. A change in one toolchain
    /// is also in each other toolchain with the same file, so the command
    /// names all of them.
    fn fix(&self) -> String {
        format!("`zan toolchain install {}`", self.names.join(" "))
    }

    fn check(&self, d: &Doctor<'_>) -> Option<Check> {
        let first = self.files.first()?;
        let what = match self.files.len() {
            1 => format!("a source file of Lean changed: {}", d.show(first)),
            count => format!(
                "{count} source files of Lean changed, for example {}",
                d.show(first)
            ),
        };
        let names = self.names.join(", ");
        Some(
            Check::warn("toolchains", "sources", format!("{names}: {what}"))
                .fix(format!("{} puts the right content back", self.fix())),
        )
    }
}

/// A warning for a toolchain whose programs or libraries are hard links
/// of store objects, as an older zan installed them on macOS. dyld can
/// then look for the libraries next to the object, and `lake` fails with
/// `Library not loaded`.
fn hard_links(d: &Doctor<'_>, name: &str, dir: &Path) -> Option<Check> {
    let files = zan_toolchain::hard_linked(dir);
    let first = files.first()?;
    let lake = dir.join("bin").join("lake");
    // The proxy repairs the toolchain when the program that it runs is a
    // hard link.
    let fix = if files.contains(&lake) {
        format!("run `lake +{name} --version` one time, which replaces the hard links")
    } else {
        format!("`zan toolchain uninstall {name}`, then `zan toolchain install {name}`")
    };
    let what = match files.len() {
        1 => format!("{} is a hard link of a store file", d.show(first)),
        count => format!(
            "{count} programs and libraries are hard links of store files, for example {}",
            d.show(first)
        ),
    };
    Some(
        Check::warn(
            "toolchains",
            "links",
            format!("{name}: {what}, so `lake` can fail with `Library not loaded`"),
        )
        .fix(fix),
    )
}

/// The active toolchain and why.
fn active_toolchain(d: &mut Doctor<'_>) {
    let (Some(cx), Some(settings)) = (&d.cx, &d.settings) else {
        return;
    };
    let check = match active::find(cx, d.global.toolchain.as_deref(), settings) {
        Ok(found) => {
            let why = active::why(&found.resolution.active.reason, cx);
            let name = found.name.to_string();
            if found.location.is_some() {
                Check::ok("toolchains", "active", format!("{name} is active, {why}"))
            } else {
                Check::warn(
                    "toolchains",
                    "active",
                    format!("{name} is active, {why}, but it is not installed"),
                )
                .fix(format!("`zan toolchain install {name}`"))
            }
        }
        Err(e) => {
            let fix = e.hints().first().map_or_else(
                || "`zan toolchain default stable`".to_owned(),
                |hint| lower_first(hint),
            );
            Check::warn("toolchains", "active", e.message()).fix(fix)
        }
    };
    d.push(check);
}

/// A hint as a fix line: the hints start with a capital letter, the fix
/// lines do not.
fn lower_first(hint: &str) -> String {
    let mut chars = hint.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_lowercase().chain(chars).collect()
    })
}

/// The toolchains that `zan gc` would remove.
fn unused(d: &mut Doctor<'_>) {
    let (Some(cx), Some(settings)) = (&d.cx, &d.settings) else {
        return;
    };
    let zan_toolchain = std::env::var("ZAN_TOOLCHAIN").ok();
    let elan_toolchain = std::env::var("ELAN_TOOLCHAIN").ok();
    let now = SystemTime::now();
    // Without the record of projects, `zan gc` removes nothing.
    let projects = match &cx.home {
        Some(home) => match projects::load(home, GcRequest::days(KEEP_DAYS), now) {
            Ok(projects) => projects,
            Err(e) => {
                let diagnostic = e.to_diagnostic();
                d.push(
                    Check::warn(
                        "store",
                        "projects",
                        format!(
                            "{}; `zan gc` removes nothing until zan can read it",
                            diagnostic.message()
                        ),
                    )
                    .fix(
                        "correct the file, or remove it and the directory `projects-used` next to it; zan records each project again when you next use it",
                    )
                    .code(diagnostic.code()),
                );
                return;
            }
        },
        None => Vec::new(),
    };
    let request = GcRequest {
        argument: d.global.toolchain.as_deref(),
        zan_toolchain: zan_toolchain.as_deref(),
        elan_toolchain: elan_toolchain.as_deref(),
        cwd: &cx.cwd,
        keep: GcRequest::days(KEEP_DAYS),
        now,
        offline: cx.offline,
        projects: &projects,
    };
    // Only `--network` makes requests. So for `<origin>:lean-toolchain`, the
    // toolchain of the last use of the project counts.
    let read_file = |origin: &str| Err(cx.no_channel_file(origin));
    let plan = match zan_toolchain::plan(&cx.dirs, settings, cx.channels(&read_file), &request) {
        Ok(plan) => plan,
        Err(e) => {
            let diagnostic = e.to_diagnostic();
            let message = format!(
                "zan cannot tell which toolchains are in use, and `zan gc` removes nothing: {}",
                diagnostic.message()
            );
            d.push(Check::warn("toolchains", "unused", message).code(diagnostic.code()));
            return;
        }
    };
    let names: Vec<String> = plan
        .removals()
        .map(|c| match c.unused_days {
            Some(days) => format!("{} unused for {days} days", c.name),
            None => format!("{} unused for more than {KEEP_DAYS} days", c.name),
        })
        .collect();
    if names.is_empty() {
        return;
    }
    let freed: u64 = match &d.store {
        Some(store) => crate::maintain::estimate_freed(store, &plan),
        None => 0,
    };
    d.push(
        Check::warn("toolchains", "unused", names.join(", "))
            .fix(format!("`zan gc` frees {}", format::bytes(freed))),
    );
}

/// The layout of the store, `tmp/`, a sample of objects and the free disk.
pub(super) fn store(d: &mut Doctor<'_>, changed: &Changed) {
    let Some(cx) = &d.cx else {
        return;
    };
    let root = cx.dirs.cache.clone();
    let Some(store) = &d.store else {
        if !root.exists() {
            let detail = format!("{} is not created yet", d.show(&root));
            d.push(Check::ok("store", "root", detail));
        }
        return;
    };
    let mut checks = Vec::new();
    let unknown = unknown_entries(&root);
    if !unknown.is_empty() {
        checks.push(
            Check::warn(
                "store",
                "buckets",
                format!(
                    "{} in the store are not known to zan {}; a newer zan can have made them",
                    unknown.join(", "),
                    crate::VERSION
                ),
            )
            .fix(update_fix(d.receipt.is_some())),
        );
    }
    let old = old_tmp_entries(&root.join(TMP));
    if old > 0 {
        checks.push(
            Check::warn(
                "store",
                "tmp",
                format!(
                    "{} in tmp/ older than 24 hours",
                    format::count(old, "entry", "entries")
                ),
            )
            .fix("`zan cache prune`"),
        );
    }
    let objects = toolchain_objects(d, store);
    let (checked, corrupt) = rehash(store, &objects, d.args.deep);
    let size = zan_store::disk_usage(&root).map_or(0, |u| u.bytes);
    let mut detail = format!("{}, {}", d.show(&root), format::bytes(size));
    if corrupt.is_empty() {
        let _ = write!(
            detail,
            ", {} re-hashed, all valid",
            format::count(checked, "object", "objects")
        );
    } else {
        checks.push(corrupt_objects(d, checked, &corrupt, changed));
    }
    #[cfg(unix)]
    if d.args.deep {
        package_trees(store, &mut detail, &mut checks);
    }
    if d.args.deep {
        package_packs(d, store, &mut detail, &mut checks);
    }
    match super::system::free_bytes(&root) {
        Some(free) if free < LOW_DISK => checks.push(
            Check::warn(
                "store",
                "disk",
                format!(
                    "{} free on the disk of the store; a Mathlib project needs about 5 GiB",
                    format::bytes(free)
                ),
            )
            .fix("free disk space, or set ZAN_CACHE_DIR to a directory on a larger disk"),
        ),
        Some(free) => {
            let _ = write!(detail, ", {} free", format::bytes(free));
        }
        None => {}
    }
    d.push(Check::ok("store", "root", detail));
    d.checks.extend(checks);
}

/// The check for the `corrupt` objects of `checked` re-hashed ones.
fn corrupt_objects(d: &Doctor<'_>, checked: u64, corrupt: &[Corrupt], changed: &Changed) -> Check {
    let fix = if corrupt.iter().all(|c| changed.objects.contains(&c.object)) {
        changed.fix()
    } else {
        let names: BTreeSet<&str> = corrupt.iter().map(|c| c.toolchain.as_str()).collect();
        let names: Vec<&str> = names.into_iter().collect();
        format!(
            "delete the corrupt objects, then run `zan toolchain uninstall` and `zan toolchain install` for {}",
            names.join(", ")
        )
    };
    Check::fail(
        "store",
        "objects",
        format!(
            "{} of {checked} re-hashed objects are corrupt, for example {}",
            corrupt.len(),
            d.show(&corrupt[0].path)
        ),
    )
    .fix(fix)
}

/// Hashes each file of the package trees in the store (`--deep` only).
/// A damaged tree is only a copy of git objects. The check changes
/// nothing: the fix names each damaged tree directory to delete, and the
/// next checkout of its revision makes it again.
#[cfg(unix)]
fn package_trees(store: &zan_store::Store, detail: &mut String, checks: &mut Vec<Check>) {
    match zan_git::verify_trees(store) {
        Ok(found) if !found.damaged.is_empty() => {
            let dirs: Vec<String> = found
                .damaged
                .iter()
                .map(|dir| dir.display().to_string())
                .collect();
            checks.push(
                Check::fail(
                    "store",
                    "trees",
                    format!(
                        "{} of {} package trees have damaged files",
                        dirs.len(),
                        found.trees
                    ),
                )
                .fix(format!(
                    "delete {} {}; the next checkout of each revision makes its tree again",
                    if dirs.len() == 1 {
                        "the directory"
                    } else {
                        "the directories"
                    },
                    dirs.join(", ")
                )),
            );
        }
        Ok(found) => {
            if found.trees > 0 {
                let _ = write!(
                    detail,
                    ", {} re-hashed, all valid",
                    format::count(found.trees, "package tree", "package trees")
                );
            }
        }
        Err(e) => checks.push(Check::warn(
            "store",
            "trees",
            format!("could not check the package trees: {e}"),
        )),
    }
}

/// Hashes each pack of a package revision in the store (`--deep` only)
/// and compares it with the checksum at its end. This finds bytes that
/// changed on the disk, not a pack that git wrote wrong. As each check of
/// `zan doctor`, it changes nothing and names the files to delete.
fn package_packs(
    d: &Doctor<'_>,
    store: &zan_store::Store,
    detail: &mut String,
    checks: &mut Vec<Check>,
) {
    let found = match zan_git::verify_packs(store) {
        Ok(found) => found,
        Err(e) => {
            checks.push(Check::warn(
                "store",
                "packs",
                format!("could not check the package packs: {e}"),
            ));
            return;
        }
    };
    if found.damaged.is_empty() && found.packs > 0 {
        let _ = write!(
            detail,
            ", {} checked, all valid",
            format::count(found.packs, "package pack", "package packs")
        );
    }
    if !found.damaged.is_empty() {
        checks.push(damaged_packs(d, &found));
    }
    if !found.unreadable.is_empty() {
        let list: Vec<String> = found
            .unreadable
            .iter()
            .map(|u| format!("{} ({})", d.show(&u.path), u.error))
            .collect();
        checks.push(
            Check::warn(
                "store",
                "packs",
                format!(
                    "could not read {}: {}",
                    format::count(
                        u64::try_from(list.len()).unwrap_or(u64::MAX),
                        "package pack",
                        "package packs"
                    ),
                    list.join(", ")
                ),
            )
            .fix("check the disk of the store; if a pack stays unreadable, delete it with its .idx and .tags files, then run `zan sync`"),
        );
    }
}

/// The fail for the packs whose bytes changed, with each file to delete
/// and each package that has a damaged pack as a hard link.
fn damaged_packs(d: &Doctor<'_>, found: &zan_git::VerifiedPacks) -> Check {
    let damaged = &found.damaged;
    let revs: Vec<&str> = damaged.iter().map(|p| p.rev.as_str()).collect();
    let mut text = format!(
        "{} of {} package packs have changed bytes: {}",
        damaged.len(),
        found.packs,
        revs.join(", ")
    );
    let files: Vec<String> = damaged.iter().map(|p| d.show(&p.path)).collect();
    let mut fix = format!(
        "delete {} with the .idx and .tags files of the same name",
        files.join(", ")
    );
    let linked: Vec<&zan_git::DamagedPack> = damaged.iter().filter(|p| p.linked).collect();
    if !linked.is_empty() {
        let packages = linking_packages(d, &linked);
        if packages.is_empty() {
            let revs: Vec<&str> = linked.iter().map(|p| p.rev.as_str()).collect();
            let _ = write!(
                text,
                "; packages that zan has no record of have the pack of {} as a hard link",
                revs.join(", ")
            );
            fix.push_str(", remove each package at these revisions from `.lake/packages` (save your own changes in each package first)");
        } else {
            let dirs: Vec<String> = packages.iter().map(|p| d.show(p)).collect();
            let _ = write!(
                text,
                "; these packages have a damaged pack as a hard link: {}",
                dirs.join(", ")
            );
            let _ = write!(
                fix,
                ", remove {} (save your own changes in each package first)",
                dirs.join(", ")
            );
        }
    }
    fix.push_str(", then run `zan sync` in each project");
    Check::fail("store", "packs", text).fix(fix)
}

/// The package directories in the projects of the record whose pack is
/// one of the files of `linked`. A package has its packs in
/// `.git/objects/pack/`.
fn linking_packages(d: &Doctor<'_>, linked: &[&zan_git::DamagedPack]) -> Vec<PathBuf> {
    let ids: HashSet<(u64, u64)> = linked.iter().filter_map(|p| p.file_id).collect();
    let Some(home) = d.cx.as_ref().and_then(|cx| cx.home.as_ref()) else {
        return Vec::new();
    };
    if ids.is_empty() {
        return Vec::new();
    }
    let projects =
        projects::load(home, GcRequest::days(KEEP_DAYS), SystemTime::now()).unwrap_or_default();
    let mut found = Vec::new();
    for project in projects {
        let Ok(packages) = fs::read_dir(project.path.join(".lake").join("packages")) else {
            continue;
        };
        for package in packages.flatten() {
            let dir = package.path().join(".git").join("objects").join("pack");
            let Ok(packs) = fs::read_dir(&dir) else {
                continue;
            };
            let linked = packs.flatten().any(|pack| {
                fs::symlink_metadata(pack.path())
                    .ok()
                    .and_then(|m| file_id(&m))
                    .is_some_and(|id| ids.contains(&id))
            });
            if linked {
                found.push(package.path());
            }
        }
    }
    found.sort();
    found
}

/// The device and the inode of a file. Other systems than Unix give no
/// link count, so no pack is linked there.
#[cfg(unix)]
#[allow(clippy::unnecessary_wraps, reason = "other systems give None")]
fn file_id(meta: &fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn file_id(_meta: &fs::Metadata) -> Option<(u64, u64)> {
    None
}

/// How to get a newer zan. Only an install with a receipt can update
/// itself. Without a receipt, a package manager, a container image or a
/// manual download put zan there, and that tool updates it.
fn update_fix(receipt: bool) -> &'static str {
    if receipt {
        "`zan self update`"
    } else {
        "update zan with the tool that installed it"
    }
}

/// The names at the top of the store that this zan does not know.
fn unknown_entries(root: &Path) -> Vec<String> {
    let Ok(dir) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut names: Vec<String> = dir
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| {
            !zan_store::BUCKETS.contains(&name.as_str())
                && !zan_store::MARKERS.contains(&name.as_str())
        })
        .collect();
    names.sort();
    names
}

/// The number of entries in `tmp/` that `zan cache prune` removes.
fn old_tmp_entries(tmp: &Path) -> u64 {
    let Ok(dir) = fs::read_dir(tmp) else {
        return 0;
    };
    let now = SystemTime::now();
    let old = dir
        .filter_map(Result::ok)
        .filter_map(|e| e.metadata().ok()?.modified().ok())
        .filter(|time| now.duration_since(*time).is_ok_and(|age| age > TMP_AGE))
        .count();
    u64::try_from(old).unwrap_or(u64::MAX)
}

/// The objects of the installed toolchains of zan, each one time, with the
/// name of the first toolchain that uses it.
fn toolchain_objects(d: &Doctor<'_>, store: &zan_store::Store) -> Vec<(ObjectId, bool, String)> {
    let Some(cx) = &d.cx else {
        return Vec::new();
    };
    let mut list = zan_toolchain::installed(&cx.dirs).unwrap_or_default();
    list.sort_by(|a, b| a.name.cmp(&b.name));
    let mut seen = HashSet::new();
    let mut objects = Vec::new();
    for toolchain in list {
        let Some(tree) = toolchain
            .receipt
            .as_ref()
            .and_then(|r| store.tree(&r.tree).ok())
        else {
            continue;
        };
        for (id, exec) in tree.objects() {
            if seen.insert((id, exec)) {
                objects.push((id, exec, toolchain.name.clone()));
            }
        }
    }
    objects
}

/// An object with a wrong content.
struct Corrupt {
    object: ObjectId,
    path: PathBuf,
    /// The name of a toolchain that uses the object.
    toolchain: String,
}

/// Re-hash a sample of `objects`, or all of them with `deep`. Gives the
/// number of objects that zan read and the corrupt ones.
fn rehash(
    store: &zan_store::Store,
    objects: &[(ObjectId, bool, String)],
    deep: bool,
) -> (u64, Vec<Corrupt>) {
    let step = if deep {
        1
    } else {
        objects.len().div_ceil(SAMPLE).max(1)
    };
    let mut checked = 0;
    let mut corrupt = Vec::new();
    for (id, exec, name) in objects.iter().step_by(step) {
        checked += 1;
        if store.verify_object(id, *exec).is_err() {
            corrupt.push(Corrupt {
                object: *id,
                path: store.object_path(id, *exec),
                toolchain: name.clone(),
            });
        }
    }
    (checked, corrupt)
}

/// Try clone, hardlink and copy from the store to the project.
pub(super) fn link_mode(d: &mut Doctor<'_>) {
    let Some(store) = &d.store else {
        return;
    };
    let tmp = store.root().join(TMP);
    let project = project_lake(d).filter(|dir| dir.is_dir());
    let target = project.clone().unwrap_or_else(|| tmp.clone());
    let works = match probe(&tmp, &target) {
        Ok(works) => works,
        // The store of another user, or of a container image.
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
            ) =>
        {
            let detail = format!(
                "you cannot write in the store {}, so zan uses only what is in it",
                d.show(store.root())
            );
            let check = Check::warn("link mode", "probe", detail);
            d.push(check.fix("if the store is yours, give your user write access to it"));
            return;
        }
        Err(e) => {
            d.push(Check::fail(
                "link mode",
                "probe",
                format!("cannot write in {}: {e}", d.show(&tmp)),
            ));
            return;
        }
    };
    let place = match &project {
        Some(dir) => format!("between the store and {}", d.show(dir)),
        None => "in the store".to_owned(),
    };
    d.push(link_check(&works, &place, cfg!(windows)));
}

/// The check for the link modes that work at `place`, the best mode first.
/// On Windows, no command of zan uses clones, so the check names the mode
/// that zan uses.
fn link_check(works: &[LinkMode], place: &str, windows: bool) -> Check {
    let clone = works.contains(&LinkMode::Clone);
    let used = works
        .iter()
        .find(|mode| !(windows && **mode == LinkMode::Clone));
    match used {
        Some(LinkMode::Clone) => Check::ok("link mode", "probe", format!("clone works {place}")),
        Some(LinkMode::Hardlink) => {
            let why = if clone {
                "the file system can clone files, but zan does not use this on Windows"
            } else {
                "clone does not work on this file system"
            };
            Check::ok(
                "link mode",
                "probe",
                format!("hardlink works {place}; {why}"),
            )
        }
        Some(LinkMode::Copy) => Check::warn(
            "link mode",
            "probe",
            format!("only copy works {place}, so each project uses more disk space"),
        )
        .fix(if clone {
            "keep the store and your projects on an NTFS disk, which has hard links"
        } else {
            "set ZAN_CACHE_DIR to a directory on the disk of your projects"
        })
        .code(Code::LinkFallback),
        None => Check::fail(
            "link mode",
            "probe",
            format!("zan cannot put a file of the store {place}"),
        ),
    }
}

/// The Lake directory of the project in the current directory.
fn project_lake(d: &Doctor<'_>) -> Option<PathBuf> {
    let cx = d.cx.as_ref()?;
    let root = zan_toolchain::project_root(&cx.cwd).ok()?;
    Some(root.join(zan_manifest::DEFAULT_LAKE_DIR))
}

/// The link modes that work from a file in `src_dir` to `dst_dir`.
fn probe(src_dir: &Path, dst_dir: &Path) -> io::Result<Vec<LinkMode>> {
    fs::create_dir_all(src_dir)?;
    let name = probe_name();
    let src = src_dir.join(format!("{name}.src"));
    fs::write(&src, b"zan doctor link probe\n")?;
    let mut works = Vec::new();
    for mode in LinkMode::ALL {
        let dst = dst_dir.join(format!("{name}.{}", mode.as_str()));
        if mode.link(&src, &dst).is_ok() {
            works.push(mode);
        }
        zan_fs::clean_file(&dst);
    }
    zan_fs::remove_file(&src)?;
    Ok(works)
}

/// A file name that no other zan uses at the same time.
fn probe_name() -> String {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    format!(".zan-doctor-{}-{nanos}", std::process::id())
}

/// The lakefile, the manifest, `lean-toolchain` and `.lake`.
pub(super) fn project(d: &mut Doctor<'_>) {
    let Some(cx) = &d.cx else {
        return;
    };
    let Ok(root) = zan_toolchain::project_root(&cx.cwd) else {
        let detail = format!("{} is not in a Lake project", d.show(&cx.cwd));
        d.push(Check::ok("project", "root", detail));
        return;
    };
    let mut parts = vec![if root.join("lakefile.lean").is_file() {
        "lakefile.lean".to_owned()
    } else {
        "lakefile.toml".to_owned()
    }];
    let mut checks = Vec::new();
    let manifest = manifest(&root, &mut parts, &mut checks);
    let mathlib = manifest
        .as_ref()
        .and_then(|m| {
            Some((
                m,
                m.packages
                    .iter()
                    .find(|p| p.name.to_string_unescaped() == "mathlib")?,
            ))
        })
        .map(|(m, entry)| package_dir(&root, m, entry));
    toolchain_file(&root, mathlib.as_deref(), &mut parts, &mut checks);
    let lake = root.join(
        manifest
            .as_ref()
            .map_or(zan_manifest::DEFAULT_LAKE_DIR, |m| m.lake_dir.as_str()),
    );
    if lake.is_dir()
        && let Err(e) = writable(&lake)
    {
        let fix = if cfg!(windows) {
            format!("give your user write access to {}", d.show(&lake))
        } else {
            format!("`sudo chown -R \"$(id -un)\" {}`", d.show(&lake))
        };
        checks.push(
            Check::fail(
                "project",
                "lake",
                format!("cannot write in {}: {e}", d.show(&lake)),
            )
            .fix(fix),
        );
    }
    let detail = format!("{}: {}", d.show(&root), parts.join(", "));
    d.push(Check::ok("project", "root", detail));
    d.checks.extend(checks);
}

/// The directory of the package `entry` of the project in `root`.
fn package_dir(root: &Path, manifest: &Manifest, entry: &PackageEntry) -> PathBuf {
    match &entry.source {
        zan_manifest::Source::Path { dir, .. } => root.join(dir),
        zan_manifest::Source::Git { .. } => {
            let packages = manifest
                .packages_dir
                .clone()
                .unwrap_or_else(|| format!("{}/packages", zan_manifest::DEFAULT_LAKE_DIR));
            root.join(packages).join(entry.name.to_string_unescaped())
        }
    }
}

/// Read `lake-manifest.json` with the package overrides, and check that the
/// packages are there.
fn manifest(root: &Path, parts: &mut Vec<String>, checks: &mut Vec<Check>) -> Option<Manifest> {
    let bytes = match fs::read(root.join(zan_manifest::DEFAULT_MANIFEST_FILE)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            parts.push("no lake-manifest.json yet".to_owned());
            return None;
        }
        Err(e) => {
            checks.push(Check::fail(
                "project",
                "manifest",
                format!("cannot read lake-manifest.json: {e}"),
            ));
            return None;
        }
    };
    let manifest = match zan_manifest::parse(&bytes) {
        Ok(manifest) => manifest,
        Err(e) => {
            let message = e.to_diagnostic("lake-manifest.json").message().to_owned();
            checks.push(
                Check::fail("project", "manifest", message)
                    .fix("`lake update` writes the manifest again"),
            );
            return None;
        }
    };
    // Copies of `zan vendor` and shared packages are not in the usual place.
    let manifest = fs::read(root.join(zan_manifest::OVERRIDES_FILE))
        .ok()
        .and_then(|bytes| manifest.with_overrides(&zan_manifest::parse(&bytes).ok()?))
        .unwrap_or(manifest);
    parts.push(format::count(
        u64::try_from(manifest.packages.len()).unwrap_or(u64::MAX),
        "package",
        "packages",
    ));
    let missing = |git: bool| -> Vec<String> {
        let packages = manifest.packages.iter();
        packages
            .filter(|p| matches!(p.source, zan_manifest::Source::Git { .. }) == git)
            .filter(|p| !package_dir(root, &manifest, p).is_dir())
            .map(|p| p.name.to_string_unescaped())
            .collect()
    };
    let clones = missing(true);
    if !clones.is_empty() {
        checks.push(
            Check::warn(
                "project",
                "packages",
                format!("not cloned yet: {}", clones.join(", ")),
            )
            .fix("`lake build` clones them"),
        );
    }
    let dirs = missing(false);
    if !dirs.is_empty() {
        checks.push(
            Check::warn(
                "project",
                "packages",
                format!("the directory is missing: {}", dirs.join(", ")),
            )
            .fix("put the directory back, or run `zan sync`"),
        );
    }
    Some(manifest)
}

/// Check that `lean-toolchain` names a version, and the version of Mathlib.
fn toolchain_file(
    root: &Path,
    mathlib: Option<&Path>,
    parts: &mut Vec<String>,
    checks: &mut Vec<Check>,
) {
    let Ok(text) = fs::read_to_string(root.join("lean-toolchain")) else {
        checks.push(
            Check::warn(
                "project",
                "toolchain",
                "no lean-toolchain, so the default toolchain builds the project",
            )
            .fix("`zan toolchain pin stable` writes the release that stable names today"),
        );
        return;
    };
    let name = text.trim();
    if let Ok(ToolchainName::Remote(remote)) = zan_toolchain::parse(name, root)
        && let Some(channel) = remote.channel
    {
        checks.push(
            Check::warn(
                "project",
                "toolchain",
                format!("lean-toolchain names the channel {channel}, not a version"),
            )
            .fix(format!(
                "`zan toolchain pin {channel}` writes the release that {channel} names today"
            )),
        );
        return;
    }
    parts.push(format!("toolchain {name}"));
    let Some(Ok(mathlib)) = mathlib.map(|dir| fs::read_to_string(dir.join("lean-toolchain")))
    else {
        return;
    };
    let mathlib = mathlib.trim();
    if mathlib == name {
        parts.push("the same as Mathlib".to_owned());
    } else {
        checks.push(
            Check::warn(
                "project",
                "toolchain",
                format!("the project uses {name}, but Mathlib uses {mathlib}"),
            )
            .fix(format!("`zan toolchain pin {mathlib}`")),
        );
    }
}

/// Make and delete a file in `dir`.
fn writable(dir: &Path) -> io::Result<()> {
    let path = dir.join(probe_name());
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    zan_fs::remove_file(&path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor::Status;

    #[test]
    fn a_hint_becomes_a_fix_line() {
        assert_eq!(
            lower_first("Run `zan toolchain default stable`"),
            "run `zan toolchain default stable`"
        );
        assert_eq!(lower_first(""), "");
    }

    #[test]
    fn the_link_mode_is_the_one_that_zan_uses() {
        let check = |works: &[LinkMode], windows| link_check(works, "in the store", windows);
        let all = check(&LinkMode::ALL, false);
        assert_eq!(all.detail, "clone works in the store");
        let all = check(&LinkMode::ALL, true);
        assert_eq!(all.status, Status::Ok);
        assert_eq!(
            all.detail,
            "hardlink works in the store; the file system can clone files, \
             but zan does not use this on Windows"
        );
        for windows in [false, true] {
            let ntfs = check(&[LinkMode::Hardlink, LinkMode::Copy], windows);
            assert_eq!(
                ntfs.detail,
                "hardlink works in the store; clone does not work on this file system"
            );
        }
        let no_links = check(&[LinkMode::Clone, LinkMode::Copy], true);
        assert_eq!(no_links.status, Status::Warn);
        assert!(no_links.fix.unwrap().contains("NTFS"));
        let copy = check(&[LinkMode::Copy], true);
        assert!(copy.fix.unwrap().contains("ZAN_CACHE_DIR"));
        assert_eq!(check(&[], true).status, Status::Fail);
    }

    #[test]
    fn unknown_entries_are_listed() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "objects-v1",
            "objects-v2",
            "lake-proxy-v1",
            "CACHEDIR.TAG",
            "VERSION",
            "notes",
        ] {
            fs::create_dir(dir.path().join(name)).unwrap();
        }
        assert_eq!(unknown_entries(dir.path()), ["notes", "objects-v2"]);
    }

    #[test]
    fn only_an_install_with_a_receipt_updates_itself() {
        assert_eq!(update_fix(true), "`zan self update`");
        assert!(!update_fix(false).contains("zan self"));
    }

    #[test]
    fn the_probe_leaves_no_files() {
        let dir = tempfile::tempdir().unwrap();
        let works = probe(&dir.path().join("tmp"), dir.path()).unwrap();
        assert!(works.contains(&LinkMode::Copy), "{works:?}");
        let left: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["tmp"]);
        assert_eq!(fs::read_dir(dir.path().join("tmp")).unwrap().count(), 0);
    }

    #[test]
    fn a_new_tmp_entry_is_not_old() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("staging")).unwrap();
        assert_eq!(old_tmp_entries(dir.path()), 0);
        assert_eq!(old_tmp_entries(&dir.path().join("none")), 0);
    }
}
