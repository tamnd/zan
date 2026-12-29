//! The store repositories in `git-v1/` and the package checkouts that
//! zan makes from them.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use zan_errors::Code;
use zan_fs::{LinkMode, LockOptions, crash_point};
use zan_store::Store;

use crate::config;
use crate::error::{Error, NotInStore};
use crate::git::{Git, GitVersion};
use crate::lock::RepoLock;
use crate::pack::{RevPack, pack_name, sync_read_only};
use crate::quarantine::Quarantine;
use crate::refs::{self, SavedRefs};
use crate::rev::Rev;
use crate::toolchain_file::{Entry, SavedFile, is_toolchain_file};
use crate::url::{RemoteUrl, RepoId};

/// The bucket of the store that holds the git repositories.
pub const BUCKET: &str = "git-v1";

/// The filter of each fetch into the store: commits only. git fetches
/// the trees and the files of a revision when zan checks it out or reads
/// a file of it, in one request each.
pub const FILTER: &str = "tree:0";

/// The first git whose `fetch` reads the objects to fetch from its input
/// (`--stdin`), with `--no-write-fetch-head` and the `noop` negotiation.
const FETCH_STDIN: GitVersion = GitVersion {
    major: 2,
    minor: 29,
    patch: 0,
};

/// The most fetches of [`Repo::make_pack`] for the trees and files of one
/// revision. It needs two: the trees, then the files.
const MISSING_ROUNDS: usize = 4;

/// The git repositories of a store, one for each remote, in
/// `git-v1/<16 hex digits>/`.
///
/// Each one is a bare partial clone that holds only the objects that zan
/// asked for. Its config has no remote URL, so no password is stored. zan
/// gives the URL to each git command. The config keeps the normalized URL
/// as `zan.url`, and [`GitStore::open`] compares it.
///
/// Each repository also keeps the pack of each revision that zan checked
/// out, in `git-v1/<id>/zan-packs/<rev>.{pack,idx,tags}`. The checkouts
/// get this pack as a hard link (see [`Repo::checkout`]).
///
/// A lock file `git-v1/<id>.lock` lets one zan process at a time change a
/// repository. A fetch that a crash stopped leaves lock files and
/// temporary packs of git. The next process that takes the lock removes
/// them.
///
/// A kill of zan does not stop its git. So each git that changes the refs
/// or fetches into the repository also holds the lock (see
/// [`zan_fs::LockFile::for_child`]), and the next zan waits for it. Two commands
/// read a list on their standard input and do not hold the lock: the fetch
/// of the objects for [`Repo::make_pack`], and `git pack-objects`. They
/// change no ref, and each file that they make has a new name or the hash
/// of its content as its name.
///
/// zan can also use a store that it cannot write. Then a checkout works if
/// the store has the pack of the commit, and [`Error::ReadOnly`] says that
/// the store does not have what a command needs.
#[derive(Debug, Clone)]
pub struct GitStore {
    git: Git,
    dir: PathBuf,
    refs: PathBuf,
    toolchain_files: PathBuf,
    tmp: PathBuf,
    root: PathBuf,
    sync: bool,
    pub(crate) lock: LockOptions,
    link: LinkMode,
    #[cfg_attr(not(unix), allow(dead_code))]
    copies: bool,
    /// The store trees that this run made, and for each one whether this
    /// run found it damaged after it made it. See [`crate::tree`]. A
    /// clone shares it: the clone is in the same run.
    #[cfg_attr(not(unix), allow(dead_code))]
    made_trees: Arc<Mutex<HashMap<PathBuf, bool>>>,
}

impl GitStore {
    /// The repositories of `store`, used with `git`.
    pub fn new(store: &Store, git: Git) -> Self {
        Self {
            git,
            dir: store.root().join(BUCKET),
            refs: store.root().join(zan_store::INDEX).join("refs"),
            toolchain_files: store
                .root()
                .join(zan_store::INDEX)
                .join(crate::TOOLCHAIN_FILES),
            tmp: store.tmp().to_path_buf(),
            root: store.root().to_path_buf(),
            sync: store.syncs(),
            lock: LockOptions::exclusive(),
            link: LinkMode::Hardlink,
            copies: true,
            made_trees: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Sets the first mode that a checkout tries for the pack of the
    /// revision. The default is [`LinkMode::Hardlink`]. When a mode fails,
    /// for example because the package is on another file system, the
    /// checkout tries the next one, and [`LinkMode::Copy`] is last.
    ///
    /// A link mode that the caller sets also stops the copies of the
    /// store trees (see [`GitStore::with_tree_copies`]): git writes the
    /// files of each package with `read-tree`.
    #[must_use]
    pub fn with_link_mode(mut self, first: LinkMode) -> Self {
        self.link = first;
        self.copies = false;
        self
    }

    /// Sets whether a checkout copies the files of a package from the
    /// store tree of its revision. The default is `true`. With `false`,
    /// git writes the files of each package with `read-tree`, as before
    /// zan kept store trees. See [`Repo::checkout`].
    #[must_use]
    pub fn with_tree_copies(mut self, copies: bool) -> Self {
        self.copies = copies;
        self
    }

    /// Whether a checkout copies the files from a store tree. Only Unix
    /// has store trees.
    #[cfg(unix)]
    pub(crate) fn copies(&self) -> bool {
        self.copies
    }

    /// Opens the store again, with the sync setting of the store that
    /// made this `GitStore`. gc of the packs uses it.
    pub(crate) fn open_store(&self) -> Result<Store, Error> {
        Ok(Store::open(&self.root)?.sync(self.sync))
    }

    /// Opens the store for the store trees only. It does not sync, also
    /// when the store of this `GitStore` syncs: see [`crate::tree`]. The
    /// packs and each other store keep their syncs.
    #[cfg(unix)]
    pub(crate) fn tree_store(&self) -> Result<Store, Error> {
        Ok(Store::open(&self.root)?.sync(false))
    }

    /// The made trees of this run, also after a panic of another thread.
    #[cfg(unix)]
    fn made_guard(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, bool>> {
        self.made_trees
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Records that this run made the store tree `path`.
    #[cfg(unix)]
    pub(crate) fn tree_made(&self, path: &Path) {
        self.made_guard().insert(path.to_path_buf(), false);
    }

    /// Records that the store tree `path` is damaged. Gives `true` if this
    /// run made it: then zan does not make it again in this run.
    #[cfg(unix)]
    pub(crate) fn tree_damaged(&self, path: &Path) -> bool {
        self.made_guard().get_mut(path).is_some_and(|damaged| {
            *damaged = true;
            true
        })
    }

    /// Whether this run made the store tree `path` and then found it
    /// damaged.
    #[cfg(unix)]
    pub(crate) fn tree_failed(&self, path: &Path) -> bool {
        self.made_guard().get(path).copied().unwrap_or(false)
    }

    /// The first mode that a checkout tries for the pack of the revision.
    pub fn link_mode(&self) -> LinkMode {
        self.link
    }

    /// The file with the last refs of `url`, if zan saves them. The refs
    /// of a mirror have their own file.
    pub(crate) fn saved_refs(&self, url: &RemoteUrl) -> Option<SavedRefs> {
        SavedRefs::new(&self.refs, &self.git.asked(url))
    }

    /// The saved file of `path` at the commit `rev` of `url`, if zan saves
    /// that file: see [`crate::toolchain_file`].
    fn toolchain_file(&self, url: &RemoteUrl, rev: &Rev, path: &str) -> Option<Entry> {
        is_toolchain_file(path).then(|| Entry::new(&self.toolchain_files, url, rev, path))
    }

    /// The saved answer for the `lean-toolchain` at `path` in the commit
    /// `rev` of `url`, or `None` if zan saved nothing. Other files than
    /// `lean-toolchain` are not saved.
    pub fn saved_file(&self, url: &RemoteUrl, rev: &Rev, path: &str) -> Option<SavedFile> {
        self.toolchain_file(url, rev, path)?.read()
    }

    /// Saves the result of a read of `path` at `rev` of `url`, if it is a
    /// `lean-toolchain`. `bytes` is `None` if the commit has no file there.
    pub(crate) fn save_file(&self, url: &RemoteUrl, rev: &Rev, path: &str, bytes: Option<&[u8]>) {
        if let Some(file) = self.toolchain_file(url, rev, path) {
            file.write(bytes);
        }
    }

    /// The `tmp/` directory of the store.
    pub(crate) fn tmp_dir(&self) -> &Path {
        &self.tmp
    }

    /// Takes the lock of the repository `git-v1/<name>`. If zan cannot
    /// write the store, this gives a [`RepoLock`] that only reads.
    pub(crate) fn lock_repo(&self, name: &str) -> Result<RepoLock, Error> {
        let path = self.dir.join(format!("{name}.lock"));
        let taken = fs::create_dir_all(&self.dir)
            .map_err(Error::io("create directory", &self.dir))
            .and_then(|()| Ok(self.lock.lock(&path, |_| {})?));
        match taken {
            Err(e) if e.is_not_writable() => RepoLock::to_read(path),
            taken => taken.map(RepoLock::Write),
        }
    }

    /// Sets the time to wait for the lock of a repository. `None` waits
    /// with no limit.
    #[must_use]
    pub fn with_lock_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.lock = self.lock.timeout(timeout);
        self
    }

    /// The git program.
    pub fn git(&self) -> &Git {
        &self.git
    }

    /// The directory `git-v1/`.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The repository for `url`. It does not have to exist: the first
    /// fetch makes it, and makes a damaged one again. If it exists and
    /// its `zan.url` is another URL than the normalized form of `url`,
    /// this is [`Error::UrlMismatch`].
    pub fn open(&self, url: &RemoteUrl) -> Result<Repo<'_>, Error> {
        let id = url.id();
        let repo = Repo {
            path: self.dir.join(id.as_str()),
            store: self,
            url: url.clone(),
            id,
        };
        repo.check_url()?;
        Ok(repo)
    }
}

/// One repository of the store. Make it with [`GitStore::open`].
#[derive(Debug)]
pub struct Repo<'a> {
    store: &'a GitStore,
    url: RemoteUrl,
    id: RepoId,
    path: PathBuf,
}

impl Repo<'_> {
    /// The name of the repository.
    pub fn id(&self) -> &RepoId {
        &self.id
    }

    /// The directory of the repository.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The URL that names the repository.
    pub fn url(&self) -> &RemoteUrl {
        &self.url
    }

    pub(crate) fn store(&self) -> &GitStore {
        self.store
    }

    /// Whether the store has the commit `rev`: the ref `refs/zan/<rev>`
    /// holds `rev`. It does not start git. A ref file that a power loss
    /// left empty is not a ref, and the next fetch writes it again.
    pub fn has(&self, rev: &Rev) -> bool {
        let name = format!("refs/zan/{rev}");
        if let Ok(text) = fs::read(self.path.join(&name)) {
            return text.trim_ascii_end() == rev.as_str().as_bytes();
        }
        fs::read_to_string(self.path.join("packed-refs")).is_ok_and(|text| {
            text.lines().any(|line| {
                line.split_once(' ')
                    .is_some_and(|(id, r)| id == rev.as_str() && r == name)
            })
        })
    }

    /// Fetches the commit `rev` from `from` into the store, with
    /// [`FILTER`]. `from` is the URL of the repository or of a mirror.
    /// Gives `false` if the store had the commit and zan did not fetch.
    ///
    /// The same fetch gets the tags of `from`, with the same filter, as
    /// Lake does. If the tags make the fetch fail, zan fetches `rev` alone
    /// and the store keeps the tags that it had.
    ///
    /// # Errors
    ///
    /// git fails. In offline mode, a commit that the store does not have is
    /// [`Error::Offline`].
    pub fn fetch(&self, rev: &Rev, from: &RemoteUrl) -> Result<bool, Error> {
        let lock = self.lock()?;
        self.prepare(&lock)?;
        self.fetch_locked(rev, from, &lock)
    }

    /// Reads the file `path` at the commit `rev`, for example
    /// `lakefile.toml`. Fetches the commit, the trees and the file if the
    /// store does not have them. Gives `None` if the commit has nothing at
    /// `path`, and [`Error::NotAFile`] if it has a directory, a symbolic
    /// link or a submodule there. A failed fetch is an error, not `None`.
    ///
    /// zan saves each `lean-toolchain` that it reads, and also that a
    /// commit has none. A later read gives the saved answer, with no fetch
    /// and also offline.
    pub fn read_file(
        &self,
        rev: &Rev,
        path: &str,
        from: &RemoteUrl,
    ) -> Result<Option<Vec<u8>>, Error> {
        check_path(path)?;
        if let Some(saved) = self.store.saved_file(from, rev, path) {
            return Ok(saved.into_bytes());
        }
        let lock = self.lock()?;
        self.prepare(&lock)?;
        self.fetch_locked(rev, from, &lock)?;
        let bytes = read_blob(&self.store.git, &self.path, rev, path, from, Some(&lock))?;
        self.store.save_file(from, rev, path, bytes.as_deref());
        Ok(bytes)
    }

    /// Whether the commit `rev` has a file, a directory, a symbolic link
    /// or a submodule at `path`. `.` is the top directory, which each
    /// commit has. Fetches as [`Repo::read_file`] does.
    pub fn exists(&self, rev: &Rev, path: &str, from: &RemoteUrl) -> Result<bool, Error> {
        if path != "." {
            check_path(path)?;
        }
        let lock = self.lock()?;
        self.prepare(&lock)?;
        self.fetch_locked(rev, from, &lock)?;
        if path == "." {
            return Ok(true);
        }
        let listed = self.list(rev, path, from, &lock)?;
        Ok(TreeEntry::find(&listed, path).is_some())
    }

    /// Whether the store already has the commit `rev`. This does not
    /// fetch, and it does not take the lock: git only reads.
    ///
    /// # Errors
    ///
    /// git cannot start.
    pub fn has_commit(&self, rev: &Rev) -> Result<bool, Error> {
        if !self.path.is_dir() {
            return Ok(false);
        }
        let git = &self.store.git;
        let mut cmd = git.local_no_fetch();
        cmd.arg("--git-dir")
            .arg(&self.path)
            .args(["cat-file", "-e", &format!("{}^{{commit}}", rev.as_str())])
            .stdin(std::process::Stdio::null());
        let output = cmd.output().map_err(|source| Error::GitMissing {
            program: git.program().to_path_buf(),
            source,
        })?;
        Ok(output.status.success())
    }

    /// The output of `git ls-tree` for one path. The caller holds the lock.
    ///
    /// `ls-tree` exits with 0 and prints nothing if the path is absent.
    /// Each other failure, for example of the fetch of a tree, exits with
    /// another code. git reads the path as a pattern, so zan asks for a
    /// literal path, and the caller keeps only the entry with this exact
    /// name.
    fn list(
        &self,
        rev: &Rev,
        path: &str,
        from: &RemoteUrl,
        lock: &RepoLock,
    ) -> Result<Vec<u8>, Error> {
        let git = &self.store.git;
        let mut ls = git.remote(from);
        ls.arg("--literal-pathspecs")
            .arg("--git-dir")
            .arg(&self.path)
            .args(["ls-tree", "-z", "--full-tree", rev.as_str(), "--", path]);
        let output = git
            .run_locked(ls, "ls-tree", Some(from), lock)
            .map_err(|e| e.or_offline(git, rev, from))?;
        Ok(output.stdout)
    }

    /// The commit of the object `oid` in the remote `from`, as `git fetch
    /// origin OID` gives it. For an annotated tag, this is the commit that
    /// the tag points to. Gives `None` if the remote does not have the
    /// object, or if the object is not a commit and not a tag of one.
    ///
    /// The fetch goes into the store, as with [`Repo::fetch`].
    pub fn commit_of(&self, oid: &Rev, from: &RemoteUrl) -> Result<Option<Rev>, Error> {
        let lock = self.lock()?;
        self.prepare(&lock)?;
        match self.fetch_locked(oid, from, &lock) {
            Ok(_) => {}
            Err(err) if err.is_missing_object() => return Ok(None),
            Err(err) => return Err(err),
        }
        let git = &self.store.git;
        let mut cmd = git.local();
        cmd.arg("--git-dir").arg(&self.path).args([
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
                program: git.program().to_path_buf(),
                source,
            })?;
        if !output.status.success() {
            return Ok(None);
        }
        let text = String::from_utf8_lossy(&output.stdout);
        Ok(Rev::parse(text.trim()).ok())
    }

    /// `HEAD`, the branches and the tags of the remote `from`. This asks
    /// the remote each time. It makes the repository if it is missing,
    /// because git runs in it. For the other refs, such as the pull
    /// requests of GitHub, use [`Repo::ls_remote_all`].
    ///
    /// zan saves the answer. In offline mode, this gives the last answer,
    /// with its time in [`RemoteRefs::saved`].
    ///
    /// # Errors
    ///
    /// git fails, or offline mode is on and there is no saved answer.
    pub fn ls_remote(&self, from: &RemoteUrl) -> Result<RemoteRefs, Error> {
        self.ask_refs(from, refs::branches_and_tags)
    }

    /// Like [`Repo::ls_remote`], with all refs of the remote.
    ///
    /// # Errors
    ///
    /// The errors of [`Repo::ls_remote`].
    pub fn ls_remote_all(&self, from: &RemoteUrl) -> Result<RemoteRefs, Error> {
        self.ask_refs(from, |git, dir, from| {
            refs::list(git, dir, from, &["origin"])
        })
    }

    fn ask_refs(
        &self,
        from: &RemoteUrl,
        ask: impl FnOnce(&Git, &Path, &RemoteUrl) -> Result<RemoteRefs, Error>,
    ) -> Result<RemoteRefs, Error> {
        let saved = self.store.saved_refs(&self.url);
        if !self.store.git.can_ask(from) {
            return saved_or_offline(&self.store.git, saved.as_ref(), from);
        }
        {
            let lock = self.lock()?;
            self.prepare(&lock)?;
            // git runs in the repository.
            if !self.path.exists() {
                lock.write()?;
            }
        }
        // git reads `remote.origin.url` from the command line. In the
        // store repository no other config gives a URL for `origin`.
        let refs = ask(&self.store.git, &self.path, from)?;
        if let Some(saved) = saved {
            saved.write(&refs);
        }
        Ok(refs)
    }

    /// The tag `tag` as the store has it, for example `v4.36.0`, in the
    /// form that [`Repo::ls_remote`] gives: the name is `refs/tags/<tag>`,
    /// and `peeled` is the commit of an annotated tag. Each fetch into the
    /// store also gets the tags of the remote, so the store has the tags
    /// that the remote had at the last fetch.
    ///
    /// This uses no network and does not take the lock: git only reads.
    /// Gives `None` if the repository or the tag is missing, if the tag
    /// does not point to a commit, or if `tag` is not a simple tag name.
    ///
    /// # Errors
    ///
    /// git cannot start or fails.
    pub fn local_tag(&self, tag: &str) -> Result<Option<RemoteRef>, Error> {
        if !simple_tag(tag) || !self.path.is_dir() {
            return Ok(None);
        }
        let name = format!("refs/tags/{tag}");
        let git = &self.store.git;
        let mut cmd = git.local();
        cmd.arg("--git-dir").arg(&self.path).args([
            "for-each-ref",
            "--format=%(refname) %(objectname) %(objecttype)",
            &name,
        ]);
        let out = git.run(cmd, "for-each-ref", None)?.stdout;
        let text = String::from_utf8_lossy(&out);
        // The pattern also matches the refs below `refs/tags/<tag>/`.
        let Some((oid, kind)) = text.lines().find_map(|line| {
            let (refname, rest) = line.split_once(' ')?;
            (refname == name).then_some(rest)?.split_once(' ')
        }) else {
            return Ok(None);
        };
        let Ok(oid) = Rev::parse(oid) else {
            return Ok(None);
        };
        let peeled = match kind {
            "commit" => None,
            "tag" => match self.peel(&oid)? {
                Some(commit) => Some(commit.as_str().to_owned()),
                None => return Ok(None),
            },
            _ => return Ok(None),
        };
        Ok(Some(RemoteRef {
            name,
            oid: oid.as_str().to_owned(),
            peeled,
        }))
    }

    /// The commit that the tag object `oid` points to, through tags of
    /// tags. `None` if it points to another kind of object or the store
    /// does not have it. This uses no network.
    fn peel(&self, oid: &Rev) -> Result<Option<Rev>, Error> {
        let git = &self.store.git;
        let mut cmd = git.local_no_fetch();
        cmd.arg("--git-dir")
            .arg(&self.path)
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &format!("{oid}^{{commit}}"),
            ])
            .stdin(std::process::Stdio::null());
        let output = cmd.output().map_err(|source| Error::GitMissing {
            program: git.program().to_path_buf(),
            source,
        })?;
        if !output.status.success() {
            return Ok(None);
        }
        Ok(Rev::parse(String::from_utf8_lossy(&output.stdout).trim()).ok())
    }

    /// Checks out the commit `rev` into the new directory `dir`, as
    /// `.lake/packages/<name>` of a project. `manifest_url` is the URL of
    /// the package in `lake-manifest.json`, exactly. `from` is the URL to
    /// fetch from.
    ///
    /// The checkout is a small git repository of its own:
    /// - `HEAD` is `rev`, and `remote.origin.url` is `manifest_url`, so
    ///   Lake finds the package up to date;
    /// - its pack has all objects of `rev`, all commits of its history and
    ///   the tags that point into them. It is a hard link to the pack of
    ///   the revision in the store, or a copy when a link is not possible
    ///   (see [`GitStore::with_link_mode`]). The package does not need the
    ///   store, so a removal of the store or of zan leaves it valid;
    /// - it is a partial clone of `origin`, as a clone by Lake of Lean
    ///   v4.35 and newer, so git fetches the files of an older commit when
    ///   a command needs them;
    /// - its index matches the files, so `git status` is clean;
    /// - `info/exclude` has `/.lake/`, the build directory of Lake.
    ///
    /// The first checkout of a revision makes its pack in the store, and
    /// later checkouts use it with no fetch. The tags in the pack are the
    /// tags that the store had then. When git cannot read the pack, zan
    /// makes it again from the store and tries once more.
    ///
    /// On Unix the first checkout also makes the store tree of the
    /// revision, and later checkouts copy the files from it and write the
    /// index with the stat data of the copies, in place of `read-tree`
    /// (see [`GitStore::with_tree_copies`] and the `zan-trees` part of
    /// the store). Such a checkout does not read the objects of the pack,
    /// so damage in the middle of the pack shows up only when git in the
    /// package reads the object, for example in `git log -p`.
    ///
    /// zan makes the checkout in a temporary directory next to `dir` and
    /// renames it, so `dir` is complete or absent. The result has each
    /// temporary directory of a stopped checkout of `dir` that zan could
    /// not remove. That is not an error, because each checkout uses a new
    /// name. The next checkout tries again to remove them.
    pub fn checkout(
        &self,
        rev: &Rev,
        dir: &Path,
        manifest_url: &str,
        from: &RemoteUrl,
    ) -> Result<Vec<NotRemoved>, Error> {
        if manifest_url.is_empty() || manifest_url.chars().any(char::is_control) {
            return Err(Error::BadUrl {
                url: crate::url::redact(manifest_url),
                reason: "the URL is empty or has a control character".to_owned(),
            });
        }
        if fs::symlink_metadata(dir).is_ok() {
            return Err(Error::Exists {
                path: dir.to_path_buf(),
            });
        }
        let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
            return Err(Error::Exists {
                path: dir.to_path_buf(),
            });
        };
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        fs::create_dir_all(parent).map_err(Error::io("create directory", parent))?;
        let lock = self.lock()?;
        self.prepare(&lock)?;
        self.fetch_locked(rev, from, &lock)?;
        // A checkout that a crash stopped leaves its temporary directory.
        // Other checkouts of this name wait for the same lock.
        let prefix = format!(".{}.zan-", name.to_string_lossy());
        let left = remove_dirs_with_prefix(parent, &prefix, |p| zan_fs::remove_dir_all(p))?;
        let pack = self.rev_pack(rev);
        if pack.is_none() {
            self.can_make_pack(rev, from, &lock)?;
        }
        // zan makes a damaged pack again, if it can write the store.
        let had_pack = pack.is_some() && lock.write().is_ok();
        let to = Target {
            dir,
            prefix: &parent.join(&prefix),
            manifest_url,
            lock: &lock,
        };
        let done = self.checkout_once(rev, &to, from, pack);
        if had_pack && matches!(done, Err(Error::Git { .. })) {
            // The cheap check of the pack reads only its ends, so damage in
            // the middle shows up only now. git ran with no network, so the
            // pack is the cause. zan makes it again from the store.
            self.remove_rev_pack(rev)?;
            self.checkout_once(rev, &to, from, None)?;
        } else {
            done?;
        }
        Ok(left)
    }

    /// Makes the pack of `rev` in the store, as the first
    /// [`Repo::checkout`] of `rev` does, with no checkout. Fetches the
    /// commit, its trees and its files if the store does not have them. A
    /// later checkout of `rev` then uses no network. Gives `false` if the
    /// pack was there.
    ///
    /// git before 2.29 cannot read a list of objects to fetch, so with it
    /// this fetches only the commit and gives `false`.
    pub fn make_pack(&self, rev: &Rev, from: &RemoteUrl) -> Result<bool, Error> {
        let lock = self.lock()?;
        self.prepare(&lock)?;
        self.fetch_locked(rev, from, &lock)?;
        if self.rev_pack(rev).is_some() || self.store.git.version() < FETCH_STDIN {
            return Ok(false);
        }
        self.can_make_pack(rev, from, &lock)?;
        self.new_pack(rev, from, &lock)?;
        Ok(true)
    }

    /// Checks that zan can write the store, before it makes the pack of
    /// `rev`. If it cannot, and offline mode is on and the store does not
    /// have the files either, the error is the one of offline mode.
    fn can_make_pack(&self, rev: &Rev, from: &RemoteUrl, lock: &RepoLock) -> Result<(), Error> {
        let Err(read_only) = lock.write() else {
            return Ok(());
        };
        if !self.store.git.can_ask(from) && !self.has_all(rev) {
            return Err(Error::Offline {
                url: self.store.git.shown(from),
                missing: NotInStore::Files(rev.to_string()),
            });
        }
        Err(read_only)
    }

    /// Fetches what the pack of `rev` needs, and makes the pack. The caller
    /// holds the lock, and the store has the commit.
    fn new_pack(&self, rev: &Rev, from: &RemoteUrl, lock: &RepoLock) -> Result<RevPack, Error> {
        self.fetch_objects(rev, from)?;
        let history = self.history(rev)?;
        self.build_pack(rev, &history, lock)
    }

    /// Puts the pack of `rev` at `dest`, for a bundle. The file is a hard
    /// link to the pack in the store or a copy of it, so the caller must
    /// not change it. Fetches and makes what the store does not have, as
    /// [`Repo::make_pack`] does.
    ///
    /// The pack in the store can be damaged. The caller checks the file
    /// with [`Quarantine`](crate::Quarantine).
    pub fn export_pack(&self, rev: &Rev, from: &RemoteUrl, dest: &Path) -> Result<(), Error> {
        let lock = self.lock()?;
        self.prepare(&lock)?;
        self.fetch_locked(rev, from, &lock)?;
        let pack = match self.rev_pack(rev) {
            Some(pack) => pack,
            None if self.store.git.version() < FETCH_STDIN => {
                return Err(Error::GitTooOld {
                    program: self.store.git.program().to_owned(),
                    found: self.store.git.version(),
                    needed: FETCH_STDIN,
                });
            }
            None => {
                self.can_make_pack(rev, from, &lock)?;
                self.new_pack(rev, from, &lock)?
            }
        };
        zan_fs::link_or_copy(self.store.link_mode(), pack.path(), dest)?;
        Ok(())
    }

    /// Whether the store has the commit `rev` with all its files, so that a
    /// checkout needs no network.
    pub fn has_all(&self, rev: &Rev) -> bool {
        self.has(rev) && self.missing(rev).is_ok_and(|missing| missing.is_empty())
    }

    /// Puts the pack that another person made into the store. A later
    /// checkout of its commit then needs no network. The store does not
    /// have the tags of the remote, until a fetch gets them.
    ///
    /// This runs [`Quarantine::check`] first. The files move out of the
    /// quarantine, which must be on the disk of the store. The index is the
    /// last file, and the ref comes after it, so after a kill the store
    /// either has the complete commit or zan does not take it as there.
    ///
    /// # Errors
    ///
    /// [`Error::BadPack`] and [`Error::TimeLimit`]: the pack is not good,
    /// and the store does not change.
    pub fn import_pack(&self, quarantine: &Quarantine<'_>) -> Result<(), Error> {
        let idx = quarantine.check()?;
        let pack = quarantine.pack();
        let rev = quarantine.rev();
        let name = pack_name(&pack, &idx, rev.as_str().len() / 2)
            .map_err(Error::io("read", &pack))?
            .ok_or_else(|| Error::BadPack {
                rev: rev.to_string(),
                op: "index-pack",
                stderr: "the index does not belong to the pack".to_owned(),
            })?;
        // As after a fetch with a filter: git may ask the remote for an
        // object that the pack does not have, for example for the trees of
        // an older commit.
        let promisor = pack.with_extension("promisor");
        write(&promisor, "")?;

        let lock = self.lock()?;
        self.prepare(&lock)?;
        lock.write()?;
        let dir = self.path.join("objects/pack");
        fs::create_dir_all(&dir).map_err(Error::io("create directory", &dir))?;
        let files = [("promisor", &promisor), ("pack", &pack), ("idx", &idx)]
            .map(|(end, from)| (from, dir.join(format!("pack-{name}.{end}"))));
        // An import that stopped can leave the first ones.
        for (_, to) in files.iter().rev() {
            zan_store::remove_tree(to).map_err(Error::io("remove", to))?;
        }
        for (from, to) in &files {
            sync_read_only(from)?;
            zan_fs::rename(from, to).map_err(Error::io("rename", from.as_path()))?;
            crash_point("git-import-renamed");
        }
        zan_fs::sync_dir(&dir)?;
        self.remove_ref(rev)?;
        crash_point("git-import-synced");
        self.write_ref(rev, &lock)
    }

    /// The trees and files of `rev` that git knows of and the store does
    /// not have, one id on each line.
    fn missing(&self, rev: &Rev) -> Result<Vec<u8>, Error> {
        let git = &self.store.git;
        let mut list = git.local_no_fetch();
        list.arg("--git-dir")
            .arg(&self.path)
            .args(["rev-list", "--objects", "--missing=print", "--no-walk"])
            .arg(rev.as_str());
        let listed = git.run(list, "rev-list", None)?.stdout;
        let mut missing = Vec::new();
        for line in listed.split(|&b| b == b'\n') {
            if let Some(id) = line.strip_prefix(b"?") {
                missing.extend_from_slice(id);
                missing.push(b'\n');
            }
        }
        Ok(missing)
    }

    /// Fetches the trees and files of `rev` that the store does not have.
    /// Each fetch asks for all missing objects that git knows of. A tree
    /// comes with all trees under it, but with no files, so the next round
    /// asks for the files. git does the same before `read-tree -u` writes
    /// the files. The caller holds the lock.
    fn fetch_objects(&self, rev: &Rev, from: &RemoteUrl) -> Result<(), Error> {
        let git = &self.store.git;
        for _ in 0..MISSING_ROUNDS {
            let missing = self.missing(rev)?;
            if missing.is_empty() {
                return Ok(());
            }
            if !git.can_ask(from) {
                return Err(Error::Offline {
                    url: git.shown(from),
                    missing: NotInStore::Files(rev.to_string()),
                });
            }
            let file = self
                .store
                .tmp
                .join(format!("git-{}-want-{}", self.id, unique()));
            fs::write(&file, &missing).map_err(Error::io("write", &file))?;
            let fetched = File::open(&file)
                .map_err(Error::io("open", &file))
                .and_then(|input| {
                    // The same fetch as git's own fetch of missing
                    // objects. With the default negotiation, zan tells the
                    // server the commits of the tags that it has, and the
                    // server then leaves out each object of their trees,
                    // although the store does not have them.
                    let mut fetch = git.remote(from);
                    fetch
                        .args(["-c", "fetch.negotiationAlgorithm=noop"])
                        .arg("--git-dir")
                        .arg(&self.path)
                        .args([
                            "fetch",
                            "--quiet",
                            "--no-tags",
                            "--no-write-fetch-head",
                            "--no-recurse-submodules",
                            "--filter=blob:none",
                            "--stdin",
                            "origin",
                        ]);
                    git.run_with_stdin(fetch, "fetch", Some(from), Stdio::from(input))
                });
            crash_point("git-objects-fetched");
            zan_fs::clean_file(&file);
            fetched?;
        }
        Err(Error::NotFetched {
            url: git.shown(from),
            rev: rev.to_string(),
        })
    }

    /// Checks out `rev` into a new temporary directory that starts with
    /// `to.prefix`, and renames it to `to.dir`.
    fn checkout_once(
        &self,
        rev: &Rev,
        to: &Target<'_>,
        from: &RemoteUrl,
        pack: Option<RevPack>,
    ) -> Result<(), Error> {
        let mut tmp = to.prefix.as_os_str().to_owned();
        tmp.push(unique());
        let tmp = PathBuf::from(tmp);
        let done = self
            .checkout_into(rev, &tmp, to, from, pack)
            .and_then(|()| {
                crash_point("git-checkout-written");
                zan_fs::rename(&tmp, to.dir).map_err(Error::io("rename", &tmp))
            });
        match done {
            Ok(()) => crash_point("git-checkout-renamed"),
            Err(_) => zan_fs::clean_dir(&tmp),
        }
        done
    }

    /// The value of `zan.store` in a checkout: `git-v1/<id>`.
    pub(crate) fn store_key(&self) -> String {
        format!("{BUCKET}/{}", self.id)
    }

    fn lock(&self) -> Result<RepoLock, Error> {
        self.store.lock_repo(self.id.as_str())
    }

    /// Checks that `zan.url` of the repository is the URL of this
    /// repository. Gives `false` if there is no repository, or one with
    /// no `zan.url`: that one is damaged.
    fn check_url(&self) -> Result<bool, Error> {
        let stored = match fs::read_to_string(self.path.join("config")) {
            Ok(text) => config::get(&config::parse(&text), "zan", "", "url"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) if e.kind() == io::ErrorKind::InvalidData => None,
            Err(e) => return Err(Error::io("read", &self.path.join("config"))(e)),
        };
        match stored {
            None => Ok(false),
            Some(stored) if stored == self.url.normalized() => Ok(true),
            Some(stored) => Err(Error::UrlMismatch {
                path: self.path.clone(),
                stored,
                wanted: self.url.normalized().to_owned(),
            }),
        }
    }

    /// Makes the repository if it is missing or damaged, and removes what
    /// a stopped git left. The caller holds the lock.
    ///
    /// A git that outlives its zan can write into a repository that
    /// `zan cache clean` just removed. It makes the directories again,
    /// but not `config`. A power loss can leave `config` empty. The
    /// packages do not use the store, so zan can remove such a repository.
    ///
    /// In a store that zan cannot write, this only checks the repository.
    /// It can be missing then.
    fn prepare(&self, lock: &RepoLock) -> Result<(), Error> {
        if lock.write().is_err() {
            if !self.check_url()? && self.path.exists() {
                lock.write()?;
            }
            return Ok(());
        }
        self.remove_old_staging()?;
        if self.check_url()? {
            return self.remove_leftovers();
        }
        if self.path.exists() {
            let old = self.staging();
            zan_fs::rename(&self.path, &old).map_err(Error::io("rename", &self.path))?;
            crash_point("git-repo-moved");
            // The next call removes what stays.
            zan_fs::clean_dir(&old);
        }
        self.create()
    }

    /// A new name in `tmp/` for this repository.
    fn staging(&self) -> PathBuf {
        self.store.tmp.join(format!("git-{}-{}", self.id, unique()))
    }

    /// Makes the repository in `tmp/` and renames it into place.
    fn create(&self) -> Result<(), Error> {
        let staging = self.staging();
        let result = write_bare(&staging, self.url.normalized()).and_then(|()| {
            crash_point("git-repo-written");
            zan_fs::rename(&staging, &self.path).map_err(Error::io("rename", &staging))
        });
        match result {
            Ok(()) => crash_point("git-repo-renamed"),
            Err(_) => zan_fs::clean_dir(&staging),
        }
        result
    }

    /// Removes the staging directories of a stopped zan, and its lists of
    /// objects to fetch, which are files. One that stays is
    /// not a problem, because the names are unique: the next call and
    /// `zan gc` try again. So this does not wait for a busy one.
    #[allow(clippy::disallowed_methods, reason = "this does not wait")]
    fn remove_old_staging(&self) -> Result<(), Error> {
        let prefix = format!("git-{}-", self.id);
        remove_dirs_with_prefix(&self.store.tmp, &prefix, |p| {
            if p.is_dir() {
                fs::remove_dir_all(p)
            } else {
                fs::remove_file(p)
            }
        })?;
        Ok(())
    }

    /// Removes the lock files and temporary packs that a stopped git left.
    /// Only zan writes to the store, and the caller holds the lock, which
    /// each git that writes refs also holds (see [`GitStore`]). A git with
    /// no lock can still write a temporary pack here only if its zan was
    /// killed. It then fails, and nobody waits for it.
    fn remove_leftovers(&self) -> Result<(), Error> {
        let rules: [(PathBuf, Leftover); 5] = [
            (self.path.clone(), is_lock),
            (self.path.join("refs/zan"), is_lock),
            (self.path.join("refs/tags"), is_lock),
            (self.path.join("objects/pack"), |name| {
                name.starts_with("tmp_") || name.starts_with(".tmp-")
            }),
            (self.path.join("objects"), |name| {
                name.starts_with("incoming-")
            }),
        ];
        for (dir, leftover) in rules {
            let Ok(iter) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in iter.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !leftover(&name) {
                    continue;
                }
                let path = entry.path();
                let removed = if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    zan_fs::remove_dir_all(&path)
                } else {
                    zan_fs::remove_file(&path)
                };
                // Only a lock file stops the next git.
                match removed {
                    Err(e) if e.kind() != io::ErrorKind::NotFound && is_lock(&name) => {
                        return Err(Error::io("remove", &path)(e));
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// Removes a broken ref of `rev`, because git refuses to update it.
    fn remove_ref(&self, rev: &Rev) -> Result<(), Error> {
        let ref_file = self.path.join(format!("refs/zan/{rev}"));
        match zan_fs::remove_file(&ref_file) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(Error::io("remove", &ref_file)(e)),
            _ => Ok(()),
        }
    }

    /// Writes the ref of `rev`, which says that the store has the commit
    /// (see [`Repo::has`]). The caller does this last.
    fn write_ref(&self, rev: &Rev, lock: &RepoLock) -> Result<(), Error> {
        let mut cmd = self.store.git.local();
        cmd.arg("--git-dir")
            .arg(&self.path)
            .args(["update-ref", "--no-deref"])
            .arg(format!("refs/zan/{rev}"))
            .arg(rev.as_str());
        self.store.git.run_locked(cmd, "update-ref", None, lock)?;
        Ok(())
    }

    fn fetch_locked(&self, rev: &Rev, from: &RemoteUrl, lock: &RepoLock) -> Result<bool, Error> {
        if self.has(rev) {
            return Ok(false);
        }
        if !self.store.git.can_ask(from) {
            // The commit can also be in the history of another one.
            if self.has_commit(rev)? {
                return Ok(false);
            }
            return Err(Error::Offline {
                url: self.store.git.shown(from),
                missing: NotInStore::Commit(rev.to_string()),
            });
        }
        lock.write()?;
        self.remove_ref(rev)?;
        // The tags let `git describe` work in a package as in a clone, as
        // Lake fetches them too. They are commits and tag objects only. One
        // fetch gets the revision and the tags. If it fails for a cause
        // other than the network or a password, for example a tag that
        // conflicts with a local one, zan fetches the revision alone.
        //
        // The fetch does not write the ref of the revision. git writes the
        // refs one after the other, so a zan that is killed there could
        // leave this ref and no tags, and no later fetch would get them.
        let both = [rev.as_str(), "+refs/tags/*:refs/tags/*"];
        if let Err(err) = self.fetch_refs(from, &both, lock) {
            if matches!(err.code(), Code::AuthRequired | Code::HostUnreachable) {
                return Err(err);
            }
            self.fetch_refs(from, &[rev.as_str()], lock)?;
        }
        crash_point("git-fetched");
        self.write_ref(rev, lock)?;
        crash_point("git-ref-written");
        if !self.has(rev) {
            return Err(Error::NotFetched {
                url: self.store.git.shown(from),
                rev: rev.to_string(),
            });
        }
        Ok(true)
    }

    /// Fetches `refspecs` from `from` into the store, with commits only.
    fn fetch_refs(
        &self,
        from: &RemoteUrl,
        refspecs: &[&str],
        lock: &RepoLock,
    ) -> Result<(), Error> {
        let mut cmd = self.store.git.remote(from);
        cmd.arg("--git-dir").arg(&self.path).args([
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-recurse-submodules",
            &format!("--filter={FILTER}"),
            "origin",
        ]);
        cmd.args(refspecs);
        self.store.git.run_locked(cmd, "fetch", Some(from), lock)?;
        Ok(())
    }

    fn checkout_into(
        &self,
        rev: &Rev,
        tmp: &Path,
        to: &Target<'_>,
        from: &RemoteUrl,
        pack: Option<RevPack>,
    ) -> Result<(), Error> {
        let manifest_url = to.manifest_url;
        let git = &self.store.git;
        // `git init` finds the settings of the file system, for example
        // `core.symlinks` and `core.ignorecase`, as for a clone by Lake.
        let mut init = git.local();
        init.args([
            "-c",
            "init.defaultBranch=main",
            "init",
            "--quiet",
            "--template=",
        ])
        .arg(tmp);
        git.run(init, "init", None)?;
        let git_dir = tmp.join(".git");
        let probed = probed_core(&git_dir)?;
        write_package_git(
            &git_dir,
            &PackageGit {
                rev,
                manifest_url,
                store_key: &self.store_key(),
                core: &probed,
            },
        )?;
        // With the pack of the revision, the package has all objects, and
        // git reads them from it with no network. Else git reads the files
        // from the store, which fetches what it does not have, and then zan
        // makes the pack.
        let (mut cmd, objects) = match &pack {
            Some(_) => (git.local(), &git_dir),
            None => (git.remote(from), &self.path),
        };
        for (key, value) in &probed {
            cmd.arg("-c").arg(format!("core.{key}={value}"));
        }
        cmd.env("GIT_INDEX_FILE", git_dir.join("index"))
            .arg("--git-dir")
            .arg(objects)
            .arg("--work-tree")
            .arg(tmp)
            .args(["read-tree", "-u", "--reset", rev.as_str()]);
        if let Some(pack) = pack {
            self.place_pack(&pack, &git_dir)?;
            #[cfg(unix)]
            if self.copy_tree(rev, tmp, &git_dir, &probed, to.lock)? {
                return Ok(());
            }
            // Only an LFS file needs a download. Each other failure means
            // that the pack is damaged.
            git.run_locked(cmd, "read-tree", None, to.lock)
                .map_err(|e| e.or_lfs_offline(git, rev, from))?;
        } else {
            // The list of commits for the pack needs only the store, so zan
            // gets it while read-tree waits for the network.
            let history = thread::scope(|scope| {
                let history = scope.spawn(|| self.history(rev));
                let read = git
                    .run_locked(cmd, "read-tree", Some(from), to.lock)
                    .map_err(|e| e.or_offline(git, rev, from));
                let history = history
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
                read.and(history)
            })?;
            let pack = self.build_pack(rev, &history, to.lock)?;
            self.place_pack(&pack, &git_dir)?;
            #[cfg(unix)]
            self.add_tree(rev, tmp, &probed, to.lock);
        }
        Ok(())
    }
}

/// Where [`Repo::checkout`] puts a package.
struct Target<'a> {
    /// The directory of the package.
    dir: &'a Path,
    /// The start of the name of the temporary directory.
    prefix: &'a Path,
    /// The URL of the package in `lake-manifest.json`.
    manifest_url: &'a str,
    /// The lock of the repository, which the checkout holds.
    lock: &'a RepoLock,
}

/// The settings that `git init` wrote in `[core]`, without the ones that
/// zan sets itself.
fn probed_core(git_dir: &Path) -> Result<Vec<(String, String)>, Error> {
    let path = git_dir.join("config");
    let text = fs::read_to_string(&path).map_err(Error::io("read", &path))?;
    Ok(config::parse(&text)
        .into_iter()
        .filter(|e| e.section == "core" && e.sub.is_empty())
        .filter(|e| {
            !matches!(
                e.key.as_str(),
                "repositoryformatversion" | "bare" | "logallrefupdates" | "trustctime"
            )
        })
        .filter(|e| e.key.bytes().all(|b| b.is_ascii_alphanumeric()))
        .map(|e| (e.key, e.value))
        .collect())
}

struct PackageGit<'a> {
    rev: &'a Rev,
    manifest_url: &'a str,
    store_key: &'a str,
    core: &'a [(String, String)],
}

/// Writes the `.git` of a checkout, after `git init`.
fn write_package_git(git_dir: &Path, p: &PackageGit<'_>) -> Result<(), Error> {
    let mut text = String::from("[core]\n\trepositoryformatversion = 1\n");
    for (key, value) in p.core {
        let _ = writeln!(text, "\t{key} = {}", config::quote(value));
    }
    text.push_str("\tbare = false\n\tlogallrefupdates = true\n");
    // Files can be hard links that other projects share, and then their
    // ctime changes. git must not read that as a change.
    text.push_str("\ttrustctime = false\n");
    text.push_str("[extensions]\n\tpartialclone = origin\n");
    // git before 2.26 uses version 0 by default, and then many servers
    // refuse the object that a lazy fetch asks for. See `Git::remote`.
    text.push_str("[protocol]\n\tversion = 2\n");
    let _ = writeln!(
        text,
        "[remote \"origin\"]\n\turl = {}\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n\tpromisor = true\n\tpartialclonefilter = {FILTER}",
        config::quote(p.manifest_url)
    );
    let _ = writeln!(text, "[zan]\n\tstore = {}", p.store_key);
    write(&git_dir.join("config"), &text)?;
    write(&git_dir.join("HEAD"), &format!("{}\n", p.rev))?;
    for sub in [
        "objects/info",
        "objects/pack",
        "refs/heads",
        "refs/tags",
        "info",
    ] {
        let path = git_dir.join(sub);
        fs::create_dir_all(&path).map_err(Error::io("create directory", &path))?;
    }
    // Lake builds a package in its `.lake/`.
    write(&git_dir.join("info/exclude"), "/.lake/\n")
}

/// Writes the files of a new bare repository.
fn write_bare(dir: &Path, normalized: &str) -> Result<(), Error> {
    for sub in [
        "objects/info",
        "objects/pack",
        "refs/heads",
        "refs/tags",
        "refs/zan",
    ] {
        let path = dir.join(sub);
        fs::create_dir_all(&path).map_err(Error::io("create directory", &path))?;
    }
    write(&dir.join("HEAD"), "ref: refs/heads/main\n")?;
    write(
        &dir.join("config"),
        &format!(
            "[core]\n\trepositoryformatversion = 1\n\tbare = true\n\
             [extensions]\n\tpartialclone = origin\n\
             [remote \"origin\"]\n\tpromisor = true\n\tpartialclonefilter = {FILTER}\n\
             [gc]\n\tauto = 0\n\
             [maintenance]\n\tauto = false\n\
             [zan]\n\turl = {}\n",
            config::quote(normalized)
        ),
    )
}

/// A ref of a remote, as `git ls-remote` gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRef {
    /// The full name, for example `refs/heads/main`, or `HEAD`.
    pub name: String,
    /// The object that the ref points to.
    pub oid: String,
    /// The object that an annotated tag points to, from the `^{}` line
    /// of the tag. `None` for other refs.
    pub peeled: Option<String>,
}

/// The refs of a remote, as `git ls-remote --symref` gives them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteRefs {
    /// The branch that `HEAD` points to, for example `refs/heads/main`.
    /// `None` if `HEAD` is detached or missing.
    pub head: Option<String>,
    /// The refs, in the order of git. `HEAD` is in the list if the remote
    /// has it.
    pub refs: Vec<RemoteRef>,
    /// The time of the answer, in seconds since the Unix epoch, if these
    /// are saved refs. `None` if the remote answered now.
    pub saved: Option<u64>,
}

impl RemoteRefs {
    /// Reads the output of `git ls-remote --symref`.
    ///
    /// ```
    /// let text = "ref: refs/heads/main\tHEAD\n\
    ///             1111111111111111111111111111111111111111\tHEAD\n\
    ///             1111111111111111111111111111111111111111\trefs/heads/main\n\
    ///             2222222222222222222222222222222222222222\trefs/tags/v1\n\
    ///             1111111111111111111111111111111111111111\trefs/tags/v1^{}\n";
    /// let refs = zan_git::RemoteRefs::parse(text);
    /// assert_eq!(refs.head.as_deref(), Some("refs/heads/main"));
    /// assert_eq!(refs.refs.len(), 3);
    /// assert_eq!(refs.refs[2].peeled.as_deref(), Some("1111111111111111111111111111111111111111"));
    /// ```
    pub fn parse(text: &str) -> RemoteRefs {
        let mut out = RemoteRefs::default();
        for line in text.lines() {
            let Some((left, name)) = line.split_once('\t') else {
                continue;
            };
            if let Some(target) = left.strip_prefix("ref: ") {
                if name == "HEAD" {
                    out.head = Some(target.to_owned());
                }
                continue;
            }
            if !left.bytes().all(|b| b.is_ascii_hexdigit()) || left.is_empty() {
                continue;
            }
            if let Some(tag) = name.strip_suffix("^{}") {
                if let Some(r) = out.refs.iter_mut().rev().find(|r| r.name == tag) {
                    r.peeled = Some(left.to_owned());
                }
                continue;
            }
            out.refs.push(RemoteRef {
                name: name.to_owned(),
                oid: left.to_owned(),
                peeled: None,
            });
        }
        out
    }
}

/// The saved refs, or the error for offline mode.
pub(crate) fn saved_or_offline(
    git: &Git,
    saved: Option<&SavedRefs>,
    from: &RemoteUrl,
) -> Result<RemoteRefs, Error> {
    saved
        .and_then(SavedRefs::read)
        .ok_or_else(|| Error::Offline {
            url: git.shown(from),
            missing: NotInStore::Refs,
        })
}

/// Reads the file `path` at the commit `rev` in the repository `git_dir`,
/// which has the commit. git fetches the trees and the file from `from`
/// if the repository does not have them. Gives `None` if the commit has
/// nothing at `path`.
pub(crate) fn read_blob(
    git: &Git,
    git_dir: &Path,
    rev: &Rev,
    path: &str,
    from: &RemoteUrl,
    lock: Option<&RepoLock>,
) -> Result<Option<Vec<u8>>, Error> {
    let run = |cmd, op| match lock {
        Some(lock) => git.run_locked(cmd, op, Some(from), lock),
        None => git.run(cmd, op, Some(from)),
    };
    // `ls-tree` exits with 0 and prints nothing if the path is absent.
    // Each other failure, for example of the fetch of a tree, exits with
    // another code. git reads the path as a pattern, so zan asks for a
    // literal path, and keeps only the entry with this exact name.
    let mut ls = git.remote(from);
    ls.arg("--literal-pathspecs")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["ls-tree", "-z", "--full-tree", rev.as_str(), "--", path]);
    let listed = run(ls, "ls-tree")
        .map_err(|e| e.or_offline(git, rev, from))?
        .stdout;
    let Some(entry) = TreeEntry::find(&listed, path) else {
        return Ok(None);
    };
    if !matches!(entry.mode, "100644" | "100755") || entry.kind != "blob" {
        return Err(Error::NotAFile {
            path: path.to_owned(),
            rev: rev.to_string(),
            kind: entry.describe(),
        });
    }
    let mut cat = git.remote(from);
    cat.arg("--git-dir")
        .arg(git_dir)
        .args(["cat-file", "blob", entry.id]);
    let output = run(cat, "cat-file").map_err(|e| e.or_offline(git, rev, from))?;
    Ok(Some(output.stdout))
}

/// Refuses a path that is empty, absolute, has an empty part, `..` or a
/// control character.
pub(crate) fn check_path(path: &str) -> Result<(), Error> {
    if path.is_empty()
        || path.starts_with('/')
        || path.chars().any(char::is_control)
        || path.split('/').any(|part| part.is_empty() || part == "..")
    {
        return Err(Error::BadPath {
            path: path.to_owned(),
        });
    }
    Ok(())
}

/// Whether `tag` is a tag name that zan gives to git: ASCII letters,
/// digits and `._+-/`, in parts that are not empty and do not start with
/// `.` or `-` and do not end in `.lock` (in any case). It has no pattern
/// character, so `for-each-ref` matches it as a name.
fn simple_tag(tag: &str) -> bool {
    let lock =
        |part: &[u8]| part.len() >= 5 && part[part.len() - 5..].eq_ignore_ascii_case(b".lock");
    tag.len() <= 255
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-/".contains(&b))
        && tag.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && !part.starts_with('-')
                && !lock(part.as_bytes())
        })
        && !tag.contains("..")
}

/// One entry of `git ls-tree -z`: `<mode> <type> <id>\t<path>`.
struct TreeEntry<'a> {
    mode: &'a str,
    kind: &'a str,
    id: &'a str,
    path: &'a [u8],
}

impl<'a> TreeEntry<'a> {
    /// The entry with exactly the name `path` in the output of `ls-tree`.
    fn find(listed: &'a [u8], path: &str) -> Option<Self> {
        listed
            .split(|&b| b == 0)
            .filter_map(TreeEntry::parse)
            .find(|e| e.path == path.as_bytes())
    }

    fn parse(line: &'a [u8]) -> Option<Self> {
        let tab = line.iter().position(|&b| b == b'\t')?;
        let head = std::str::from_utf8(&line[..tab]).ok()?;
        let mut parts = head.split(' ');
        let (mode, kind, id) = (parts.next()?, parts.next()?, parts.next()?);
        if parts.next().is_some() || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        Some(Self {
            mode,
            kind,
            id,
            path: &line[tab + 1..],
        })
    }

    /// What the entry is, for an error message.
    fn describe(&self) -> &'static str {
        match (self.mode, self.kind) {
            (_, "tree") => "directory",
            ("120000", _) => "symbolic link",
            (_, "commit") => "submodule",
            _ => "special entry",
        }
    }
}

/// A test of a file name for [`Repo::remove_leftovers`].
type Leftover = fn(&str) -> bool;

/// A lock file of git, for example `packed-refs.lock`.
fn is_lock(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("lock"))
}

/// A temporary directory that zan could not remove.
#[derive(Debug)]
pub struct NotRemoved {
    /// The directory.
    pub path: PathBuf,
    /// Why zan could not remove it.
    pub cause: io::Error,
}

/// Removes each directory of `dir` whose name starts with `prefix`, with
/// `remove`. Gives the ones that stay.
fn remove_dirs_with_prefix(
    dir: &Path,
    prefix: &str,
    remove: impl Fn(&Path) -> io::Result<()>,
) -> Result<Vec<NotRemoved>, Error> {
    let mut left = Vec::new();
    let iter = match fs::read_dir(dir) {
        Ok(iter) => iter,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(left),
        Err(e) => return Err(Error::io("read directory", dir)(e)),
    };
    for entry in iter.flatten() {
        if entry.file_name().to_string_lossy().starts_with(prefix) {
            let path = entry.path();
            match remove(&path) {
                Err(cause) if cause.kind() != io::ErrorKind::NotFound => {
                    left.push(NotRemoved { path, cause });
                }
                _ => {}
            }
        }
    }
    Ok(left)
}

pub(crate) fn write(path: &Path, text: &str) -> Result<(), Error> {
    fs::write(path, text).map_err(Error::io("write", path))
}

/// A name part that no other process and no other call uses.
pub(crate) fn unique() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    format!(
        "{}-{}-{}",
        std::process::id(),
        nanos,
        COUNT.fetch_add(1, Ordering::Relaxed)
    )
}
