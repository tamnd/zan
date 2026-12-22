//! Find the workspace root (spec 8.1.1).

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use zan_manifest::DEFAULT_MANIFEST_FILE;
use zan_resolver::ConfigLang;
use zan_resolver::path::normalize;

use crate::Error;
use crate::config::file_name;

/// The packages directory when the manifest gives none.
pub const DEFAULT_PACKAGES_DIR: &str = ".lake/packages";

/// The workspace root that [`find_root`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// The root directory, canonical.
    pub dir: PathBuf,
    /// The lakefile of the root.
    pub lang: ConfigLang,
    /// Both `lakefile.lean` and `lakefile.toml` exist. zan uses
    /// `lakefile.lean`, as Lake does.
    pub both: bool,
    /// The search started in a package of the packages directory of this
    /// root.
    pub dependency: Option<Dependency>,
}

impl Found {
    /// The lakefile of the root, relative to the root: `lakefile.lean` or
    /// `lakefile.toml`.
    pub fn config_file(&self) -> &'static str {
        file_name(self.lang)
    }

    /// The notes for the user, in order. The caller prints them. The note
    /// about two lakefiles comes once for each project: the caller records
    /// it in `.lake/zan/state.v1`.
    pub fn notes(&self) -> Vec<Note> {
        let mut notes = Vec::new();
        if self.both {
            notes.push(Note::BothLakefiles);
        }
        if let Some(dep) = &self.dependency {
            notes.push(Note::Dependency {
                rel_dir: dep.rel_dir.clone(),
                root: self.dir.clone(),
            });
        }
        notes
    }
}

/// A package of the packages directory where the search started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dependency {
    /// The name of the package in the manifest of the root, without
    /// escapes.
    pub name: String,
    /// The package directory, relative to the root, with `/` between
    /// parts, for example `.lake/packages/batteries`.
    pub rel_dir: String,
}

/// A note about the search, for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Note {
    /// Both lakefiles exist. This is an `info` line.
    BothLakefiles,
    /// The search started in a package of another workspace, and zan uses
    /// that workspace. This is a `note` line.
    Dependency {
        /// The package directory, relative to the root.
        rel_dir: String,
        /// The root.
        root: PathBuf,
    },
}

impl fmt::Display for Note {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Note::BothLakefiles => f.write_str(
                "both lakefile.lean and lakefile.toml exist; using lakefile.lean (as Lake does)",
            ),
            Note::Dependency { rel_dir, root } => write!(
                f,
                "{rel_dir} belongs to the workspace at {}; using it (pass --project to override)",
                root.display()
            ),
        }
    }
}

/// Find the workspace root, as spec 8.1.1 says.
///
/// With `project` (`--project` or `ZAN_PROJECT`), the root is that
/// directory, and it must have a lakefile. With no `project`, zan looks
/// in `start` and in each parent directory for `lakefile.lean` and
/// `lakefile.toml`. The first directory with one of them is the
/// candidate. If the candidate is a package in the packages directory of
/// a workspace further up (`X/.lake/packages/NAME`, or `subDir` in it),
/// and the manifest of `X` lists the package, then `X` is the root.
///
/// The caller makes `start` from `-C` or the current directory. The
/// search reads no lakefile. It reads a manifest only for the check of
/// the candidate.
///
/// # Errors
///
/// [`Error::NoProject`] if no directory has a lakefile,
/// [`Error::NotAProject`] if `project` has none, and [`Error::Io`] if
/// `start` or `project` cannot be made canonical.
pub fn find_root(start: &Path, project: Option<&Path>) -> Result<Found, Error> {
    if let Some(project) = project {
        let dir = canonical(project).map_err(Error::io("open", project))?;
        let Some((lang, both)) = lakefile_in(&dir) else {
            return Err(Error::NotAProject { dir });
        };
        return Ok(Found {
            dir,
            lang,
            both,
            dependency: None,
        });
    }
    let start = canonical(start).map_err(Error::io("open", start))?;
    for dir in start.ancestors() {
        if let Some((lang, both)) = lakefile_in(dir) {
            return Ok(owner(dir).unwrap_or_else(|| Found {
                dir: dir.to_path_buf(),
                lang,
                both,
                dependency: None,
            }));
        }
    }
    Err(Error::NoProject { start })
}

/// The workspace further up that has `candidate` in its packages
/// directory, if there is one.
fn owner(candidate: &Path) -> Option<Found> {
    for dir in candidate.ancestors().skip(1) {
        let Some((lang, both)) = lakefile_in(dir) else {
            continue;
        };
        let Ok(rel) = candidate.strip_prefix(dir) else {
            continue;
        };
        let rel = rel
            .components()
            .map(|c| c.as_os_str().to_str())
            .collect::<Option<Vec<_>>>()?
            .join("/");
        if let Some(name) = listed(dir, &rel) {
            return Some(Found {
                dir: dir.to_path_buf(),
                lang,
                both,
                dependency: Some(Dependency { name, rel_dir: rel }),
            });
        }
    }
    None
}

/// The name of the package that the manifest of `dir` puts in the
/// packages directory at `rel`, if there is one.
fn listed(dir: &Path, rel: &str) -> Option<String> {
    let bytes = fs::read(dir.join(DEFAULT_MANIFEST_FILE)).ok()?;
    let manifest = zan_manifest::parse(&bytes).ok()?;
    let packages_dir = normalize(
        manifest
            .packages_dir
            .as_deref()
            .unwrap_or(DEFAULT_PACKAGES_DIR),
    );
    let inside = rel.strip_prefix(&packages_dir)?.strip_prefix('/')?;
    if inside.is_empty() {
        return None;
    }
    manifest.packages.iter().find_map(|entry| {
        let pkg_dir = zan_resolver::entry_dir(entry, &packages_dir, true).ok()?;
        let in_packages = pkg_dir
            .strip_prefix(&packages_dir)
            .is_some_and(|rest| rest.starts_with('/'));
        (in_packages && pkg_dir == rel).then(|| entry.name.to_string_unescaped())
    })
}

/// The lakefile in `dir`, and whether both exist.
pub(crate) fn lakefile_in(dir: &Path) -> Option<(ConfigLang, bool)> {
    let lean = is_file(&dir.join(file_name(ConfigLang::Lean)));
    let toml = is_file(&dir.join(file_name(ConfigLang::Toml)));
    match (lean, toml) {
        (true, both) => Some((ConfigLang::Lean, both)),
        (false, true) => Some((ConfigLang::Toml, false)),
        (false, false) => None,
    }
}

/// Whether `path` is a file, after links.
pub(crate) fn is_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file())
}

/// Make a path canonical. On Windows, the `\\?\` prefix goes away when
/// the path has a drive letter and is short enough, as the `dunce` crate
/// does.
///
/// # Errors
///
/// The path does not exist or cannot be read.
pub fn canonical(path: &Path) -> io::Result<PathBuf> {
    let path = fs::canonicalize(path)?;
    if cfg!(windows)
        && let Some(rest) = path.to_str().and_then(|s| s.strip_prefix(r"\\?\"))
        && rest.as_bytes().get(1) == Some(&b':')
        && rest.as_bytes()[0].is_ascii_alphabetic()
        && rest.len() < 260
    {
        return Ok(PathBuf::from(rest));
    }
    Ok(path)
}
