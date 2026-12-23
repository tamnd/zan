//! The [`Source`] of `zan update`: Git remotes through the store, files on
//! the disk, lakefiles, and Reservoir.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::error::Error as _;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::Scope;
use std::time::SystemTime;
use std::{fs, io};

use zan_cli::args::GlobalArgs;
use zan_errors::{Code, Diagnostic};
use zan_git::{Git, GitStore, Origin, RemoteUrl, Repo, Rev, Scheme};
use zan_http::Mirrors;
use zan_imports::Name;
use zan_lakefile::{LakeVersion, Lakefile};
use zan_output::format;
use zan_probe::{Probe, Request, Toolchain};
use zan_reservoir::{Package, Reservoir, Version};
use zan_resolver::{ConfigLang, Location, Ref, Refs, Require, Source, SourceError};
use zan_store::Store;
use zan_workspace::{ReadError, config_of, config_of_toml};

/// How many remotes [`EarlyRefs`] asks at the same time.
const PARALLEL_REFS: usize = 8;

/// The probe and the toolchain that reads `lakefile.lean`. zan opens
/// them only when a `lakefile.lean` must be read, because most workspaces
/// have none, and the toolchain can be missing.
pub(crate) struct Prober<'a> {
    ws: PathBuf,
    update: bool,
    tools: PathBuf,
    project_cache: PathBuf,
    dep_cache: PathBuf,
    find_dir: Box<dyn FnMut() -> Result<PathBuf, Diagnostic> + 'a>,
    opened: Option<Opened>,
}

/// The probes and the toolchain of a [`Prober`].
struct Opened {
    project: Probe,
    deps: Probe,
    toolchain: Toolchain,
}

impl<'a> Prober<'a> {
    /// A prober for the workspace `ws`. `find_dir` gives the directory of
    /// the toolchain of the Lake that runs, and installs it if needed.
    pub(crate) fn new(
        store: &Store,
        ws: &Path,
        find_dir: impl FnMut() -> Result<PathBuf, Diagnostic> + 'a,
    ) -> Self {
        let index = store.root().join(zan_store::INDEX);
        Prober {
            ws: ws.to_path_buf(),
            update: false,
            tools: store.root().join("tools-v1"),
            project_cache: ws.join(".lake").join("zan").join("probe"),
            dep_cache: index.join("probe"),
            find_dir: Box::new(find_dir),
            opened: None,
        }
    }

    /// The prober of `zan update`. With `LAKE_SANDBOX=1`, the error then
    /// gives `lake --sandbox update` in the workspace. For `zan add` and
    /// `zan remove`, that command is not the same work: it does not change
    /// the lakefile. So there the error only says to give `--sandbox` to
    /// the Lake command.
    pub(crate) fn for_update(mut self) -> Self {
        self.update = true;
        self
    }

    fn open(&mut self) -> Result<&Opened, SourceError> {
        if self.opened.is_none() {
            let dir = (self.find_dir)().map_err(|d| {
                let mut error = source_error(&d);
                // The details say where the toolchain comes from.
                if d.code() == Code::OfflineMissing {
                    for detail in d.details() {
                        let _ = write!(error.message, "; {detail}");
                    }
                }
                error
            })?;
            let toolchain =
                Toolchain::open(dir).map_err(|e| SourceError::new(e.code(), e.to_string()))?;
            let mut project = Probe::new(&self.tools, &self.project_cache);
            let mut deps = Probe::new(&self.tools, &self.dep_cache);
            if self.update {
                project = project.command("update", &self.ws);
                deps = deps.command("update", &self.ws);
            }
            self.opened = Some(Opened {
                project,
                deps,
                toolchain,
            });
        }
        Ok(self.opened.as_ref().expect("opened above"))
    }

    /// The probe for the files of the workspace and its toolchain.
    pub(crate) fn project(&mut self) -> Result<(&Probe, &Toolchain), SourceError> {
        let opened = self.open()?;
        Ok((&opened.project, &opened.toolchain))
    }

    /// The probe for the files of commits and its toolchain.
    fn deps(&mut self) -> Result<(&Probe, &Toolchain), SourceError> {
        let opened = self.open()?;
        Ok((&opened.deps, &opened.toolchain))
    }
}

/// The Git store, made when the first Git question comes, so that a
/// workspace with no Git dependency does not need git.
/// Threads can share it: the checkouts of [`super::steps::Runner`] run
/// in parallel.
pub(crate) struct LazyGit<'a> {
    store: &'a Store,
    offline: bool,
    mirrors: Mirrors,
    repos: OnceLock<GitStore>,
    /// The time of the saved refs that zan used in place of an answer, in
    /// seconds since the Unix epoch, by the URL of the remote.
    saved: BTreeMap<String, u64>,
}

/// The git program, which asks `mirrors` in place of the remotes that they
/// cover.
pub(crate) fn find_git(mirrors: &Mirrors) -> Result<Git, zan_git::Error> {
    let git = Git::find("git")?;
    if mirrors.is_empty() {
        return Ok(git);
    }
    let mirrors = mirrors.clone();
    Ok(git.mirrors(move |url| match mirrors.try_find(url) {
        Ok(found) => Ok(found.map(|found| found.url)),
        Err(e) => Err(e
            .source()
            .map_or_else(|| e.to_string(), ToString::to_string)),
    }))
}

impl<'a> LazyGit<'a> {
    /// The Git store of `store`, not made yet. With `offline`, git asks no
    /// remote.
    pub(crate) fn new(store: &'a Store, offline: bool) -> Self {
        LazyGit {
            store,
            offline,
            mirrors: Mirrors::default(),
            repos: OnceLock::new(),
            saved: BTreeMap::new(),
        }
    }

    /// The Git store of `store` with the options `--offline` and
    /// `--mirror` of a command.
    pub(crate) fn for_command(store: &'a Store, global: &GlobalArgs) -> Result<Self, Diagnostic> {
        Ok(LazyGit {
            mirrors: crate::mirror::mirrors(global)?,
            ..LazyGit::new(store, global.offline)
        })
    }

    /// The Git store. It finds git the first time.
    pub(crate) fn repos(&self) -> Result<&GitStore, zan_git::Error> {
        if let Some(repos) = self.repos.get() {
            return Ok(repos);
        }
        // Two threads can both find git. The first one keeps its store.
        let git = find_git(&self.mirrors)?.offline(self.offline);
        let made = GitStore::new(self.store, git);
        Ok(self.repos.get_or_init(|| made))
    }

    /// The git program.
    pub(crate) fn git(&self) -> Result<&Git, zan_git::Error> {
        Ok(self.repos()?.git())
    }

    /// Remember that the refs of `url` are saved refs, if they are. `saved`
    /// is the time of [`zan_git::RemoteRefs`].
    pub(crate) fn note_saved(&mut self, url: &str, saved: Option<u64>) {
        if let Some(time) = saved {
            self.saved.insert(url.to_owned(), time);
        }
    }

    /// The age of the saved refs that zan used, for example `refs for 3
    /// repositories are 2 days old`. It is the age of the oldest ones.
    /// `None` if zan used no saved refs.
    pub(crate) fn age_of_refs(&self, now: SystemTime) -> Option<String> {
        let oldest = self.saved.values().min()?;
        let count = self.saved.len();
        Some(format!(
            "refs for {} are {}",
            format::count(count as u64, "repository", "repositories"),
            age(*oldest, now)
        ))
    }
}

/// The answers of the real world for the resolver.
pub(crate) struct RealSource<'s, 'a, 'p> {
    /// The workspace directory.
    ws: &'s Path,
    git: &'s mut LazyGit<'a>,
    reservoir: &'s Reservoir<'a>,
    prober: &'s mut Prober<'p>,
    /// The rules of the Lake that runs, for `lakefile.toml`. `None` for a
    /// Lake that does not read `lakefile.toml`.
    lake: Option<LakeVersion>,
    /// The name of the toolchain of the Lake that runs.
    toolchain_name: String,
    /// The URLs that the user wrote: in the lakefile and the manifest of
    /// the root, and in `LAKE_PKG_URL_MAP`. They can be local paths.
    user_urls: BTreeSet<String>,
    refs: HashMap<String, Refs>,
    /// The URLs whose answer in `refs` has all refs of the remote.
    all_refs: BTreeSet<String>,
    /// The URLs whose answer in `refs` has no `HEAD`, because zan did not
    /// ask for it.
    no_head: BTreeSet<String>,
    /// The refs that zan asks for while the resolver runs.
    early: Option<&'s EarlyRefs>,
    /// The files that zan read from commits, by URL, commit and path. A
    /// commit does not change, and the resolver reads some files twice.
    files: HashMap<(String, String, String), Option<Vec<u8>>>,
    /// The text of `lean-toolchain` after an update of the toolchain that
    /// zan did not write yet.
    toolchain_file: Option<String>,
    /// The directory for the `lakefile.lean` files of commits.
    scratch: PathBuf,
    next_idx: u32,
    /// The number of `post_update` hooks of each package that has hooks,
    /// by its name in the manifest. `None` means that zan could not count
    /// them, because Lake's `translate-config` read the lakefile.
    pub(crate) hooks: BTreeMap<String, Option<u64>>,
    /// Starts the prefetch of a Git package, with its URL and commit.
    prefetch: super::prefetch::Start<'s>,
}

impl<'s, 'a, 'p> RealSource<'s, 'a, 'p> {
    /// A source for the workspace `ws`, with the Lake of the toolchain
    /// `toolchain_name`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        ws: &'s Path,
        store: &Store,
        git: &'s mut LazyGit<'a>,
        reservoir: &'s Reservoir<'a>,
        prober: &'s mut Prober<'p>,
        toolchain_name: &str,
        user_urls: BTreeSet<String>,
        toolchain_file: Option<String>,
    ) -> Self {
        RealSource {
            ws,
            git,
            reservoir,
            prober,
            lake: LakeVersion::of_toolchain(toolchain_name),
            toolchain_name: toolchain_name.to_owned(),
            user_urls,
            refs: HashMap::new(),
            all_refs: BTreeSet::new(),
            no_head: BTreeSet::new(),
            early: None,
            files: HashMap::new(),
            toolchain_file,
            scratch: store.tmp().join("zan-update-lakefiles"),
            next_idx: 1,
            hooks: BTreeMap::new(),
            prefetch: None,
        }
    }

    /// Call `start` with the URL and the commit of each Git package whose
    /// lakefile the resolver reads, before zan reads the configuration in
    /// it. `start` must not change what the resolver sees: it can only
    /// fetch into the store.
    pub(crate) fn prefetch_packages(&mut self, start: &'s dyn Fn(&str, &str)) {
        self.prefetch = Some(start);
    }

    /// Use the answers of `early` for [`Source::refs`].
    pub(crate) fn early_refs(&mut self, early: &'s EarlyRefs) {
        self.early = Some(early);
    }

    /// Keep the answer of the remote `url`. `all` tells if it has all refs
    /// of the remote.
    fn keep_refs(&mut self, url: &str, listed: zan_git::RemoteRefs, all: bool) -> Refs {
        self.git.note_saved(url, listed.saved);
        if listed.head_unknown {
            self.no_head.insert(url.to_owned());
        } else {
            self.no_head.remove(url);
        }
        let refs = refs_of(listed);
        self.refs.insert(url.to_owned(), refs.clone());
        if all {
            self.all_refs.insert(url.to_owned());
        }
        refs
    }

    /// The refs of the remote `url`. With `head`, they have `HEAD`. Else
    /// they can be only the branches and the tags.
    fn refs_with(&mut self, url: &str, head: bool) -> Result<Refs, SourceError> {
        if let Some(refs) = self.refs.get(url) {
            if !head || !self.no_head.contains(url) {
                return Ok(refs.clone());
            }
        } else if let Some((listed, all)) = self.early.and_then(|early| early.answer(url)) {
            let refs = self.keep_refs(url, listed, all);
            if !head || !self.no_head.contains(url) {
                return Ok(refs);
            }
        }
        let (repo, remote) = self.repo(url)?;
        let (listed, all) = list_refs(&repo, &remote, head).map_err(|e| git_error(&e))?;
        Ok(self.keep_refs(url, listed, all))
    }

    /// Use `refs` as the refs of the remote `url`, so that zan does not
    /// ask the remote for them.
    pub(crate) fn know_refs(&mut self, url: &str, refs: Refs) {
        self.refs.insert(url.to_owned(), refs);
    }

    /// The path of a workspace location on the disk.
    fn disk(&self, path: &str) -> PathBuf {
        if path == "." {
            self.ws.to_path_buf()
        } else {
            self.ws.join(path)
        }
    }

    /// The remote and the store repository of `url`.
    fn repo(&mut self, url: &str) -> Result<(Repo<'_>, RemoteUrl), SourceError> {
        let remote = remote_url(self.ws, url, &self.user_urls)?;
        let repos = self.git.repos().map_err(|e| git_error(&e))?;
        let repo = repos.open(&remote).map_err(|e| git_error(&e))?;
        Ok((repo, remote))
    }

    /// The configuration of a `lakefile.toml` with this text.
    fn toml_requires(&self, file: &str, text: &[u8]) -> Result<Vec<Require>, SourceError> {
        let Some(lake) = self.lake else {
            return Err(read_error(&ReadError::OldLake {
                toolchain: self.toolchain_name.clone(),
            }));
        };
        let text = String::from_utf8_lossy(text);
        let lakefile =
            Lakefile::parse(file, &text, lake).map_err(|e| read_error(&ReadError::Lakefile(e)))?;
        // The unknown keys of a dependency are not shown: the user cannot
        // change its lakefile.
        let config = config_of_toml(&lakefile).map_err(|e| read_error(&e))?;
        Ok(config.requires)
    }

    /// The configuration of a `lakefile.lean` of the package `name`
    /// through the probe.
    fn lean_requires(
        &mut self,
        name: &Name,
        ws_dir: &Path,
        file: &str,
        project: bool,
    ) -> Result<Vec<Require>, SourceError> {
        let request = request_of(name, ws_dir, file, self.next_idx);
        self.next_idx += 1;
        let (probe, toolchain) = if project {
            self.prober.project()?
        } else {
            self.prober.deps()?
        };
        let loaded = probe
            .load(toolchain, &request)
            .map_err(|e| read_error(&ReadError::Probe(e)))?;
        let config = config_of(&loaded.output).map_err(|e| read_error(&e))?;
        if config.post_update_hooks != Some(0) {
            self.hooks
                .insert(name.to_string_unescaped(), config.post_update_hooks);
        }
        Ok(config.requires)
    }
}

impl Source for RealSource<'_, '_, '_> {
    fn refs(&mut self, url: &str) -> Result<Refs, SourceError> {
        self.refs_with(url, true)
    }

    /// A pull request of GitHub is not in the short answer, so zan asks
    /// again for all refs. Offline, the saved refs are all that zan has.
    ///
    /// The request for `HEAD` gets all refs of the remote, so zan asks for
    /// `HEAD` only when `rev` is `HEAD` or the refs do not have `rev`.
    /// Then the resolver can need the default branch.
    fn refs_for(&mut self, url: &str, rev: &str) -> Result<Refs, SourceError> {
        let refs = self.refs_with(url, rev == "HEAD")?;
        if zan_resolver::names_other_ref(rev) && !self.git.offline && !self.all_refs.contains(url) {
            let (repo, remote) = self.repo(url)?;
            let listed = repo.ls_remote_all(&remote).map_err(|e| git_error(&e))?;
            return Ok(self.keep_refs(url, listed, true));
        }
        // Offline, the saved refs do not have `rev`, and the resolver says
        // so. It does not need `HEAD` for that error.
        if self.no_head.contains(url)
            && !self.git.offline
            && zan_resolver::find_ref(&refs, rev).is_none()
        {
            return self.refs_with(url, true);
        }
        Ok(refs)
    }

    fn missing_ref(&mut self, url: &str, rev: &str) -> Option<SourceError> {
        let time = *self.git.saved.get(url)?;
        let error = SourceError::new(
            Code::OfflineMissing,
            format!(
                "the saved refs of {} are {} and do not have `{rev}`, and offline mode is on",
                zan_git::redact(url),
                age(time, SystemTime::now())
            ),
        );
        Some(error.hint("Run the same command once without --offline"))
    }

    fn commit(&mut self, url: &str, oid: &str) -> Result<Option<String>, SourceError> {
        let Ok(rev) = Rev::parse(oid) else {
            return Ok(None);
        };
        let (repo, remote) = self.repo(url)?;
        let commit = repo.commit_of(&rev, &remote).map_err(|e| git_error(&e))?;
        Ok(commit.map(|c| c.as_str().to_owned()))
    }

    fn read(&mut self, at: &Location) -> Result<Option<Vec<u8>>, SourceError> {
        match at {
            Location::Workspace(path) => {
                if path == "lean-toolchain"
                    && let Some(text) = &self.toolchain_file
                {
                    return Ok(Some(text.clone().into_bytes()));
                }
                let disk = self.disk(path);
                match fs::read(&disk) {
                    Ok(bytes) => Ok(Some(bytes)),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                    Err(e) => Err(io_error("read", &disk, &e)),
                }
            }
            Location::Git { url, commit, path } => self.read_git(url, commit, path),
        }
    }

    fn exists(&mut self, at: &Location) -> Result<bool, SourceError> {
        match at {
            Location::Workspace(path) => {
                if path == "lean-toolchain" && self.toolchain_file.is_some() {
                    return Ok(true);
                }
                let disk = self.disk(path);
                disk.try_exists().map_err(|e| io_error("find", &disk, &e))
            }
            Location::Git { url, commit, path } => {
                let key = (url.clone(), commit.clone(), path.clone());
                if let Some(Some(_)) = self.files.get(&key) {
                    return Ok(true);
                }
                let rev = parse_rev(commit)?;
                let (repo, remote) = self.repo(url)?;
                repo.exists(&rev, path, &remote).map_err(|e| git_error(&e))
            }
        }
    }

    fn requires(
        &mut self,
        name: &Name,
        at: &Location,
        lang: ConfigLang,
    ) -> Result<Vec<Require>, SourceError> {
        match (at, lang) {
            (Location::Workspace(path), ConfigLang::Toml) => {
                let disk = self.disk(path);
                let text = fs::read(&disk).map_err(|e| io_error("read", &disk, &e))?;
                self.toml_requires(&disk.display().to_string(), &text)
            }
            (Location::Workspace(path), ConfigLang::Lean) => {
                let ws = self.ws.to_path_buf();
                self.lean_requires(name, &ws, path, true)
            }
            (Location::Git { url, commit, path }, lang) => {
                let Some(text) = self.read_git(url, commit, path)? else {
                    return Err(SourceError::new(
                        Code::LakefileInvalid,
                        format!(
                            "no file `{path}` in commit {commit} of {}",
                            zan_git::redact(url)
                        ),
                    ));
                };
                if let Some(start) = self.prefetch {
                    start(url, commit);
                }
                match lang {
                    ConfigLang::Toml => self.toml_requires(path, &text),
                    ConfigLang::Lean => {
                        let dir = self.lakefile_dir(url, commit, path, &text)?;
                        self.lean_requires(name, &dir, path, false)
                    }
                }
            }
        }
    }

    fn reservoir_package(
        &mut self,
        scope: &str,
        name: &str,
    ) -> Result<Option<Package>, SourceError> {
        self.reservoir
            .package(scope, name)
            .map_err(|e| reservoir_error(&e))
    }

    fn reservoir_versions(&mut self, scope: &str, name: &str) -> Result<Vec<Version>, SourceError> {
        self.reservoir
            .versions(scope, name)
            .map_err(|e| reservoir_error(&e))
    }
}

impl RealSource<'_, '_, '_> {
    /// The file at `path` in the commit `commit` of the remote `url`, or
    /// `None` if there is no file. zan reads each file once.
    fn read_git(
        &mut self,
        url: &str,
        commit: &str,
        path: &str,
    ) -> Result<Option<Vec<u8>>, SourceError> {
        let key = (url.to_owned(), commit.to_owned(), path.to_owned());
        if let Some(bytes) = self.files.get(&key) {
            return Ok(bytes.clone());
        }
        let rev = parse_rev(commit)?;
        let (repo, remote) = self.repo(url)?;
        let bytes = repo
            .read_file(&rev, path, &remote)
            .map_err(|e| git_error(&e))?;
        self.files.insert(key, bytes.clone());
        Ok(bytes)
    }

    /// Write the `lakefile.lean` of a commit to a directory of its own, so
    /// that the probe can read it. The directory depends only on the URL
    /// and the commit, so the cache of the probe finds the result of an
    /// earlier run. Only the lakefile is there: a lakefile that imports
    /// other files of its package does not load.
    fn lakefile_dir(
        &self,
        url: &str,
        commit: &str,
        path: &str,
        text: &[u8],
    ) -> Result<PathBuf, SourceError> {
        let mut hasher = blake3::Hasher::new();
        hasher.update(url.as_bytes());
        hasher.update(b"\0");
        hasher.update(commit.as_bytes());
        let hex = hasher.finalize().to_hex();
        let dir = self.scratch.join(&hex.as_str()[..16]);
        let file = dir.join(path);
        if fs::read(&file).ok().as_deref() != Some(text) {
            if let Some(parent) = file.parent() {
                fs::create_dir_all(parent).map_err(|e| io_error("create", parent, &e))?;
            }
            zan_fs::write_atomic(&file, text).map_err(|e| io_error("write", &file, e.io()))?;
        }
        Ok(dir)
    }
}

/// The probe request for the lakefile `file` (relative to `ws_dir`) of
/// the package `name`, the package number `idx` of the workspace. Lake
/// gives the lakefile the name that the workspace gives the package, and
/// the lakefile can read it with `__name__`. The probe reads the name with
/// `String.toName`, so it gets the escapes of `Name.toString`.
fn request_of(name: &Name, ws_dir: &Path, file: &str, idx: u32) -> Request {
    let (rel_dir, file) = match file.rsplit_once('/') {
        Some((dir, file)) => (dir, file),
        None => (".", file),
    };
    let mut request = Request::new(ws_dir, file);
    request.rel_dir = PathBuf::from(rel_dir);
    request.idx = idx;
    request.name = name.to_string();
    request
}

/// The refs of a remote as the resolver takes them.
fn refs_of(listed: zan_git::RemoteRefs) -> Refs {
    Refs {
        head: listed.head,
        refs: listed
            .refs
            .into_iter()
            .map(|r| Ref {
                name: r.name,
                oid: r.oid,
                peeled: r.peeled,
            })
            .collect(),
    }
}

/// [`remote`] with the error as a [`SourceError`].
fn remote_url(
    ws: &Path,
    url: &str,
    user_urls: &BTreeSet<String>,
) -> Result<RemoteUrl, SourceError> {
    remote(ws, url, user_urls).map_err(|e| git_error(&e))
}

/// The URL for git. Lake uses the real path of a URL that is a path on the
/// disk. A local path is allowed only in a URL from the user.
pub(crate) fn remote(
    ws: &Path,
    url: &str,
    user_urls: &BTreeSet<String>,
) -> Result<RemoteUrl, zan_git::Error> {
    let origin = if user_urls.contains(url) {
        Origin::User
    } else {
        Origin::Dependency
    };
    let on_disk = if url.is_empty() {
        None
    } else {
        zan_workspace::canonical(&ws.join(url)).ok()
    };
    let text = match &on_disk {
        Some(path) => path.to_string_lossy().into_owned(),
        None => url.to_owned(),
    };
    RemoteUrl::parse(&text, origin)
}

/// The refs of `remote` for [`Source::refs`], and whether they are all its
/// refs. A remote on the disk gives all of them: it can have refs that no
/// `git push` makes, and the answer is fast. With no `head`, the answer
/// can be only the branches and the tags.
fn list_refs(
    repo: &Repo<'_>,
    remote: &RemoteUrl,
    head: bool,
) -> Result<(zan_git::RemoteRefs, bool), zan_git::Error> {
    if remote.scheme() == Scheme::File {
        Ok((repo.ls_remote_all(remote)?, true))
    } else if head {
        Ok((repo.ls_remote(remote)?, false))
    } else {
        Ok((repo.ls_remote_no_head(remote)?, false))
    }
}

/// The refs that zan asks the remotes for while the resolver runs, for
/// example while the resolver asks Reservoir for the URL of a package.
/// A failure is not kept: the resolver asks again and gives the error.
/// So the result of the resolver is the same with or without these
/// answers, only faster.
pub(crate) struct EarlyRefs {
    /// The Git store for the questions. `None` if zan asks nothing.
    repos: Option<GitStore>,
    asks: Vec<EarlyAsk>,
    /// The index of the next ask that a thread takes.
    next: AtomicUsize,
    /// Whether the threads run. No answer comes before they run.
    started: AtomicBool,
}

/// One remote to ask.
struct EarlyAsk {
    url: String,
    remote: RemoteUrl,
    /// Whether the resolver can need `HEAD` of the remote.
    head: bool,
    /// The answer of `list_refs`. `None` if the question failed.
    answer: OnceLock<Option<(zan_git::RemoteRefs, bool)>>,
}

/// Gives [`EarlyAsk`] no answer when the thread ends without one, so that
/// no question waits for ever.
struct NoAnswer<'e>(&'e EarlyAsk);

impl Drop for NoAnswer<'_> {
    fn drop(&mut self) {
        let _ = self.0.answer.set(None);
    }
}

impl EarlyRefs {
    /// The questions for the remotes `urls` of the workspace `ws`, with
    /// the Git store of `git`. Each URL comes with whether the resolver
    /// can need `HEAD` of it. A URL that is not valid gets no question.
    pub(crate) fn new(
        ws: &Path,
        user_urls: &BTreeSet<String>,
        urls: &[(String, bool)],
        git: &LazyGit<'_>,
    ) -> Self {
        let mut asks: Vec<EarlyAsk> = Vec::new();
        for (url, head) in urls {
            if let Some(ask) = asks.iter_mut().find(|ask| &ask.url == url) {
                ask.head |= head;
                continue;
            }
            if let Ok(remote) = remote_url(ws, url, user_urls) {
                asks.push(EarlyAsk {
                    url: url.clone(),
                    remote,
                    head: *head,
                    answer: OnceLock::new(),
                });
            }
        }
        // A workspace with no Git remote to ask does not need git.
        let repos = if asks.is_empty() {
            None
        } else {
            git.repos().ok().cloned()
        };
        if repos.is_none() {
            asks.clear();
        }
        EarlyRefs {
            repos,
            asks,
            next: AtomicUsize::new(0),
            started: AtomicBool::new(false),
        }
    }

    /// Run `f` while zan asks the remotes on other threads. The answers
    /// can come after `f` ends, and this waits for them.
    pub(crate) fn during<T>(&self, f: impl FnOnce() -> T) -> T {
        std::thread::scope(|scope| {
            self.start(scope);
            f()
        })
    }

    /// Ask the remotes on at most [`PARALLEL_REFS`] threads of `scope`.
    /// This does not wait.
    fn start<'scope>(&'scope self, scope: &'scope Scope<'scope, '_>) {
        let Some(repos) = &self.repos else {
            return;
        };
        for _ in 0..self.asks.len().min(PARALLEL_REFS) {
            scope.spawn(move || self.work(repos));
        }
        self.started.store(true, Ordering::Release);
    }

    /// Take the next ask until none is left.
    fn work(&self, repos: &GitStore) {
        while let Some(ask) = self.asks.get(self.next.fetch_add(1, Ordering::Relaxed)) {
            let no_answer = NoAnswer(ask);
            let listed = repos
                .open(&ask.remote)
                .and_then(|repo| list_refs(&repo, &ask.remote, ask.head));
            let _ = ask.answer.set(listed.ok());
            drop(no_answer);
        }
    }

    /// The answer for `url`, as `list_refs` gives it. This waits for
    /// the answer. `None` if zan did not ask, or if the question failed.
    fn answer(&self, url: &str) -> Option<(zan_git::RemoteRefs, bool)> {
        if !self.started.load(Ordering::Acquire) {
            return None;
        }
        let ask = self.asks.iter().find(|ask| ask.url == url)?;
        ask.answer.wait().clone()
    }
}

fn parse_rev(commit: &str) -> Result<Rev, SourceError> {
    Rev::parse(commit).map_err(|e| git_error(&e))
}

/// The age of an answer of `time`, in seconds since the Unix epoch, for
/// example `2 days old`.
fn age(time: u64, now: SystemTime) -> String {
    let now = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let (count, one, many) = match now.saturating_sub(time) {
        s if s < 60 => return "less than 1 minute old".to_owned(),
        s if s < 60 * 60 => (s / 60, "minute", "minutes"),
        s if s < 24 * 60 * 60 => (s / (60 * 60), "hour", "hours"),
        s => (s / (24 * 60 * 60), "day", "days"),
    };
    format!("{} old", format::count(count, one, many))
}

/// A [`SourceError`] with the code, the message and the hints of `d`.
fn source_error(d: &Diagnostic) -> SourceError {
    d.hints()
        .iter()
        .fold(SourceError::new(d.code(), d.message()), |error, hint| {
            error.hint(hint.clone())
        })
}

/// The error of a Reservoir lookup. The causes name the server that did not
/// answer, and a [`SourceError`] has no causes, so they go in its message.
pub(crate) fn reservoir_error(e: &zan_reservoir::Error) -> SourceError {
    let diagnostic = e.to_diagnostic();
    let mut error = source_error(&diagnostic);
    for cause in diagnostic.causes() {
        error.message.push_str(": ");
        error.message.push_str(cause);
    }
    error
}

/// The diagnostic of `e`, with its hints. `prefix` comes before the message.
pub(crate) fn source_diagnostic(prefix: &str, e: &SourceError) -> Diagnostic {
    let diagnostic = Diagnostic::new(e.code, format!("{prefix}{}", e.message));
    e.hints
        .iter()
        .fold(diagnostic, |diagnostic, hint| diagnostic.hint(hint.clone()))
}

/// A [`SourceError`] for an error of `zan-git`.
pub(crate) fn git_error(e: &zan_git::Error) -> SourceError {
    source_error(&e.to_diagnostic())
}

fn read_error(e: &ReadError) -> SourceError {
    // The error of the resolver puts the path of the lakefile before the
    // message, so the message does not name it again.
    if let ReadError::Probe(zan_probe::Error::Sandbox {
        package,
        dir,
        command,
        lake_has_sandbox,
    }) = e
        && !package.is_empty()
    {
        return read_error(&ReadError::Probe(zan_probe::Error::Sandbox {
            package: String::new(),
            dir: dir.clone(),
            command: command.clone(),
            lake_has_sandbox: *lake_has_sandbox,
        }));
    }
    let error = SourceError::new(e.code(), e.to_string());
    e.to_diagnostic()
        .hints()
        .iter()
        .fold(error, |error, hint| error.hint(hint.clone()))
}

fn io_error(op: &str, path: &Path, e: &io::Error) -> SourceError {
    let code = match e.kind() {
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
            Code::PermissionDenied
        }
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Code::DiskFull,
        _ => Code::Internal,
    };
    SourceError::new(code, format!("cannot {op} {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_age_of_the_oldest_saved_refs_is_shown() {
        let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        let ages = [
            (1_000_001, "less than 1 minute old"),
            (999_941, "less than 1 minute old"),
            (999_940, "1 minute old"),
            (1_000_000 - 2 * 60 * 60, "2 hours old"),
            (1_000_000 - 47 * 60 * 60, "1 day old"),
        ];
        for (time, text) in ages {
            assert_eq!(age(time, now), text);
        }
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut git = LazyGit::new(&store, true);
        assert_eq!(git.age_of_refs(now), None);
        let mut saved = |url: &str, days: u64| {
            let listed = zan_git::RemoteRefs {
                saved: Some(1_000_000 - days * 24 * 60 * 60),
                ..zan_git::RemoteRefs::default()
            };
            git.note_saved(url, listed.saved);
        };
        saved("https://example.invalid/a", 2);
        saved("https://example.invalid/b", 1);
        assert_eq!(
            git.age_of_refs(now).unwrap(),
            "refs for 2 repositories are 2 days old"
        );
    }

    #[test]
    fn the_probe_gets_the_name_of_the_workspace() {
        let ws = Path::new("/ws");
        let doc_gen = Name::from_strs(["doc-gen4"]);
        let request = request_of(&doc_gen, ws, ".lake/packages/doc-gen4/lakefile.lean", 3);
        assert_eq!(request.name, "«doc-gen4»");
        assert_eq!(request.rel_dir, Path::new(".lake/packages/doc-gen4"));
        assert_eq!(request.file, Path::new("lakefile.lean"));
        assert_eq!(request.idx, 3);
        let two = Name::from_strs(["Http", "lean"]);
        let request = request_of(&two, ws, "lakefile.lean", 1);
        assert_eq!(request.name, "Http.lean");
        assert_eq!(request.rel_dir, Path::new("."));
    }

    /// Lake gives a dependency the name of its `require`, and its lakefile
    /// can read it with `__name__`. The probe gives the same answer as Lake
    /// only when zan gives it the name. This test builds the probe, so it runs
    /// only when `ZAN_PROBE_TOOLCHAIN` is set.
    #[test]
    #[ignore = "needs ZAN_PROBE_TOOLCHAIN"]
    fn a_lakefile_reads_the_name_that_the_workspace_gives() {
        let Some(tc) = std::env::var_os("ZAN_PROBE_TOOLCHAIN") else {
            return;
        };
        let toolchain = Toolchain::open(PathBuf::from(tc)).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let probe = Probe::new(tmp.path().join("tools"), tmp.path().join("cache"));
        let ws = tmp.path().join("ws");
        let dir = ws.join(".lake/packages/given");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("lakefile.lean"),
            "import Lake\nopen Lake DSL\n\npackage declared\n\nrequire dep from s!\"../{__name__}\"\n",
        )
        .unwrap();
        let file = ".lake/packages/given/lakefile.lean";
        let load = |request: &Request| {
            let output = probe.load(&toolchain, request).unwrap().output;
            let config = config_of(&output).unwrap();
            let path = match &config.requires[0].source {
                Some(zan_resolver::RequireSource::Path { dir, .. }) => dir.clone(),
                other => panic!("not a path: {other:?}"),
            };
            (config.name.to_string(), path)
        };
        let given = Name::from_strs(["given"]);
        // The package keeps the name of its `package` command. So zan
        // counts the hooks by the name in the manifest, not by this name.
        assert_eq!(
            load(&request_of(&given, &ws, file, 1)),
            ("declared".to_owned(), "../given.1".to_owned())
        );
        // Without the name, `__name__` gives the name of the `package`
        // command.
        let mut anonymous = request_of(&given, &ws, file, 1);
        anonymous.name = String::new();
        assert_eq!(
            load(&anonymous),
            ("declared".to_owned(), "../declared.1".to_owned())
        );
    }
}
