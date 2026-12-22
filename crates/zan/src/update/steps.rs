//! Run the [`Step`]s of the resolver on the disk.
//!
//! The resolver checks the paths of the steps as text. A symbolic link on
//! the disk can still lead out of the packages directory, so this module
//! checks again before it changes anything: no part of the path under
//! the base directory is a symbolic link, and the canonical parent of the
//! target is inside the canonical base directory.
//!
//! zan never removes work of the user. Before it replaces a clone, it
//! checks for changes in the files and for commits that no remote, tag,
//! old manifest or Git store has. A clone with such work goes to
//! `.lake/zan/kept`. A kill in the middle can leave a clone aside as
//! `.zan-aside-*` in the packages directory: [`tidy`] puts it back or
//! keeps it at the start of the next run.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use zan_errors::{Code, Diagnostic};
use zan_git::{CloneState, RemoteUrl, Rev};
use zan_resolver::Step;
use zan_resolver::path::{Refusal, check_inside, check_target, normalize};

use super::Error;
use super::commit::{io_error, native};
use super::source::{LazyGit, remote};

/// The prefix of a clone that zan moved aside to replace it.
const ASIDE: &str = ".zan-aside-";

/// The prefix of a copy that is not complete, and of a clone that
/// `zan remove` deletes.
const COPY: &str = ".zan-copy-";

/// What [`Runner::remove_clone`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Removal {
    /// The clone is gone.
    Removed,
    /// There was no clone.
    Missing,
    /// The clone stays.
    Kept(Keep),
    /// zan moved the clone aside, but could not delete it. [`tidy`]
    /// deletes it in a later run.
    NotDeleted {
        /// The directory that is left.
        aside: PathBuf,
        /// Why the removal failed.
        cause: String,
    },
}

/// Why a clone stays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Keep {
    /// zan did not make it: Lake or the user did, or it is not a clone.
    NotZan,
    /// Its `HEAD` is not the revision of the old manifest.
    OtherHead,
    /// `git status` shows changes.
    Changed,
    /// `HEAD`, a branch or the stash has commits that no remote branch,
    /// old manifest or Git store of zan has.
    Commits,
}

impl fmt::Display for Keep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Keep::NotZan => "zan did not make it",
            Keep::OtherHead => "it is not at the revision of the manifest",
            Keep::Changed => "it has changes that are not in a commit",
            Keep::Commits => "it has commits that no remote or Git store of zan has",
        })
    }
}

/// Runs the steps of one resolution.
pub(crate) struct Runner<'s, 'a> {
    /// The workspace directory.
    ws: &'s Path,
    /// The packages directory of the root, relative to the workspace.
    packages_dir: &'s str,
    git: &'s mut LazyGit<'a>,
    /// The URLs that the user wrote. They can be local paths.
    user_urls: &'s BTreeSet<String>,
    /// The commit of each clone in the old manifest, by the directory of
    /// its step. A clone at this commit has no commits of the user.
    known: &'s BTreeMap<String, Rev>,
    /// The warnings for the user, for example about a package that zan
    /// moved aside.
    pub(crate) warnings: Vec<Diagnostic>,
}

impl<'s, 'a> Runner<'s, 'a> {
    /// A runner for the workspace `ws`.
    pub(crate) fn new(
        ws: &'s Path,
        packages_dir: &'s str,
        git: &'s mut LazyGit<'a>,
        user_urls: &'s BTreeSet<String>,
        known: &'s BTreeMap<String, Rev>,
    ) -> Self {
        Runner {
            ws,
            packages_dir,
            git,
            user_urls,
            known,
            warnings: Vec::new(),
        }
    }

    /// Run one step.
    pub(crate) fn run(&mut self, step: &Step) -> Result<(), Error> {
        match step {
            Step::MovePackagesDir { from, to } => self.move_dir(from, to),
            Step::Checkout { dir, url, commit } => self.checkout(dir, url, commit),
            Step::Copy { from, to } => self.copy(from, to),
        }
    }

    /// Rename the packages directory, as Lake does when `packagesDir`
    /// changes.
    fn move_dir(&self, from: &str, to: &str) -> Result<(), Error> {
        let from = self.checked(".", from, false)?;
        if fs::symlink_metadata(&from).is_err() {
            return Ok(());
        }
        let to = native(self.ws, &normalize(to));
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent).map_err(io_error("create", parent))?;
        }
        fs::rename(&from, &to).map_err(io_error("rename", &from))
    }

    /// Put the commit in the clone at `dir`.
    ///
    /// A clone that is at the commit stays. zan sets its remote, as Lake
    /// does. In other cases zan moves the old directory aside, makes a new
    /// clone from the Git store, and moves the `.lake` directory of the
    /// old clone into it. zan removes the old clone if it had no work of
    /// the user. Else it keeps it in `.lake/zan/kept` and warns.
    fn checkout(&mut self, dir: &str, url: &str, commit: &str) -> Result<(), Error> {
        let target = self.checked(self.packages_dir, dir, true)?;
        let rev = Rev::parse(commit).map_err(Error::Git)?;
        let remote = remote(self.ws, url, self.user_urls).map_err(Error::Git)?;
        let state = match fs::symlink_metadata(&target) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return self.fresh(&rev, &target, &remote);
            }
            Err(e) => return Err(io_error("read", &target)(e)),
            Ok(meta) if meta.is_dir() => {
                let git = self.git.git().map_err(Error::Git)?;
                git.clone_state(&target).map_err(Error::Git)?
            }
            Ok(_) => None,
        };
        if let Some(CloneState {
            head: Some(head),
            origin,
        }) = &state
            && *head == rev
        {
            let git = self.git.git().map_err(Error::Git)?;
            if origin.as_deref() != Some(remote.as_str()) {
                git.set_origin(&target, remote.as_str())
                    .map_err(Error::Git)?;
            }
            if git.clone_changed(&target).map_err(Error::Git)? {
                self.warnings.push(Diagnostic::new(
                    Code::PackageModified,
                    format!("{dir}: repository has local changes"),
                ));
            }
            return Ok(());
        }
        let old = state.map(|s| s.origin);
        self.replace(dir, &target, &rev, &remote, old.as_ref())
    }

    /// Move the old directory at `target` aside and make a new clone.
    /// `old` is `Some` with the URL of its `origin` if the old directory
    /// is a clone.
    fn replace(
        &mut self,
        dir: &str,
        target: &Path,
        rev: &Rev,
        remote: &RemoteUrl,
        old: Option<&Option<String>>,
    ) -> Result<(), Error> {
        let was_clone = old.is_some();
        let changed = match old {
            // A clone that git cannot read is kept.
            Some(origin) => self
                .user_work(dir, target, remote, origin.as_deref())
                .unwrap_or(true),
            None => true,
        };
        let name = target
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let aside = target.with_file_name(format!("{ASIDE}{}-{name}", unique()));
        fs::rename(target, &aside).map_err(io_error("rename", target))?;
        if let Err(e) = self.fresh(rev, target, remote) {
            let _ = fs::rename(&aside, target);
            return Err(e);
        }
        if was_clone {
            let old_lake = aside.join(".lake");
            if fs::symlink_metadata(&old_lake).is_ok() {
                // The build files of the old commit. Lake keeps them, and
                // checks their traces.
                let _ = fs::rename(&old_lake, target.join(".lake"));
            }
        }
        if !changed {
            return fs::remove_dir_all(&aside).map_err(io_error("remove", &aside));
        }
        let kept = keep(self.ws, &name, &aside);
        self.warnings.push(kept_warning(
            &format!("`{dir}` had changes or commits that a new checkout would lose"),
            &kept,
        ));
        Ok(())
    }

    /// Whether the clone at `target` has work of the user that a new
    /// clone would lose: a change in the files, or a commit at `HEAD`, a
    /// branch or the stash that these places do not have: a remote or a
    /// tag of the clone, the commit of the old manifest, and the Git store
    /// of `remote` or of the old `origin`.
    fn user_work(
        &mut self,
        dir: &str,
        target: &Path,
        remote: &RemoteUrl,
        origin: Option<&str>,
    ) -> Result<bool, zan_git::Error> {
        let known: Vec<Rev> = self.known.get(dir).cloned().into_iter().collect();
        let origin =
            origin.and_then(|url| super::source::remote(self.ws, url, self.user_urls).ok());
        let repos = self.git.repos()?;
        let git = repos.git();
        if git.clone_changed(target)? {
            return Ok(true);
        }
        let mut tips = git.clone_local_tips(target, &known)?;
        for url in std::iter::once(remote).chain(origin.as_ref()) {
            if tips.is_empty() {
                break;
            }
            let repo = repos.open(url)?;
            let mut missing = Vec::new();
            for tip in tips {
                if !repo.has_commit(&tip)? {
                    missing.push(tip);
                }
            }
            tips = missing;
        }
        Ok(!tips.is_empty())
    }

    /// Remove the clone at `dir` of a package that the manifest no longer
    /// has, as `zan remove` does. `url` and `commit` are the URL and the
    /// revision of the package in the old manifest.
    ///
    /// zan removes the clone only when zan made it, `HEAD` is `commit`,
    /// `git status` is clean, and the clone has no commit that a remote
    /// branch, the old manifest or the Git store does not have. In all
    /// other cases the clone stays, and the result says why.
    pub(crate) fn remove_clone(
        &mut self,
        dir: &str,
        url: &str,
        commit: &str,
    ) -> Result<Removal, Error> {
        if fs::symlink_metadata(native(self.ws, &normalize(dir)))
            .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        {
            return Ok(Removal::Missing);
        }
        let target = self.checked(self.packages_dir, dir, true)?;
        let meta = fs::symlink_metadata(&target).map_err(io_error("read", &target))?;
        if !meta.is_dir() {
            return Ok(Removal::Kept(Keep::NotZan));
        }
        let rev = Rev::parse(commit).map_err(Error::Git)?;
        let git = self.git.git().map_err(Error::Git)?;
        // A clone that git cannot read stays.
        let state = match git.clone_state(&target) {
            Ok(Some(state)) if git.made_by_zan(&target).unwrap_or(false) => state,
            _ => return Ok(Removal::Kept(Keep::NotZan)),
        };
        if state.head.as_ref() != Some(&rev) {
            return Ok(Removal::Kept(Keep::OtherHead));
        }
        if git.clone_changed(&target).unwrap_or(true) {
            return Ok(Removal::Kept(Keep::Changed));
        }
        let remote = remote(self.ws, url, self.user_urls).map_err(Error::Git)?;
        if self
            .user_work(dir, &target, &remote, state.origin.as_deref())
            .unwrap_or(true)
        {
            return Ok(Removal::Kept(Keep::Commits));
        }
        // Rename first, so a failed removal does not leave half a clone
        // under the name of the package. The name is that of a copy that
        // is not complete, so [`tidy`] deletes it after a kill.
        let aside = target.with_file_name(format!("{COPY}{}", unique()));
        fs::rename(&target, &aside).map_err(io_error("rename", &target))?;
        match fs::remove_dir_all(&aside) {
            Ok(()) => Ok(Removal::Removed),
            Err(e) => Ok(Removal::NotDeleted {
                aside,
                cause: e.to_string(),
            }),
        }
    }

    /// Make a new clone at `target`, which does not exist.
    fn fresh(&mut self, rev: &Rev, target: &Path, remote: &RemoteUrl) -> Result<(), Error> {
        let repos = self.git.repos().map_err(Error::Git)?;
        let repo = repos.open(remote).map_err(Error::Git)?;
        repo.checkout(rev, target, remote.as_str(), remote)
            .map_err(Error::Git)
    }

    /// Copy a directory, as Lake's `copyDirAll` does after it removes the
    /// target. zan copies into a temporary directory first, so a failure
    /// leaves the old target.
    fn copy(&self, from: &str, to: &str) -> Result<(), Error> {
        let target = self.checked(self.packages_dir, to, true)?;
        let src = self.ws.join(from);
        let tmp = target.with_file_name(format!("{COPY}{}", unique()));
        // `checked` makes only the packages directory. The target can be
        // deeper.
        if let Some(parent) = tmp.parent() {
            fs::create_dir_all(parent).map_err(io_error("create", parent))?;
        }
        fs::create_dir(&tmp).map_err(io_error("create", &tmp))?;
        let skip: Vec<PathBuf> = [&target, &tmp]
            .into_iter()
            .filter_map(|p| zan_workspace::canonical(p).ok())
            .collect();
        let copied = copy_tree(&src, &tmp, &skip, &mut Vec::new());
        if let Err(e) = copied {
            let _ = fs::remove_dir_all(&tmp);
            return Err(e);
        }
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.is_dir() => {
                fs::remove_dir_all(&target).map_err(io_error("remove", &target))?;
            }
            // A link is removed, not followed.
            Ok(_) => fs::remove_file(&target).map_err(io_error("remove", &target))?,
            Err(_) => {}
        }
        fs::rename(&tmp, &target).map_err(io_error("rename", &tmp))
    }

    /// Check the target `rel` of a step on the disk, and give its native
    /// path. `base` is the directory that must hold it, relative to the
    /// workspace. With `target`, the text check of
    /// [`check_target`] applies, and zan makes `base` if it is missing.
    fn checked(&self, base: &str, rel: &str, target: bool) -> Result<PathBuf, Error> {
        let text = if target {
            check_target(rel, base)
        } else {
            check_inside(rel, base, true)
        };
        text.map_err(|refusal| Error::Unsafe {
            path: PathBuf::from(rel),
            reason: refusal_text(&refusal),
        })?;
        let base_dir = native(self.ws, &normalize(base));
        if target {
            fs::create_dir_all(&base_dir).map_err(io_error("create", &base_dir))?;
        }
        let canon_base =
            zan_workspace::canonical(&base_dir).map_err(io_error("read", &base_dir))?;
        let rest = under(rel, base).ok_or_else(|| Error::Unsafe {
            path: PathBuf::from(rel),
            reason: "it is not inside its directory".to_owned(),
        })?;
        let parts: Vec<&str> = rest.split('/').collect();
        let mut path = base_dir.clone();
        let mut deepest = canon_base.clone();
        for part in &parts[..parts.len() - 1] {
            path.push(part);
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(Error::Unsafe {
                        path,
                        reason: "it is a symbolic link".to_owned(),
                    });
                }
                Ok(meta) if !meta.is_dir() => {
                    return Err(Error::Unsafe {
                        path,
                        reason: "it is not a directory".to_owned(),
                    });
                }
                Ok(_) => {
                    deepest = zan_workspace::canonical(&path).map_err(io_error("read", &path))?;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(e) => return Err(io_error("read", &path)(e)),
            }
        }
        if !deepest.starts_with(&canon_base) {
            return Err(Error::Unsafe {
                path: PathBuf::from(rel),
                reason: format!("its parent is {} on the disk", deepest.display()),
            });
        }
        Ok(native(&base_dir, &rest))
    }
}

/// Clean the packages directory `packages_dir` after a kill: remove each
/// copy that is not complete, and put each clone that zan moved aside
/// back. If its place has a new clone, zan moves the old one to
/// `.lake/zan/kept`. Gives the warnings for the user.
pub(crate) fn tidy(ws: &Path, packages_dir: &str) -> Result<Vec<Diagnostic>, Error> {
    let dir = native(ws, &normalize(packages_dir));
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io_error("read", &dir)(e)),
    };
    let mut warnings = Vec::new();
    for entry in entries {
        let entry = entry.map_err(io_error("read", &dir))?;
        let file_name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        if file_name.starts_with(COPY) && is_dir {
            fs::remove_dir_all(&path).map_err(io_error("remove", &path))?;
            continue;
        }
        let Some(rest) = file_name.strip_prefix(ASIDE) else {
            continue;
        };
        // The rest is `PID-NANOS-COUNT-NAME`.
        let name = rest
            .splitn(4, '-')
            .nth(3)
            .filter(|n| !n.is_empty() && !n.starts_with('.'));
        if let Some(name) = name {
            let target = dir.join(name);
            if fs::symlink_metadata(&target).is_err() {
                fs::rename(&path, &target).map_err(io_error("rename", &path))?;
                continue;
            }
        }
        let name = name.unwrap_or("package");
        let kept = keep(ws, name, &path);
        warnings.push(kept_warning(
            &format!("an earlier `zan update` stopped and left the old clone of `{name}` aside"),
            &kept,
        ));
    }
    Ok(warnings)
}

/// Move a directory with work of the user to `.lake/zan/kept`. If zan
/// cannot move it, it stays where it is. Gives where it is.
fn keep(ws: &Path, name: &str, aside: &Path) -> PathBuf {
    let kept_dir = ws.join(".lake").join("zan").join("kept");
    let kept = kept_dir.join(format!("{name}-{}", unique()));
    if fs::create_dir_all(&kept_dir).is_ok() && fs::rename(aside, &kept).is_ok() {
        kept
    } else {
        aside.to_path_buf()
    }
}

/// The warning about a clone that zan keeps at `kept`. `what` is the
/// start of the sentence.
fn kept_warning(what: &str, kept: &Path) -> Diagnostic {
    Diagnostic::new(
        Code::PackageModified,
        format!("{what}, so zan moved it to {}", kept.display()),
    )
    .hint("Copy the changes you need from there, then remove it")
}

/// The reason of a refusal, as a part of a sentence.
fn refusal_text(refusal: &Refusal) -> String {
    match refusal {
        Refusal::Outside => "it is not inside its directory".to_owned(),
        Refusal::Part { part, problem } => format!("its part `{part}` {problem}"),
    }
}

/// The part of `path` under `dir`, both normal. `None` if `path` is not
/// strictly inside `dir`.
fn under(path: &str, dir: &str) -> Option<String> {
    let (path, dir) = (normalize(path), normalize(dir));
    let rest = if dir == "." {
        (path != "." && path != ".." && !path.starts_with("../") && !path.starts_with('/'))
            .then_some(path.as_str())
    } else {
        path.strip_prefix(&dir).and_then(|r| r.strip_prefix('/'))
    };
    rest.filter(|r| !r.is_empty()).map(str::to_owned)
}

/// Copy the directory `src` into the existing directory `dst`. Links are
/// followed, as in Lake. The directories in `skip` are not copied, so a
/// copy into the source does not copy itself. `stack` has the canonical
/// directories above, so a link loop is an error.
fn copy_tree(
    src: &Path,
    dst: &Path,
    skip: &[PathBuf],
    stack: &mut Vec<PathBuf>,
) -> Result<(), Error> {
    let canon = zan_workspace::canonical(src).map_err(io_error("read", src))?;
    if stack.contains(&canon) {
        return Err(Error::Unsafe {
            path: src.to_path_buf(),
            reason: "a symbolic link makes a loop".to_owned(),
        });
    }
    stack.push(canon);
    let entries = fs::read_dir(src).map_err(io_error("read", src))?;
    for entry in entries {
        let entry = entry.map_err(io_error("read", src))?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let meta = fs::metadata(&from).map_err(io_error("read", &from))?;
        if meta.is_dir() {
            if zan_workspace::canonical(&from).is_ok_and(|c| skip.contains(&c)) {
                continue;
            }
            fs::create_dir(&to).map_err(io_error("create", &to))?;
            copy_tree(&from, &to, skip, stack)?;
        } else {
            fs::copy(&from, &to).map_err(io_error("copy", &from))?;
        }
    }
    stack.pop();
    Ok(())
}

/// A name part that no other run uses.
fn unique() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    format!(
        "{}-{nanos}-{}",
        std::process::id(),
        COUNT.fetch_add(1, Ordering::Relaxed)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn under_gives_the_part_inside() {
        assert_eq!(
            under(".lake/packages/a", ".lake/packages").as_deref(),
            Some("a")
        );
        assert_eq!(
            under(".lake/packages/a/b", ".lake/packages/").as_deref(),
            Some("a/b")
        );
        assert_eq!(under(".lake/packages", ".lake/packages"), None);
        assert_eq!(under(".lake/packagesx/a", ".lake/packages"), None);
        assert_eq!(under("x/y", ".").as_deref(), Some("x/y"));
        assert_eq!(under("../y", "."), None);
        assert_eq!(under(".", "."), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_the_packages_directory_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let outside = dir.path().join("outside");
        fs::create_dir_all(ws.join(".lake/packages")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, ws.join(".lake/packages/evil")).unwrap();
        let store = zan_store::Store::open(dir.path().join("store")).unwrap();
        let mut git = LazyGit::new(&store);
        let urls = BTreeSet::new();
        let known = BTreeMap::new();
        let runner = Runner::new(&ws, ".lake/packages", &mut git, &urls, &known);
        let err = runner
            .checked(".lake/packages", ".lake/packages/evil/x", true)
            .unwrap_err();
        assert!(matches!(err, Error::Unsafe { .. }), "{err:?}");
        // A link as the target itself is allowed: zan never follows it.
        assert!(
            runner
                .checked(".lake/packages", ".lake/packages/evil", true)
                .is_ok()
        );
        let ok = runner
            .checked(".lake/packages", ".lake/packages/new/x", true)
            .unwrap();
        assert_eq!(ok, ws.join(".lake/packages/new/x"));
    }

    #[test]
    fn copy_replaces_the_target_and_skips_itself() {
        let dir = tempfile::tempdir().unwrap();
        let ws = zan_workspace::canonical(dir.path()).unwrap();
        fs::create_dir_all(ws.join("dep/sub")).unwrap();
        fs::write(ws.join("dep/a.txt"), "a").unwrap();
        fs::write(ws.join("dep/sub/b.txt"), "b").unwrap();
        fs::create_dir_all(ws.join("dep/pkgs/dep")).unwrap();
        fs::write(ws.join("dep/pkgs/dep/old.txt"), "old").unwrap();
        let store = zan_store::Store::open(ws.join("store")).unwrap();
        let mut git = LazyGit::new(&store);
        let urls = BTreeSet::new();
        let known = BTreeMap::new();
        let runner = Runner::new(&ws, "dep/pkgs", &mut git, &urls, &known);
        runner.copy("dep", "dep/pkgs/dep").unwrap();
        let copied = ws.join("dep/pkgs/dep");
        assert_eq!(fs::read_to_string(copied.join("a.txt")).unwrap(), "a");
        assert_eq!(fs::read_to_string(copied.join("sub/b.txt")).unwrap(), "b");
        assert!(!copied.join("old.txt").exists());
        // The target is inside the source, and the copy does not copy it.
        assert!(!copied.join("pkgs/dep").exists());
    }
}
