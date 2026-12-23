//! Reads of small files at commits of a remote, with no history:
//! [`Peek`].

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{Error, NotInStore};
use crate::git::Git;
use crate::refs::SavedRefs;
use crate::repo::{GitStore, RemoteRefs, Repo, check_path, read_blob, saved_or_offline};
use crate::rev::Rev;
use crate::toolchain_file::SavedFile;
use crate::url::RemoteUrl;

/// The filter of a fetch of [`Peek`]: the commit, its trees and its small
/// files. `lean-toolchain` is one short line, so it comes in the same
/// fetch. git fetches a larger file when zan reads it, in one more
/// request.
pub const PEEK_FILTER: &str = "blob:limit=256";

/// A temporary bare repository in `tmp/` of the store, for one remote. It
/// fetches commits with `--depth=1`, so it gets no history.
///
/// A fetch into the store repository ([`GitStore::open`]) also gets the
/// tags and the history of the commit, as Lake does. For Mathlib these
/// are more than 10 MB. A question such as "which toolchain does this tag
/// need" does not need them. One fetch of a peek gets the trees of each
/// commit that it asks for, which is less than 1 MB for a Mathlib commit.
///
/// If offline mode is on and the remote is not on the disk, a peek reads
/// the commits that the repository of the store has.
///
/// zan saves each `lean-toolchain` that a peek reads, as
/// [`Repo::read_file`] does, and a later read needs no fetch.
///
/// The directory is removed when the peek is dropped.
#[derive(Debug)]
pub struct Peek<'a> {
    git: &'a Git,
    store: &'a GitStore,
    dir: PathBuf,
    /// Whether the repository in `dir` is there. zan makes it before the
    /// first fetch, so a run that needs no commit makes nothing.
    made: bool,
    from: RemoteUrl,
    saved: Option<SavedRefs>,
    /// The repository of the store, if git cannot ask the remote.
    stored: Option<Repo<'a>>,
    /// The commits that a fetch got.
    fetched: BTreeSet<String>,
}

impl GitStore {
    /// A new peek at the remote `from`.
    ///
    /// # Errors
    ///
    /// Offline mode is on and the repository of the store cannot be
    /// opened.
    pub fn peek(&self, from: &RemoteUrl) -> Result<Peek<'_>, Error> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let stored = if self.git().can_ask(from) {
            None
        } else {
            Some(self.open(from)?)
        };
        let dir = self
            .tmp_dir()
            .join(format!("peek-{}-{n}", std::process::id()));
        Ok(Peek {
            git: self.git(),
            store: self,
            dir,
            made: false,
            from: from.clone(),
            saved: self.saved_refs(from),
            stored,
            fetched: BTreeSet::new(),
        })
    }
}

impl Peek<'_> {
    /// The branches and tags of the remote, and the branch that `HEAD`
    /// points to. It asks for no other refs, as [`Repo::ls_remote`] does.
    ///
    /// zan saves the answer. In offline mode, this gives the last answer,
    /// with its time in [`RemoteRefs::saved`].
    ///
    /// # Errors
    ///
    /// git fails, for example with no network, or offline mode is on and
    /// there is no saved answer.
    ///
    /// [`Repo::ls_remote`]: crate::Repo::ls_remote
    pub fn ls_remote(&self) -> Result<RemoteRefs, Error> {
        if !self.git.can_ask(&self.from) {
            return saved_or_offline(self.git, self.saved.as_ref(), &self.from);
        }
        let out = self.list()?;
        if let Some(saved) = &self.saved {
            saved.write(&out);
        }
        Ok(out)
    }

    /// `HEAD`, the branches and the tags, in one request and with no
    /// repository.
    ///
    /// With the name `HEAD`, the server sends all refs, also the pull
    /// requests, and zan keeps only these. This is as much data as the
    /// request for `HEAD` of [`Repo::ls_remote`], which also asks for the
    /// branches and tags in a second request. With protocol version 0,
    /// the server sends all refs in each case.
    ///
    /// git needs no repository for `ls-remote`. It runs in `tmp/` of the
    /// store, and it does not look for a repository above it, because the
    /// top of the store has an empty `.git` file.
    fn list(&self) -> Result<RemoteRefs, Error> {
        let tmp = self.store.tmp_dir();
        fs::create_dir_all(tmp).map_err(Error::io("create directory", tmp))?;
        let mut cmd = self.git.remote(&self.from);
        cmd.current_dir(tmp);
        if let Some(top) = tmp.parent() {
            cmd.env("GIT_CEILING_DIRECTORIES", top);
        }
        cmd.args([
            "ls-remote",
            "--symref",
            "origin",
            "HEAD",
            "refs/heads/*",
            "refs/tags/*",
        ]);
        let output = self.git.run(cmd, "ls-remote", Some(&self.from))?;
        let mut out = RemoteRefs::parse(&String::from_utf8_lossy(&output.stdout));
        out.refs.retain(|r| {
            r.name == "HEAD"
                || r.name.starts_with("refs/heads/")
                || r.name.starts_with("refs/tags/")
        });
        Ok(out)
    }

    /// Makes the repository in `dir`, if it is not there.
    fn make(&mut self) -> Result<(), Error> {
        if self.made {
            return Ok(());
        }
        let tmp = self.store.tmp_dir();
        fs::create_dir_all(tmp).map_err(Error::io("create directory", tmp))?;
        // A directory that an earlier process with the same id left.
        if self.dir.exists() {
            fs::remove_dir_all(&self.dir).map_err(Error::io("remove", &self.dir))?;
        }
        let mut init = self.git.local();
        init.args(["init", "--quiet", "--bare", "--template="])
            .arg(&self.dir);
        self.git.run(init, "init", None)?;
        self.made = true;
        Ok(())
    }

    /// The directory of the repository. It is there only after a fetch.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether a fetch got the commit `rev`.
    pub fn has(&self, rev: &Rev) -> bool {
        self.fetched.contains(rev.as_str())
    }

    /// The repository of the store, if git cannot ask the remote and the
    /// store has the commit of `oid`.
    fn stored_with(&self, oid: &Rev) -> Result<Option<&Repo<'_>>, Error> {
        match &self.stored {
            Some(repo) if repo.has_commit(oid)? => Ok(Some(repo)),
            _ => Ok(None),
        }
    }

    /// Fetches the commits `revs` that the peek does not have, in one
    /// request.
    ///
    /// # Errors
    ///
    /// git fails, for example because the remote does not have one of the
    /// commits, or offline mode is on.
    pub fn fetch(&mut self, revs: &[Rev]) -> Result<(), Error> {
        let mut todo: Vec<&Rev> = revs.iter().filter(|r| !self.has(r)).collect();
        todo.sort_by_key(|r| r.as_str());
        todo.dedup();
        if todo.is_empty() {
            return Ok(());
        }
        if !self.git.can_ask(&self.from) {
            return Err(Error::Offline {
                url: self.git.shown(&self.from),
                missing: NotInStore::Commit(todo[0].to_string()),
            });
        }
        self.make()?;
        // The repository is removed at the end, so git need not clean it.
        let mut cmd = self.git.remote(&self.from);
        cmd.args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"])
            .arg("--git-dir")
            .arg(&self.dir)
            .args([
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-recurse-submodules",
                "--depth=1",
                &format!("--filter={PEEK_FILTER}"),
                "origin",
            ]);
        for rev in &todo {
            cmd.arg(format!("+{rev}:refs/zan/{rev}"));
        }
        self.git.run(cmd, "fetch", Some(&self.from))?;
        self.fetched
            .extend(todo.into_iter().map(|r| r.as_str().to_owned()));
        Ok(())
    }

    /// Reads the file `path` at the commit `rev`, as
    /// [`Repo::read_file`](crate::Repo::read_file) does. Fetches the
    /// commit alone if the peek does not have it.
    ///
    /// # Errors
    ///
    /// As [`Repo::read_file`](crate::Repo::read_file).
    pub fn read_file(&mut self, rev: &Rev, path: &str) -> Result<Option<Vec<u8>>, Error> {
        check_path(path)?;
        if let Some(saved) = self.saved_file(rev, path) {
            return Ok(saved.into_bytes());
        }
        if let Some(repo) = self.stored_with(rev)? {
            return repo.read_file(rev, path, &self.from);
        }
        self.fetch(std::slice::from_ref(rev))?;
        let bytes = read_blob(self.git, &self.dir, rev, path, &self.from)?;
        self.store
            .save_file(&self.from, rev, path, bytes.as_deref());
        Ok(bytes)
    }

    /// The saved `lean-toolchain` at `path` in the commit `rev`, as
    /// [`GitStore::saved_file`] gives it. A read of a saved file needs no
    /// fetch.
    pub fn saved_file(&self, rev: &Rev, path: &str) -> Option<SavedFile> {
        self.store.saved_file(&self.from, rev, path)
    }

    /// The commit of the object `oid` in the remote, as
    /// [`Repo::commit_of`](crate::Repo::commit_of) gives it. `None` if the
    /// remote does not have the object, or if it is not a commit and not
    /// a tag of one.
    ///
    /// # Errors
    ///
    /// git fails for another cause.
    pub fn commit_of(&mut self, oid: &Rev) -> Result<Option<Rev>, Error> {
        if let Some(repo) = self.stored_with(oid)? {
            return repo.commit_of(oid, &self.from);
        }
        match self.fetch(std::slice::from_ref(oid)) {
            Ok(()) => {}
            Err(err) if err.is_missing_object() => return Ok(None),
            Err(err) => return Err(err),
        }
        let mut cmd = self.git.local();
        cmd.arg("--git-dir").arg(&self.dir).args([
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &format!("{oid}^{{commit}}"),
        ]);
        let output = cmd
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|source| Error::GitMissing {
                program: self.git.program().to_path_buf(),
                source,
            })?;
        if !output.status.success() {
            return Ok(None);
        }
        let text = String::from_utf8_lossy(&output.stdout);
        Ok(Rev::parse(text.trim()).ok())
    }

    /// The size of the packs that the fetches wrote, in bytes: about what
    /// came over the network, after the refs.
    pub fn pack_bytes(&self) -> u64 {
        let Ok(entries) = fs::read_dir(self.dir.join("objects").join("pack")) else {
            return 0;
        };
        entries
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "pack"))
            .filter_map(|e| e.metadata().ok())
            .map(|m| m.len())
            .sum()
    }
}

impl Drop for Peek<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}
