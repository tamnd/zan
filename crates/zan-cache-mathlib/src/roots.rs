//! The modules that the user asks for on the command line.
//!
//! `lake exe cache get` takes modules and paths. zan reads them the same
//! way (`leanModulesFromSpec` in `Cache/IO.lean`):
//!
//! - `Mathlib.Data.Nat.Basic` is one module.
//! - `Mathlib.Data.+` is every module in the directory `Mathlib/Data`.
//! - `Mathlib.Data.*` is the module `Mathlib.Data` and every module in its
//!   directory.
//! - `Mathlib/Data/Nat/Basic.lean` is a file of the project.
//! - `Mathlib/Data/` is every `.lean` file in that directory.

use std::fs;
use std::path::{Component, Path, PathBuf};

use zan_imports::{Name, Part};

use crate::error::Error;
use crate::hash::Finder;
use crate::project::Project;

/// The root modules for `items`, each with its source file relative to the
/// project. With no items, the root is `Mathlib`.
pub fn resolve(project: &Project, items: &[String]) -> Result<Vec<(Name, PathBuf)>, Error> {
    let finder = Finder::new(project);
    if items.is_empty() {
        let mathlib = Name::from_strs(["Mathlib"]);
        let path = finder.find(&mathlib)?;
        return Ok(vec![(mathlib, path)]);
    }
    let mut roots: Vec<(Name, PathBuf)> = Vec::new();
    for item in items {
        for (name, path) in resolve_one(project, &finder, item)? {
            if let Some(entry) = roots.iter_mut().find(|(n, _)| *n == name) {
                entry.1 = path;
            } else {
                roots.push((name, path));
            }
        }
    }
    Ok(roots)
}

fn bad(item: &str, reason: &str) -> Error {
    Error::BadArgument {
        argument: item.to_owned(),
        reason: reason.to_owned(),
    }
}

fn resolve_one(
    project: &Project,
    finder: &Finder<'_>,
    item: &str,
) -> Result<Vec<(Name, PathBuf)>, Error> {
    if item.starts_with('-') {
        return Err(bad(item, "an option must come before the modules"));
    }
    let parts: Vec<String> = Path::new(item)
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    let is_lean = Path::new(item).extension().is_some_and(|e| e == "lean");
    if parts.len() > 1 || is_lean {
        return from_path(project, item, &parts, is_lean);
    }

    let (text, glob) = if let Some(text) = item.strip_suffix(".*") {
        (text, Glob::AndSubmodules)
    } else if let Some(text) = item.strip_suffix(".+") {
        (text, Glob::Submodules)
    } else {
        (item, Glob::One)
    };
    let module = Name::parse(text);
    if module.is_anonymous() {
        return Err(bad(item, "it is not a path or a module name"));
    }
    let source = finder.find(&module)?;
    if glob == Glob::One {
        return Ok(vec![(module, source)]);
    }
    let folder = source.with_extension("");
    let mut found = Vec::new();
    if project.root().join(&folder).is_dir() {
        if glob == Glob::AndSubmodules {
            found.push((module.clone(), source));
        }
        found.extend(walk(project, &module, &folder)?);
    }
    if found.is_empty() {
        return Err(bad(item, "no module matches it"));
    }
    Ok(found)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Glob {
    One,
    Submodules,
    AndSubmodules,
}

/// A path to a `.lean` file or to a directory, relative to the project.
fn from_path(
    project: &Project,
    item: &str,
    parts: &[String],
    is_lean: bool,
) -> Result<Vec<(Name, PathBuf)>, Error> {
    let path: PathBuf = parts.iter().collect();
    if !project.root().join(&path).exists() {
        return Err(bad(item, "the path does not exist"));
    }
    let mut names = parts.to_vec();
    if let Some(last) = names.last_mut()
        && let Some(stem) = last.strip_suffix(".lean")
    {
        *last = stem.to_owned();
    }
    let module = Name::from_strs(names);
    if is_lean {
        Ok(vec![(module, path)])
    } else {
        walk(project, &module, &path)
    }
}

/// Every `.lean` file in `folder` and its subdirectories, with its module
/// name. The name is the path relative to the source directory of
/// `module`.
fn walk(project: &Project, module: &Name, folder: &Path) -> Result<Vec<(Name, PathBuf)>, Error> {
    let src = project
        .source_dir(module)
        .map(Path::to_path_buf)
        .ok_or_else(|| Error::UnknownPrefix {
            module: module.to_string(),
            search_path: project.search_path().to_vec(),
        })?;
    let mut files = Vec::new();
    let mut stack = vec![folder.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let full = project.root().join(&dir);
        let entries = fs::read_dir(&full).map_err(|e| Error::io("read", &full, e))?;
        for entry in entries {
            let entry = entry.map_err(|e| Error::io("read", &full, e))?;
            let path = dir.join(entry.file_name());
            if project.root().join(&path).is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "lean") {
                files.push(path);
            }
        }
    }
    files.sort();
    let src_norm: PathBuf = normal(&src);
    Ok(files
        .into_iter()
        .filter_map(|file| {
            let rel = normal(&file);
            let rel = rel.strip_prefix(&src_norm).ok()?.with_extension("");
            let parts: Vec<Part> = rel
                .components()
                .map(|c| Part::Str(c.as_os_str().to_string_lossy().into_owned()))
                .collect();
            Some((Name::from_parts(parts), file))
        })
        .collect())
}

/// The path without `.` parts.
fn normal(path: &Path) -> PathBuf {
    path.components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect()
}
