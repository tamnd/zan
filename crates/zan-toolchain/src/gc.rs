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

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use zan_fs::{LockError, LockOptions};
use zan_store::{Store, StoreLock};
use zan_version::ToolchainName;

use crate::active::{Reason, Request, active, canonical_dir};
use crate::elan::{Channels, Net};
use crate::projects::Project;
use crate::resolve::parse_in;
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
    /// zan can install. For a channel, this is the release that zan uses
    /// for it now.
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
    /// zan is offline, so a channel is its newest installed toolchain.
    pub offline: bool,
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

/// A project that zan or elan knows, and the toolchain that it uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownProject {
    /// The path as elan wrote it, or as zan wrote it if elan does not know
    /// the project.
    pub user: String,
    /// The canonical path.
    pub path: PathBuf,
    /// The first line of the `lean-toolchain` file, or the toolchain of the
    /// last use if zan cannot read the file.
    pub text: String,
    /// The name of the toolchain that `text` means now, if zan knows it.
    pub toolchain: Option<String>,
    /// zan cannot read the file now, for example because the directory is on
    /// a disk that is not mounted.
    pub missing: bool,
}

/// The projects in elan's `known-projects` and in the record of zan
/// (`recorded`), and the toolchain that each one uses. `installed` has the
/// names of the installed toolchains.
///
/// `zan gc`, `zan doctor` and `elan toolchain gc` all use this function, so
/// that they give the same answer. A project in both records is there one
/// time, also when the two paths differ only by a link or, on Windows, by
/// the case.
///
/// As elan does, zan reads each `lean-toolchain` file now, and a file with
/// no valid name uses nothing. If zan cannot read the file, the project uses
/// the toolchain of its last use, for as long as the project is in the
/// record of zan. elan does not know that toolchain, so a project that only
/// elan knows uses nothing then.
///
/// An error means that zan cannot tell which projects exist. No toolchain is
/// unused then.
pub fn project_users(
    dirs: &Dirs,
    recorded: &[Project],
    installed: &[&str],
    channels: Channels<'_>,
    offline: bool,
) -> Result<Vec<KnownProject>, Error> {
    let last: HashMap<PathBuf, &Project> =
        recorded.iter().map(|p| (path_key(&p.path), p)).collect();
    let net = Net {
        no_net: false,
        offline,
    };
    let users = known_projects(dirs)?
        .into_iter()
        .chain(recorded.iter().map(|p| p.path.display().to_string()));
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for user in users {
        let path = canonical_dir(Path::new(&user));
        let key = path_key(&path);
        let last = last.get(&key).map(|p| p.toolchain.clone());
        if !seen.insert(key) {
            continue;
        }
        let Ok(text) = fs::read_to_string(path.join("lean-toolchain")) else {
            if let Some(last) = last {
                out.push(KnownProject {
                    user,
                    path,
                    text: last.clone(),
                    toolchain: Some(last),
                    missing: true,
                });
            }
            continue;
        };
        let text = text.lines().next().unwrap_or("").trim().to_owned();
        let Ok(name) = parse_in(&text, &path, dirs) else {
            continue;
        };
        let resolved = crate::elan::resolve(&name, installed, channels, net);
        // An offline zan runs the newest installed toolchain of a channel.
        // Else the last use says more than elan's guess, which does not look
        // at the origin.
        let toolchain = resolved.live.ok().or(if offline {
            resolved.cached.or(last)
        } else {
            last.or(resolved.cached)
        });
        out.push(KnownProject {
            user,
            path,
            text,
            toolchain,
            missing: false,
        });
    }
    Ok(out)
}

/// The key that finds a canonical path in the two records. Windows does not
/// look at the case of a path.
fn path_key(path: &Path) -> PathBuf {
    match path.to_str() {
        Some(text) if cfg!(windows) => PathBuf::from(text.to_lowercase()),
        _ => path.to_path_buf(),
    }
}

/// The lines of elan's `known-projects`, one directory on each line. A
/// missing file has no lines.
pub fn known_projects(dirs: &Dirs) -> Result<Vec<String>, Error> {
    let Some(home) = &dirs.elan_home else {
        return Ok(Vec::new());
    };
    let path = home.join(crate::elan::KNOWN_PROJECTS);
    match fs::read_to_string(&path) {
        Ok(text) => Ok(text
            .split('\n')
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(Error::io("read", path)(e)),
    }
}

/// Collect the roots: the settings, the environment, the toolchain of the
/// current directory, the projects that zan or elan knows (see
/// [`project_users`]) and the links of elan into `toolchains-v1`.
///
/// A name that zan cannot parse or resolve is a root without a directory
/// name, so it keeps nothing. An error means that zan cannot tell which
/// toolchains are in use.
pub fn roots(
    dirs: &Dirs,
    settings: &Settings,
    channels: Channels<'_>,
    request: &GcRequest<'_>,
) -> Result<Vec<Root>, Error> {
    let installed = installed(dirs)?;
    let names: Vec<&str> = installed.iter().map(|t| t.name.as_str()).collect();
    let known = project_users(dirs, request.projects, &names, channels, request.offline)?;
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
    let net = Net {
        no_net: false,
        offline: request.offline,
    };
    let resolve = |text: &str, base: &Path| {
        let name = parse_in(text, base, dirs).ok()?;
        let resolved = crate::elan::resolve(&name, &names, channels, net);
        resolved.live.ok().or(resolved.cached)
    };
    let mut roots: Vec<Root> = texts
        .into_iter()
        .map(|(kind, text, base)| {
            let dir = resolve(&text, &base).as_deref().and_then(dir_name);
            Root { kind, text, dir }
        })
        .collect();
    // The project of the current directory is one root, also when it is in a
    // record.
    let current = current(dirs, settings, request.cwd);
    let is_current = |project: &KnownProject| {
        let file = project.path.join("lean-toolchain");
        current.as_ref().is_some_and(|(path, _)| *path == file)
    };
    if let Some((path, text)) = &current {
        let toolchain = match known.iter().find(|p| is_current(p)) {
            Some(project) => project.toolchain.clone(),
            None => resolve(text, path.parent().unwrap_or(path)),
        };
        roots.push(Root {
            kind: RootKind::Current(path.clone()),
            text: text.clone(),
            dir: toolchain.as_deref().and_then(dir_name),
        });
    }
    for project in known.iter().filter(|p| !is_current(p)) {
        let path = project.path.clone();
        roots.push(Root {
            kind: if project.missing {
                RootKind::MissingProject(path)
            } else {
                RootKind::Project(path)
            },
            text: project.text.clone(),
            dir: project.toolchain.as_deref().and_then(dir_name),
        });
    }
    for link in crate::elan_links(dirs) {
        if let Some(dir) = crate::link::store_dir(dirs, &link) {
            roots.push(Root {
                kind: RootKind::Link(link.path),
                text: link.name,
                dir: Some(dir),
            });
        }
    }
    Ok(roots)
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

/// The directory name in `toolchains-v1` of a resolved name, or `None` if
/// the name is not a release.
fn dir_name(name: &str) -> Option<String> {
    match zan_version::parse_resolved(name).ok()? {
        ToolchainName::Remote(remote) => Some(remote.dir_name()),
        ToolchainName::Local(_) | ToolchainName::Path(_) => None,
    }
}

/// Decide which toolchains of zan to remove.
pub fn plan(
    dirs: &Dirs,
    settings: &Settings,
    channels: Channels<'_>,
    request: &GcRequest<'_>,
) -> Result<Plan, Error> {
    let roots = roots(dirs, settings, channels, request)?;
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
    match zan_fs::remove_file(path) {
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
