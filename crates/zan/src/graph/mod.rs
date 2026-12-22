//! The package graph of a workspace as the disk has it: the manifest of
//! the root, and the lakefiles and manifests in the packages directory.
//! `zan tree` and `zan why` show it, and `zan remove` asks it which
//! package still needs a dependency.
//!
//! zan reads a `lakefile.lean` as text with
//! [`zan_lakefile::lean_requires`] and never runs it. So it can miss a
//! `require` in a condition, or one that a macro makes. The readers here
//! use no network, take no lock and write nothing.

mod tree;
mod why;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use zan_cli::args::GlobalArgs;
use zan_errors::{Code, Diagnostic};
use zan_imports::Name;
use zan_lakefile::{LakeVersion, Lakefile};
use zan_manifest::{DEFAULT_MANIFEST_FILE, PackageEntry};
use zan_resolver::origin::{Known, Origin, origins};
use zan_resolver::{ConfigLang, InputVer, RequireSource, UpdateEpoch};
use zan_version::lake::ToolchainVer;
use zan_workspace::{DEFAULT_PACKAGES_DIR, Found, ReadError, config_of_toml, lake_name};

use crate::screen::clean;
use crate::toolchain::Context;

pub(crate) use tree::run_tree;
pub(crate) use why::run_why;

/// The file of the toolchain of a package.
const TOOLCHAIN_FILE: &str = "lean-toolchain";

/// A `require` that zan read from a lakefile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Req {
    /// The name of the package, as Lake names its manifest entry.
    pub(crate) name: Name,
    /// The line of the `require`, from 1, if zan knows it.
    pub(crate) line: Option<usize>,
    /// The revision or the version that the `require` asks for.
    pub(crate) rev: Option<String>,
}

/// The `require`s of a lakefile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Requires {
    /// The lakefile, relative to the package directory.
    pub(crate) file: String,
    /// The `require`s that zan read, in the order of the file.
    pub(crate) list: Vec<Req>,
    /// False if the file has a `require` whose name zan cannot read.
    pub(crate) complete: bool,
}

/// Why zan does not know the `require`s of a package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NotRead {
    /// The package directory is not on the disk.
    Missing {
        /// The directory, relative to the workspace.
        dir: String,
    },
    /// The manifest entry has a path that zan refuses.
    BadPath,
    /// The package directory has no lakefile.
    NoLakefile,
    /// zan cannot read the `require`s of the lakefile.
    Unreadable {
        /// The lakefile, relative to the package directory.
        file: String,
    },
}

impl NotRead {
    /// Why, for the line of the package.
    pub(crate) fn why(&self) -> String {
        match self {
            NotRead::Missing { dir } => {
                format!("{} is missing, so its requires are not known", clean(dir))
            }
            NotRead::BadPath => {
                "its path in the manifest is not safe, so zan did not read it".to_owned()
            }
            NotRead::NoLakefile => "it has no lakefile, so its requires are not known".to_owned(),
            NotRead::Unreadable { file } => {
                format!("zan cannot read the requires of its {}", clean(file))
            }
        }
    }
}

/// The `require`s of the lakefile `config_file` in `dir`. A name with no
/// extension is the `.lean` file if there is one, else the `.toml` file,
/// as in Lake.
pub(crate) fn lakefile_requires(
    dir: &Path,
    config_file: &str,
    lake: LakeVersion,
) -> Result<Requires, NotRead> {
    let has_ext = Path::new(config_file)
        .extension()
        .is_some_and(|e| e == "lean" || e == "toml");
    let candidates = if has_ext {
        vec![config_file.to_owned()]
    } else {
        vec![format!("{config_file}.lean"), format!("{config_file}.toml")]
    };
    let Some((file, text)) = candidates.into_iter().find_map(|file| {
        let text = fs::read_to_string(dir.join(&file)).ok()?;
        Some((file, text))
    }) else {
        return Err(NotRead::NoLakefile);
    };
    let unreadable = || NotRead::Unreadable { file: file.clone() };
    if Path::new(&file).extension().is_some_and(|e| e == "lean") {
        let found = zan_lakefile::lean_requires(&text).ok_or_else(unreadable)?;
        let complete = found.iter().all(|r| r.name.is_some());
        let list = found
            .into_iter()
            .filter_map(|r| {
                Some(Req {
                    name: lake_name(&r.name?.plain()),
                    line: Some(r.line),
                    rev: r.rev,
                })
            })
            .collect();
        return Ok(Requires {
            file,
            list,
            complete,
        });
    }
    let lakefile = Lakefile::parse(&file, &text, lake).map_err(|_| unreadable())?;
    let config = config_of_toml(&lakefile).map_err(|_| unreadable())?;
    let lines = lakefile.require_lines().unwrap_or_default();
    let list = config
        .requires
        .into_iter()
        .enumerate()
        .map(|(i, r)| Req {
            line: lines.get(i).copied(),
            rev: match (&r.source, &r.version) {
                (Some(RequireSource::Git { rev: Some(rev), .. }), _) | (_, InputVer::Git(rev)) => {
                    Some(rev.clone())
                }
                (_, InputVer::Ver(range)) => Some(range.to_string()),
                _ => None,
            },
            name: r.name,
        })
        .collect();
    Ok(Requires {
        file,
        list,
        complete: true,
    })
}

/// The `require`s of the package of a manifest entry, from its directory
/// in the workspace `ws`.
pub(crate) fn package_requires(
    ws: &Path,
    entry: &PackageEntry,
    packages_dir: &str,
    copies_paths: bool,
    lake: LakeVersion,
) -> Result<Requires, NotRead> {
    let dir =
        zan_resolver::entry_dir(entry, packages_dir, copies_paths).map_err(|_| NotRead::BadPath)?;
    let abs = ws.join(&dir);
    if !abs.is_dir() {
        return Err(NotRead::Missing { dir });
    }
    lakefile_requires(&abs, &entry.config_file, lake)
}

/// A package of the manifest, with what the disk says of it.
#[derive(Debug)]
pub(crate) struct Package {
    /// The entry of the root manifest.
    pub(crate) entry: PackageEntry,
    /// Its `require`s.
    pub(crate) requires: Result<Requires, NotRead>,
    /// Its `lean-toolchain`, if it has one.
    pub(crate) toolchain: Option<String>,
    /// The entries of its own manifest: the name and the revision (the
    /// commit, or the directory of a path package). `None` if the
    /// package is not on the disk.
    pub(crate) pins: Option<BTreeMap<Name, String>>,
}

impl Package {
    /// The name as Lake prints it, with no control characters.
    pub(crate) fn shown(&self) -> String {
        clean(&self.entry.name.to_string_unescaped())
    }

    /// The name, the input revision and the short commit, such as
    /// `batteries main (66e4691)`.
    pub(crate) fn label(&self) -> String {
        let name = self.shown();
        match &self.entry.source {
            zan_manifest::Source::Git { rev, input_rev, .. } => {
                let short: String = clean(rev).chars().take(7).collect();
                match input_rev {
                    Some(input) if input != rev => format!("{name} {} ({short})", clean(input)),
                    _ => format!("{name} {short}"),
                }
            }
            zan_manifest::Source::Path { dir, .. } => format!("{name} (path {})", clean(dir)),
        }
    }
}

/// The commit of a Git entry, or the directory of a path entry.
fn entry_rev(entry: &PackageEntry) -> &str {
    match &entry.source {
        zan_manifest::Source::Git { rev, .. } => rev,
        zan_manifest::Source::Path { dir, .. } => dir,
    }
}

/// The graph of a workspace.
#[derive(Debug)]
pub(crate) struct Graph {
    /// The name of the root package.
    pub(crate) root: Name,
    /// The `require`s of the root.
    pub(crate) root_requires: Result<Requires, NotRead>,
    /// The manifest of the root, relative to the workspace.
    pub(crate) manifest_file: String,
    /// The packages directory, relative to the workspace.
    pub(crate) packages_dir: String,
    /// The packages of the manifest, in its order.
    pub(crate) packages: Vec<Package>,
    /// The `lean-toolchain` of the root.
    pub(crate) toolchain: Option<String>,
    /// The `lake update` of the toolchain, if zan knows it.
    epoch: Option<UpdateEpoch>,
}

impl Graph {
    /// Read the graph of the workspace that contains the current
    /// directory, or `--project`.
    pub(crate) fn open(global: &GlobalArgs) -> Result<Graph, Diagnostic> {
        let cx = Context::new(global)?;
        let found = zan_workspace::find_root(&cx.cwd, global.project.as_deref())
            .map_err(|e| e.to_diagnostic())?;
        Graph::read(&found)
    }

    /// Read the graph of the workspace that [`zan_workspace::find_root`]
    /// found.
    pub(crate) fn read(found: &Found) -> Result<Graph, Diagnostic> {
        let ws = found.dir.as_path();
        let toolchain = read_toolchain(ws);
        let lake = toolchain
            .as_deref()
            .map_or(Some(LakeVersion::NEWEST), LakeVersion::of_toolchain);
        let epoch = toolchain
            .as_deref()
            .and_then(|t| UpdateEpoch::of_toolchain(&ToolchainVer::parse(t)));
        let config_file = found.config_file();
        let config = match found.lang {
            ConfigLang::Toml => {
                let Some(lake) = lake else {
                    return Err(ReadError::OldLake {
                        toolchain: toolchain.unwrap_or_default(),
                    }
                    .to_diagnostic());
                };
                Some(toml_config(ws, config_file, lake)?)
            }
            ConfigLang::Lean => None,
        };
        // A Lake before v4.8 reads no `lakefile.toml`. zan reads them as
        // the oldest Lake that does.
        let lake = lake.unwrap_or(LakeVersion::OLDEST);
        let manifest_file = config
            .as_ref()
            .and_then(|c| c.manifest_file.clone())
            .unwrap_or_else(|| DEFAULT_MANIFEST_FILE.to_owned());
        let manifest = read_manifest(ws, &manifest_file)?;
        let packages_dir = config
            .as_ref()
            .and_then(|c| c.packages_dir.clone())
            .or_else(|| manifest.packages_dir.clone())
            .unwrap_or_else(|| DEFAULT_PACKAGES_DIR.to_owned());
        let packages_dir = zan_resolver::path::normalize(&packages_dir);
        let root = match &config {
            Some(c) => c.name.clone(),
            None if !manifest.name.is_anonymous() => manifest.name.clone(),
            None => Name::from_strs([ws
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned())]),
        };
        let root_requires = lakefile_requires(ws, config_file, lake);
        let copies = epoch.is_none_or(UpdateEpoch::copies_paths);
        let packages = manifest
            .packages
            .into_iter()
            .map(|entry| read_package(ws, entry, &packages_dir, copies, lake))
            .collect();
        Ok(Graph {
            root,
            root_requires,
            manifest_file,
            packages_dir,
            packages,
            toolchain,
            epoch,
        })
    }

    /// The name of the root as Lake prints it.
    pub(crate) fn root_shown(&self) -> String {
        clean(&self.root.to_string_unescaped())
    }

    /// The package of the manifest with this name.
    pub(crate) fn package(&self, name: &Name) -> Option<&Package> {
        self.packages.iter().find(|p| p.entry.name == *name)
    }

    /// The `require`s of the root or of a package. `None` for a name that
    /// is not in the manifest.
    pub(crate) fn requires_of(&self, name: &Name) -> Option<&Result<Requires, NotRead>> {
        if *name == self.root {
            Some(&self.root_requires)
        } else {
            self.package(name).map(|p| &p.requires)
        }
    }

    /// The packages whose `require`s zan does not know, or knows only in
    /// part, with the reason.
    pub(crate) fn not_read(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let mut add = |shown: String, requires: &Result<Requires, NotRead>| match requires {
            Err(e) => out.push((shown, e.why())),
            Ok(r) if !r.complete => out.push((
                shown,
                format!("zan cannot read all requires of its {}", clean(&r.file)),
            )),
            Ok(_) => {}
        };
        add(self.root_shown(), &self.root_requires);
        for p in &self.packages {
            add(p.shown(), &p.requires);
        }
        out
    }

    /// Who gave each package its entry in a full `lake update`, as
    /// [`origins`] walks the packages. An origin is kept only if zan read
    /// every package before it in the walk. Lake before v4.37 has two
    /// orders, one with a toolchain update and one without. zan does not
    /// know which one wrote the manifest, so it keeps an origin only if
    /// both orders give it.
    fn origins(&self) -> BTreeMap<Name, Option<Origin>> {
        let Some(epoch) = self.epoch else {
            return BTreeMap::new();
        };
        let Ok(root) = &self.root_requires else {
            return BTreeMap::new();
        };
        if !root.complete {
            return BTreeMap::new();
        }
        let root_requires: Vec<Name> = root.list.iter().map(|r| r.name.clone()).collect();
        let mut known = |name: &Name| -> Option<Known> {
            let p = self.package(name)?;
            let requires = p.requires.as_ref().ok().filter(|r| r.complete)?;
            Some(Known {
                requires: requires.list.iter().map(|r| r.name.clone()).collect(),
                pins: p.pins.as_ref()?.keys().cloned().collect(),
            })
        };
        let first = origins(&self.root, &root_requires, true, &mut known);
        if epoch.root_first() {
            return first;
        }
        let second = origins(&self.root, &root_requires, false, &mut known);
        first
            .into_iter()
            .map(|(name, origin)| {
                let same = second.get(&name) == Some(&origin);
                (name, origin.filter(|_| same))
            })
            .collect()
    }

    /// Who set the pin of `name`, if zan is sure: the origin of a full
    /// `lake update` (see [`Graph::origins`]), when the disk agrees with
    /// it. For a manifest, its entry must have the revision of the root
    /// manifest. For a `require`, its revision must be the input revision
    /// of the root manifest.
    pub(crate) fn pin_owner(&self, name: &Name) -> Option<Origin> {
        let entry = &self.package(name)?.entry;
        let origin = self.origins().remove(name)??;
        let agrees = match &origin {
            Origin::Manifest(owner) => self
                .package(owner)
                .and_then(|p| p.pins.as_ref()?.get(name))
                .is_some_and(|rev| rev == entry_rev(entry)),
            Origin::Require(parent) => {
                let input = match &entry.source {
                    zan_manifest::Source::Git { input_rev, .. } => input_rev.as_deref(),
                    zan_manifest::Source::Path { .. } => None,
                };
                self.requires_of(parent)
                    .and_then(|r| r.as_ref().ok())
                    .and_then(|r| r.list.iter().find(|q| q.name == *name))
                    .is_some_and(|q| q.rev.as_deref() == input)
            }
        };
        agrees.then_some(origin)
    }

    /// The names of the manifest that no `require` that zan read leads to
    /// from the root.
    pub(crate) fn not_reached(&self) -> Vec<&Package> {
        let mut seen = BTreeSet::new();
        let mut todo = vec![self.root.clone()];
        while let Some(name) = todo.pop() {
            if !seen.insert(name.clone()) {
                continue;
            }
            if let Some(Ok(r)) = self.requires_of(&name) {
                todo.extend(r.list.iter().map(|q| q.name.clone()));
            }
        }
        self.packages
            .iter()
            .filter(|p| !seen.contains(&p.entry.name))
            .collect()
    }

    /// The short name of the toolchain of the root, such as `v4.35.0`.
    pub(crate) fn root_toolchain(&self) -> Option<String> {
        self.toolchain.as_deref().map(short_toolchain)
    }
}

/// A toolchain with no `leanprover/lean4:` before it.
pub(crate) fn short_toolchain(toolchain: &str) -> String {
    clean(
        toolchain
            .strip_prefix("leanprover/lean4:")
            .unwrap_or(toolchain),
    )
}

/// The first line of `lean-toolchain` in `dir`, trimmed.
fn read_toolchain(dir: &Path) -> Option<String> {
    let text = fs::read_to_string(dir.join(TOOLCHAIN_FILE)).ok()?;
    let line = text.lines().next()?.trim();
    (!line.is_empty()).then(|| line.to_owned())
}

/// The configuration of the root `lakefile.toml`.
fn toml_config(
    ws: &Path,
    file: &str,
    lake: LakeVersion,
) -> Result<zan_workspace::PackageConfig, Diagnostic> {
    let text = fs::read_to_string(ws.join(file)).map_err(|e| {
        Diagnostic::new(Code::LakefileInvalid, format!("zan cannot read {file}"))
            .cause(e.to_string())
    })?;
    let lakefile = Lakefile::parse(file, &text, lake).map_err(|e| e.to_diagnostic())?;
    config_of_toml(&lakefile).map_err(|e| e.to_diagnostic())
}

/// The manifest of the root.
fn read_manifest(ws: &Path, file: &str) -> Result<zan_manifest::Manifest, Diagnostic> {
    let bytes = match fs::read(ws.join(file)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Diagnostic::new(
                Code::ManifestUnreadable,
                format!("The workspace has no {file}"),
            )
            .hint("Run `zan update` to make it"));
        }
        Err(e) => {
            return Err(Diagnostic::new(
                Code::ManifestUnreadable,
                format!("zan cannot read {file}"),
            )
            .cause(e.to_string()));
        }
    };
    zan_manifest::parse(&bytes).map_err(|e| {
        Diagnostic::new(Code::ManifestUnreadable, format!("zan cannot read {file}"))
            .cause(e.to_string())
    })
}

/// A package of the manifest, with its `require`s, its toolchain and its
/// own manifest from the disk.
fn read_package(
    ws: &Path,
    entry: PackageEntry,
    packages_dir: &str,
    copies: bool,
    lake: LakeVersion,
) -> Package {
    let requires = package_requires(ws, &entry, packages_dir, copies, lake);
    let dir: Option<PathBuf> = zan_resolver::entry_dir(&entry, packages_dir, copies)
        .ok()
        .map(|d| ws.join(d))
        .filter(|d| d.is_dir());
    let toolchain = dir.as_deref().and_then(read_toolchain);
    let pins = dir.as_deref().map(|dir| {
        let file = entry
            .manifest_file
            .as_deref()
            .unwrap_or(DEFAULT_MANIFEST_FILE);
        // Lake reads a missing or bad manifest of a dependency as one with
        // no entries.
        fs::read(dir.join(file))
            .ok()
            .and_then(|bytes| zan_manifest::parse(&bytes).ok())
            .map_or_else(BTreeMap::new, |m| {
                m.packages
                    .iter()
                    .map(|e| (e.name.clone(), entry_rev(e).to_owned()))
                    .collect()
            })
    });
    Package {
        entry,
        requires,
        toolchain,
        pins,
    }
}

/// The `require` of `child` in the lakefile of `parent`, if zan read it.
pub(crate) fn require_of<'g>(graph: &'g Graph, parent: &Name, child: &Name) -> Option<&'g Req> {
    graph
        .requires_of(parent)?
        .as_ref()
        .ok()?
        .list
        .iter()
        .find(|r| r.name == *child)
}

/// Warn about the packages of the manifest that are not on the disk, and
/// say how to check them out.
pub(crate) fn warn_missing(graph: &Graph, out: &crate::Output) {
    let missing: Vec<String> = graph
        .packages
        .iter()
        .filter(|p| matches!(p.requires, Err(NotRead::Missing { .. })))
        .map(Package::shown)
        .collect();
    if missing.is_empty() {
        return;
    }
    let dir = clean(&graph.packages_dir);
    out.warn(&match missing.as_slice() {
        [one] => format!("{one} is not in {dir}, so zan does not know its requires"),
        many => format!(
            "{} packages are not in {dir}, so zan does not know their requires: {}",
            many.len(),
            many.join(", ")
        ),
    });
    out.summary(&format!(
        "hint: Run `lake build` to check out the packages of {}",
        clean(&graph.manifest_file)
    ));
}

/// The JSON form of a `require`.
fn req_json(file: &str, req: &Req) -> serde_json::Value {
    serde_json::json!({
        "name": req.name.to_string_unescaped(),
        "file": file,
        "line": req.line,
        "rev": req.rev,
    })
}

impl Graph {
    /// The root or the package of the manifest that the user names, as
    /// Lake prints the name or as a lakefile writes it.
    pub(crate) fn find(&self, text: &str) -> Result<Name, Diagnostic> {
        let names: Vec<&Name> = std::iter::once(&self.root)
            .chain(self.packages.iter().map(|p| &p.entry.name))
            .collect();
        let wanted = lake_name(text);
        if let Some(name) = names
            .iter()
            .find(|n| ***n == wanted || n.to_string_unescaped() == text)
        {
            return Ok((*name).clone());
        }
        let shown: Vec<String> = names.iter().map(|n| n.to_string_unescaped()).collect();
        let shown: Vec<&str> = shown.iter().map(String::as_str).collect();
        let diagnostic = Diagnostic::new(
            Code::UnknownPackage,
            format!(
                "{} is not a package of {}",
                clean(text),
                clean(&self.manifest_file)
            ),
        );
        Err(match zan_lakefile::nearest(text, &shown) {
            Some(near) => diagnostic.hint(format!("Did you mean {}?", clean(&near))),
            None => diagnostic.hint("Run `zan tree` to see the packages of the workspace"),
        })
    }
}

/// The lines that list the packages whose `require`s zan did not read, so
/// that the user knows the answer can be short of some packages. Empty if
/// zan read all of them.
pub(crate) fn not_read_lines(graph: &Graph) -> Vec<String> {
    let list = graph.not_read();
    if list.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![
        String::new(),
        "zan did not read all requires of these packages, so it can miss some links:".to_owned(),
    ];
    lines.extend(
        list.into_iter()
            .map(|(name, why)| format!("  {name}: {why}")),
    );
    lines
}
