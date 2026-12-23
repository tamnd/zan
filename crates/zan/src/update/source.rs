//! The [`Source`] of `zan update`: Git remotes through the store, files on
//! the disk, lakefiles, and Reservoir.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::{fs, io};

use zan_errors::{Code, Diagnostic};
use zan_git::{Git, GitStore, Origin, RemoteUrl, Repo, Rev, Scheme};
use zan_imports::Name;
use zan_lakefile::{LakeVersion, Lakefile};
use zan_probe::{Probe, Request, Toolchain};
use zan_reservoir::{Package, Reservoir, Version};
use zan_resolver::{ConfigLang, Location, Ref, Refs, Require, Source, SourceError};
use zan_store::Store;
use zan_workspace::{ReadError, config_of, config_of_toml};

/// How many remotes [`RealSource::prefetch_refs`] asks at the same time.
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
            let dir = (self.find_dir)().map_err(|d| SourceError::new(d.code(), d.message()))?;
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
    repos: OnceLock<GitStore>,
}

impl<'a> LazyGit<'a> {
    /// The Git store of `store`, not made yet.
    pub(crate) fn new(store: &'a Store) -> Self {
        LazyGit {
            store,
            repos: OnceLock::new(),
        }
    }

    /// The Git store. It finds git the first time.
    pub(crate) fn repos(&self) -> Result<&GitStore, zan_git::Error> {
        if let Some(repos) = self.repos.get() {
            return Ok(repos);
        }
        // Two threads can both find git. The first one keeps its store.
        let made = GitStore::new(self.store, Git::find("git")?);
        Ok(self.repos.get_or_init(|| made))
    }

    /// The git program.
    pub(crate) fn git(&self) -> Result<&Git, zan_git::Error> {
        Ok(self.repos()?.git())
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
    /// The branches and tags of remotes, by URL, for
    /// [`Source::branches_and_tags`].
    branches: HashMap<String, Refs>,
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
            branches: HashMap::new(),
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

    /// Ask the remotes `urls` for their refs in parallel, and keep the
    /// answers for [`Source::refs`]. A URL with `true` gets only its
    /// branches and tags, for [`Source::branches_and_tags`]. A failure is
    /// not kept: the resolver asks again and gives the error. So the
    /// result of the resolver is the same with or without this call, only
    /// faster.
    pub(crate) fn prefetch_refs(&mut self, urls: &[(String, bool)]) {
        let mut todo: Vec<(String, RemoteUrl, bool)> = Vec::new();
        for (url, branches) in urls {
            if self.refs.contains_key(url)
                || (*branches && self.branches.contains_key(url))
                || todo.iter().any(|(u, ..)| u == url)
            {
                continue;
            }
            if let Ok(remote) = remote_url(self.ws, url, &self.user_urls) {
                let branches = *branches && remote.scheme() != Scheme::File;
                todo.push((url.clone(), remote, branches));
            }
        }
        if todo.len() < 2 {
            return;
        }
        let Ok(repos) = self.git.repos() else {
            return;
        };
        let mut found = Vec::new();
        for chunk in todo.chunks(PARALLEL_REFS) {
            std::thread::scope(|scope| {
                let asks: Vec<_> = chunk
                    .iter()
                    .map(|(url, remote, branches)| {
                        scope.spawn(move || {
                            let refs = repos.open(remote).and_then(|repo| {
                                if *branches {
                                    repo.ls_remote_branches(remote)
                                } else {
                                    repo.ls_remote(remote)
                                }
                            });
                            (url, *branches, refs)
                        })
                    })
                    .collect();
                for ask in asks {
                    if let Ok((url, branches, Ok(listed))) = ask.join() {
                        found.push((url.clone(), branches, refs_of(listed)));
                    }
                }
            });
        }
        for (url, branches, refs) in found {
            if branches {
                self.branches.insert(url, refs);
            } else {
                self.refs.insert(url, refs);
            }
        }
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
        if let Some(refs) = self.refs.get(url) {
            return Ok(refs.clone());
        }
        let (repo, remote) = self.repo(url)?;
        let listed = repo.ls_remote(&remote).map_err(|e| git_error(&e))?;
        let refs = refs_of(listed);
        self.refs.insert(url.to_owned(), refs.clone());
        Ok(refs)
    }

    /// All refs if zan has them already. Else only the branches and tags,
    /// but not for a local remote, which can have other refs that
    /// [`zan_resolver`] does not expect.
    fn branches_and_tags(&mut self, url: &str) -> Result<Option<Refs>, SourceError> {
        if let Some(refs) = self.refs.get(url).or_else(|| self.branches.get(url)) {
            return Ok(Some(refs.clone()));
        }
        let (repo, remote) = self.repo(url)?;
        if remote.scheme() == Scheme::File {
            return Ok(None);
        }
        let listed = repo
            .ls_remote_branches(&remote)
            .map_err(|e| git_error(&e))?;
        let refs = refs_of(listed);
        self.branches.insert(url.to_owned(), refs.clone());
        Ok(Some(refs))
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
            .map_err(|e| SourceError::new(e.code(), e.to_string()))
    }

    fn reservoir_versions(&mut self, scope: &str, name: &str) -> Result<Vec<Version>, SourceError> {
        self.reservoir
            .versions(scope, name)
            .map_err(|e| SourceError::new(e.code(), e.to_string()))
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

fn parse_rev(commit: &str) -> Result<Rev, SourceError> {
    Rev::parse(commit).map_err(|e| git_error(&e))
}

/// A [`SourceError`] for an error of `zan-git`.
fn git_error(e: &zan_git::Error) -> SourceError {
    SourceError::new(e.code(), e.to_string())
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
