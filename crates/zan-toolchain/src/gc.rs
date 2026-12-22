//! Garbage collection of the toolchains of zan.
//!
//! A toolchain is in use if a root names it: the default of zan or elan, an
//! override of zan or elan, `ZAN_TOOLCHAIN`, `ELAN_TOOLCHAIN`, the
//! `--toolchain` argument, the file that chooses the toolchain of the
//! current directory, the `lean-toolchain` file of a project in the
//! record of zan (see [`crate::projects`]) or of a known project of elan,
//! the last toolchain of a recorded project whose directory is missing, or
//! a linked toolchain of elan that points to it. zan removes a
//! toolchain only if it is not in use and nobody used it in the last
//! `--keep-days` days.
//!
//! zan records the last use of a toolchain in a stamp file next to it,
//! `toolchains-v1/<dir>.used`. The proxy and the install change the time of
//! the stamp, at most one time in an hour. The toolchains of elan are never
//! removed.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use zan_catalogue::Catalogue;
use zan_fs::{LockError, LockOptions};
use zan_store::{Store, StoreLock};
use zan_version::ToolchainName;

use crate::active::{Reason, Request, active};
use crate::projects::Project;
use crate::resolve::{parse, resolve_channel};
use crate::settings::{Owner, Settings};
use crate::{Dirs, Error, InstalledToolchain, Receipt, Source, TOOLCHAINS, installed};

/// The default number of days that zan keeps a toolchain after its last use.
pub const KEEP_DAYS: u32 = 30;

/// The suffix of the stamp file that records the last use of a toolchain.
pub const USED: &str = ".used";

/// zan changes the time of a stamp at most one time in this period, so
/// that a proxy does not write on each launch.
const STAMP_PERIOD: Duration = Duration::from_hours(1);

const DAY: Duration = Duration::from_hours(24);

/// Record that a toolchain is used now.
///
/// `path` is the directory of the toolchain. If it is not in the store of
/// zan, nothing happens. zan changes the time of the stamp only if the time
/// is more than one hour old. Errors are ignored: a missing stamp only
/// makes a toolchain look older.
pub fn mark_used(dirs: &Dirs, path: &Path) {
    let toolchains = dirs.toolchains();
    if path.parent() != Some(toolchains.as_path()) {
        return;
    }
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        mark_used_in(&toolchains, name);
    }
}

/// Touch the stamp of the toolchain `dir` in the directory `toolchains`,
/// if the time of the stamp is more than one hour old.
pub(crate) fn mark_used_in(toolchains: &Path, dir: &str) {
    let stamp = toolchains.join(format!("{dir}{USED}"));
    let now = SystemTime::now();
    if let Ok(meta) = fs::metadata(&stamp)
        && let Ok(time) = meta.modified()
        && now.duration_since(time).is_ok_and(|age| age < STAMP_PERIOD)
    {
        return;
    }
    if let Ok(file) = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&stamp)
    {
        let _ = file.set_modified(now);
    }
}

/// The time of the last use of a toolchain of zan: the newer of the time of
/// its stamp and the time of its receipt. `None` if neither exists.
pub fn last_used(path: &Path) -> Option<SystemTime> {
    let mut stamp = path.as_os_str().to_owned();
    stamp.push(USED);
    let time = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok();
    time(Path::new(&stamp)).max(time(&path.join(crate::RECEIPT)))
}

/// What makes a toolchain a root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootKind {
    /// The `--toolchain` argument of the command.
    Argument,
    /// An environment variable, `ZAN_TOOLCHAIN` or `ELAN_TOOLCHAIN`.
    Environment(&'static str),
    /// The default toolchain of zan or elan.
    Default(Owner),
    /// An override for a directory.
    Override {
        /// The directory of the override.
        dir: PathBuf,
        /// The tool that set the override.
        owner: Owner,
    },
    /// The `lean-toolchain` or `leanpkg.toml` file that chooses the
    /// toolchain of the current directory, or the toolchain directory that
    /// the current directory is in. The project need not be in a record.
    Current(PathBuf),
    /// The `lean-toolchain` file of a project in the record of zan or of a
    /// known project of elan.
    Project(PathBuf),
    /// A project in the record of zan whose directory or `lean-toolchain`
    /// file is missing now, for example on a disk that is not mounted. Its
    /// root is the toolchain of its last use, until the record drops it.
    MissingProject(PathBuf),
    /// A linked toolchain of elan whose target is in `toolchains-v1`. The
    /// value is the link.
    Link(PathBuf),
}

/// A name that keeps a toolchain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Root {
    /// What made the name a root.
    pub kind: RootKind,
    /// The name as the source wrote it.
    pub text: String,
    /// The directory name in `toolchains-v1`, if the name is a release that
    /// zan can install. A channel is resolved with the catalogue.
    pub dir: Option<String>,
}

/// The inputs of [`plan`] that do not come from files.
#[derive(Debug, Clone, Copy)]
pub struct GcRequest<'a> {
    /// The `--toolchain` argument.
    pub argument: Option<&'a str>,
    /// The value of `ZAN_TOOLCHAIN`.
    pub zan_toolchain: Option<&'a str>,
    /// The value of `ELAN_TOOLCHAIN`.
    pub elan_toolchain: Option<&'a str>,
    /// The current directory: its toolchain is a root, and it is the base
    /// of relative names.
    pub cwd: &'a Path,
    /// Keep a toolchain that was used in this period.
    pub keep: Duration,
    /// The time from which the ages are measured.
    pub now: SystemTime,
    /// The projects in the record of zan, from [`crate::projects::load`]
    /// or [`crate::projects::update`].
    pub projects: &'a [Project],
}

impl GcRequest<'_> {
    /// The period of `days` days.
    pub fn days(days: u32) -> Duration {
        DAY * days
    }
}

/// What garbage collection does with a toolchain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Remove it: no root names it, and it was not used in the period.
    Remove,
    /// Keep it, because these roots name it.
    InUse(Vec<RootKind>),
    /// Keep it, because it was used in the period.
    Recent,
}

/// One toolchain of zan in a [`Plan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The canonical name.
    pub name: String,
    /// The directory of the toolchain.
    pub path: PathBuf,
    /// The receipt, if the toolchain has one.
    pub receipt: Option<Receipt>,
    /// The time of the last use, if zan knows it.
    pub last_used: Option<SystemTime>,
    /// The whole days since the last use, if zan knows it.
    pub unused_days: Option<u64>,
    /// What garbage collection does with it.
    pub decision: Decision,
}

/// The plan of garbage collection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// The toolchains of zan, in the order of `zan toolchain list`.
    pub toolchains: Vec<Candidate>,
    /// The toolchains of elan. zan never removes them.
    pub external: Vec<InstalledToolchain>,
    /// The roots.
    pub roots: Vec<Root>,
}

impl Plan {
    /// The toolchains to remove.
    pub fn removals(&self) -> impl Iterator<Item = &Candidate> {
        self.toolchains
            .iter()
            .filter(|c| c.decision == Decision::Remove)
    }

    /// The toolchains to keep.
    pub fn kept(&self) -> impl Iterator<Item = &Candidate> {
        self.toolchains
            .iter()
            .filter(|c| c.decision != Decision::Remove)
    }
}

/// Collect the roots: the settings, the environment, the toolchain of the
/// current directory, the projects in the record of zan, the known projects
/// of elan and the links of elan into `toolchains-v1`.
///
/// A known project of elan is a root only if its directory and its
/// `lean-toolchain` file still exist. A recorded project whose file is
/// missing keeps the toolchain of its last use. A name that zan cannot
/// parse or resolve is a root without a directory name, so it keeps
/// nothing.
pub fn roots(
    dirs: &Dirs,
    settings: &Settings,
    catalogue: &Catalogue,
    request: &GcRequest<'_>,
) -> Vec<Root> {
    let mut texts: Vec<(RootKind, String, PathBuf)> = Vec::new();
    let cwd = request.cwd.to_path_buf();
    if let Some(text) = request.argument {
        texts.push((RootKind::Argument, text.to_owned(), cwd.clone()));
    }
    for (var, value) in [
        ("ZAN_TOOLCHAIN", request.zan_toolchain),
        ("ELAN_TOOLCHAIN", request.elan_toolchain),
    ] {
        if let Some(text) = value.filter(|v| !v.is_empty()) {
            texts.push((RootKind::Environment(var), text.to_owned(), cwd.clone()));
        }
    }
    for (owner, value) in [
        (Owner::Zan, &settings.zan_default),
        (Owner::Elan, &settings.elan_default),
    ] {
        if let Some(text) = value {
            texts.push((RootKind::Default(owner), text.clone(), cwd.clone()));
        }
    }
    for (owner, overrides) in [
        (Owner::Zan, &settings.zan_overrides),
        (Owner::Elan, &settings.elan_overrides),
    ] {
        for (dir, text) in overrides {
            let dir = PathBuf::from(dir);
            let kind = RootKind::Override {
                dir: dir.clone(),
                owner,
            };
            texts.push((kind, text.clone(), dir));
        }
    }
    let current = current(dirs, settings, request.cwd);
    // The project of the current directory is one root, also when it is in a
    // record.
    let is_current = |project: &Path| {
        let file = project.join("lean-toolchain");
        current.as_ref().is_some_and(|(path, _)| *path == file)
    };
    if let Some((path, text)) = &current {
        let base = path.parent().unwrap_or(path).to_path_buf();
        texts.push((RootKind::Current(path.clone()), text.clone(), base));
    }
    let recorded: Vec<&Path> = request.projects.iter().map(|p| p.path.as_path()).collect();
    for project in request.projects {
        if is_current(&project.path) {
            continue;
        }
        match toolchain_file(&project.path) {
            Some(text) => {
                texts.push((
                    RootKind::Project(project.path.clone()),
                    text,
                    project.path.clone(),
                ));
            }
            None if !project.present() => texts.push((
                RootKind::MissingProject(project.path.clone()),
                project.toolchain.clone(),
                project.path.clone(),
            )),
            None => {}
        }
    }
    for project in known_projects(dirs) {
        if recorded.contains(&project.as_path()) || is_current(&project) {
            continue;
        }
        if let Some(text) = toolchain_file(&project) {
            texts.push((RootKind::Project(project.clone()), text, project));
        }
    }
    let mut roots: Vec<Root> = texts
        .into_iter()
        .map(|(kind, text, base)| {
            let dir = dir_name(&text, &base, catalogue);
            Root { kind, text, dir }
        })
        .collect();
    for link in crate::elan_links(dirs) {
        if let Some(dir) = crate::link::store_dir(dirs, &link) {
            roots.push(Root {
                kind: RootKind::Link(link.path),
                text: link.name,
                dir: Some(dir),
            });
        }
    }
    roots
}

/// The file or the directory that chooses the toolchain of `cwd`, and the
/// name of the toolchain. This is the walk of [`crate::active()`] with no
/// argument and no environment, so that `--toolchain` does not hide the
/// project. An override and a default are roots of their own. A file that
/// zan cannot read keeps nothing, as for the other projects.
fn current(dirs: &Dirs, settings: &Settings, cwd: &Path) -> Option<(PathBuf, String)> {
    let request = Request {
        argument: None,
        zan_toolchain: None,
        elan_toolchain: None,
        cwd,
    };
    let active = active(&request, dirs, settings).ok()?.active;
    match active.reason {
        Reason::ToolchainFile(path)
        | Reason::LeanpkgFile(path)
        | Reason::InToolchainDirectory(path) => Some((path, active.text)),
        Reason::Argument
        | Reason::Environment(_)
        | Reason::Override { .. }
        | Reason::Default(_) => None,
    }
}

/// The first line of the `lean-toolchain` file of a project, if the file
/// exists and the line is not empty.
fn toolchain_file(project: &Path) -> Option<String> {
    let text = fs::read_to_string(project.join("lean-toolchain")).ok()?;
    let line = text.lines().next().unwrap_or("").trim();
    (!line.is_empty()).then(|| line.to_owned())
}

/// The directory name of a release in `toolchains-v1`, or `None` if the
/// name is not a release that zan knows.
fn dir_name(text: &str, base: &Path, catalogue: &Catalogue) -> Option<String> {
    match parse(text, base).ok()? {
        ToolchainName::Remote(remote) => Some(resolve_channel(remote, catalogue).ok()?.dir_name()),
        ToolchainName::Local(_) | ToolchainName::Path(_) => None,
    }
}

/// The directories in `$ELAN_HOME/known-projects` that still exist. The
/// file has one path on each line.
pub fn known_projects(dirs: &Dirs) -> Vec<PathBuf> {
    let Some(file) = dirs
        .elan_home
        .as_deref()
        .map(|h| h.join(crate::elan::KNOWN_PROJECTS))
    else {
        return Vec::new();
    };
    let Ok(text) = fs::read_to_string(file) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
        .filter(|dir| dir.is_dir())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Decide which toolchains of zan to remove.
pub fn plan(
    dirs: &Dirs,
    settings: &Settings,
    catalogue: &Catalogue,
    request: &GcRequest<'_>,
) -> Result<Plan, Error> {
    let roots = roots(dirs, settings, catalogue, request);
    let mut toolchains = Vec::new();
    let mut external = Vec::new();
    for toolchain in installed(dirs)? {
        match toolchain.source {
            Source::Zan => {}
            Source::Elan => {
                external.push(toolchain);
                continue;
            }
            Source::Path => continue,
        }
        let dir = toolchain
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let users: Vec<RootKind> = roots
            .iter()
            .filter(|root| root.dir.as_deref() == Some(dir))
            .map(|root| root.kind.clone())
            .collect();
        let last_used = last_used(&toolchain.path);
        let age = last_used.map(|t| request.now.duration_since(t).unwrap_or_default());
        let decision = if !users.is_empty() {
            Decision::InUse(users)
        } else if age.is_some_and(|age| age < request.keep) {
            Decision::Recent
        } else {
            Decision::Remove
        };
        toolchains.push(Candidate {
            name: toolchain.name,
            path: toolchain.path,
            receipt: toolchain.receipt,
            last_used,
            unused_days: age.map(|age| age.as_secs() / DAY.as_secs()),
            decision,
        });
    }
    Ok(Plan {
        toolchains,
        external,
        roots,
    })
}

/// Remove a toolchain of zan.
///
/// zan takes the lock `toolchains-v1/<dir>.lock` without a wait. If another
/// process holds it, for example an install or an uninstall, the toolchain
/// stays and the result is `None`. The same holds on Windows when another
/// process has a file of the toolchain open. Else zan releases the directory with
/// [`Store::release`] and deletes its stamp. The result is the disk bytes
/// that zan freed now. The objects and the rest of the files go with the
/// next prune.
pub fn remove(store: &Store, _lock: &StoreLock, path: &Path) -> Result<Option<u64>, Error> {
    let toolchains = store.root().join(TOOLCHAINS);
    let Some(dir) = path.file_name().and_then(|n| n.to_str()) else {
        return Ok(None);
    };
    if path.parent() != Some(toolchains.as_path()) {
        return Ok(None);
    }
    let _entry = match LockOptions::exclusive().try_lock(&toolchains.join(format!("{dir}.lock"))) {
        Ok(lock) => lock,
        Err(LockError::WouldBlock { .. } | LockError::Timeout { .. }) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let freed = match store.release(path) {
        Ok(Some(freed)) => freed,
        // On Windows a toolchain with an open file stays, like a toolchain
        // that another process locks.
        Ok(None) | Err(zan_store::Error::InUse { .. }) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    remove_stamp(&toolchains.join(format!("{dir}{USED}")))?;
    Ok(Some(freed))
}

/// Remove the stamps of toolchains that are not installed. Gives the
/// number of removed stamps.
pub fn remove_stale_stamps(dirs: &Dirs, _lock: &StoreLock) -> Result<u64, Error> {
    let toolchains = dirs.toolchains();
    let entries = match fs::read_dir(&toolchains) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(Error::io("read directory", &toolchains)(e)),
    };
    let mut removed = 0;
    for entry in entries {
        let entry = entry.map_err(Error::io("read directory", &toolchains))?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Some(dir) = name.strip_suffix(USED) else {
            continue;
        };
        if fs::symlink_metadata(toolchains.join(dir)).is_err() && remove_stamp(&entry.path())? {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Remove a usage stamp. The result is `true` if zan removed it.
///
/// The stamp is only a hint, so a stamp that is busy on Windows stays for
/// the next gc. Another process can hold it open for a moment, and then
/// zan tries again for about [`zan_fs::BUSY_WAIT`]. A stamp that another
/// process deleted while a third process had it open is "delete pending":
/// Windows removes the name when the last handle closes, and until then
/// each delete and each open is denied. A stamp that zan can read but may
/// not delete gives an error.
fn remove_stamp(path: &Path) -> Result<bool, Error> {
    match zan_fs::retry_busy(|| fs::remove_file(path)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) if zan_fs::is_busy(&e) && !denied(&e, path) => Ok(false),
        Err(e) => Err(Error::io("remove", path)(e)),
    }
}

/// Whether a busy error is a real "access denied": Windows denied the
/// delete, but the file can still be opened, so no delete is pending.
fn denied(e: &io::Error, path: &Path) -> bool {
    e.raw_os_error() == Some(5) && fs::symlink_metadata(path).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days() {
        assert_eq!(GcRequest::days(0), Duration::ZERO);
        assert_eq!(GcRequest::days(30).as_secs(), 30 * 86_400);
    }
}
