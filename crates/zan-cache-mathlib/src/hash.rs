//! The file hashes of the Mathlib cache, as `Cache/Hashing.lean` of Mathlib
//! computes them.
//!
//! The hash of a module mixes four things: the root hash of Mathlib, the
//! hash of the path of the module, the hash of its source, and the hashes
//! of its imports that the cache has. A module has no hash if its source is
//! missing, or if an import has no hash. The name of the cache file of a
//! module is its hash as 16 hex digits, with `.ltar` after it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use zan_hash::{bytes_hash, crlf_to_lf, list_hash, str_hash};
use zan_imports::{Name, Part};

use crate::error::Error;
use crate::key::Key;
use crate::parallel::map;
use crate::project::{MANIFEST, Project, TOOLCHAIN};

/// The roots of `isPartOfMathlibCache` in Mathlib v4.30.0 to v4.38.0-rc2,
/// all together.
///
/// The hashes never use this list: they use the roots of the checkout,
/// [`Key::roots`]. Only the build gate of zan uses it, to find the
/// modules that should come from the cache. A root that a Mathlib version
/// does not have adds no module there, and a root that zan does not know
/// never stops a build.
pub const CACHE_ROOTS: [&str; 22] = [
    "Mathlib",
    "Batteries",
    "BatteriesRecycling",
    "Aesop",
    "Cli",
    "ImportGraph",
    "LeanSearchClient",
    "Plausible",
    "Qq",
    "ProofWidgets",
    "Archive",
    "Counterexamples",
    "Wanted",
    "MathlibTest",
    "Requests",
    "OpenAIClient",
    "Reap",
    "Canonical",
    "Duper",
    "Auto",
    "PremiseSelection",
    "Hammer",
];

/// The root of the module is in [`CACHE_ROOTS`]. For the build gate only:
/// see [`Key::covers`] for the hashes.
pub fn is_cached(module: &Name) -> bool {
    matches!(module.parts().first(), Some(Part::Str(root)) if CACHE_ROOTS.contains(&root.as_str()))
}

/// The hash of the text of a file (`hashFileContents`). Each `\r\n` counts
/// as `\n`, so that a checkout with `autocrlf` gets the same hash.
pub fn content_hash(text: &[u8]) -> u64 {
    bytes_hash(&crlf_to_lf(text))
}

/// The root hash: `generation` ([`Key::generation`]), then the hashes of
/// `lakefile.lean`, `lean-toolchain` and `lake-manifest.json` of the
/// Mathlib package.
pub fn root_hash(mathlib: &Path, generation: u64) -> Result<u64, Error> {
    let mut hashes = vec![generation];
    for name in ["lakefile.lean", TOOLCHAIN, MANIFEST] {
        let path = mathlib.join(name);
        let text = fs::read(&path).map_err(|e| Error::io("read", &path, e))?;
        if std::str::from_utf8(&text).is_err() {
            return Err(Error::NotUtf8(path));
        }
        hashes.push(content_hash(&text));
    }
    Ok(list_hash(hashes))
}

/// The parts of the path of a module, as
/// `mkFilePath (mod.components.map toString) |>.withExtension ext` gives
/// them. Each part is escaped as `Name.toString` escapes it.
pub fn path_parts(module: &Name, ext: &str) -> Vec<String> {
    let mut parts: Vec<String> = module
        .parts()
        .iter()
        .map(|part| Name::from_parts(vec![part.clone()]).to_string())
        .collect();
    if let Some(last) = parts.last_mut() {
        // `FilePath.withExtension`: the stem is the name up to the last `.`,
        // unless that `.` is the first character.
        let stem = match last.rfind('.') {
            Some(i) if i > 0 => &last[..i],
            _ => last.as_str(),
        };
        *last = format!("{stem}.{ext}");
    }
    parts
}

/// The relative path of a file of a module, for example
/// `Mathlib/Init.trace` for `Mathlib.Init` and `trace`.
pub fn module_path(module: &Name, ext: &str) -> PathBuf {
    path_parts(module, ext).iter().collect()
}

/// The hash of the path of a module: the hash of the list of the parts of
/// `Mathlib/Init.lean` for `Mathlib.Init`.
pub fn path_hash(module: &Name) -> u64 {
    list_hash(path_parts(module, "lean").iter().map(|p| str_hash(p)))
}

/// The hash of a module from the root hash, the hash of its path, the hash
/// of its source and the hashes of its cached imports, in import order.
pub fn file_hash(root: u64, path: u64, content: u64, imports: &[u64]) -> u64 {
    list_hash(
        [root, path, content]
            .into_iter()
            .chain(imports.iter().copied()),
    )
}

/// The name of the cache file for a hash: 16 lowercase hex digits and
/// `.ltar`.
pub fn ltar_name(hash: u64) -> String {
    format!("{hash:016x}.ltar")
}

/// One module with a hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Module {
    /// The name of the module.
    pub name: Name,
    /// The hash of the module. The cache file is [`ltar_name`] of it.
    pub hash: u64,
}

/// The modules that a `get` needs, with their hashes.
#[derive(Debug, Clone, Default)]
pub struct Hashes {
    /// The modules with a hash, sorted by name.
    pub modules: Vec<Module>,
    /// The sources that do not exist. No module that imports one of them
    /// has a hash.
    pub missing_sources: Vec<PathBuf>,
    /// The roots that have no hash, so the cache does not cover them.
    pub uncovered: Vec<Name>,
}

/// What zan knows about one module after it read the source.
#[derive(Debug)]
enum Node {
    /// The source does not exist.
    Missing(PathBuf),
    /// The hash of the source and the imports that the cache has, in order.
    Read { content: u64, imports: Vec<Name> },
}

/// The search for the source file of a module (`Lean.findLean`), with a
/// cache of the search path entry of each root.
#[derive(Debug)]
pub(crate) struct Finder<'p> {
    project: &'p Project,
    roots: Mutex<HashMap<Part, Option<PathBuf>>>,
}

impl<'p> Finder<'p> {
    pub(crate) fn new(project: &'p Project) -> Self {
        Finder {
            project,
            roots: Mutex::new(HashMap::new()),
        }
    }

    /// The source file of `module`, relative to the project.
    pub(crate) fn find(&self, module: &Name) -> Result<PathBuf, Error> {
        let unknown = || Error::UnknownPrefix {
            module: module.to_string(),
            search_path: self.project.search_path().to_vec(),
        };
        let root = module.parts().first().ok_or_else(unknown)?;
        let base = {
            let mut roots = self
                .roots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            roots
                .entry(root.clone())
                .or_insert_with(|| self.project.source_dir(module).map(Path::to_path_buf))
                .clone()
        };
        let mut path = base.ok_or_else(unknown)?;
        let parts = module.parts();
        for (i, part) in parts.iter().enumerate() {
            let text = match part {
                Part::Str(s) | Part::Num(s) => s.as_str(),
            };
            if i + 1 == parts.len() {
                path.push(format!("{text}.lean"));
            } else {
                path.push(text);
            }
        }
        Ok(path)
    }
}

/// Compute the hashes of `roots` and of all the modules that they import,
/// with `jobs` threads.
///
/// Each root is a module and its source file, relative to the project.
pub fn hash_modules(
    project: &Project,
    roots: &[(Name, PathBuf)],
    jobs: usize,
) -> Result<Hashes, Error> {
    Ok(hash_and_count(project, roots, &[], jobs)?.0)
}

/// [`hash_modules`] for `roots`, and the number of modules with a hash
/// that `roots` and `more` import together. A get of some modules uses it
/// to say how many modules a get of all would have. zan reads each file
/// once for both.
pub fn hash_and_count(
    project: &Project,
    roots: &[(Name, PathBuf)],
    more: &[(Name, PathBuf)],
    jobs: usize,
) -> Result<(Hashes, usize), Error> {
    let mathlib = project.root().join(project.mathlib_dir());
    let key = Key::read(&mathlib)?;
    let root = root_hash(&mathlib, key.generation)?;
    let finder = Finder::new(project);
    let all: Vec<(Name, PathBuf)> = roots.iter().chain(more).cloned().collect();
    let nodes = read_all(project, &finder, &key, &all, jobs)?;
    let mut memo: HashMap<&Name, Option<u64>> = HashMap::with_capacity(nodes.len());
    for (name, _) in &all {
        compute(name, &nodes, root, &mut memo)?;
    }

    let mut hashes = Hashes::default();
    for (name, _) in roots {
        if memo.get(name).copied().flatten().is_none() && !hashes.uncovered.contains(name) {
            hashes.uncovered.push(name.clone());
        }
    }
    let found = closure(roots.iter().map(|(name, _)| name), &nodes, &memo);
    let count = if more.is_empty() {
        found.len()
    } else {
        closure(all.iter().map(|(name, _)| name), &nodes, &memo).len()
    };
    hashes.modules = found
        .into_iter()
        .map(|(name, hash)| Module { name, hash })
        .collect();
    let mut missing: Vec<PathBuf> = nodes
        .values()
        .filter_map(|node| match node {
            Node::Missing(path) => Some(path.clone()),
            Node::Read { .. } => None,
        })
        .collect();
    missing.sort();
    hashes.missing_sources = missing;
    Ok((hashes, count))
}

/// The modules with a hash that `roots` import, with the roots, and their
/// hashes. A root without a hash adds nothing.
fn closure<'n>(
    roots: impl Iterator<Item = &'n Name>,
    nodes: &'n HashMap<Name, Node>,
    memo: &HashMap<&'n Name, Option<u64>>,
) -> BTreeMap<Name, u64> {
    let mut seen: HashSet<&Name> = HashSet::new();
    let mut stack: Vec<&Name> = roots.filter(|name| seen.insert(name)).collect();
    let mut found = BTreeMap::new();
    while let Some(name) = stack.pop() {
        let Some(Some(hash)) = memo.get(name).copied() else {
            continue;
        };
        found.insert(name.clone(), hash);
        if let Some(Node::Read { imports, .. }) = nodes.get(name) {
            for import in imports {
                if seen.insert(import) {
                    stack.push(import);
                }
            }
        }
    }
    found
}

/// Read every module that the roots import, level by level. The files of
/// one level are read in parallel.
fn read_all(
    project: &Project,
    finder: &Finder<'_>,
    key: &Key,
    roots: &[(Name, PathBuf)],
    jobs: usize,
) -> Result<HashMap<Name, Node>, Error> {
    let mut nodes: HashMap<Name, Node> = HashMap::new();
    let mut queued: HashSet<Name> = HashSet::new();
    let mut level: Vec<(Name, PathBuf)> = Vec::new();
    for (name, path) in roots {
        if queued.insert(name.clone()) {
            level.push((name.clone(), path.clone()));
        }
    }
    while !level.is_empty() {
        let results = map(&level, jobs, |(_, path)| {
            read_node(project, finder, key, path)
        });
        let mut next = Vec::new();
        for ((name, _), result) in level.into_iter().zip(results) {
            let node = result?;
            if let Node::Read { imports, .. } = &node {
                for import in imports {
                    if queued.insert(import.clone()) {
                        let path = finder.find(import)?;
                        next.push((import.clone(), path));
                    }
                }
            }
            nodes.insert(name, node);
        }
        level = next;
    }
    Ok(nodes)
}

/// Read one source file: the hash of its text and its imports that
/// `key` covers.
fn read_node(
    project: &Project,
    finder: &Finder<'_>,
    key: &Key,
    path: &Path,
) -> Result<Node, Error> {
    let full = project.root().join(path);
    let bytes = match fs::read(&full) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(Node::Missing(path.to_path_buf()));
        }
        Err(e) => return Err(Error::io("read", &full, e)),
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Err(Error::NotUtf8(path.to_path_buf()));
    };
    let header = zan_imports::parse(text).map_err(|source| Error::Header {
        path: path.to_path_buf(),
        source,
    })?;
    let imports: Vec<Name> = header
        .imports
        .into_iter()
        .map(|import| import.module)
        .filter(|import| key.covers(import))
        .collect();
    // Check each import now, so that an unknown prefix stops the command as
    // in `getFileImports`.
    for import in &imports {
        finder.find(import)?;
    }
    Ok(Node::Read {
        content: content_hash(&bytes),
        imports,
    })
}

/// Compute the hash of `start` and of its imports, without recursion.
fn compute<'n>(
    start: &'n Name,
    nodes: &'n HashMap<Name, Node>,
    root: u64,
    memo: &mut HashMap<&'n Name, Option<u64>>,
) -> Result<(), Error> {
    if memo.contains_key(start) {
        return Ok(());
    }
    let mut stack: Vec<(&'n Name, usize)> = vec![(start, 0)];
    let mut on_stack: HashSet<&'n Name> = HashSet::from([start]);
    while let Some((name, next)) = stack.last_mut() {
        let name: &'n Name = name;
        match nodes.get(name) {
            None | Some(Node::Missing(_)) => {
                memo.insert(name, None);
                on_stack.remove(name);
                stack.pop();
            }
            Some(Node::Read { content, imports }) => {
                if let Some(import) = imports.get(*next) {
                    *next += 1;
                    if memo.contains_key(import) {
                        continue;
                    }
                    if !on_stack.insert(import) {
                        return Err(Error::Cycle(import.to_string()));
                    }
                    stack.push((import, 0));
                    continue;
                }
                let hashes: Option<Vec<u64>> = imports
                    .iter()
                    .map(|import| memo.get(import).copied().flatten())
                    .collect();
                let hash = hashes.map(|hashes| file_hash(root, path_hash(name), *content, &hashes));
                memo.insert(name, hash);
                on_stack.remove(name);
                stack.pop();
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_paths_escape_parts() {
        let name = Name::from_strs(["Mathlib", "Init"]);
        assert_eq!(path_parts(&name, "lean"), ["Mathlib", "Init.lean"]);
        assert_eq!(module_path(&name, "trace"), Path::new("Mathlib/Init.trace"));
        let odd = Name::from_strs(["A", "b c"]);
        assert_eq!(path_parts(&odd, "lean"), ["A", "«b c».lean"]);
    }

    #[test]
    fn path_hash_is_the_list_hash_of_the_parts() {
        let name = Name::from_strs(["Mathlib", "Init"]);
        assert_eq!(
            path_hash(&name),
            list_hash([str_hash("Mathlib"), str_hash("Init.lean")])
        );
    }

    #[test]
    fn cached_roots() {
        assert!(is_cached(&Name::from_strs(["Mathlib", "Init"])));
        assert!(is_cached(&Name::from_strs(["Qq"])));
        assert!(!is_cached(&Name::from_strs(["Init", "Core"])));
        assert!(!is_cached(&Name::from_strs(["Lean"])));
    }

    #[test]
    fn content_hash_ignores_crlf() {
        assert_eq!(content_hash(b"a\r\nb\r\n"), content_hash(b"a\nb\n"));
        assert_eq!(content_hash(b"import X\n"), str_hash("import X\n"));
    }

    #[test]
    fn ltar_names_have_16_digits() {
        assert_eq!(ltar_name(0xab), "00000000000000ab.ltar");
    }
}
