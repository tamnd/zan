//! The store repositories in `git-v1/` and the package checkouts that use
//! them.

use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use zan_fs::{LockFile, LockOptions};
use zan_store::Store;

use crate::config;
use crate::error::Error;
use crate::git::Git;
use crate::rev::Rev;
use crate::url::{RemoteUrl, RepoId};

/// The bucket of the store that holds the git repositories.
pub const BUCKET: &str = "git-v1";

/// The filter of each fetch into the store: commits only. git fetches
/// the trees and the files of a revision when zan checks it out or reads
/// a file of it, in one request each.
pub const FILTER: &str = "tree:0";

/// The git repositories of a store, one for each remote, in
/// `git-v1/<16 hex digits>/`.
///
/// Each one is a bare partial clone that holds only the objects that zan
/// asked for. Its config has no remote URL, so no password is stored. zan
/// gives the URL to each git command. The config keeps the normalized URL
/// as `zan.url`, and [`GitStore::open`] compares it.
///
/// A lock file `git-v1/<id>.lock` lets one zan process at a time change a
/// repository. A fetch that a crash stopped leaves lock files and
/// temporary packs of git. The next process that takes the lock removes
/// them.
#[derive(Debug)]
pub struct GitStore {
    git: Git,
    dir: PathBuf,
    tmp: PathBuf,
    lock: LockOptions,
}

impl GitStore {
    /// The repositories of `store`, used with `git`.
    pub fn new(store: &Store, git: Git) -> Self {
        Self {
            git,
            dir: store.root().join(BUCKET),
            tmp: store.tmp().to_path_buf(),
            lock: LockOptions::exclusive(),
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
    /// fetch makes it. If it exists and its `zan.url` is not the
    /// normalized form of `url`, this is [`Error::UrlMismatch`].
    pub fn open(&self, url: &RemoteUrl) -> Result<Repo<'_>, Error> {
        let id = url.id();
        let repo = Repo {
            path: self.dir.join(id.as_str()),
            store: self,
            url: url.clone(),
            id,
        };
        if repo.path.exists() {
            repo.check_url()?;
        }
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

    /// The `objects` directory, which the checkouts use as alternates.
    pub fn objects(&self) -> PathBuf {
        self.path.join("objects")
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
    pub fn fetch(&self, rev: &Rev, from: &RemoteUrl) -> Result<bool, Error> {
        let _lock = self.lock()?;
        self.prepare()?;
        self.fetch_locked(rev, from)
    }

    /// Reads the file `path` at the commit `rev`, for example
    /// `lakefile.toml`. Fetches the commit, the trees and the file if the
    /// store does not have them. Gives `None` if the commit has nothing at
    /// `path`, and [`Error::NotAFile`] if it has a directory, a symbolic
    /// link or a submodule there. A failed fetch is an error, not `None`.
    pub fn read_file(
        &self,
        rev: &Rev,
        path: &str,
        from: &RemoteUrl,
    ) -> Result<Option<Vec<u8>>, Error> {
        if path.is_empty()
            || path.starts_with('/')
            || path.chars().any(char::is_control)
            || path.split('/').any(|part| part.is_empty() || part == "..")
        {
            return Err(Error::BadPath {
                path: path.to_owned(),
            });
        }
        let _lock = self.lock()?;
        self.prepare()?;
        self.fetch_locked(rev, from)?;
        // `ls-tree` exits with 0 and prints nothing if the path is absent.
        // Each other failure, for example of the fetch of a tree, exits
        // with another code. git reads the path as a pattern, so zan asks
        // for a literal path and keeps only the entry with this exact name.
        let git = &self.store.git;
        let mut ls = git.remote(from);
        ls.arg("--literal-pathspecs")
            .arg("--git-dir")
            .arg(&self.path)
            .args(["ls-tree", "-z", "--full-tree", rev.as_str(), "--", path]);
        let listed = git.run(ls, "ls-tree", Some(from))?.stdout;
        let Some(entry) = listed
            .split(|&b| b == 0)
            .filter_map(TreeEntry::parse)
            .find(|e| e.path == path.as_bytes())
        else {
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
            .arg(&self.path)
            .args(["cat-file", "blob", entry.id]);
        Ok(Some(git.run(cat, "cat-file", Some(from))?.stdout))
    }

    /// Checks out the commit `rev` into the new directory `dir`, as
    /// `.lake/packages/<name>` of a project. `manifest_url` is the URL of
    /// the package in `lake-manifest.json`, exactly. `from` is the URL to
    /// fetch from.
    ///
    /// The checkout is a small git repository of its own:
    /// - `HEAD` is `rev`, and `remote.origin.url` is `manifest_url`, so
    ///   Lake finds the package up to date;
    /// - `objects/info/alternates` names the objects of the store, so git
    ///   commands in the package can read the history;
    /// - it is a partial clone of `origin`, so git fetches an object that
    ///   the store does not have when a command needs it;
    /// - its index matches the files, so `git status` is clean.
    ///
    /// zan makes the checkout in a temporary directory next to `dir` and
    /// renames it, so `dir` is complete or absent.
    pub fn checkout(
        &self,
        rev: &Rev,
        dir: &Path,
        manifest_url: &str,
        from: &RemoteUrl,
    ) -> Result<(), Error> {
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
        let _lock = self.lock()?;
        self.prepare()?;
        self.fetch_locked(rev, from)?;
        // A checkout that a crash stopped leaves its temporary directory.
        // Other checkouts of this name wait for the same lock.
        let prefix = format!(".{}.zan-", name.to_string_lossy());
        remove_dirs_with_prefix(parent, &prefix)?;
        let tmp = parent.join(format!("{prefix}{}", unique()));
        let done = self
            .checkout_into(rev, &tmp, manifest_url, from)
            .and_then(|()| fs::rename(&tmp, dir).map_err(Error::io("rename", &tmp)));
        if done.is_err() {
            let _ = fs::remove_dir_all(&tmp);
        }
        done
    }

    /// Points the alternates of the checkout in `dir` at this repository,
    /// for example after the store moved. Gives `false` if `dir` is not a
    /// checkout of this repository or its alternates were right.
    pub fn relink(&self, dir: &Path) -> Result<bool, Error> {
        let git_dir = dir.join(".git");
        let Ok(text) = fs::read_to_string(git_dir.join("config")) else {
            return Ok(false);
        };
        let entries = config::parse(&text);
        if config::get(&entries, "zan", "", "store") != Some(self.store_key()) {
            return Ok(false);
        }
        let file = git_dir.join("objects/info/alternates");
        let want = alternates_line(&self.objects())?;
        if fs::read_to_string(&file).is_ok_and(|t| t == want) {
            return Ok(false);
        }
        zan_fs::write_atomic(&file, want.as_bytes())?;
        Ok(true)
    }

    /// The value of `zan.store` in a checkout: `git-v1/<id>`.
    pub(crate) fn store_key(&self) -> String {
        format!("{BUCKET}/{}", self.id)
    }

    fn lock(&self) -> Result<LockFile, Error> {
        let dir = &self.store.dir;
        fs::create_dir_all(dir).map_err(Error::io("create directory", dir))?;
        let path = dir.join(format!("{}.lock", self.id));
        Ok(self.store.lock.lock(&path, |_| {})?)
    }

    fn check_url(&self) -> Result<(), Error> {
        let stored = fs::read_to_string(self.path.join("config"))
            .ok()
            .and_then(|text| config::get(&config::parse(&text), "zan", "", "url"))
            .unwrap_or_default();
        if stored == self.url.normalized() {
            Ok(())
        } else {
            Err(Error::UrlMismatch {
                path: self.path.clone(),
                stored,
                wanted: self.url.normalized().to_owned(),
            })
        }
    }

    /// Makes the repository if it is missing, or checks its URL, and
    /// removes what a stopped git left. The caller holds the lock.
    fn prepare(&self) -> Result<(), Error> {
        self.remove_old_staging()?;
        if self.path.exists() {
            self.check_url()?;
            self.remove_leftovers()
        } else {
            self.create()
        }
    }

    /// Makes the repository in `tmp/` and renames it into place.
    fn create(&self) -> Result<(), Error> {
        let staging = self.store.tmp.join(format!("git-{}-{}", self.id, unique()));
        let result = write_bare(&staging, self.url.normalized())
            .and_then(|()| fs::rename(&staging, &self.path).map_err(Error::io("rename", &staging)));
        if result.is_err() {
            let _ = fs::remove_dir_all(&staging);
        }
        result
    }

    /// Removes the staging directories of a stopped [`Repo::create`].
    fn remove_old_staging(&self) -> Result<(), Error> {
        remove_dirs_with_prefix(&self.store.tmp, &format!("git-{}-", self.id))
    }

    /// Removes the lock files and temporary packs that a stopped git left.
    /// Only zan writes to the store, and the caller holds the lock, so no
    /// git process uses them.
    fn remove_leftovers(&self) -> Result<(), Error> {
        let rules: [(PathBuf, Leftover); 4] = [
            (self.path.clone(), is_lock),
            (self.path.join("refs/zan"), is_lock),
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
                if !leftover(&entry.file_name().to_string_lossy()) {
                    continue;
                }
                let path = entry.path();
                let removed = if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    fs::remove_dir_all(&path)
                } else {
                    fs::remove_file(&path)
                };
                match removed {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => {
                        return Err(Error::io("remove", &path)(e));
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn fetch_locked(&self, rev: &Rev, from: &RemoteUrl) -> Result<bool, Error> {
        if self.has(rev) {
            return Ok(false);
        }
        // git refuses to update a broken ref, so remove it first.
        let ref_file = self.path.join(format!("refs/zan/{rev}"));
        match fs::remove_file(&ref_file) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                return Err(Error::io("remove", &ref_file)(e));
            }
            _ => {}
        }
        let mut cmd = self.store.git.remote(from);
        cmd.arg("--git-dir").arg(&self.path).args([
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-recurse-submodules",
            &format!("--filter={FILTER}"),
            "origin",
            &format!("+{rev}:refs/zan/{rev}"),
        ]);
        self.store.git.run(cmd, "fetch", Some(from))?;
        if !self.has(rev) {
            return Err(Error::NotFetched {
                url: from.redacted(),
                rev: rev.to_string(),
            });
        }
        Ok(true)
    }

    fn checkout_into(
        &self,
        rev: &Rev,
        tmp: &Path,
        manifest_url: &str,
        from: &RemoteUrl,
    ) -> Result<(), Error> {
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
                objects: &self.objects(),
                core: &probed,
            },
        )?;
        let mut cmd: Command = git.remote(from);
        for (key, value) in &probed {
            cmd.arg("-c").arg(format!("core.{key}={value}"));
        }
        cmd.env("GIT_INDEX_FILE", git_dir.join("index"))
            .arg("--git-dir")
            .arg(&self.path)
            .arg("--work-tree")
            .arg(tmp)
            .args(["read-tree", "-u", "--reset", rev.as_str()]);
        git.run(cmd, "read-tree", Some(from))?;
        Ok(())
    }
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
    objects: &'a Path,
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
    write(
        &git_dir.join("objects/info/alternates"),
        &alternates_line(p.objects)?,
    )?;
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

/// The line of `objects/info/alternates` for `objects`: an absolute path,
/// with `/` on Windows too.
fn alternates_line(objects: &Path) -> Result<String, Error> {
    let path = std::path::absolute(objects).map_err(Error::io("resolve", objects))?;
    let text = path.to_string_lossy();
    if text.contains('\n') || text.starts_with('"') {
        return Err(Error::BadPath {
            path: text.into_owned(),
        });
    }
    let text = if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text.into_owned()
    };
    Ok(format!("{text}\n"))
}

/// One entry of `git ls-tree -z`: `<mode> <type> <id>\t<path>`.
struct TreeEntry<'a> {
    mode: &'a str,
    kind: &'a str,
    id: &'a str,
    path: &'a [u8],
}

impl<'a> TreeEntry<'a> {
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

/// Removes each entry of `dir` whose name starts with `prefix`.
fn remove_dirs_with_prefix(dir: &Path, prefix: &str) -> Result<(), Error> {
    let iter = match fs::read_dir(dir) {
        Ok(iter) => iter,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::io("read directory", dir)(e)),
    };
    for entry in iter.flatten() {
        if entry.file_name().to_string_lossy().starts_with(prefix) {
            let path = entry.path();
            match fs::remove_dir_all(&path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => {
                    return Err(Error::io("remove", &path)(e));
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn write(path: &Path, text: &str) -> Result<(), Error> {
    fs::write(path, text).map_err(Error::io("write", path))
}

/// A name part that no other process and no other call uses.
fn unique() -> String {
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
