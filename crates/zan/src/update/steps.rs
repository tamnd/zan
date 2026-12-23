//! Run the [`Step`]s of the resolver on the disk.
//!
//! The resolver checks the paths of the steps as text. A symbolic link on
//! the disk can still lead out of the packages directory, so this module
//! checks again before it changes anything: no part of the path under
//! the base directory is a symbolic link, and the canonical parent of the
//! target is inside the canonical base directory.
//!
//! When a clone must move to another commit, zan makes a new checkout
//! from the Git store and moves the `.lake` of the old clone into it, so
//! the build files stay, as in Lake.
//!
//! zan never removes work of the user. Before it replaces a clone, it
//! checks for changes that git does not ignore, and for commits at
//! `HEAD`, on a branch or in the stash that no remote branch of the clone,
//! old manifest or Git store has. A tag does not count, because the user
//! can tag a commit of their own. A clone with such work goes to
//! `.lake/zan/kept` with Z0311, and so does a clone that git cannot read.
//! The files that git ignores (other than `.lake`) of a removed clone go
//! away with no warning.
//!
//! `zan sync` sets [`Runner::keep_in_place`]: a clone with such work
//! stays where it is, at its commit, with Z0311, and the runner lists it
//! in [`Runner::kept`].
//!
//! Checkouts that follow each other run in parallel, at most
//! [`PARALLEL`] at a time, unless the directory of one is inside the
//! other. Most of their time goes to git, which waits for the network or
//! reads and writes files. Most checkouts only check a clone that is at
//! its commit, and at most [`PARALLEL_CLONES`] of them make a new clone
//! at the same time. [`Runner::run_all`] keeps the order of the steps for
//! the warnings, and a failed checkout does not stop the others of its
//! group.
//!
//! A kill in the middle can leave a clone aside as `.zan-aside-*`. The
//! aside is always at the top of the packages directory, also for a
//! package name with `/`, and its name has the path of the clone with
//! escapes. [`tidy`] puts it back or keeps it at the start of the next
//! run. Parallel checkouts can leave more than one aside.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use zan_errors::{Code, Diagnostic};
use zan_git::{CloneState, RemoteUrl, Rev};
use zan_resolver::Step;
use zan_resolver::path::{Refusal, check_inside, check_target, join, normalize};

use super::Error;
use super::commit::{io_error, native};
use super::source::{LazyGit, remote};

/// The prefix of a clone that zan moved aside to replace it.
const ASIDE: &str = ".zan-aside-";

/// The prefix of a copy that is not complete, and of a clone that
/// `zan remove` deletes.
const COPY: &str = ".zan-copy-";

/// How many checkouts run at the same time.
const PARALLEL: usize = 8;

/// How many new clones zan makes at the same time.
const PARALLEL_CLONES: usize = 4;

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
    git: &'s LazyGit<'a>,
    /// The URLs that the user wrote. They can be local paths.
    user_urls: &'s BTreeSet<String>,
    /// The commit of each clone in the old manifest, by the directory of
    /// its step. A clone at this commit has no commits of the user.
    known: &'s BTreeMap<String, Rev>,
    /// The warnings for the user, for example about a package that zan
    /// moved aside.
    pub(crate) warnings: Vec<Diagnostic>,
    /// The number of steps that changed the disk. A clone that is at its
    /// commit does not count.
    pub(crate) changed: usize,
    /// Leave a clone with work of the user as it is, in place of a new
    /// checkout and a move to `.lake/zan/kept`.
    keep_in_place: bool,
    /// The directories of the clones with work of the user that stay as
    /// they are: at their commit with changes, or, with
    /// [`Runner::keep_in_place`], at another commit.
    pub(crate) kept: Vec<String>,
    /// The part of [`Runner::kept`] that is not at its commit.
    pub(crate) away: Vec<String>,
    /// The directory and the commit of each clone that has the files of
    /// its commit and no other change: the clones that this runner made,
    /// and the clones at their commit where `git status` showed nothing.
    pub(crate) clean: Vec<(String, String)>,
    /// The places for new clones, when the runner runs in a group.
    slots: Option<&'s Slots>,
}

/// What a runner of a group did, for [`Runner::run_all`].
struct Outcome {
    warnings: Vec<Diagnostic>,
    kept: Vec<String>,
    away: Vec<String>,
    clean: Vec<(String, String)>,
    changed: usize,
    result: Result<(), Error>,
}

/// A number of places that threads take and give back.
struct Slots {
    free: Mutex<usize>,
    freed: Condvar,
}

impl Slots {
    fn new(free: usize) -> Self {
        Slots {
            free: Mutex::new(free),
            freed: Condvar::new(),
        }
    }

    /// Wait for a free place and take it until the guard drops.
    fn take(&self) -> Slot<'_> {
        let mut free = self.free.lock().unwrap_or_else(PoisonError::into_inner);
        while *free == 0 {
            free = self
                .freed
                .wait(free)
                .unwrap_or_else(PoisonError::into_inner);
        }
        *free -= 1;
        Slot(self)
    }
}

/// A place of [`Slots`]. The drop gives it back.
struct Slot<'s>(&'s Slots);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        *self.0.free.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        self.0.freed.notify_one();
    }
}

/// The error of a step. When an offline zan does not have a commit, the
/// error also says which package needs it.
fn step_failed(step: &Step, e: &Error) -> Diagnostic {
    let diagnostic = e.to_diagnostic();
    match step {
        Step::Checkout { dir, .. } if e.code() == Code::OfflineMissing => {
            diagnostic.detail(format!("the package in {dir} needs it"))
        }
        _ => diagnostic,
    }
}

/// `first` with the message and the details of `next`. Both are errors of
/// [`step_failed`] for data that an offline zan does not have, so they have
/// the same hint.
fn join_missing(first: Diagnostic, next: &Diagnostic) -> Diagnostic {
    next.details()
        .iter()
        .fold(first.detail(next.message().to_owned()), |joined, detail| {
            joined.detail(detail.clone())
        })
}

impl<'s, 'a> Runner<'s, 'a> {
    /// A runner for the workspace `ws`.
    pub(crate) fn new(
        ws: &'s Path,
        packages_dir: &'s str,
        git: &'s LazyGit<'a>,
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
            changed: 0,
            keep_in_place: false,
            kept: Vec::new(),
            away: Vec::new(),
            clean: Vec::new(),
            slots: None,
        }
    }

    /// Leave each clone with work of the user where it is, at its commit,
    /// and warn. `zan sync` does this, because the user can still be at
    /// work in the clone.
    pub(crate) fn keep_in_place(mut self) -> Self {
        self.keep_in_place = true;
        self
    }

    /// Run the steps in their order. Checkouts that follow each other
    /// run in parallel, at most [`PARALLEL`] at a time, unless the
    /// directory of one is inside the other. The warnings, the kept
    /// clones and the changes come in the order of the steps.
    ///
    /// When a checkout fails, the others of its group still run, and the
    /// steps after the group do not. Each error before the last one goes
    /// to [`Runner::warnings`], and the result is the last one, so the
    /// user sees all of them. If an offline zan does not have the commits,
    /// one error names all of them.
    pub(crate) fn run_all(&mut self, steps: &[Step]) -> Result<(), Diagnostic> {
        let mut rest = steps;
        while !rest.is_empty() {
            let (group, tail) = rest.split_at(group_len(rest));
            rest = tail;
            if let [step] = group {
                self.run(step).map_err(|e| step_failed(step, &e))?;
                continue;
            }
            let mut failed = Vec::new();
            for (step, done) in group.iter().zip(self.run_group(group)) {
                self.warnings.extend(done.warnings);
                self.kept.extend(done.kept);
                self.away.extend(done.away);
                self.clean.extend(done.clean);
                self.changed += done.changed;
                if let Err(e) = done.result {
                    failed.push(step_failed(step, &e));
                }
            }
            if failed.iter().all(|e| e.code() == Code::OfflineMissing) {
                failed = failed
                    .into_iter()
                    .reduce(|first, next| join_missing(first, &next))
                    .into_iter()
                    .collect();
            }
            if let Some(last) = failed.pop() {
                self.warnings.append(&mut failed);
                return Err(last);
            }
        }
        Ok(())
    }

    /// Run the steps of `group` on at most [`PARALLEL`] threads. Each step
    /// gets a runner of its own for its warnings. The result is in the
    /// order of the steps.
    fn run_group(&self, group: &[Step]) -> Vec<Outcome> {
        let next = AtomicUsize::new(0);
        let slots = Slots::new(PARALLEL_CLONES);
        let mut done: Vec<_> = group.iter().map(|_| None).collect();
        thread::scope(|scope| {
            let workers: Vec<_> = (0..PARALLEL.min(group.len()))
                .map(|_| {
                    scope.spawn(|| {
                        let mut mine = Vec::new();
                        loop {
                            let i = next.fetch_add(1, Ordering::Relaxed);
                            let Some(step) = group.get(i) else {
                                return mine;
                            };
                            let mut runner = self.empty();
                            runner.slots = Some(&slots);
                            let result = runner.run(step);
                            mine.push((
                                i,
                                Outcome {
                                    warnings: runner.warnings,
                                    kept: runner.kept,
                                    away: runner.away,
                                    clean: runner.clean,
                                    changed: runner.changed,
                                    result,
                                },
                            ));
                        }
                    })
                })
                .collect();
            for worker in workers {
                let mine = worker
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
                for (i, outcome) in mine {
                    done[i] = Some(outcome);
                }
            }
        });
        done.into_iter().flatten().collect()
    }

    /// A runner with the same settings and no warnings yet.
    fn empty<'x>(&self) -> Runner<'x, 'a>
    where
        's: 'x,
    {
        Runner {
            ws: self.ws,
            packages_dir: self.packages_dir,
            git: self.git,
            user_urls: self.user_urls,
            known: self.known,
            warnings: Vec::new(),
            changed: 0,
            keep_in_place: self.keep_in_place,
            kept: Vec::new(),
            away: Vec::new(),
            clean: Vec::new(),
            slots: self.slots,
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
    fn move_dir(&mut self, from: &str, to: &str) -> Result<(), Error> {
        let from = self.checked(".", from, false)?;
        if fs::symlink_metadata(&from).is_err() {
            return Ok(());
        }
        self.changed += 1;
        let to = native(self.ws, &normalize(to));
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent).map_err(io_error("create", parent))?;
        }
        zan_fs::rename(&from, &to).map_err(io_error("rename", &from))
    }

    /// Put the commit in the clone at `dir`.
    ///
    /// A clone that is at the commit stays. zan sets its remote, as Lake
    /// does. In other cases zan moves the old directory aside, makes a new
    /// clone from the Git store, and moves the `.lake` directory of the
    /// old clone into it. zan removes the old clone if it had no work of
    /// the user. Else it keeps it in `.lake/zan/kept` and warns. With
    /// [`Runner::keep_in_place`], such a clone stays as it is.
    fn checkout(&mut self, dir: &str, url: &str, commit: &str) -> Result<(), Error> {
        let target = self.checked(self.packages_dir, dir, true)?;
        let rev = Rev::parse(commit).map_err(Error::Git)?;
        let remote = remote(self.ws, url, self.user_urls).map_err(Error::Git)?;
        let state = match fs::symlink_metadata(&target) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.changed += 1;
                self.fresh(&rev, &target, &remote)?;
                // Lake makes `.lake` in the package when it first builds
                // it, and the cache get when it first unpacks into it.
                // Made now, the change of the package directory is old by
                // the time the cache get stamps it, and the get need not
                // wait for it.
                let _ = fs::create_dir(target.join(".lake"));
                self.clean.push((dir.to_owned(), commit.to_owned()));
                return Ok(());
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
                self.kept.push(dir.to_owned());
                self.warnings.push(Diagnostic::new(
                    Code::PackageModified,
                    format!("{dir}: repository has local changes"),
                ));
            } else {
                self.clean.push((dir.to_owned(), commit.to_owned()));
            }
            return Ok(());
        }
        let old = state.map(|s| s.origin);
        let changed = match &old {
            // A clone that git cannot read is kept.
            Some(origin) => self
                .user_work(dir, &target, &remote, origin.as_deref())
                .unwrap_or(true),
            None => true,
        };
        if changed && self.keep_in_place {
            self.kept.push(dir.to_owned());
            self.away.push(dir.to_owned());
            let why = if old.is_some() {
                "has changes or commits that a new checkout would lose"
            } else {
                "is not a Git clone"
            };
            self.warnings.push(
                Diagnostic::new(
                    Code::PackageModified,
                    format!("`{dir}` {why}, so zan left it as it is and not at {rev}"),
                )
                .hint("Save your work in another place and remove the directory, then run `zan sync` again"),
            );
            return Ok(());
        }
        self.changed += 1;
        self.replace(dir, &target, &rev, &remote, old.is_some(), changed)?;
        self.clean.push((dir.to_owned(), commit.to_owned()));
        Ok(())
    }

    /// Move the old directory at `target` aside and make a new clone.
    /// `was_clone` tells if the old directory is a clone, and `changed` if
    /// it has work of the user.
    fn replace(
        &mut self,
        dir: &str,
        target: &Path,
        rev: &Rev,
        remote: &RemoteUrl,
        was_clone: bool,
        changed: bool,
    ) -> Result<(), Error> {
        // The aside is at the top of the packages directory, also for a
        // name with `/`, so `tidy` finds it after a kill.
        let rest = under(dir, self.packages_dir).ok_or_else(|| Error::Unsafe {
            path: PathBuf::from(dir),
            reason: "it is not inside its directory".to_owned(),
        })?;
        let name = encode_name(&rest);
        let base_dir = native(self.ws, &normalize(self.packages_dir));
        let aside = base_dir.join(format!("{ASIDE}{}-{name}", unique()));
        zan_fs::rename(target, &aside).map_err(io_error("rename", target))?;
        if let Err(e) = self.fresh(rev, target, remote) {
            let _ = zan_fs::rename(&aside, target);
            return Err(e);
        }
        if was_clone {
            let old_lake = aside.join(".lake");
            if fs::symlink_metadata(&old_lake).is_ok() {
                // The build files of the old commit. Lake keeps them, and
                // checks their traces.
                let _ = zan_fs::rename(&old_lake, target.join(".lake"));
            }
        }
        if !changed {
            // With the name of a copy that is not complete, [`tidy`]
            // deletes it. It puts an aside back.
            let old = base_dir.join(format!("{COPY}{}", unique()));
            let old = match zan_fs::rename(&aside, &old) {
                Ok(()) => old,
                Err(_) => aside,
            };
            if let Err(e) = zan_fs::remove_dir_all(&old) {
                self.warnings.push(left_warning(&old, &e));
            }
            return Ok(());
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
        zan_fs::rename(&target, &aside).map_err(io_error("rename", &target))?;
        match zan_fs::remove_dir_all(&aside) {
            Ok(()) => Ok(Removal::Removed),
            Err(e) => Ok(Removal::NotDeleted {
                aside,
                cause: e.to_string(),
            }),
        }
    }

    /// Make a new clone at `target`, which does not exist.
    fn fresh(&mut self, rev: &Rev, target: &Path, remote: &RemoteUrl) -> Result<(), Error> {
        let _slot = self.slots.map(Slots::take);
        let repos = self.git.repos().map_err(Error::Git)?;
        let repo = repos.open(remote).map_err(Error::Git)?;
        let left = repo
            .checkout(rev, target, remote.as_str(), remote)
            .map_err(Error::Git)?;
        self.warnings.extend(
            left.iter()
                .map(|left| left_warning(&left.path, &left.cause)),
        );
        Ok(())
    }

    /// Copy a directory, as Lake's `copyDirAll` does after it removes the
    /// target. zan copies into a temporary directory first, so a failure
    /// leaves the old target.
    fn copy(&mut self, from: &str, to: &str) -> Result<(), Error> {
        self.changed += 1;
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
            zan_fs::clean_dir(&tmp);
            return Err(e);
        }
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.is_dir() => {
                zan_fs::remove_dir_all(&target).map_err(io_error("remove", &target))?;
            }
            // A link is removed, not followed.
            Ok(_) => zan_fs::remove_file(&target).map_err(io_error("remove", &target))?,
            Err(_) => {}
        }
        zan_fs::rename(&tmp, &target).map_err(io_error("rename", &tmp))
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

/// The steps that change something on the disk, for a dry run. A
/// [`Runner`] does not change a clone that is at its commit, or a packages
/// directory that is not there. This only reads the disk.
pub(crate) fn changing<'s>(
    ws: &Path,
    git: &mut LazyGit<'_>,
    steps: &'s [Step],
) -> Result<Vec<&'s Step>, Error> {
    // A rename that the dry run does not do: the clones are at the old path.
    let mut renamed: Option<(&str, &str)> = None;
    let mut out = Vec::new();
    for step in steps {
        let changes = match step {
            Step::MovePackagesDir { from, to } => {
                let there = fs::symlink_metadata(native(ws, &normalize(from))).is_ok();
                if there {
                    renamed = Some((from, to));
                }
                there
            }
            Step::Checkout { dir, commit, .. } => {
                let now = renamed
                    .and_then(|(from, to)| Some(join(from, &under(dir, to)?)))
                    .unwrap_or_else(|| dir.clone());
                let target = native(ws, &normalize(&now));
                let is_dir = fs::symlink_metadata(&target).is_ok_and(|meta| meta.is_dir());
                let state = if is_dir {
                    let git = git.git().map_err(Error::Git)?;
                    git.clone_state(&target).map_err(Error::Git)?
                } else {
                    None
                };
                let head = state.and_then(|state| state.head);
                head.is_none_or(|head| head.as_str() != commit)
            }
            Step::Copy { .. } => true,
        };
        if changes {
            out.push(step);
        }
    }
    Ok(out)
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
            if let Err(e) = zan_fs::remove_dir_all(&path) {
                warnings.push(left_warning(&path, &e));
            }
            continue;
        }
        let Some(rest) = file_name.strip_prefix(ASIDE) else {
            continue;
        };
        // The rest is `PID-NANOS-COUNT-NAME`, and the name has escapes.
        let encoded = rest.splitn(4, '-').nth(3).unwrap_or_default();
        let place = decode_name(encoded).filter(|rel| put_back_to(&dir, rel));
        if let Some(rel) = &place {
            let target = native(&dir, rel);
            if fs::symlink_metadata(&target).is_err() {
                zan_fs::rename(&path, &target).map_err(io_error("rename", &path))?;
                continue;
            }
        }
        let shown = place.unwrap_or_else(|| "package".to_owned());
        let flat = if encoded.is_empty() {
            "package"
        } else {
            encoded
        };
        let kept = keep(ws, flat, &path);
        warnings.push(kept_warning(
            &format!("an earlier `zan update` stopped and left the old clone of `{shown}` aside"),
            &kept,
        ));
    }
    Ok(warnings)
}

/// The path `rel` of a clone under the packages directory as one name:
/// `%` becomes `%25`, `/` becomes `%2F` and `\\` becomes `%5C`.
fn encode_name(rel: &str) -> String {
    let mut name = String::with_capacity(rel.len());
    for c in rel.chars() {
        match c {
            '%' => name.push_str("%25"),
            '/' => name.push_str("%2F"),
            '\\' => name.push_str("%5C"),
            c => name.push(c),
        }
    }
    name
}

/// The path of [`encode_name`] back. `None` if the name is not one that
/// zan makes.
fn decode_name(name: &str) -> Option<String> {
    let mut rel = String::with_capacity(name.len());
    let mut rest = name;
    while let Some(at) = rest.find('%') {
        rel.push_str(&rest[..at]);
        let (c, after) = match rest.get(at..at + 3)? {
            "%25" => ('%', at + 3),
            "%2F" => ('/', at + 3),
            "%5C" => ('\\', at + 3),
            _ => return None,
        };
        rel.push(c);
        rest = &rest[after..];
    }
    rel.push_str(rest);
    Some(rel)
}

/// Whether zan can put a clone back at `rel` in the packages directory
/// `dir`: each part is a normal name, and each parent exists and is a
/// directory, not a symbolic link.
fn put_back_to(dir: &Path, rel: &str) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || *p == "." || *p == ".." || p.contains('\\'))
        || parts[0].starts_with('.')
    {
        return false;
    }
    let mut path = dir.to_path_buf();
    for part in &parts[..parts.len() - 1] {
        path.push(part);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => {}
            _ => return false,
        }
    }
    true
}

/// Move a directory with work of the user to `.lake/zan/kept`. If zan
/// cannot move it, it stays where it is. Gives where it is.
fn keep(ws: &Path, name: &str, aside: &Path) -> PathBuf {
    let kept_dir = ws.join(".lake").join("zan").join("kept");
    let kept = kept_dir.join(format!("{name}-{}", unique()));
    if fs::create_dir_all(&kept_dir).is_ok() && zan_fs::rename(aside, &kept).is_ok() {
        kept
    } else {
        aside.to_path_buf()
    }
}

/// The warning about a temporary directory that zan could not remove. Its
/// name is unique, so it does not stop the command.
fn left_warning(path: &Path, cause: &io::Error) -> Diagnostic {
    Diagnostic::new(
        Code::FilesInUse,
        format!("could not remove the old files in {}", path.display()),
    )
    .detail(cause.to_string())
    .hint("You can go on. The next zan command that changes the packages removes them")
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

/// How many steps at the start of `steps` run as one group: the
/// checkouts that follow each other, up to one whose directory is inside
/// another of the group, or the same. Each other step is a group of one.
fn group_len(steps: &[Step]) -> usize {
    let mut dirs: Vec<String> = Vec::new();
    for step in steps {
        let Step::Checkout { dir, .. } = step else {
            break;
        };
        // A file system can ignore the case of names.
        let dir = normalize(dir).to_lowercase();
        let nested = |other: &String| {
            *other == dir || under(&dir, other).is_some() || under(other, &dir).is_some()
        };
        if dirs.iter().any(nested) {
            break;
        }
        dirs.push(dir);
    }
    dirs.len().max(1)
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

    fn checkout(dir: &str) -> Step {
        Step::Checkout {
            dir: dir.to_owned(),
            url: "https://example.invalid/x".to_owned(),
            commit: "1".repeat(40),
        }
    }

    #[test]
    fn a_group_has_the_checkouts_that_do_not_nest() {
        let p = |name: &str| checkout(&format!(".lake/packages/{name}"));
        let mv = Step::MovePackagesDir {
            from: "a".to_owned(),
            to: "b".to_owned(),
        };
        assert_eq!(group_len(&[p("a"), p("b"), p("c")]), 3);
        assert_eq!(group_len(&[p("a"), p("b"), mv.clone(), p("c")]), 2);
        assert_eq!(group_len(&[mv, p("a")]), 1);
        assert_eq!(group_len(&[p("a"), p("b"), p("a/x"), p("c")]), 2);
        assert_eq!(group_len(&[p("a/x"), p("a")]), 1);
        assert_eq!(group_len(&[p("A"), p("a")]), 1);
        assert_eq!(group_len(&[p("ab"), p("a")]), 2);
    }

    #[test]
    fn names_of_asides_go_back_to_paths() {
        for rel in ["a", "a/b", "50%/x", r"a\b", "%2F"] {
            assert_eq!(decode_name(&encode_name(rel)).as_deref(), Some(rel));
        }
        assert_eq!(encode_name("a/b%"), "a%2Fb%25");
        assert_eq!(decode_name("a%2"), None);
        assert_eq!(decode_name("a%41"), None);
    }

    #[test]
    fn tidy_puts_back_a_clone_with_a_slash_in_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let packages = ws.join(".lake/packages");
        fs::create_dir_all(packages.join("a")).unwrap();
        // The new clone of `a/b` was not made yet.
        let aside = packages.join(".zan-aside-1-2-3-a%2Fb");
        fs::create_dir_all(&aside).unwrap();
        fs::write(aside.join("mine.txt"), "mine").unwrap();
        assert_eq!(tidy(ws, ".lake/packages").unwrap().len(), 0);
        assert!(packages.join("a/b/mine.txt").is_file());
        assert!(!aside.exists());

        // The new clone is there: the old one is kept with a flat name.
        fs::create_dir_all(&aside).unwrap();
        let warnings = tidy(ws, ".lake/packages").unwrap();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].message().contains("`a/b`"), "{warnings:?}");
        let kept: Vec<String> = fs::read_dir(ws.join(".lake/zan/kept"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(kept.len(), 1);
        assert!(kept[0].starts_with("a%2Fb-"), "{kept:?}");

        // A name that leaves the packages directory is never put back.
        let evil = packages.join(".zan-aside-1-2-3-..%2Fx");
        fs::create_dir_all(&evil).unwrap();
        assert_eq!(tidy(ws, ".lake/packages").unwrap().len(), 1);
        assert!(!ws.join(".lake/x").exists());
        assert!(!evil.exists());
    }

    /// Leave a file in `dir` that nobody can remove while the result
    /// lives, or give `None` if this user can remove each file.
    #[cfg(unix)]
    fn stuck(dir: &Path) -> Option<impl Drop> {
        use std::os::unix::fs::PermissionsExt;

        struct Open(PathBuf);
        impl Drop for Open {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
            }
        }

        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("file"), b"").unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
        let open = Open(dir.to_path_buf());
        // Root can write in each directory.
        fs::write(dir.join("probe"), b"").is_err().then_some(open)
    }

    #[cfg(windows)]
    #[allow(
        clippy::unnecessary_wraps,
        reason = "the function for Unix can give `None`"
    )]
    fn stuck(dir: &Path) -> Option<fs::File> {
        use std::os::windows::fs::OpenOptionsExt;

        fs::create_dir_all(dir).unwrap();
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).share_mode(0);
        Some(options.open(dir.join("file")).unwrap())
    }

    #[test]
    fn tidy_goes_on_when_a_copy_stays() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let packages = ws.join(".lake/packages");
        let copy = packages.join(".zan-copy-1-2-3");
        let Some(held) = stuck(&copy) else {
            return;
        };
        let aside = packages.join(".zan-aside-1-2-3-a");
        fs::create_dir_all(&aside).unwrap();
        let warnings = tidy(ws, ".lake/packages").unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(warnings[0].code(), Code::FilesInUse);
        assert!(warnings[0].message().contains(".zan-copy-1-2-3"));
        assert!(packages.join("a").is_dir());

        // The next run removes it.
        drop(held);
        assert_eq!(tidy(ws, ".lake/packages").unwrap().len(), 0);
        assert!(!copy.exists());
    }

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
        let git = LazyGit::new(&store, false);
        let urls = BTreeSet::new();
        let known = BTreeMap::new();
        let runner = Runner::new(&ws, ".lake/packages", &git, &urls, &known);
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
        let git = LazyGit::new(&store, false);
        let urls = BTreeSet::new();
        let known = BTreeMap::new();
        let mut runner = Runner::new(&ws, "dep/pkgs", &git, &urls, &known);
        runner.copy("dep", "dep/pkgs/dep").unwrap();
        let copied = ws.join("dep/pkgs/dep");
        assert_eq!(fs::read_to_string(copied.join("a.txt")).unwrap(), "a");
        assert_eq!(fs::read_to_string(copied.join("sub/b.txt")).unwrap(), "b");
        assert!(!copied.join("old.txt").exists());
        // The target is inside the source, and the copy does not copy it.
        assert!(!copied.join("pkgs/dep").exists());
    }
}
