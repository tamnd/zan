//! The modules of the Mathlib cache that a project imports, for
//! `zan cache get --needed`.
//!
//! zan reads the import header of each `.lean` file of the project and of
//! each package that the Mathlib cache does not build. The imports that
//! the cache has are the roots of the get. The get then takes their
//! import closure, as for modules on the command line.
//!
//! The files are all `.lean` files in the directory of the package, also
//! tests, executables, scripts and `lakefile.lean`, so that the get finds
//! each import that a target can have. Directories with a name that starts
//! with `.` are not read, so `.lake` and `.git` are not. When zan is not
//! sure, it gets more modules and not fewer.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use zan_imports::Name;

use crate::error::Error;
use crate::hash::Finder;
use crate::key::Key;
use crate::parallel::map;
use crate::project::{MANIFEST, PACKAGES_DIR, Project};

/// What zan found in the files of the project.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Needed {
    /// The cached modules that the files import, each with its source
    /// file relative to the project, sorted by name.
    pub roots: Vec<(Name, PathBuf)>,
    /// The number of `.lean` files that zan read.
    pub files: usize,
    /// The packages, other than the project, whose files zan read.
    pub packages: Vec<String>,
    /// The imports of cached modules that have no source file. zan does
    /// not get them: the build reports them.
    pub absent: Vec<Name>,
    /// The files whose imports zan cannot read, with the reason. Lean
    /// cannot read them either, so the build reports them.
    pub unreadable: Vec<(PathBuf, String)>,
}

/// The packages that the Mathlib cache builds: Mathlib and each package of
/// the manifest of Mathlib.
fn covered(project: &Project) -> HashSet<String> {
    let mut names = HashSet::from(["mathlib".to_owned()]);
    let path = project.root().join(project.mathlib_dir()).join(MANIFEST);
    if let Ok(bytes) = fs::read(&path)
        && let Ok(manifest) = zan_manifest::parse(&bytes)
    {
        names.extend(
            manifest
                .packages
                .iter()
                .map(|e| e.name.to_string_unescaped()),
        );
    }
    names
}

/// Find the cached modules that the project in `project` imports.
pub fn find(project: &Project, jobs: usize) -> Result<Needed, Error> {
    let key = Key::read(&project.root().join(project.mathlib_dir()))?;
    let covered = covered(project);
    let packages_dir = project
        .manifest()
        .packages_dir
        .clone()
        .unwrap_or_else(|| PACKAGES_DIR.to_owned());
    // zan reads the project and each package that the cache does not
    // build. The walk of a directory does not go into another package.
    let mut skip: HashSet<PathBuf> = HashSet::from([normal(Path::new(&packages_dir))]);
    let mut starts = vec![PathBuf::new()];
    let mut packages = Vec::new();
    for (entry, dir) in project
        .manifest()
        .packages
        .iter()
        .zip(project.search_path())
    {
        let dir = normal(dir);
        skip.insert(dir.clone());
        let name = entry.name.to_string_unescaped();
        if !covered.contains(&name) {
            starts.push(dir);
            packages.push(name);
        }
    }
    let mut files = Vec::new();
    for start in &starts {
        walk(project.root(), start, &skip, &mut files)?;
    }
    files.sort();
    files.dedup();

    let headers = map(&files, jobs, |path| {
        let full = project.root().join(path);
        let bytes = fs::read(&full).map_err(|e| Error::io("read", &full, e))?;
        let Ok(text) = std::str::from_utf8(&bytes) else {
            return Ok(Err("it is not UTF-8".to_owned()));
        };
        Ok(zan_imports::parse(text)
            .map(|header| {
                header
                    .imports
                    .into_iter()
                    .map(|import| import.module)
                    .filter(|import| key.covers(import))
                    .collect::<Vec<Name>>()
            })
            .map_err(|e| e.to_string()))
    });
    let mut imports: BTreeSet<Name> = BTreeSet::new();
    let mut unreadable = Vec::new();
    for (path, header) in files.iter().zip(headers) {
        match header? {
            Ok(names) => imports.extend(names),
            Err(why) => unreadable.push((path.clone(), why)),
        }
    }

    let finder = Finder::new(project);
    let mut roots = Vec::new();
    let mut absent = Vec::new();
    for name in imports {
        match finder.find(&name) {
            Ok(path) if project.root().join(&path).is_file() => roots.push((name, path)),
            _ => absent.push(name),
        }
    }
    Ok(Needed {
        roots,
        files: files.len(),
        packages,
        absent,
        unreadable,
    })
}

/// Add each `.lean` file in `start` and its subdirectories to `files`,
/// relative to `root`. The walk does not go into directories whose name
/// starts with `.`, into the directories of `skip` other than `start`, or
/// through links to directories.
fn walk(
    root: &Path,
    start: &Path,
    skip: &HashSet<PathBuf>,
    files: &mut Vec<PathBuf>,
) -> Result<(), Error> {
    let mut stack = vec![start.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let full = root.join(&dir);
        let entries = match fs::read_dir(&full) {
            Ok(entries) => entries,
            // A path package that is not there: the build reports it.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && dir == start => {
                return Ok(());
            }
            Err(e) => return Err(Error::io("read", &full, e)),
        };
        for entry in entries {
            let entry = entry.map_err(|e| Error::io("read", &full, e))?;
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue;
            }
            let path = dir.join(&name);
            let kind = entry.file_type().map_err(|e| Error::io("read", &full, e))?;
            if kind.is_dir() {
                if !skip.contains(&path) {
                    stack.push(path);
                }
            } else if Path::new(&name).extension().is_some_and(|e| e == "lean")
                && (kind.is_file() || root.join(&path).is_file())
            {
                files.push(path);
            }
        }
    }
    Ok(())
}

/// The path without `.` parts. The project itself is the empty path.
fn normal(path: &Path) -> PathBuf {
    path.components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_walk_skips_hidden_directories_and_other_packages() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for path in [
            "A.lean",
            "A/B.lean",
            "A/notes.md",
            ".lake/packages/p/P.lean",
            ".git/X.lean",
            "local/L.lean",
            "test/T.lean",
        ] {
            let full = root.join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, "").unwrap();
        }
        let skip = HashSet::from([PathBuf::from(".lake/packages"), PathBuf::from("local")]);
        let mut files = Vec::new();
        walk(root, Path::new(""), &skip, &mut files).unwrap();
        files.sort();
        assert_eq!(
            files,
            [
                PathBuf::from("A/B.lean"),
                PathBuf::from("A.lean"),
                PathBuf::from("test/T.lean")
            ]
        );
        let mut files = Vec::new();
        walk(root, Path::new("local"), &skip, &mut files).unwrap();
        assert_eq!(files, [PathBuf::from("local/L.lean")]);
        let mut files = Vec::new();
        walk(root, Path::new("gone"), &skip, &mut files).unwrap();
        assert_eq!(files, Vec::<PathBuf>::new());
    }
}
