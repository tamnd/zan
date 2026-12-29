//! The resolver of `lake update`.
//!
//! This is a translation of `Workspace.updateAndMaterializeCore`,
//! `reuseManifest`, `addDependencyEntries`, `updateAndMaterializeDep`,
//! `Workspace.resolveDepsCore`, `Workspace.updateToolchain` and
//! `Workspace.writeManifest` in `src/lake/Lake/Load/Resolve.lean`, of
//! `Dependency.materialize` and `PackageEntry.materialize` in
//! `src/lake/Lake/Load/Materialize.lean`, and of `resolveConfigFile` in
//! `src/lake/Lake/Load/Package.lean`, from Lean 4 (Copyright (c) 2017
//! Microsoft Corporation, 2022 Mac Malone, Apache-2.0). The comments name
//! the places where the Lake versions differ.

use std::collections::{BTreeMap, BTreeSet};

use zan_imports::Name;
use zan_manifest::{DEFAULT_CONFIG_FILE, DEFAULT_MANIFEST_FILE, Format, Manifest, PackageEntry};
use zan_reservoir::{GitSource, Version};
use zan_version::lake::{StdVer, ToolchainVer, VerRange};

use crate::error::{Error, PathKind};
use crate::event::{Candidate, Event, PinOf};
use crate::git::{self, Checkout, ExistingClone};
use crate::origin::Origin;
use crate::path::{check_inside, check_target, extension, join, normalize, strip_dir};
use crate::source::{ConfigLang, Location, Source, SourceError};
use crate::{InputVer, Require, RequireSource, UpdateEpoch};

/// The root package of the workspace, as its lakefile gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Root {
    /// The `name` of the root package.
    pub name: Name,
    /// The lakefile, relative to the workspace, for example
    /// `lakefile.toml`.
    pub config_file: String,
    /// The manifest, relative to the workspace. Lake uses
    /// `lake-manifest.json`.
    pub manifest_file: String,
    /// The `require`s, in the order of the lakefile.
    pub requires: Vec<Require>,
    /// The `lakeDir`, `.lake` by default.
    pub lake_dir: String,
    /// The `packagesDir`, `.lake/packages` by default.
    pub packages_dir: String,
    /// The `fixedToolchain` option.
    pub fixed_toolchain: bool,
}

impl Root {
    /// A root with the default directories and no `require`s.
    pub fn new(name: Name) -> Root {
        Root {
            name,
            config_file: "lakefile.toml".to_owned(),
            manifest_file: DEFAULT_MANIFEST_FILE.to_owned(),
            requires: Vec::new(),
            lake_dir: zan_manifest::DEFAULT_LAKE_DIR.to_owned(),
            packages_dir: ".lake/packages".to_owned(),
            fixed_toolchain: false,
        }
    }

    /// The text of the manifest that Lake writes for a root with no
    /// `require`s, for example before the first build.
    ///
    /// ```
    /// use zan_imports::Name;
    /// use zan_manifest::Format;
    ///
    /// let root = zan_resolver::Root::new(Name::from_strs(["demo"]));
    /// let text = root.empty_manifest(Format::V1_3);
    /// assert!(text.starts_with("{\"version\": \"1.3.0\",\n"));
    /// assert!(text.contains("\"packages\": [],\n \"name\": \"demo\""));
    /// ```
    pub fn empty_manifest(&self, format: Format) -> String {
        self.manifest(format, Vec::new()).to_text(format)
    }

    /// The manifest of the root with `packages`.
    pub(crate) fn manifest(&self, format: Format, packages: Vec<PackageEntry>) -> Manifest {
        Manifest {
            version: format.version(),
            name: self.name.clone(),
            lake_dir: self.lake_dir.clone(),
            packages_dir: Some(self.packages_dir.clone()),
            fixed_toolchain: self.fixed_toolchain,
            packages,
        }
    }
}

/// What `lake update` gets from the command line, the environment and the
/// disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Input {
    /// The root package.
    pub root: Root,
    /// The packages to update. Empty means all, unless `keep_pins` is
    /// set.
    pub to_update: Vec<Name>,
    /// Keep the entry of each non-inherited package that is not in
    /// `to_update`, also when `to_update` is empty. `zan lock` sets it,
    /// so that only the packages that differ from the lakefiles change.
    /// With a name in `to_update`, `lake update` keeps the same entries.
    ///
    /// The resolver then also takes the URL of a `require` from Reservoir
    /// with a revision from the old entry with the same name and scope. So
    /// `zan lock` can move such a package when Reservoir does not answer.
    pub keep_pins: bool,
    /// Update `lean-toolchain` from the dependencies. `--keep-toolchain`
    /// makes this false.
    pub update_toolchain: bool,
    /// `LAKE_PKG_URL_MAP`: the URL to use for a package.
    pub url_map: BTreeMap<Name, String>,
    /// The Git clones that are already in the packages directory, by
    /// directory relative to the workspace. Only Lake before Lean v4.35
    /// looks at them.
    pub clones: BTreeMap<String, ExistingClone>,
}

/// A change to the disk that `lake update` makes, in order.
///
/// The resolver checks the paths of the steps as text (see
/// [`crate::path::check_target`] and [`crate::path::check_inside`]): the
/// target of [`Step::Checkout`] and of [`Step::Copy`] is strictly inside
/// the packages directory and has no `.git` part, and the `from` of
/// [`Step::MovePackagesDir`] is strictly inside the workspace. Each part
/// under these directories is a plain name on Windows and on Unix.
/// The text check cannot see symbolic links. A link in the packages
/// directory can point anywhere. So the code that runs the steps must
/// check again on the disk: it must open each part of the path with
/// `O_NOFOLLOW` (or an equal call on Windows), or make the parent
/// directory canonical and check that it is still inside, before it
/// removes, writes or renames anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Rename the packages directory.
    MovePackagesDir {
        /// The old directory.
        from: String,
        /// The new directory.
        to: String,
    },
    /// Check out a commit in a clone. The clone is made if it is not
    /// there.
    Checkout {
        /// The directory of the clone.
        dir: String,
        /// The remote.
        url: String,
        /// The commit.
        commit: String,
    },
    /// Copy a directory, after the removal of the target.
    Copy {
        /// The directory to copy.
        from: String,
        /// The new directory.
        to: String,
    },
}

/// The result of a resolution that ran to the end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    /// The new manifest.
    pub manifest: Manifest,
    /// The text of the new manifest, as Lake writes it.
    pub text: String,
    /// The changes to the disk.
    pub steps: Vec<Step>,
    /// Where the entry of each package came from: a `require` (of the root,
    /// for an entry that the old manifest of the root kept) or the manifest
    /// of a dependency.
    pub origins: BTreeMap<Name, Origin>,
    /// The dependencies whose manifest has an entry for each package, with
    /// the source in that entry. The manifest of a package lists all the
    /// packages that it reaches, so this also tells which dependencies
    /// reach a package.
    pub pinned_by: BTreeMap<Name, BTreeMap<Name, zan_manifest::Source>>,
}

/// How `lake update` ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Lake writes the manifest.
    Done(Resolution),
    /// Lake writes the new toolchain to `lean-toolchain` (with no line
    /// feed), does not write the manifest, and must run again with the new
    /// toolchain. Lake exits with code 4 when it cannot restart itself.
    Restart {
        /// The new toolchain.
        toolchain: ToolchainVer,
        /// The changes to the disk before the stop.
        steps: Vec<Step>,
    },
}

/// Choose the dependencies of a workspace as `lake update` of the given
/// epoch does.
///
/// The resolver reads everything through `source` and pushes its messages
/// to `events`, also when it fails.
///
/// # Errors
///
/// The errors are the errors of Lake. After an error, Lake does not write
/// the manifest.
pub fn resolve(
    input: &Input,
    epoch: UpdateEpoch,
    source: &mut dyn Source,
    events: &mut Vec<Event>,
) -> Result<Outcome, Error> {
    Resolver::new(input, epoch, source, events).run()
}

/// Make the changes to the disk for entries that zan chose before, in the
/// order of the manifest. Lake's rules choose a package that a `require`
/// needs and that has no entry. Also gives the packages with a `require`.
pub(crate) fn complete(
    input: &Input,
    epoch: UpdateEpoch,
    chosen: &[(PackageEntry, Option<Origin>)],
    source: &mut dyn Source,
    events: &mut Vec<Event>,
) -> Result<(Resolution, BTreeSet<Name>), Error> {
    let mut resolver = Resolver::new(input, epoch, source, events);
    resolver.reuse_manifest()?;
    // Lock all the entries first: a manifest must not replace one.
    for (entry, origin) in chosen {
        resolver.locked.insert(entry.name.clone(), entry.clone());
        let origin = origin.clone().map(|o| (entry.name.clone(), o));
        resolver.origins.extend(origin);
    }
    let mut deps = Vec::with_capacity(chosen.len());
    for (entry, _) in chosen {
        deps.push(resolver.materialize_chosen(entry)?);
    }
    resolver.add_all(deps)?;
    let needy = resolver.packages.iter().filter(|p| !p.requires.is_empty());
    let needy = needy.map(|p| p.name.clone()).collect();
    Ok((resolver.write_manifest(), needy))
}

/// A package of the workspace.
#[derive(Debug, Clone)]
struct Package {
    name: Name,
    rel_dir: String,
    config_file: String,
    manifest_file: String,
    requires: Vec<Require>,
}

/// A dependency with its directory and entry (`MaterializedDep`).
#[derive(Debug, Clone)]
struct Materialized {
    rel_pkg_dir: String,
    entry: PackageEntry,
    fixed_toolchain: bool,
}

impl Materialized {
    fn pretty_name(&self) -> String {
        self.entry.name.to_string_unescaped()
    }

    /// The real directory of the package.
    fn pkg_dir(&self) -> String {
        normalize(&self.rel_pkg_dir)
    }

    fn manifest_file(&self) -> String {
        let rel = self
            .entry
            .manifest_file
            .as_deref()
            .unwrap_or(DEFAULT_MANIFEST_FILE);
        join(&self.pkg_dir(), rel)
    }
}

/// A Git dependency to check out.
struct GitDep {
    /// The name for messages.
    name: String,
    /// The directory of the clone.
    dir: String,
    /// The URL of the `require` or of Reservoir.
    url: String,
    input_rev: Option<String>,
    sub_dir: Option<String>,
}

/// A manifest file, as `Manifest.load` reads it.
enum Loaded {
    Missing,
    Bad(String),
    Ok(Manifest),
}

struct Resolver<'a> {
    input: &'a Input,
    epoch: UpdateEpoch,
    source: &'a mut dyn Source,
    events: &'a mut Vec<Event>,
    pkgs_dir: String,
    /// The entries of the update (`UpdateT` state).
    locked: BTreeMap<Name, PackageEntry>,
    /// The entries of the old manifest that are not in `locked`, with
    /// [`Input::keep_pins`].
    old: BTreeMap<Name, PackageEntry>,
    /// Where each entry of `locked` came from.
    origins: BTreeMap<Name, Origin>,
    /// The dependencies whose manifest has an entry for each package, with
    /// the source in that entry.
    pinned_by: BTreeMap<Name, BTreeMap<Name, zan_manifest::Source>>,
    /// The packages of the workspace. The root is first.
    packages: Vec<Package>,
    /// The directories that hold a checkout or a copy, with what is in
    /// them. Each directory is normal.
    mounts: Vec<(String, Location)>,
    clones: BTreeMap<String, ExistingClone>,
    steps: Vec<Step>,
}

impl<'a> Resolver<'a> {
    fn new(
        input: &'a Input,
        epoch: UpdateEpoch,
        source: &'a mut dyn Source,
        events: &'a mut Vec<Event>,
    ) -> Self {
        let root = Package {
            name: input.root.name.clone(),
            rel_dir: ".".to_owned(),
            config_file: input.root.config_file.clone(),
            manifest_file: input.root.manifest_file.clone(),
            requires: input.root.requires.clone(),
        };
        let mut resolver = Resolver {
            input,
            epoch,
            source,
            events,
            pkgs_dir: input.root.packages_dir.clone(),
            locked: BTreeMap::new(),
            old: BTreeMap::new(),
            origins: BTreeMap::new(),
            pinned_by: BTreeMap::new(),
            packages: vec![root],
            mounts: Vec::new(),
            clones: input.clones.clone(),
            steps: Vec::new(),
        };
        for (dir, clone) in &input.clones {
            if let Some(commit) = &clone.commit {
                resolver.mount(
                    dir,
                    Location::Git {
                        url: clone.url.clone(),
                        commit: commit.clone(),
                        path: ".".to_owned(),
                    },
                );
            }
        }
        resolver
    }

    fn run(&mut self) -> Result<Outcome, Error> {
        self.reuse_manifest()?;
        if self.epoch.root_first() || self.input.update_toolchain {
            // Lake from Lean v4.37 always does this. Older Lake does it
            // only when it updates the toolchain.
            let requires = self.input.root.requires.clone();
            let mut deps = Vec::with_capacity(requires.len());
            for dep in requires.iter().rev() {
                deps.push(self.update_and_materialize(0, dep)?);
            }
            if self.input.update_toolchain
                && let Some(toolchain) = self.update_toolchain(&deps)?
            {
                return Ok(Outcome::Restart {
                    toolchain,
                    steps: std::mem::take(&mut self.steps),
                });
            }
            self.add_all(deps)?;
        } else {
            // Lake before Lean v4.37 with `--keep-toolchain`: the root is
            // one more package, so its `require`s do not beat the entries
            // of the manifests that come before them.
            self.resolve_deps(0)?;
        }
        Ok(Outcome::Done(self.write_manifest()))
    }

    /// Add the packages of the root, then all that they need.
    fn add_all(&mut self, deps: Vec<Materialized>) -> Result<(), Error> {
        let start = self.packages.len();
        for dep in deps {
            self.add_dependency_entries(&dep);
            self.add_package(&dep)?;
        }
        if start != self.packages.len() {
            self.resolve_deps(start)?;
        }
        Ok(())
    }

    /// `Workspace.resolveDepsCore`: for each package from `start` on, the
    /// `require`s from the last to the first.
    fn resolve_deps(&mut self, start: usize) -> Result<(), Error> {
        let mut i = start;
        while i < self.packages.len() {
            let requires = self.packages[i].requires.clone();
            for dep in requires.iter().rev() {
                if self.packages.iter().any(|p| p.name == dep.name) {
                    continue;
                }
                let m = self.update_and_materialize(i, dep)?;
                self.add_dependency_entries(&m);
                self.add_package(&m)?;
            }
            i += 1;
        }
        Ok(())
    }

    /// `reuseManifest`.
    fn reuse_manifest(&mut self) -> Result<(), Error> {
        let root = self.input.root.name.to_string_unescaped();
        let file = self.input.root.manifest_file.clone();
        match self.load_manifest(&file) {
            Loaded::Ok(manifest) => {
                self.validate_names(&manifest.packages)?;
                let to_update = &self.input.to_update;
                if !to_update.is_empty() || self.input.keep_pins {
                    for entry in manifest.packages {
                        if !entry.inherited && !to_update.contains(&entry.name) {
                            let root = self.input.root.name.clone();
                            self.origins
                                .insert(entry.name.clone(), Origin::Require(root));
                            self.locked.insert(entry.name.clone(), entry);
                        } else if self.input.keep_pins {
                            self.old.insert(entry.name.clone(), entry);
                        }
                    }
                }
                if let Some(old) = manifest.packages_dir
                    && old != self.pkgs_dir
                    && self.dir_exists(&old)?
                {
                    guard(&file, PathKind::PackagesDir, &old, ".")?;
                    let new = self.pkgs_dir.clone();
                    self.events.push(Event::PackagesDirChanged {
                        old: old.clone(),
                        new: new.clone(),
                    });
                    self.move_dir(&old, &new);
                }
            }
            Loaded::Missing => {
                self.validate_names(&[])?;
                self.events.push(Event::NoPreviousManifest { root });
            }
            Loaded::Bad(reason) => {
                if !self.input.to_update.is_empty() {
                    return Err(Error::ManifestUnreadable { file, reason });
                }
                self.events
                    .push(Event::IgnoredManifest { root, file, reason });
            }
        }
        Ok(())
    }

    /// The names of `lake update NAME...` must be known, from Lean v4.34.
    fn validate_names(&self, entries: &[PackageEntry]) -> Result<(), Error> {
        if !self.epoch.checks_names() {
            return Ok(());
        }
        let root = &self.input.root;
        for name in &self.input.to_update {
            let known = root.requires.iter().any(|r| &r.name == name)
                || entries.iter().any(|e| &e.name == name);
            if !known {
                return Err(Error::UnknownPackage {
                    name: name.to_string_unescaped(),
                });
            }
        }
        Ok(())
    }

    /// `updateAndMaterializeDep`: the locked entry if there is one, else
    /// the `require`, whose entry is then locked.
    fn update_and_materialize(
        &mut self,
        parent: usize,
        dep: &Require,
    ) -> Result<Materialized, Error> {
        if let Some(entry) = self.locked.get(&dep.name).cloned() {
            return self.materialize_entry(entry);
        }
        let inherited = parent != 0;
        // `pkg.relDir / "."` is `pkg.relDir`, as Lake joins paths with
        // `joinRelative`.
        let parent_dir = self.packages[parent].rel_dir.clone();
        let m = self.materialize_require(dep, inherited, &parent_dir)?;
        let by = self.packages[parent].name.clone();
        self.origins
            .insert(m.entry.name.clone(), Origin::Require(by));
        self.locked.insert(m.entry.name.clone(), m.entry.clone());
        Ok(m)
    }

    /// `Dependency.materialize`.
    fn materialize_require(
        &mut self,
        dep: &Require,
        inherited: bool,
        parent_dir: &str,
    ) -> Result<Materialized, Error> {
        let pretty = dep.pretty_name();
        let entry = |source| PackageEntry {
            name: dep.name.clone(),
            scope: dep.scope.clone(),
            inherited,
            config_file: DEFAULT_CONFIG_FILE.to_owned(),
            manifest_file: None,
            source,
        };
        match &dep.source {
            Some(RequireSource::Path { dir, copy }) => {
                let copy = *copy && self.epoch.copies_paths();
                let rel_src = join(parent_dir, dir);
                let rel_path = if copy {
                    let dst = join(&self.pkgs_dir, &pretty);
                    self.copy(&pretty, &rel_src, &dst)?;
                    dst
                } else {
                    rel_src.clone()
                };
                let source = zan_manifest::Source::Path { dir: rel_src, copy };
                self.make_dep(&pretty, rel_path, entry(source))
            }
            Some(RequireSource::Git { url, rev, sub_dir }) => {
                let git = GitDep {
                    name: pretty.clone(),
                    dir: join(&self.pkgs_dir, &pretty),
                    url: url.clone(),
                    input_rev: rev.clone(),
                    sub_dir: sub_dir.clone(),
                };
                self.materialize_git(git, entry)
            }
            None => self.materialize_reservoir(dep, entry),
        }
    }

    /// A `require` with no source: the package comes from Reservoir.
    fn materialize_reservoir(
        &mut self,
        dep: &Require,
        entry: impl FnOnce(zan_manifest::Source) -> PackageEntry,
    ) -> Result<Materialized, Error> {
        if let Some(git) = self.old_source(dep) {
            return self.materialize_git(git, entry);
        }
        let full_name = dep.full_name();
        let (pkg, source) = reservoir_source(self.source, dep)?;
        let input_rev = match &dep.version {
            InputVer::None | InputVer::Unsupported(_) => source.default_branch,
            InputVer::Git(rev) => Some(rev.clone()),
            InputVer::Ver(range) => {
                let mut parsed = reservoir_versions(self.source, dep)?;
                let lake = parsed.iter().position(|(ver, _)| range.test(ver));
                let zan = parsed.iter().position(|(ver, _)| range.test_zan(ver));
                if lake != zan {
                    self.order_note(range, lake.into_iter().chain(zan).map(|i| &parsed[i].0));
                }
                let Some((ver, Version { revision, .. })) = lake.map(|i| parsed.swap_remove(i))
                else {
                    return Err(Error::VersionNotFound {
                        full_name,
                        range: range.to_string(),
                    });
                };
                self.events.push(Event::UsingVersion {
                    full_name,
                    version: ver.to_string(),
                    revision: revision.clone(),
                });
                Some(revision)
            }
        };
        // The directory has the name that Reservoir gives, but the entry
        // has the name of the `require`.
        let git = GitDep {
            dir: join(&self.pkgs_dir, &pkg.name),
            name: pkg.full_name,
            url: source.url,
            input_rev,
            sub_dir: source.sub_dir,
        };
        self.materialize_git(git, entry)
    }

    /// The Git source of a `require` from Reservoir with a revision, from
    /// the old entry with the same name and scope. `None` if there is no
    /// such entry: then the source comes from Reservoir.
    fn old_source(&self, dep: &Require) -> Option<GitDep> {
        let InputVer::Git(rev) = &dep.version else {
            return None;
        };
        let old = self.old.get(&dep.name)?;
        if dep.scope.is_empty() || old.scope != dep.scope {
            return None;
        }
        let zan_manifest::Source::Git { url, sub_dir, .. } = &old.source else {
            return None;
        };
        let name = dep.pretty_name();
        Some(GitDep {
            dir: join(&self.pkgs_dir, &name),
            name,
            url: url.clone(),
            input_rev: Some(rev.clone()),
            sub_dir: sub_dir.clone(),
        })
    }

    /// `materializeGit` of `Dependency.materialize`. The URL of
    /// `LAKE_PKG_URL_MAP` goes into the entry.
    fn materialize_git(
        &mut self,
        git: GitDep,
        entry: impl FnOnce(zan_manifest::Source) -> PackageEntry,
    ) -> Result<Materialized, Error> {
        let mut entry = entry(zan_manifest::Source::Path {
            dir: String::new(),
            copy: false,
        });
        let url = self
            .input
            .url_map
            .get(&entry.name)
            .cloned()
            .unwrap_or(git.url);
        let rel_pkg_dir = package_dir(&git.name, &git.dir, git.sub_dir.as_deref())?;
        let commit = self.checkout(&git.name, &git.dir, &url, git.input_rev.as_deref())?;
        entry.source = zan_manifest::Source::Git {
            url,
            rev: commit,
            input_rev: git.input_rev,
            sub_dir: git.sub_dir,
        };
        self.make_dep(&git.name, rel_pkg_dir, entry)
    }

    /// `mkDep` of `Dependency.materialize`.
    fn make_dep(
        &mut self,
        name: &str,
        rel_pkg_dir: String,
        entry: PackageEntry,
    ) -> Result<Materialized, Error> {
        let pkg_dir = normalize(&rel_pkg_dir);
        if !self.dir_exists(&pkg_dir)? {
            return Err(Error::PackageDirNotFound {
                name: name.to_owned(),
                dir: rel_pkg_dir,
            });
        }
        let fixed_toolchain = match self.load_manifest(&join(&pkg_dir, DEFAULT_MANIFEST_FILE)) {
            Loaded::Ok(m) => m.fixed_toolchain,
            _ => false,
        };
        Ok(Materialized {
            rel_pkg_dir,
            entry,
            fixed_toolchain,
        })
    }

    /// Materialize an entry that zan chose. As for a `require`, a copy
    /// replaces the old one, but only for a dependency of the root.
    fn materialize_chosen(&mut self, entry: &PackageEntry) -> Result<Materialized, Error> {
        if let zan_manifest::Source::Path { dir, copy: true } = &entry.source
            && !entry.inherited
            && self.epoch.copies_paths()
        {
            let pretty = entry.name.to_string_unescaped();
            let to = join(&self.pkgs_dir, &pretty);
            self.copy(&pretty, dir, &to)?;
        }
        self.materialize_entry(entry.clone())
    }

    /// `PackageEntry.materialize`. The entry does not change. The URL of
    /// `LAKE_PKG_URL_MAP` is only used to fetch.
    fn materialize_entry(&mut self, entry: PackageEntry) -> Result<Materialized, Error> {
        let pretty = entry.name.to_string_unescaped();
        let rel_pkg_dir = match &entry.source {
            zan_manifest::Source::Path { dir, copy } => {
                if *copy && self.epoch.copies_paths() {
                    let dst = join(&self.pkgs_dir, &pretty);
                    if !self.dir_exists(&normalize(&dst))? {
                        self.copy(&pretty, dir, &dst)?;
                    }
                    dst
                } else {
                    dir.clone()
                }
            }
            zan_manifest::Source::Git {
                url, rev, sub_dir, ..
            } => {
                let git_dir = join(&self.pkgs_dir, &pretty);
                let url = self.input.url_map.get(&entry.name).unwrap_or(url).clone();
                let rel_pkg_dir = package_dir(&pretty, &git_dir, sub_dir.as_deref())?;
                self.checkout(&pretty, &git_dir, &url, Some(rev))?;
                rel_pkg_dir
            }
        };
        let pkg_dir = normalize(&rel_pkg_dir);
        // The entry can come from the manifest of another package. Its
        // files must stay in the package directory.
        let config = join(&pkg_dir, &entry.config_file);
        guard(&pretty, PathKind::ConfigFile, &config, &pkg_dir)?;
        if let Some(file) = &entry.manifest_file {
            guard(
                &pretty,
                PathKind::ManifestFile,
                &join(&pkg_dir, file),
                &pkg_dir,
            )?;
        }
        if !self.dir_exists(&pkg_dir)? {
            return Err(Error::PackageDirNotFound {
                name: pretty,
                dir: rel_pkg_dir,
            });
        }
        let fixed_toolchain = match &entry.manifest_file {
            Some(file) => match self.load_manifest(&join(&pkg_dir, file)) {
                Loaded::Ok(m) => m.fixed_toolchain,
                _ => false,
            },
            None => false,
        };
        Ok(Materialized {
            rel_pkg_dir,
            entry,
            fixed_toolchain,
        })
    }

    /// Check out a revision in a clone and give the commit.
    fn checkout(
        &mut self,
        name: &str,
        git_dir: &str,
        url: &str,
        rev: Option<&str>,
    ) -> Result<String, Error> {
        guard(name, PathKind::Clone, git_dir, &self.pkgs_dir)?;
        let dir = normalize(git_dir);
        let c = Checkout {
            name,
            dir: &dir,
            url,
            rev,
        };
        let commit = if self.epoch.fetches_revisions() {
            git::fetch_revision(self.source, &c)?
        } else {
            git::clone_revision(self.source, &c, &mut self.clones)?
        };
        self.mount(
            &dir,
            Location::Git {
                url: url.to_owned(),
                commit: commit.clone(),
                path: ".".to_owned(),
            },
        );
        self.steps.push(Step::Checkout {
            dir,
            url: url.to_owned(),
            commit: commit.clone(),
        });
        Ok(commit)
    }

    /// `copyDirAll`, after the removal of the target.
    fn copy(&mut self, name: &str, from: &str, to: &str) -> Result<(), Error> {
        guard(name, PathKind::Copy, to, &self.pkgs_dir)?;
        let src = normalize(from);
        if !self.dir_exists(&src)? {
            return Err(Error::NoSuchFile {
                file: from.to_owned(),
            });
        }
        let location = self.locate(&src);
        let dst = normalize(to);
        self.mount(&dst, location);
        self.steps.push(Step::Copy { from: src, to: dst });
        Ok(())
    }

    /// `addDependencyEntries`: lock the entries of the manifest of a
    /// dependency that are not locked yet.
    fn add_dependency_entries(&mut self, dep: &Materialized) {
        let file = dep.manifest_file();
        match self.load_manifest(&file) {
            Loaded::Ok(manifest) => {
                for mut entry in manifest.packages {
                    self.pinned_by
                        .entry(entry.name.clone())
                        .or_default()
                        .insert(dep.entry.name.clone(), entry.source.clone());
                    if let Some(kept) = self.locked.get(&entry.name).cloned() {
                        self.pin_conflict(&kept, &entry, &dep.entry.name);
                        continue;
                    }
                    self.origins
                        .insert(entry.name.clone(), Origin::Manifest(dep.entry.name.clone()));
                    entry.inherited = true;
                    // `PackageEntry.inDirectory` matches only `copy =
                    // false`: an entry with `copy = true` keeps its
                    // directory, relative to the other workspace.
                    if let zan_manifest::Source::Path { dir, copy: false } = &mut entry.source {
                        *dir = join(&dep.rel_pkg_dir, dir);
                    }
                    self.locked.insert(entry.name.clone(), entry);
                }
            }
            Loaded::Missing => self.events.push(Event::MissingManifest {
                package: dep.pretty_name(),
                file,
            }),
            Loaded::Bad(reason) => self.events.push(Event::BadManifest {
                package: dep.pretty_name(),
                file,
                reason,
            }),
        }
    }

    /// Tell when the manifest of `by` pins the Git package of `entry` at
    /// another commit than the entry that a dependency gave first. Lake
    /// keeps the first entry with no message. A `require` of the root is
    /// not a conflict: the user chose it.
    fn pin_conflict(&mut self, kept: &PackageEntry, entry: &PackageEntry, by: &Name) {
        let (
            zan_manifest::Source::Git {
                rev: kept_rev,
                input_rev: kept_input,
                url: kept_url,
                sub_dir: kept_sub_dir,
            },
            zan_manifest::Source::Git {
                rev,
                input_rev,
                url,
                sub_dir,
            },
        ) = (&kept.source, &entry.source)
        else {
            return;
        };
        let Some(kept_by) = self.origins.get(&entry.name) else {
            return;
        };
        if kept_rev == rev || *kept_by == Origin::Require(self.input.root.name.clone()) {
            return;
        }
        self.events.push(Event::PinConflict {
            package: entry.name.clone(),
            kept: Box::new(PinOf {
                by: kept_by.clone(),
                rev: kept_rev.clone(),
                input_rev: kept_input.clone(),
                url: kept_url.clone(),
                sub_dir: kept_sub_dir.clone(),
            }),
            ignored: Box::new(PinOf {
                by: Origin::Manifest(by.clone()),
                rev: rev.clone(),
                input_rev: input_rev.clone(),
                url: url.clone(),
                sub_dir: sub_dir.clone(),
            }),
            needed: !entry.inherited,
        });
    }

    /// `Workspace.addDepPackage'`: find the lakefile of the dependency
    /// and read its `require`s.
    fn add_package(&mut self, dep: &Materialized) -> Result<(), Error> {
        let name = dep.pretty_name();
        let pkg_dir = dep.pkg_dir();
        let rel_config = dep.entry.config_file.clone();
        let (config_file, lang) = if let Some(ext) = extension(&rel_config) {
            let file = join(&pkg_dir, &rel_config);
            if !self.exists(&file)? {
                return Err(Error::ConfigNotFound { name, file });
            }
            let lang = match ext {
                "lean" => ConfigLang::Lean,
                "toml" => ConfigLang::Toml,
                _ => return Err(Error::ConfigExtension { name, file }),
            };
            (rel_config, lang)
        } else {
            let lean = format!("{rel_config}.lean");
            let toml = format!("{rel_config}.toml");
            let lean_file = join(&pkg_dir, &lean);
            let toml_file = join(&pkg_dir, &toml);
            if self.exists(&lean_file)? {
                if self.exists(&toml_file)? {
                    self.events.push(Event::BothConfigs {
                        package: name.clone(),
                        lean: lean.clone(),
                        toml,
                    });
                }
                (lean, ConfigLang::Lean)
            } else if self.exists(&toml_file)? {
                (toml, ConfigLang::Toml)
            } else {
                return Err(Error::NoConfig {
                    name,
                    lean: lean_file,
                    toml: toml_file,
                });
            }
        };
        let file = join(&pkg_dir, &config_file);
        let location = self.locate(&normalize(&file));
        let requires = self
            .source
            .requires(&dep.entry.name, &location, lang)
            .map_err(|cause| Error::Config { name, file, cause })?;
        self.packages.push(Package {
            name: dep.entry.name.clone(),
            rel_dir: dep.rel_pkg_dir.clone(),
            config_file,
            manifest_file: dep
                .entry
                .manifest_file
                .clone()
                .unwrap_or_else(|| DEFAULT_MANIFEST_FILE.to_owned()),
            requires,
        });
        Ok(())
    }

    /// Say which pair of versions Lake and zan order in different ways,
    /// when a version range chose in Lake's order a version that zan's
    /// order would not choose. `chosen` are the two choices.
    fn order_note<'v>(&mut self, range: &VerRange, chosen: impl Iterator<Item = &'v StdVer>) {
        for ver in chosen {
            for cmp in range.clauses().iter().flatten() {
                if cmp.test(ver) != cmp.test_zan(ver) {
                    let (first, second) = if ver < &cmp.ver {
                        (ver, &cmp.ver)
                    } else {
                        (&cmp.ver, ver)
                    };
                    self.events.push(Event::LakeOrder {
                        first: first.to_string(),
                        second: second.to_string(),
                    });
                    return;
                }
            }
        }
    }

    /// `Workspace.updateToolchain`. Gives the new toolchain, if Lake
    /// writes one.
    fn update_toolchain(&mut self, deps: &[Materialized]) -> Result<Option<ToolchainVer>, Error> {
        let root_tc = self.read_toolchain(".")?;
        let mut src = self.input.root.name.clone();
        let mut tc = root_tc.clone();
        let mut fixed = self.input.root.fixed_toolchain;
        let mut clashes = Vec::new();
        let mut order = Vec::new();
        for dep in deps {
            let Some(dep_tc) = self.read_toolchain(&dep.pkg_dir())? else {
                continue;
            };
            let clash = Candidate {
                toolchain: dep_tc.clone(),
                source: dep.entry.name.clone(),
                fixed: dep.fixed_toolchain,
            };
            let step = toolchain_step(tc.as_ref(), fixed, &dep_tc, dep.fixed_toolchain, &mut order);
            if step == ToolchainStep::Clash {
                clashes.push(clash);
            }
            if step == ToolchainStep::Replace {
                src = dep.entry.name.clone();
                tc = Some(dep_tc);
                fixed = dep.fixed_toolchain;
            }
        }
        self.events.extend(order);
        if !clashes.is_empty() {
            let mut candidates = Vec::with_capacity(clashes.len() + 1);
            if let Some(toolchain) = tc {
                candidates.push(Candidate {
                    toolchain,
                    source: src,
                    fixed,
                });
            }
            candidates.extend(clashes);
            self.events.push(Event::ToolchainClash { candidates });
            return Ok(None);
        }
        let Some(tc) = tc else {
            self.events.push(Event::ToolchainNoInfo);
            return Ok(None);
        };
        if root_tc.as_ref() == Some(&tc) {
            self.events.push(Event::ToolchainUpToDate);
            return Ok(None);
        }
        self.events.push(Event::ToolchainUpdate {
            toolchain: tc.clone(),
        });
        Ok(Some(tc))
    }

    /// `ToolchainVer.ofDir?`.
    fn read_toolchain(&mut self, dir: &str) -> Result<Option<ToolchainVer>, Error> {
        let file = join(dir, "lean-toolchain");
        let bytes = self.read(&file)?;
        Ok(bytes.map(|b| ToolchainVer::from_file(&String::from_utf8_lossy(&b))))
    }

    /// `Workspace.writeManifest`.
    fn write_manifest(&mut self) -> Resolution {
        let mut packages = Vec::new();
        for pkg in &self.packages {
            if let Some(entry) = self.locked.get(&pkg.name) {
                let mut entry = entry.clone();
                entry.manifest_file = Some(pkg.manifest_file.clone());
                entry.config_file.clone_from(&pkg.config_file);
                packages.push(entry);
            }
        }
        let format = self.epoch.format();
        let manifest = self.input.root.manifest(format, packages);
        let text = manifest.to_text(format);
        Resolution {
            manifest,
            text,
            steps: std::mem::take(&mut self.steps),
            origins: std::mem::take(&mut self.origins),
            pinned_by: std::mem::take(&mut self.pinned_by),
        }
    }

    /// `Manifest.load`.
    fn load_manifest(&mut self, file: &str) -> Loaded {
        match self.source.read(&self.locate(&normalize(file))) {
            Ok(None) => Loaded::Missing,
            Ok(Some(bytes)) if bytes.is_empty() && self.epoch.empty_manifest_is_missing() => {
                Loaded::Missing
            }
            Ok(Some(bytes)) => match zan_manifest::parse(&bytes) {
                Ok(manifest) => Loaded::Ok(manifest),
                Err(e) => Loaded::Bad(e.to_string()),
            },
            Err(e) => Loaded::Bad(e.message),
        }
    }

    /// The location of a workspace path, through the checkouts and the
    /// copies. `path` is normal.
    fn locate(&self, path: &str) -> Location {
        let mut best: Option<(usize, &Location, &str)> = None;
        for (dir, location) in &self.mounts {
            if let Some(rest) = strip_dir(path, dir)
                && best.is_none_or(|(len, _, _)| dir.len() > len)
            {
                best = Some((dir.len(), location, rest));
            }
        }
        match best {
            Some((_, location, rest)) => location.child(rest),
            None => Location::Workspace(path.to_owned()),
        }
    }

    /// Put `location` at `dir`, in place of what was there.
    fn mount(&mut self, dir: &str, location: Location) {
        let dir = normalize(dir);
        self.mounts.retain(|(d, _)| strip_dir(d, &dir).is_none());
        self.mounts.push((dir, location));
    }

    /// Rename the packages directory.
    fn move_dir(&mut self, old: &str, new: &str) {
        let (old, new) = (normalize(old), normalize(new));
        let rebase = |path: &str| strip_dir(path, &old).map(|rest| normalize(&join(&new, rest)));
        for (dir, _) in &mut self.mounts {
            if let Some(moved) = rebase(dir) {
                *dir = moved;
            }
        }
        self.clones = std::mem::take(&mut self.clones)
            .into_iter()
            .map(|(dir, clone)| (rebase(&dir).unwrap_or(dir), clone))
            .collect();
        self.steps
            .push(Step::MovePackagesDir { from: old, to: new });
    }

    fn read(&mut self, path: &str) -> Result<Option<Vec<u8>>, Error> {
        let path = normalize(path);
        let location = self.locate(&path);
        self.source
            .read(&location)
            .map_err(|cause| Error::Read { file: path, cause })
    }

    fn exists(&mut self, path: &str) -> Result<bool, Error> {
        let path = normalize(path);
        let location = self.locate(&path);
        self.source
            .exists(&location)
            .map_err(|cause| Error::Read { file: path, cause })
    }

    /// Whether a directory exists, also when it only holds checkouts or
    /// copies.
    fn dir_exists(&mut self, path: &str) -> Result<bool, Error> {
        let path = normalize(path);
        if self
            .mounts
            .iter()
            .any(|(dir, _)| strip_dir(dir, &path).is_some())
        {
            return Ok(true);
        }
        self.exists(&path)
    }
}

/// The directory of the package of a manifest entry, relative to the
/// workspace and normal, as `PackageEntry.materialize` gives it.
///
/// A Git entry is in the packages directory: `packages_dir/NAME`, or
/// `subDir` in it. A path entry is its directory, or, with `copy = true`,
/// its copy `packages_dir/NAME`. `copies_paths` says whether the Lake of
/// the workspace knows `copy` (see [`UpdateEpoch::copies_paths`]).
///
/// The function checks the paths as the resolver does: the clone or the
/// copy, `subDir`, `configFile` and `manifestFile`.
///
/// ```
/// use zan_manifest::{PackageEntry, Source};
///
/// let entry = PackageEntry {
///     name: zan_imports::Name::parse("batteries"),
///     scope: String::new(),
///     inherited: false,
///     config_file: "lakefile.toml".to_owned(),
///     manifest_file: None,
///     source: Source::Git {
///         url: "https://github.com/leanprover-community/batteries".to_owned(),
///         rev: "8d2a2b4".to_owned(),
///         input_rev: None,
///         sub_dir: Some("./lib".to_owned()),
///     },
/// };
/// let dir = zan_resolver::entry_dir(&entry, ".lake/packages", true).unwrap();
/// assert_eq!(dir, ".lake/packages/batteries/lib");
/// ```
///
/// # Errors
///
/// [`Error::UnsafePath`] if a path leaves its directory or has a part
/// that zan refuses.
pub fn entry_dir(
    entry: &PackageEntry,
    packages_dir: &str,
    copies_paths: bool,
) -> Result<String, Error> {
    let pretty = entry.name.to_string_unescaped();
    let rel_pkg_dir = match &entry.source {
        zan_manifest::Source::Path { dir, copy } => {
            if *copy && copies_paths {
                let dst = join(packages_dir, &pretty);
                guard(&pretty, PathKind::Copy, &dst, packages_dir)?;
                dst
            } else {
                dir.clone()
            }
        }
        zan_manifest::Source::Git { sub_dir, .. } => {
            let git_dir = join(packages_dir, &pretty);
            guard(&pretty, PathKind::Clone, &git_dir, packages_dir)?;
            package_dir(&pretty, &git_dir, sub_dir.as_deref())?
        }
    };
    let pkg_dir = normalize(&rel_pkg_dir);
    guard(
        &pretty,
        PathKind::ConfigFile,
        &join(&pkg_dir, &entry.config_file),
        &pkg_dir,
    )?;
    if let Some(file) = &entry.manifest_file {
        guard(
            &pretty,
            PathKind::ManifestFile,
            &join(&pkg_dir, file),
            &pkg_dir,
        )?;
    }
    Ok(pkg_dir)
}

/// Refuse a path that leaves `dir`, before a step uses it.
pub(crate) fn guard(name: &str, kind: PathKind, path: &str, dir: &str) -> Result<(), Error> {
    let checked = if kind.target() {
        check_target(path, dir)
    } else {
        check_inside(path, dir, kind.strict())
    };
    checked.map_err(|refusal| Error::UnsafePath {
        name: name.to_owned(),
        kind,
        path: path.to_owned(),
        dir: dir.to_owned(),
        refusal,
    })
}

/// The directory of a Git package: the clone, or `subDir` in the clone.
pub(crate) fn package_dir(name: &str, git_dir: &str, sub: Option<&str>) -> Result<String, Error> {
    match sub {
        Some(sub) => {
            let dir = join(git_dir, sub);
            guard(name, PathKind::SubDir, &dir, git_dir)?;
            Ok(dir)
        }
        None => Ok(git_dir.to_owned()),
    }
}

/// What a dependency does to the toolchain in `Workspace.updateToolchain`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolchainStep {
    /// The toolchain stays, and is good for the dependency.
    Keep,
    /// The toolchain becomes the toolchain of the dependency.
    Replace,
    /// The two toolchains do not agree.
    Clash,
}

/// One step of `Workspace.updateToolchain`: the toolchain `tc` up to here
/// against the toolchain `dep` of a dependency. The `fixed` flags are the
/// `fixedToolchain` of the package that `tc` comes from and of the
/// dependency.
pub(crate) fn toolchain_step(
    tc: Option<&ToolchainVer>,
    fixed: bool,
    dep: &ToolchainVer,
    dep_fixed: bool,
    notes: &mut Vec<Event>,
) -> ToolchainStep {
    let Some(tc) = tc else {
        return ToolchainStep::Replace;
    };
    if dep_fixed {
        if fixed {
            if tc == dep {
                ToolchainStep::Keep
            } else {
                ToolchainStep::Clash
            }
        } else if lake_le(tc, dep, notes) {
            ToolchainStep::Replace
        } else {
            ToolchainStep::Clash
        }
    } else if lake_le(dep, tc, notes) {
        ToolchainStep::Keep
    } else if !fixed && lake_lt(tc, dep, notes) {
        ToolchainStep::Replace
    } else {
        ToolchainStep::Clash
    }
}

/// The Reservoir package of a `require` with no source, and its Git source.
pub(crate) fn reservoir_source(
    source: &mut dyn Source,
    dep: &Require,
) -> Result<(zan_reservoir::Package, GitSource), Error> {
    let pretty = dep.pretty_name();
    if dep.scope.is_empty() {
        return Err(Error::MissingSource { name: pretty });
    }
    // Lake before v4.32.0 checks the text before it asks Reservoir.
    if let InputVer::Unsupported(text) = &dep.version {
        return Err(Error::UnsupportedVersion {
            name: dep.name.to_string(),
            version: text.clone(),
        });
    }
    let mut pkg = match source.reservoir_package(&dep.scope, &pretty) {
        Ok(Some(pkg)) => pkg,
        Ok(None) => {
            return Err(Error::NotIndexed {
                scope: dep.scope.clone(),
                name: pretty,
                version: dep.version.clone(),
            });
        }
        Err(cause) => {
            return Err(Error::ReservoirFailed {
                full_name: dep.full_name(),
                cause,
            });
        }
    };
    match pkg.git.take() {
        Some(git) => Ok((pkg, git)),
        None => Err(Error::NoGitSource {
            full_name: pkg.full_name,
        }),
    }
}

/// The Reservoir versions for a `require` with no source, in the order of
/// Reservoir.
pub(crate) fn reservoir_versions(
    source: &mut dyn Source,
    dep: &Require,
) -> Result<Vec<(StdVer, Version)>, Error> {
    let failed = |cause| Error::VersionsFailed {
        full_name: dep.full_name(),
        cause,
    };
    source
        .reservoir_versions(&dep.scope, &dep.pretty_name())
        .map_err(failed)?
        .into_iter()
        .map(|v| match StdVer::parse(&v.version) {
            Ok(ver) => Ok((ver, v)),
            Err(e) => Err(failed(SourceError::new(
                zan_errors::Code::RequestFailed,
                format!("bad version `{}`: {e}", v.version),
            ))),
        })
        .collect()
}

/// `a <= b` in Lake's order of toolchains. When zan's order gives
/// another answer, add a note to `notes`.
fn lake_le(a: &ToolchainVer, b: &ToolchainVer, notes: &mut Vec<Event>) -> bool {
    let lake = a.le(b);
    if lake != a.zan_le(b) {
        order_note(a, b, lake, notes);
    }
    lake
}

/// `a < b` in Lake's order of toolchains, with a note as in [`lake_le`].
fn lake_lt(a: &ToolchainVer, b: &ToolchainVer, notes: &mut Vec<Event>) -> bool {
    let lake = a.lt(b);
    if lake != a.zan_lt(b) {
        order_note(a, b, lake, notes);
    }
    lake
}

/// The note for two toolchains that Lake and zan order in different ways.
/// `a_first` says whether Lake puts `a` first.
fn order_note(a: &ToolchainVer, b: &ToolchainVer, a_first: bool, notes: &mut Vec<Event>) {
    let (first, second) = if a_first { (a, b) } else { (b, a) };
    let note = Event::LakeOrder {
        first: tag(first),
        second: tag(second),
    };
    if !notes.contains(&note) {
        notes.push(note);
    }
}

/// The short name of a toolchain for a note, for example `v4.40.0-rc10`.
fn tag(toolchain: &ToolchainVer) -> String {
    let text = toolchain.to_string();
    match text.split_once(':') {
        Some((_, tag)) => tag.to_owned(),
        None => text,
    }
}
