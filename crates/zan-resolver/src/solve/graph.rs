//! The packages, candidates and requirements that the solver works on.
//!
//! [`Gather`] reads them through the [`Source`]. The [`Graph`] is plain
//! data, so the solver itself asks nothing. The lists have the order of
//! `lake update`: the last `require` of the root first, then the packages
//! of its manifest.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use zan_errors::Code;
use zan_imports::Name;
use zan_manifest::{DEFAULT_CONFIG_FILE, DEFAULT_MANIFEST_FILE, PackageEntry};
use zan_reservoir::Version;
use zan_version::lake::{StdVer, ToolchainVer};

use super::{Notice, Options, Origin};
use crate::error::{Error, PathKind};
use crate::git::{self, Checkout};
use crate::path::{extension, join, normalize};
use crate::resolve::{
    ToolchainStep, guard, package_dir, reservoir_source, reservoir_versions, toolchain_step,
};
use crate::source::{ConfigLang, Location, Source, SourceError};
use crate::{Input, InputVer, Require, RequireSource, UpdateEpoch};

/// The input of the solver.
#[derive(Debug, Default)]
pub(super) struct Graph {
    /// The packages. The `require`s of the root come first, so a package
    /// is a direct dependency if its index is below [`Graph::directs`].
    pub(super) pkgs: Vec<Pkg>,
    pub(super) directs: usize,
    /// The toolchain of the project.
    pub(super) have: Option<ToolchainVer>,
    /// The toolchains that the solver can choose, best first.
    pub(super) toolchains: Vec<ToolchainVer>,
    /// There are more candidates than were read, so a search with no
    /// solution proves nothing.
    pub(super) more: bool,
    pub(super) exact_toolchain: bool,
}

/// A package, with the commits that it can have.
#[derive(Debug)]
pub(super) struct Pkg {
    pub(super) name: Name,
    /// What the root asks for, for a direct dependency.
    pub(super) ask: String,
    /// The root or its manifest decides the commit, so that the
    /// requirements of other packages do not count.
    pub(super) settled: bool,
    pub(super) cands: Vec<Cand>,
}

/// A commit (or a directory) that a package can have.
#[derive(Debug)]
pub(super) struct Cand {
    pub(super) offer: Offer,
    /// Candidates of one package with the same number come from the same
    /// repository.
    pub(super) repo: usize,
    pub(super) meta: Meta,
    pub(super) claims: Vec<Claim>,
}

/// A place that a `require` or a manifest entry can give a package.
#[derive(Debug, Clone)]
pub(super) struct Offer {
    pub(super) entry: PackageEntry,
    pub(super) origin: Origin,
    pub(super) location: Location,
    /// The `inputRev` is a tag for the commit.
    pub(super) tagged: bool,
    /// The directory in the workspace.
    rel_dir: String,
    /// The remote does not have the commit. Another version in the range
    /// can still be good, so this is not an error at once.
    gone: Option<Error>,
}

impl Offer {
    /// Two offers with the same key have the same files.
    fn key(&self) -> (&str, &str) {
        match &self.location {
            Location::Workspace(path) => ("", path),
            Location::Git { commit, path, .. } => (commit, path),
        }
    }

    pub(super) fn url(&self) -> Option<&str> {
        match &self.location {
            Location::Workspace(_) => None,
            Location::Git { url, .. } => Some(url),
        }
    }

    pub(super) fn commit(&self) -> Option<&str> {
        match &self.location {
            Location::Workspace(_) => None,
            Location::Git { commit, .. } => Some(commit),
        }
    }
}

/// What the files of a candidate say.
#[derive(Debug, Clone, Default)]
pub(super) struct Meta {
    pub(super) toolchain: Option<ToolchainVer>,
    pub(super) fixed: bool,
    config_file: String,
    reqs: Reqs,
    /// Why the requirements are not known.
    pub(super) unknown: Option<Notice>,
    /// Why the package cannot be used.
    pub(super) broken: Option<Error>,
}

/// The requirements of a candidate, as its files give them.
#[derive(Debug, Clone, Default)]
enum Reqs {
    #[default]
    None,
    Manifest(Vec<PackageEntry>),
    Lakefile(Vec<Require>),
}

/// What a candidate says about another package.
#[derive(Debug)]
pub(super) struct Claim {
    name: Name,
    /// The index of the package, if a package needs it.
    pub(super) target: Option<usize>,
    /// The candidate has the package as its own requirement. Else its
    /// manifest only has it for another package.
    pub(super) needs: bool,
    /// Only the offers fit. Else each commit of the same repository fits
    /// that is not older.
    exact: bool,
    /// The commit that the tag has now, if it moved.
    also: Option<String>,
    pub(super) offers: Vec<Offer>,
    /// The candidate for each offer.
    pub(super) picks: Vec<Option<u32>>,
    /// The candidates that fit.
    pub(super) allowed: Vec<u32>,
    /// What the candidate asks for, for messages.
    pub(super) ask: String,
    /// The file that asks.
    pub(super) file: String,
}

impl Graph {
    /// Whether the toolchain is good for a direct dependency.
    pub(super) fn accepts(&self, toolchain: &ToolchainVer, meta: &Meta) -> bool {
        match &meta.toolchain {
            Some(tc) if self.exact_toolchain => tc == toolchain,
            Some(tc) => fits(toolchain, tc, meta.fixed),
            None => true,
        }
    }

    /// The offers for a package that is not a direct dependency. A
    /// manifest lists the whole graph, so the manifests of the direct
    /// dependencies are usually enough. The manifests of the other
    /// packages count if the solver can choose direct dependencies that
    /// all do not list the package, or if `full` is set.
    fn offers(&self, name: &Name, full: bool) -> Vec<Offer> {
        let directs = &self.pkgs[..self.directs];
        let lacks = |c: &Cand| c.meta.broken.is_none() && c.claims.iter().all(|c| c.name != *name);
        let open = directs.iter().all(|p| p.cands.iter().any(lacks));
        let pkgs = if full || open { &self.pkgs } else { directs };
        let claims = claims(pkgs).filter(|c| c.name == *name);
        claims.flat_map(|c| c.offers.iter().cloned()).collect()
    }

    /// Whether a manifest lists a commit that is not a candidate.
    fn left_out(&self) -> bool {
        self.pkgs.iter().filter(|p| !p.settled).any(|p| {
            let known = |o: &Offer| p.cands.iter().any(|c| c.offer.key() == o.key());
            !self.offers(&p.name, true).iter().all(known)
        })
    }
}

/// Whether Lake keeps the toolchain `chosen` when it meets a package with
/// the toolchain `tc`.
fn fits(chosen: &ToolchainVer, tc: &ToolchainVer, fixed: bool) -> bool {
    toolchain_step(Some(chosen), true, tc, fixed, &mut Vec::new()) == ToolchainStep::Keep
}

/// Reads the graph.
pub(super) struct Gather<'a> {
    pub(super) input: &'a Input,
    pub(super) epoch: UpdateEpoch,
    pub(super) options: Options,
    pub(super) source: &'a mut dyn Source,
    /// The toolchain of the project, in place of the `lean-toolchain`.
    pub(super) toolchain: Option<ToolchainVer>,
    /// The number of versions to read for a version range.
    pub(super) limit: usize,
    /// Take the candidates from the manifests of all the packages.
    pub(super) full: bool,
    pub(super) more: bool,
    /// The candidates that were read. Only for lookups, because the order
    /// of a `HashMap` is random.
    pub(super) metas: HashMap<(Location, String), Meta>,
}

impl Gather<'_> {
    pub(super) fn graph(&mut self) -> Result<Graph, Error> {
        self.more = false;
        let root = Offer {
            entry: git_entry(&self.input.root.name, ""),
            origin: Origin::Path,
            location: Location::Workspace(".".to_owned()),
            tagged: false,
            rel_dir: ".".to_owned(),
            gone: None,
        };
        let mut graph = Graph {
            have: match &self.toolchain {
                Some(tc) => Some(tc.clone()),
                None => self.read_toolchain(&root.location)?,
            },
            exact_toolchain: self.options.exact_toolchain,
            ..Graph::default()
        };
        let locked = self.locked(&root)?;
        let mut ids = BTreeMap::new();
        for dep in self.input.root.requires.iter().rev() {
            if dep.name == self.input.root.name || ids.contains_key(&dep.name) {
                continue;
            }
            let (offers, ask) = match locked.get(&dep.name) {
                Some(offer) => (vec![offer.clone()], "as in the manifest".to_owned()),
                None => (self.offers(dep, &root, false)?, ask_of(dep)),
            };
            ids.insert(dep.name.clone(), graph.pkgs.len());
            let pkg = self.package(&dep.name, ask, true, &offers)?;
            graph.pkgs.push(pkg);
        }
        graph.directs = graph.pkgs.len();
        // The number of candidates whose claims are there, for each package.
        let mut read: Vec<usize> = Vec::new();
        while read.len() < graph.pkgs.len()
            || (read.iter().zip(&graph.pkgs)).any(|(n, p)| *n < p.cands.len())
        {
            read.resize(graph.pkgs.len(), 0);
            for (p, n) in read.iter_mut().enumerate() {
                for c in *n..graph.pkgs[p].cands.len() {
                    let claims = self.claims(&graph.pkgs[p].cands[c], p < graph.directs)?;
                    match claims {
                        Ok(claims) => graph.pkgs[p].cands[c].claims = claims,
                        Err(e) => graph.pkgs[p].cands[c].meta.broken = Some(e),
                    }
                }
                *n = graph.pkgs[p].cands.len();
            }
            let needed: Vec<Name> = claims(&graph.pkgs)
                .filter(|c| c.needs)
                .map(|c| c.name.clone())
                .collect();
            for name in needed {
                if name == self.input.root.name {
                    continue;
                }
                let p = *ids.entry(name.clone()).or_insert(graph.pkgs.len());
                if p == graph.pkgs.len() {
                    let locked = locked.get(&name);
                    let offers: Vec<Offer> = locked.into_iter().cloned().collect();
                    let pkg = self.package(&name, String::new(), locked.is_some(), &offers)?;
                    graph.pkgs.push(pkg);
                }
                if !graph.pkgs[p].settled {
                    let offers = graph.offers(&name, self.full);
                    self.add(&mut graph.pkgs[p], &offers)?;
                }
            }
        }
        link(&mut graph, &ids);
        self.toolchains(&mut graph);
        graph.more = self.more || graph.left_out();
        Ok(graph)
    }

    /// The entries of the manifest that `lake update NAME...` keeps.
    fn locked(&mut self, root: &Offer) -> Result<BTreeMap<Name, Offer>, Error> {
        let to_update = &self.input.to_update;
        if to_update.is_empty() {
            return Ok(BTreeMap::new());
        }
        let file = self.input.root.manifest_file.clone();
        let entries = match self.read(&root.location, &file)? {
            Some(bytes) => {
                zan_manifest::parse(&bytes)
                    .map_err(|e| Error::ManifestUnreadable {
                        file,
                        reason: e.to_string(),
                    })?
                    .packages
            }
            None => Vec::new(),
        };
        for name in to_update {
            if !self.input.root.requires.iter().any(|r| &r.name == name)
                && !entries.iter().any(|e| &e.name == name)
            {
                return Err(Error::UnknownPackage {
                    name: name.to_string_unescaped(),
                });
            }
        }
        let mut locked = BTreeMap::new();
        for entry in entries {
            if !entry.inherited && !to_update.contains(&entry.name) {
                let mut offer = self.entry_offer(&entry, root)?;
                offer.origin = Origin::Locked;
                offer.entry.inherited = false;
                locked.insert(entry.name, offer);
            }
        }
        Ok(locked)
    }

    /// Make a package from the offers, and read each candidate.
    fn package(
        &mut self,
        name: &Name,
        ask: String,
        settled: bool,
        offers: &[Offer],
    ) -> Result<Pkg, Error> {
        let mut pkg = Pkg {
            name: name.clone(),
            ask,
            settled,
            cands: Vec::new(),
        };
        self.add(&mut pkg, offers)?;
        Ok(pkg)
    }

    /// Add the offers that the package does not have.
    fn add(&mut self, pkg: &mut Pkg, offers: &[Offer]) -> Result<(), Error> {
        let cands = &mut pkg.cands;
        for offer in offers {
            if cands.iter().any(|c| c.offer.key() == offer.key()) {
                continue;
            }
            let meta = self.meta(offer)?;
            let same = cands
                .iter()
                .map(|c| (c.repo, c.offer.url()))
                .find(|(_, url)| self.same_repo(*url, offer.url()));
            let repo = same.map_or(cands.len(), |(repo, _)| repo);
            let mut offer = offer.clone();
            offer.entry.config_file.clone_from(&meta.config_file);
            offer
                .entry
                .manifest_file
                .get_or_insert_with(|| DEFAULT_MANIFEST_FILE.to_owned());
            cands.push(Cand {
                offer,
                repo,
                meta,
                claims: Vec::new(),
            });
        }
        Ok(())
    }

    /// Whether two URLs are one repository. A repository that moved has
    /// two URLs with the same refs.
    fn same_repo(&mut self, a: Option<&str>, b: Option<&str>) -> bool {
        let (Some(a), Some(b)) = (a, b) else {
            return a == b;
        };
        if normalize_url(a) == normalize_url(b) {
            return true;
        }
        let mut refs = |url| -> Option<BTreeSet<(String, String)>> {
            let refs = self.source.refs(url).ok()?.refs;
            Some(refs.into_iter().map(|r| (r.name, r.oid)).collect())
        };
        matches!((refs(a), refs(b)), (Some(a), Some(b)) if a == b && !a.is_empty())
    }

    /// What the files of a candidate say about other packages. The inner
    /// error makes the candidate unusable.
    fn claims(&mut self, cand: &Cand, direct: bool) -> Result<Result<Vec<Claim>, Error>, Error> {
        let mut out = Vec::new();
        let claim = |name: &Name, offers, ask, file: &str| Claim {
            name: name.clone(),
            target: None,
            needs: true,
            exact: true,
            also: None,
            offers,
            picks: Vec::new(),
            allowed: Vec::new(),
            ask,
            file: file.to_owned(),
        };
        match &cand.meta.reqs {
            Reqs::None => {}
            Reqs::Manifest(entries) => {
                let file = cand.offer.entry.manifest_file.as_deref();
                for entry in entries {
                    let mut offer = self.entry_offer(entry, &cand.offer)?;
                    offer.entry.inherited = true;
                    let file = file.unwrap_or(DEFAULT_MANIFEST_FILE);
                    let mut claim = claim(&entry.name, vec![offer], String::new(), file);
                    claim.needs = !entry.inherited;
                    if direct && claim.needs {
                        self.bind(&mut claim)?;
                    }
                    claim.ask = ask_of_entry(entry, claim.exact);
                    out.push(claim);
                }
            }
            Reqs::Lakefile(requires) => {
                for dep in requires.iter().rev() {
                    let offers = match self.offers(dep, &cand.offer, true) {
                        Ok(offers) => offers,
                        Err(e) if is_missing(&e) => return Ok(Err(e)),
                        Err(e) => return Err(e),
                    };
                    let exact = !matches!(offers[0].origin, Origin::Branch { .. });
                    let mut claim = claim(&dep.name, offers, ask_of(dep), &cand.meta.config_file);
                    claim.exact = exact;
                    out.push(claim);
                }
            }
        }
        Ok(Ok(out))
    }

    /// Find out if a manifest entry comes from a tag, a commit or a
    /// branch. A branch moves, so its commit in the manifest is only the
    /// commit of one day.
    fn bind(&mut self, claim: &mut Claim) -> Result<(), Error> {
        let offer = &claim.offers[0];
        let zan_manifest::Source::Git { rev, input_rev, .. } = &offer.entry.source else {
            return Ok(());
        };
        let Some(input) = input_rev else {
            claim.exact = false;
            return Ok(());
        };
        if rev.starts_with(input.as_str()) && input.len() >= 7 {
            return Ok(());
        }
        let url = offer.url().unwrap_or_default().to_owned();
        let found = match self.source.refs_for(&url, input) {
            Ok(refs) => git::find_ref(&refs, input).cloned(),
            Err(e) if e.code == Code::GitNotFound => None,
            Err(cause) => {
                return Err(Error::FetchFailed {
                    name: claim.name.to_string_unescaped(),
                    rev: input.clone(),
                    url,
                    cause: Some(cause),
                });
            }
        };
        match found {
            Some(r) if r.name.starts_with("refs/tags/") => {
                claim.offers[0].tagged = claim.offers[0].commit() == Some(r.commit());
                claim.also = Some(r.commit().to_owned());
            }
            _ => claim.exact = is_sha(input),
        }
        Ok(())
    }

    /// The offer of a manifest entry of the package `parent`.
    fn entry_offer(&mut self, entry: &PackageEntry, parent: &Offer) -> Result<Offer, Error> {
        let pretty = entry.name.to_string_unescaped();
        let dir = join(&self.input.root.packages_dir, &pretty);
        let mut entry = entry.clone();
        let (location, rel_dir) = match &mut entry.source {
            zan_manifest::Source::Path { dir: path, copy } => {
                if *copy && self.epoch.copies_paths() {
                    // Lake reads this directory from the workspace.
                    guard(&pretty, PathKind::Copy, &dir, &self.input.root.packages_dir)?;
                    (Location::Workspace(normalize(path)), dir)
                } else {
                    let location = under(&parent.location, path);
                    if parent.rel_dir != "." {
                        *path = join(&parent.rel_dir, path);
                    }
                    (location, path.clone())
                }
            }
            zan_manifest::Source::Git {
                url, rev, sub_dir, ..
            } => {
                let url = self.input.url_map.get(&entry.name).unwrap_or(url).clone();
                self.git_place(&pretty, &dir, url, rev.clone(), sub_dir.as_deref())?
            }
        };
        Ok(Offer {
            entry,
            origin: Origin::Pin {
                by: parent.entry.name.to_string_unescaped(),
            },
            location,
            tagged: false,
            rel_dir,
            gone: None,
        })
    }

    /// Where a commit of a repository is, and its directory in the
    /// workspace.
    fn git_place(
        &self,
        name: &str,
        dir: &str,
        url: String,
        commit: String,
        sub_dir: Option<&str>,
    ) -> Result<(Location, String), Error> {
        guard(name, PathKind::Clone, dir, &self.input.root.packages_dir)?;
        let rel_dir = package_dir(name, dir, sub_dir)?;
        let path = normalize(sub_dir.unwrap_or("."));
        Ok((Location::Git { url, commit, path }, rel_dir))
    }

    /// The offers of a `require` in the lakefile of `parent`, best first.
    /// There is always one, or an error.
    fn offers(
        &mut self,
        dep: &Require,
        parent: &Offer,
        inherited: bool,
    ) -> Result<Vec<Offer>, Error> {
        let pretty = dep.pretty_name();
        let mut entry = git_entry(&dep.name, &dep.scope);
        entry.inherited = inherited;
        match &dep.source {
            Some(RequireSource::Path { dir, copy }) => {
                let copy = *copy && self.epoch.copies_paths();
                let from = join(&parent.rel_dir, dir);
                let rel_dir = if copy {
                    let to = join(&self.input.root.packages_dir, &pretty);
                    guard(&pretty, PathKind::Copy, &to, &self.input.root.packages_dir)?;
                    to
                } else {
                    from.clone()
                };
                entry.source = zan_manifest::Source::Path { dir: from, copy };
                Ok(vec![Offer {
                    entry,
                    origin: Origin::Path,
                    location: under(&parent.location, dir),
                    tagged: false,
                    rel_dir,
                    gone: None,
                }])
            }
            Some(RequireSource::Git { url, rev, sub_dir }) => {
                let dir = join(&self.input.root.packages_dir, &pretty);
                let rev = rev.as_deref();
                only(self.git_offer(entry, &dir, url, rev, sub_dir.as_deref())?)
            }
            None => {
                let (pkg, git) = reservoir_source(self.source, dep)?;
                let dir = join(&self.input.root.packages_dir, &pkg.name);
                let sub = git.sub_dir.as_deref();
                let rev = match &dep.version {
                    InputVer::None | InputVer::Unsupported(_) => git.default_branch.as_deref(),
                    InputVer::Git(rev) => Some(rev.as_str()),
                    InputVer::Ver(range) => {
                        let mut versions = reservoir_versions(self.source, dep)?;
                        versions.retain(|(ver, _)| range.test(ver));
                        if versions.is_empty() {
                            return Err(Error::VersionNotFound {
                                full_name: dep.full_name(),
                                range: range.to_string(),
                            });
                        }
                        self.more |= versions.len() > self.limit;
                        versions.sort_by(newest_first);
                        return versions
                            .into_iter()
                            .take(self.limit)
                            .map(|(ver, v)| {
                                let entry = entry.clone();
                                let rev = Some(v.revision.as_str());
                                let mut offer = self.git_offer(entry, &dir, &git.url, rev, sub)?;
                                offer.origin = Origin::Reservoir {
                                    version: ver.to_string(),
                                };
                                Ok(offer)
                            })
                            .collect();
                    }
                };
                only(self.git_offer(entry, &dir, &git.url, rev, sub)?)
            }
        }
    }

    /// The commit that Lake checks out for a revision. If the remote does
    /// not have the revision, the offer says so in [`Offer::gone`].
    fn git_offer(
        &mut self,
        mut entry: PackageEntry,
        dir: &str,
        url: &str,
        rev: Option<&str>,
        sub_dir: Option<&str>,
    ) -> Result<Offer, Error> {
        let name = entry.name.to_string_unescaped();
        let url = self
            .input
            .url_map
            .get(&entry.name)
            .map_or(url, String::as_str)
            .to_owned();
        let checkout = Checkout {
            name: &name,
            dir,
            url: &url,
            rev,
        };
        let commit = if self.epoch.fetches_revisions() {
            git::fetch_revision(self.source, &checkout)
        } else {
            git::clone_revision(self.source, &checkout, &mut BTreeMap::new())
        };
        let (commit, gone) = match commit {
            Err(e) if is_missing(&e) => (rev.unwrap_or_default().to_owned(), Some(e)),
            commit => (commit?, None),
        };
        let origin = match rev {
            Some(rev) if is_sha(rev) => Origin::Commit,
            _ => {
                let name = rev.unwrap_or("master");
                let refs = self.source.refs_for(&url, name).unwrap_or_default();
                let found = git::find_ref(&refs, name);
                let head = refs.head.as_deref().unwrap_or("HEAD");
                let full = found.map_or(head, |r| &r.name);
                match full.strip_prefix("refs/tags/") {
                    Some(tag) => Origin::Tag {
                        name: tag.to_owned(),
                    },
                    None => Origin::Branch {
                        name: full.strip_prefix("refs/heads/").unwrap_or(full).to_owned(),
                    },
                }
            }
        };
        let (location, rel_dir) =
            self.git_place(&name, dir, url.clone(), commit.clone(), sub_dir)?;
        entry.source = zan_manifest::Source::Git {
            url,
            rev: commit,
            input_rev: rev.map(str::to_owned),
            sub_dir: sub_dir.map(str::to_owned),
        };
        Ok(Offer {
            entry,
            origin,
            location,
            tagged: false,
            rel_dir,
            gone,
        })
    }

    fn meta(&mut self, offer: &Offer) -> Result<Meta, Error> {
        let entry = &offer.entry;
        let files = (&entry.name, &entry.config_file, &entry.manifest_file);
        let key = (offer.location.clone(), format!("{files:?}"));
        if let Some(meta) = self.metas.get(&key) {
            return Ok(meta.clone());
        }
        let read = match &offer.gone {
            Some(e) => Err(e.clone()),
            None => self.read_meta(offer),
        };
        let meta = match read {
            Err(e) if is_missing(&e) => Meta {
                broken: Some(e),
                config_file: offer.entry.config_file.clone(),
                ..Meta::default()
            },
            meta => meta?,
        };
        self.metas.insert(key, meta.clone());
        Ok(meta)
    }

    /// Read the files of a candidate.
    fn read_meta(&mut self, offer: &Offer) -> Result<Meta, Error> {
        let name = offer.entry.name.to_string_unescaped();
        let (dir, entry) = (&offer.rel_dir, &offer.entry);
        let config = join(dir, &entry.config_file);
        guard(&name, PathKind::ConfigFile, &config, dir)?;
        let manifest = entry
            .manifest_file
            .as_deref()
            .unwrap_or(DEFAULT_MANIFEST_FILE);
        guard(&name, PathKind::ManifestFile, &join(dir, manifest), dir)?;
        // A path in a commit cannot leave the commit.
        let outside = matches!(&offer.location, Location::Git { path, .. }
            if path.starts_with("..") || path.starts_with('/'));
        if outside || !self.exists(&offer.location, ".")? {
            return Err(Error::PackageDirNotFound {
                name,
                dir: dir.clone(),
            });
        }
        let mut meta = Meta {
            toolchain: self.read_toolchain(&offer.location)?,
            ..Meta::default()
        };
        let lang;
        (meta.config_file, lang) = self.config_file(offer, &name)?;
        let bytes = self
            .read(&offer.location, manifest)?
            .filter(|b| !(b.is_empty() && self.epoch.empty_manifest_is_missing()));
        let reason = match bytes.map(|b| zan_manifest::parse(&b)) {
            Some(Ok(m)) => {
                meta.fixed = m.fixed_toolchain;
                meta.reqs = Reqs::Manifest(m.packages);
                return Ok(meta);
            }
            Some(Err(e)) => format!("zan cannot read its {manifest} ({e})"),
            None => format!("it has no {manifest}"),
        };
        let reason = if lang == ConfigLang::Toml {
            let at = child(&offer.location, &meta.config_file);
            match self.source.requires(&entry.name, &at, lang) {
                Ok(requires) => {
                    meta.reqs = Reqs::Lakefile(requires);
                    return Ok(meta);
                }
                Err(e) if e.code == Code::LakefileInvalid => format!("{reason}, and {e}"),
                Err(cause) => {
                    let file = join(dir, &meta.config_file);
                    return Err(Error::Config { name, file, cause });
                }
            }
        } else {
            format!("{reason}, and only Lean can read a lakefile.lean")
        };
        meta.unknown = Some(Notice::RequirementsUnknown { name, reason });
        Ok(meta)
    }

    /// The lakefile of a candidate, as Lake finds it.
    fn config_file(&mut self, offer: &Offer, name: &str) -> Result<(String, ConfigLang), Error> {
        let config = &offer.entry.config_file;
        let file = |f: &str| join(&offer.rel_dir, f);
        if let Some(ext) = extension(config) {
            let (name, file) = (name.to_owned(), file(config));
            let lang = match ext {
                "lean" => ConfigLang::Lean,
                "toml" => ConfigLang::Toml,
                _ => return Err(Error::ConfigExtension { name, file }),
            };
            if self.exists(&offer.location, config)? {
                return Ok((config.clone(), lang));
            }
            return Err(Error::ConfigNotFound { name, file });
        }
        let (lean, toml) = (format!("{config}.lean"), format!("{config}.toml"));
        if self.exists(&offer.location, &lean)? {
            return Ok((lean, ConfigLang::Lean));
        }
        if self.exists(&offer.location, &toml)? {
            return Ok((toml, ConfigLang::Toml));
        }
        Err(Error::NoConfig {
            name: name.to_owned(),
            lean: file(&lean),
            toml: file(&toml),
        })
    }

    fn read_toolchain(&mut self, at: &Location) -> Result<Option<ToolchainVer>, Error> {
        let bytes = self.read(at, "lean-toolchain")?;
        Ok(bytes.map(|b| ToolchainVer::from_file(&String::from_utf8_lossy(&b))))
    }

    fn read(&mut self, at: &Location, file: &str) -> Result<Option<Vec<u8>>, Error> {
        self.source.read(&child(at, file)).map_err(read_error(file))
    }

    fn exists(&mut self, at: &Location, file: &str) -> Result<bool, Error> {
        self.source
            .exists(&child(at, file))
            .map_err(read_error(file))
    }

    /// List the toolchains to choose from: the toolchain of the project,
    /// then the toolchains of the direct dependencies that Lake can change
    /// to, oldest first.
    fn toolchains(&self, graph: &mut Graph) {
        let mut all: Vec<ToolchainVer> = graph.have.iter().cloned().collect();
        if self.input.update_toolchain {
            let root_fixed = self.input.root.fixed_toolchain;
            for cand in graph.pkgs[..graph.directs].iter().flat_map(|p| &p.cands) {
                if let Some(tc) = &cand.meta.toolchain
                    && !all.contains(tc)
                    && graph
                        .have
                        .as_ref()
                        .is_none_or(|have| fits(tc, have, root_fixed))
                {
                    all.push(tc.clone());
                }
            }
        }
        let older = |tc: &ToolchainVer| all.iter().filter(|o| o.lt(tc)).count();
        let mut sorted = all.clone();
        sorted.sort_by_cached_key(|tc| (older(tc), tc.to_string()));
        graph.toolchains = sorted;
    }
}

/// What [`link`] compares of a candidate.
struct Key {
    commit: String,
    path: String,
    repo: usize,
    toolchain: Option<ToolchainVer>,
}

impl Key {
    fn new(cand: &Cand) -> Key {
        let (commit, path) = cand.offer.key();
        Key {
            commit: commit.to_owned(),
            path: path.to_owned(),
            repo: cand.repo,
            toolchain: cand.meta.toolchain.clone(),
        }
    }
}

/// Connect each claim with its package and the candidates that fit.
fn link(graph: &mut Graph, ids: &BTreeMap<Name, usize>) {
    let mut pkgs = std::mem::take(&mut graph.pkgs);
    let keys: Vec<Vec<Key>> = pkgs
        .iter()
        .map(|p| p.cands.iter().map(Key::new).collect())
        .collect();
    let settled: Vec<bool> = pkgs.iter().map(|p| p.settled).collect();
    for (p, pkg) in pkgs.iter_mut().enumerate() {
        for claim in pkg.cands.iter_mut().flat_map(|c| &mut c.claims) {
            let Some(&target) = ids.get(&claim.name) else {
                continue;
            };
            claim.target = Some(target);
            let keys = &keys[target];
            claim.picks = claim
                .offers
                .iter()
                .map(|o| {
                    let (commit, path) = o.key();
                    let found = keys
                        .iter()
                        .position(|k| k.commit == commit && k.path == path);
                    found.map(index)
                })
                .collect();
            // Only the own requirements of a direct dependency bind. The
            // `require`s of the root win over them, as in Lake.
            let binds = p < graph.directs && claim.needs && !settled[target];
            let pin = claim.picks.first().copied().flatten();
            let pin = pin.map(|c| &keys[c as usize]).filter(|_| !claim.exact);
            claim.allowed = (0..keys.len())
                .map(index)
                .filter(|c| {
                    let key = &keys[*c as usize];
                    !binds
                        || claim.picks.contains(&Some(*c))
                        || claim.also.as_deref() == Some(&key.commit)
                        || pin.is_some_and(|pin| {
                            pin.repo == key.repo
                                && !is_older(key.toolchain.as_ref(), pin.toolchain.as_ref())
                        })
                })
                .collect();
        }
    }
    graph.pkgs = pkgs;
}

fn claims(pkgs: &[Pkg]) -> impl Iterator<Item = &Claim> {
    pkgs.iter().flat_map(|p| &p.cands).flat_map(|c| &c.claims)
}

/// Whether a commit is older than another one, by their toolchains. The
/// solver has no other sign of the age, because a source gives no history.
fn is_older(a: Option<&ToolchainVer>, b: Option<&ToolchainVer>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if a.zan_lt(b))
}

/// The index of a candidate. A package never has 2^32 candidates.
pub(super) fn index(i: usize) -> u32 {
    u32::try_from(i).unwrap_or(u32::MAX)
}

/// Newest first by date. Reservoir gives nearly this order, but not for
/// each package.
fn newest_first(a: &(StdVer, Version), b: &(StdVer, Version)) -> std::cmp::Ordering {
    (b.1.date.cmp(&a.1.date))
        .then_with(|| b.0.zan_cmp(&a.0))
        .then_with(|| a.1.revision.cmp(&b.1.revision))
}

fn git_entry(name: &Name, scope: &str) -> PackageEntry {
    PackageEntry {
        name: name.clone(),
        scope: scope.to_owned(),
        inherited: false,
        config_file: DEFAULT_CONFIG_FILE.to_owned(),
        manifest_file: None,
        source: zan_manifest::Source::Path {
            dir: String::new(),
            copy: false,
        },
    }
}

/// The location of `file` in the package at `at`.
fn child(at: &Location, file: &str) -> Location {
    at.child(&normalize(file))
}

/// The location of a path dependency of the package at `at`. The path can
/// have `..`.
fn under(at: &Location, dir: &str) -> Location {
    match at {
        Location::Workspace(path) => Location::Workspace(normalize(&join(path, dir))),
        Location::Git { url, commit, path } => Location::Git {
            url: url.clone(),
            commit: commit.clone(),
            path: normalize(&join(path, dir)),
        },
    }
}

fn read_error(file: &str) -> impl FnOnce(SourceError) -> Error {
    let file = file.to_owned();
    move |cause| Error::Read { file, cause }
}

/// The offer of a `require` that names one revision.
fn only(offer: Offer) -> Result<Vec<Offer>, Error> {
    match offer.gone {
        Some(e) => Err(e),
        None => Ok(vec![offer]),
    }
}

/// Whether the error says that something is not there. Then only the
/// candidate is bad. After another error, such as no network, a new run
/// could give another answer, so the solver must stop.
fn is_missing(e: &Error) -> bool {
    match e {
        Error::FetchFailed { cause, .. } => {
            cause.as_ref().is_none_or(|c| c.code == Code::GitNotFound)
        }
        Error::CloneFailed { cause, .. } | Error::Read { cause, .. } => {
            cause.code == Code::GitNotFound
        }
        Error::RevisionNotFound { .. }
        | Error::NoHead { .. }
        | Error::MissingSource { .. }
        | Error::NotIndexed { .. }
        | Error::VersionNotFound { .. }
        | Error::NoGitSource { .. }
        | Error::PackageDirNotFound { .. }
        | Error::ConfigNotFound { .. }
        | Error::ConfigExtension { .. }
        | Error::NoConfig { .. } => true,
        _ => false,
    }
}

fn is_sha(rev: &str) -> bool {
    git::is_full_sha(rev)
}

/// A URL in the form that names the repository: no `.git`, no `/` at the
/// end, and the scheme and the host in lower case.
fn normalize_url(url: &str) -> String {
    let url = match url.split_once(':') {
        Some((host, path)) if host.contains('@') && !path.starts_with("//") => {
            format!("ssh://{host}/{path}")
        }
        _ => url.to_owned(),
    };
    let url = url.trim_end_matches('/');
    let url = url.strip_suffix(".git").unwrap_or(url);
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
            // GitHub ignores the case of the owner and the repository.
            let host = host.to_ascii_lowercase();
            let path = if host == "github.com" {
                path.to_ascii_lowercase()
            } else {
                path.to_owned()
            };
            format!("{}://{host}/{path}", scheme.to_ascii_lowercase())
        }
        None => url.to_owned(),
    }
}

/// A commit in a message, for example `commit 208461c`.
pub(super) fn short_commit(commit: &str) -> String {
    format!("commit {}", commit.get(..7).unwrap_or(commit))
}

/// What a `require` asks for, for messages.
fn ask_of(dep: &Require) -> String {
    let rev = match (&dep.source, &dep.version) {
        (Some(RequireSource::Path { dir, .. }), _) => {
            return format!("in the directory {}", super::code(dir));
        }
        (Some(RequireSource::Git { rev, .. }), _) => rev.as_deref(),
        (None, InputVer::None | InputVer::Unsupported(_)) => None,
        (None, InputVer::Git(rev)) => Some(rev.as_str()),
        (None, InputVer::Ver(range)) => {
            return format!("in the range {}", super::code(&range.to_string()));
        }
    };
    match rev {
        Some(rev) if is_sha(rev) => format!("at {}", short_commit(rev)),
        Some(rev) => format!("at {}", super::code(rev)),
        None => "with no `rev`".to_owned(),
    }
}

fn ask_of_entry(entry: &PackageEntry, exact: bool) -> String {
    let newer = if exact { "" } else { " or newer" };
    match &entry.source {
        zan_manifest::Source::Path { dir, .. } => format!("in the directory {}", super::code(dir)),
        zan_manifest::Source::Git { rev, input_rev, .. } => match input_rev {
            Some(input) if !is_sha(input) => {
                format!("at {} ({}{newer})", super::code(input), short_commit(rev))
            }
            _ => format!("at {}{newer}", short_commit(rev)),
        },
    }
}
