//! Load the packages of a workspace into one model.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use zan_imports::Name;
use zan_manifest::{
    DEFAULT_LAKE_DIR, DEFAULT_MANIFEST_FILE, Manifest, OVERRIDES_FILE, PackageEntry,
};
use zan_resolver::path::normalize;
use zan_resolver::{ConfigLang, Require, Root, UpdateEpoch};
use zan_version::lake::ToolchainVer;

use crate::Error;
use crate::config::{ConfigAt, ConfigReader, PackageConfig, ReadError};
use crate::root::{DEFAULT_PACKAGES_DIR, Found, is_file};

/// A workspace: the root package, its manifest, its toolchain and the
/// packages of the manifest.
///
/// The model does not change after [`Workspace::load`].
#[derive(Debug)]
pub struct Workspace {
    /// The root directory, canonical.
    pub dir: PathBuf,
    /// The lakefile of the root, relative to the root.
    pub config_file: String,
    /// The language of the lakefile of the root.
    pub lang: ConfigLang,
    /// The configuration of the root package.
    pub config: PackageConfig,
    /// The manifest, relative to the root.
    pub manifest_file: String,
    /// The manifest, or `None` if there is no file or the file is empty.
    pub manifest: Option<Manifest>,
    /// The manifest with the entries of [`OVERRIDES_FILE`], or `None` if
    /// there is no such file or it changes nothing. See
    /// [`Workspace::built_manifest`].
    pub overridden: Option<Manifest>,
    /// The text of `lean-toolchain` without the white space at the start
    /// and the end, or `None` if there is no file.
    pub toolchain: Option<String>,
    /// The packages directory, relative to the root and normal.
    pub packages_dir: String,
    /// The packages of the manifest, in the order of the manifest, each
    /// with the source that Lake builds: an entry of [`OVERRIDES_FILE`]
    /// replaces the one of the manifest.
    pub packages: Vec<Package>,
    /// The directories in the packages directory that no package of the
    /// manifest uses, sorted. Lake does not look at them.
    pub unknown_dirs: Vec<String>,
}

/// A package of the manifest.
#[derive(Debug)]
pub struct Package {
    /// The entry of the manifest.
    pub entry: PackageEntry,
    /// The package directory, relative to the root and normal. A path
    /// dependency can have an absolute directory.
    pub rel_dir: String,
    /// What zan found in the package directory.
    pub state: PackageState,
}

impl Package {
    /// The configuration, if zan read it.
    pub fn config(&self) -> Option<&PackageConfig> {
        match &self.state {
            PackageState::Read { config, .. } => Some(config),
            _ => None,
        }
    }
}

/// What zan found in the directory of a package.
#[derive(Debug)]
pub enum PackageState {
    /// The directory is not there: the package needs a checkout.
    Missing,
    /// The directory has no lakefile.
    NoConfig {
        /// The lakefile that the manifest names, relative to the package
        /// directory, for example `lakefile` (with no extension, Lake looks
        /// for `lakefile.lean`, then `lakefile.toml`).
        file: String,
    },
    /// zan read the lakefile.
    Read {
        /// The lakefile, relative to the package directory.
        file: String,
        /// The language of the lakefile.
        lang: ConfigLang,
        /// Both `lakefile.lean` and `lakefile.toml` exist. Lake uses
        /// `lakefile.lean`.
        both: bool,
        /// The configuration.
        config: PackageConfig,
    },
    /// The lakefile cannot be read.
    Failed {
        /// The lakefile, relative to the package directory.
        file: String,
        /// Why.
        error: ReadError,
    },
}

/// A package of the workspace: the root, or a package of the manifest by
/// its index in [`Workspace::packages`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Node {
    /// The root package.
    Root,
    /// A package of the manifest.
    Package(usize),
}

/// A `require` of a package, and the package of the manifest that it
/// names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Edge<'a> {
    /// The `require`.
    pub require: &'a Require,
    /// The index of the package in [`Workspace::packages`], or `None` if
    /// the manifest has no package with the name: the manifest is out of
    /// date.
    pub to: Option<usize>,
}

impl Workspace {
    /// Load the workspace at `found`.
    ///
    /// zan reads the lakefile of the root, `lean-toolchain`, the manifest,
    /// and the lakefile of each package of the manifest that is on the
    /// disk, through `reader`. A package that is not on the disk, or whose
    /// lakefile cannot be read, gets a [`PackageState`] that says so, and
    /// the load goes on.
    ///
    /// A `require` of the root with no source and no scope is an error
    /// here, also though Lake finds it only when it must fetch the
    /// package (spec 8.2.2, rule 6). In the lakefile of a dependency, it
    /// is not an error, because Lake may never fetch it.
    ///
    /// # Errors
    ///
    /// The lakefile of the root, the manifest or [`OVERRIDES_FILE`] cannot
    /// be read, a file
    /// cannot be read, or a manifest entry has a path that zan refuses
    /// (Z0410).
    pub fn load(found: &Found, reader: &mut dyn ConfigReader) -> Result<Workspace, Error> {
        let config_file = found.config_file().to_owned();
        let at = ConfigAt {
            ws_dir: &found.dir,
            rel_dir: ".",
            file: &config_file,
            lang: found.lang,
            name: None,
            idx: 0,
        };
        let config = reader
            .read(&at)
            .and_then(checked_root)
            .map_err(|source| Error::Config {
                file: at.path(),
                source,
            })?;
        let toolchain = read_optional(&found.dir.join("lean-toolchain"))?
            .map(|bytes| String::from_utf8_lossy(&bytes).trim_ascii().to_owned());
        let manifest_file = config
            .manifest_file
            .clone()
            .unwrap_or_else(|| DEFAULT_MANIFEST_FILE.to_owned());
        let manifest = read_manifest(&found.dir.join(&manifest_file), true)?;
        // Lake stops if it cannot read this file.
        let overridden = match &manifest {
            Some(manifest) => read_manifest(&found.dir.join(OVERRIDES_FILE), false)?
                .and_then(|overrides| manifest.with_overrides(&overrides)),
            None => None,
        };
        let packages_dir = normalize(
            config
                .packages_dir
                .as_deref()
                .unwrap_or(DEFAULT_PACKAGES_DIR),
        );
        // Only a Lake that knows `copy` writes `copy = true`, so a
        // toolchain that zan does not know keeps the copy.
        let copies_paths = toolchain
            .as_deref()
            .and_then(|t| UpdateEpoch::of_toolchain(&ToolchainVer::from_file(t)))
            .is_none_or(UpdateEpoch::copies_paths);
        let mut packages = Vec::new();
        let built = overridden.as_ref().or(manifest.as_ref());
        for (i, entry) in built.iter().flat_map(|m| &m.packages).enumerate() {
            let rel_dir = zan_resolver::entry_dir(entry, &packages_dir, copies_paths)
                .map_err(Error::UnsafePath)?;
            let idx = u32::try_from(i + 1).unwrap_or(u32::MAX);
            let state = package_state(&found.dir, entry, &rel_dir, idx, reader);
            packages.push(Package {
                entry: entry.clone(),
                rel_dir,
                state,
            });
        }
        let unknown_dirs = unknown_dirs(&found.dir, &packages_dir, &packages)?;
        Ok(Workspace {
            dir: found.dir.clone(),
            config_file,
            lang: found.lang,
            config,
            manifest_file,
            manifest,
            overridden,
            toolchain,
            packages_dir,
            packages,
            unknown_dirs,
        })
    }

    /// The manifest with the sources that Lake builds: [`Self::manifest`]
    /// with the entries of [`OVERRIDES_FILE`]. Lake compares the `require`s
    /// of the root with [`Self::manifest`].
    pub fn built_manifest(&self) -> Option<&Manifest> {
        self.overridden.as_ref().or(self.manifest.as_ref())
    }

    /// The index of the package of the manifest with this name.
    pub fn package(&self, name: &Name) -> Option<usize> {
        self.packages.iter().position(|p| &p.entry.name == name)
    }

    /// The `require`s of a package. A package with no configuration has
    /// none.
    pub fn requires(&self, node: Node) -> &[Require] {
        match node {
            Node::Root => &self.config.requires,
            Node::Package(i) => self.packages[i]
                .config()
                .map_or(&[][..], |c| &c.requires[..]),
        }
    }

    /// The `require`s of a package, each with the package of the manifest
    /// that it names.
    pub fn edges(&self, node: Node) -> Vec<Edge<'_>> {
        self.requires(node)
            .iter()
            .map(|require| Edge {
                require,
                to: self.package(&require.name),
            })
            .collect()
    }

    /// The packages that Lake loads, in the order of the manifest: those
    /// that the root requires, and those that these packages require.
    ///
    /// The manifest can have more. With a `require` in a condition that is
    /// false, Lake keeps the entries of the package and of its
    /// dependencies, but does not load them (`Workspace.resolveDepsCore`
    /// in `src/lake/Lake/Load/Resolve.lean`).
    pub fn used(&self) -> Vec<&Package> {
        let mut used = vec![false; self.packages.len()];
        let mut nodes = vec![Node::Root];
        while let Some(node) = nodes.pop() {
            for i in self.edges(node).iter().filter_map(|edge| edge.to) {
                if !std::mem::replace(&mut used[i], true) {
                    nodes.push(Node::Package(i));
                }
            }
        }
        let packages = self.packages.iter().zip(used);
        packages.filter(|(_, used)| *used).map(|(p, _)| p).collect()
    }

    /// The toolchain of `lean-toolchain`, as Lake reads it.
    pub fn toolchain_ver(&self) -> Option<ToolchainVer> {
        self.toolchain.as_deref().map(ToolchainVer::from_file)
    }

    /// The root package as the resolver takes it.
    pub fn resolver_root(&self) -> Root {
        Root {
            name: self.config.name.clone(),
            config_file: self.config_file.clone(),
            manifest_file: self.manifest_file.clone(),
            requires: self.config.requires.clone(),
            lake_dir: DEFAULT_LAKE_DIR.to_owned(),
            packages_dir: self.packages_dir.clone(),
            fixed_toolchain: self.config.fixed_toolchain,
        }
    }
}

/// Refuse a `require` of the root that has no source and no scope (spec
/// 8.2.2 rule 6).
///
/// Lake reports it only when it fetches the package. `lake update`
/// fetches each `require` of the root, from the last to the first. When
/// two `require`s have one name, the earlier one takes the entry of the
/// later one, so only the last `require` of each name counts. The check
/// is not for the lakefile of a dependency: Lake skips a `require` whose
/// package is already in the workspace, so it may never fetch it.
fn checked_root(config: PackageConfig) -> Result<PackageConfig, ReadError> {
    let requires = &config.requires;
    let bad = requires.iter().enumerate().find(|&(i, r)| {
        r.source.is_none()
            && r.scope.is_empty()
            && !requires[i + 1..].iter().any(|later| later.name == r.name)
    });
    if let Some((_, r)) = bad {
        return Err(ReadError::Invalid {
            message: format!(
                "the `require` of `{}` has no source and no scope for Reservoir",
                r.pretty_name()
            ),
        });
    }
    Ok(config)
}

/// Find and read the lakefile of a package, as `resolveConfigFile` of
/// Lake finds it.
fn package_state(
    ws_dir: &Path,
    entry: &PackageEntry,
    rel_dir: &str,
    idx: u32,
    reader: &mut dyn ConfigReader,
) -> PackageState {
    let pkg_dir = ws_dir.join(rel_dir);
    if !pkg_dir.is_dir() {
        return PackageState::Missing;
    }
    let (file, lang, both) = match find_config(&pkg_dir, &entry.config_file) {
        Ok(Some(found)) => found,
        Ok(None) => {
            return PackageState::NoConfig {
                file: entry.config_file.clone(),
            };
        }
        Err(error) => {
            return PackageState::Failed {
                file: entry.config_file.clone(),
                error,
            };
        }
    };
    let at = ConfigAt {
        ws_dir,
        rel_dir,
        file: &file,
        lang,
        name: Some(&entry.name),
        idx,
    };
    match reader.read(&at) {
        Ok(config) => PackageState::Read {
            file,
            lang,
            both,
            config,
        },
        Err(error) => PackageState::Failed { file, error },
    }
}

/// The lakefile `file` in `pkg_dir`, its language, and whether both
/// lakefiles exist. With no extension, Lake looks for `FILE.lean`, then
/// for `FILE.toml`.
fn find_config(
    pkg_dir: &Path,
    file: &str,
) -> Result<Option<(String, ConfigLang, bool)>, ReadError> {
    if let Some(ext) = Path::new(file).extension() {
        let lang = match ext.to_str() {
            Some("lean") => ConfigLang::Lean,
            Some("toml") => ConfigLang::Toml,
            _ => {
                return Err(ReadError::Invalid {
                    message: format!(
                        "the lakefile `{file}` has an extension that Lake does not read"
                    ),
                });
            }
        };
        return Ok(is_file(&pkg_dir.join(file)).then(|| (file.to_owned(), lang, false)));
    }
    let lean = format!("{file}.lean");
    let toml = format!("{file}.toml");
    let has_lean = is_file(&pkg_dir.join(&lean));
    let has_toml = is_file(&pkg_dir.join(&toml));
    Ok(if has_lean {
        Some((lean, ConfigLang::Lean, has_toml))
    } else if has_toml {
        Some((toml, ConfigLang::Toml, false))
    } else {
        None
    })
}

/// The directories in the packages directory that no package uses.
fn unknown_dirs(
    ws_dir: &Path,
    packages_dir: &str,
    packages: &[Package],
) -> Result<Vec<String>, Error> {
    let dir = ws_dir.join(packages_dir);
    let read = match fs::read_dir(&dir) {
        Ok(read) => read,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Error::io("list", &dir)(e)),
    };
    let prefix = format!("{packages_dir}/");
    let used: BTreeSet<&str> = packages
        .iter()
        .filter_map(|p| p.rel_dir.strip_prefix(&prefix))
        .filter_map(|rest| rest.split('/').next())
        .collect();
    let mut unknown = Vec::new();
    for item in read {
        let item = item.map_err(Error::io("list", &dir))?;
        let is_dir = fs::metadata(item.path()).is_ok_and(|m| m.is_dir());
        let name = item.file_name().to_string_lossy().into_owned();
        if is_dir && !used.contains(name.as_str()) {
            unknown.push(name);
        }
    }
    unknown.sort();
    Ok(unknown)
}

/// The manifest in `path`, or `None` if there is no file. An empty file is
/// no manifest if `may_be_empty`.
fn read_manifest(path: &Path, may_be_empty: bool) -> Result<Option<Manifest>, Error> {
    match read_optional(path)? {
        None => Ok(None),
        Some(bytes) if bytes.is_empty() && may_be_empty => Ok(None),
        Some(bytes) => zan_manifest::parse(&bytes)
            .map(Some)
            .map_err(|source| Error::Manifest {
                file: path.to_path_buf(),
                source,
            }),
    }
}

/// The bytes of a file, or `None` if there is no file.
fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, Error> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io("read", path)(e)),
    }
}
