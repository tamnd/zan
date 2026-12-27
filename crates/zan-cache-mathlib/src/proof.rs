//! The proof that the build files of a module are the files of its `.ltar`
//! file, also when the `.ltar` file is no longer in the cache.
//!
//! The name of a `.ltar` file is the hash that zan computes for a module.
//! The trace of the module has another hash, the one of Lake, and only the
//! header of the `.ltar` file links the two. So without the `.ltar` file,
//! a trace alone does not tell for which commit of Mathlib it is.
//!
//! While the `.ltar` file is there, a `get` writes one line for the module
//! to [`FILE`]: the module, the hash in the name of the `.ltar` file, and a
//! digest of the `depHash` and the outputs in the trace. The digest has only
//! the outputs that are on the disk, because a `.ltar` file can lack an
//! output that its trace names.
//!
//! When a later `get` does not find the `.ltar` file, it reads the line.
//! The files are right if the line has the hash that zan computes now, if
//! the trace and the files on the disk give the same digest, and if each
//! file has the content hash in the trace. zan reads each file for this. The
//! size and the times of a file prove nothing, for example after a copy of
//! the project.
//!
//! A `.hash` file that Lake cannot read is not wrong, because Lake then
//! hashes the build file again. A `.hash` file that Lake can read must have
//! the hash in the trace.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use zan_trace::Artifact;

use crate::error::Error;
use crate::hash::{Module, ltar_name, module_path};
use crate::parallel;
use crate::project::{LIB_DIR, Project};
use crate::unpack::{self, ltar_dep_hash};
use crate::verify;

/// The list of the unpacked modules, relative to the project.
pub(crate) const FILE: &str = ".lake/zan/mathlib-unpacked-v1";

/// The lines of [`FILE`]: for each module, the hash in the name of its
/// `.ltar` file and the digest.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Record(HashMap<String, (u64, String)>);

/// What [`Record::prove`] found for the modules whose `.ltar` file is not
/// in the cache.
#[derive(Debug, Default)]
pub(crate) struct Proven {
    /// The hashes of the modules whose build files are right.
    pub(crate) right: HashSet<u64>,
    /// The hashes of the modules with a build file that changed or that is
    /// not there. zan must replace all their files.
    pub(crate) changed: HashSet<u64>,
    /// The first module that changed, and its file, relative to the
    /// project.
    pub(crate) first: Option<(String, PathBuf)>,
}

impl Record {
    /// Read the lines of the project in `root`. zan skips a line that it
    /// cannot read, and then it downloads the `.ltar` file.
    pub(crate) fn read(root: &Path) -> Self {
        let Ok(text) = fs::read_to_string(root.join(FILE)) else {
            return Self::default();
        };
        let lines = text.lines().filter_map(|line| {
            let mut parts = line.split('\t');
            let module = parts.next()?.to_owned();
            let hash = u64::from_str_radix(parts.next()?, 16).ok()?;
            let digest = parts.next()?.to_owned();
            parts.next().is_none().then_some((module, (hash, digest)))
        });
        Self(lines.collect())
    }

    /// The digest of `module`, if the line is for this hash of the module.
    fn digest(&self, module: &Module) -> Option<&str> {
        self.line(&module.name.to_string(), module.hash)
    }

    /// The digest of the module `name`, if the line is for `hash`.
    pub(crate) fn line(&self, name: &str, hash: u64) -> Option<&str> {
        let (have, digest) = self.0.get(name)?;
        (*have == hash).then_some(digest.as_str())
    }

    /// The number of `modules` that have a line.
    pub(crate) fn count(&self, modules: &[&Module]) -> usize {
        modules
            .iter()
            .filter(|module| self.digest(module).is_some())
            .count()
    }

    /// Check the build files of each of `modules` that has a line. zan
    /// changes no file.
    pub(crate) fn prove(
        &self,
        project: &Project,
        modules: &[&Module],
        jobs: usize,
    ) -> Result<Proven, Error> {
        let found = parallel::map(modules, jobs, |module| {
            let (Some(want), Some(src)) = (self.digest(module), project.source_dir(&module.name))
            else {
                return Ok(None);
            };
            let dir = project.root().join(src);
            // With no trace, the module is not unpacked.
            if !dir.join(trace_path(module)).is_file() {
                return Ok(None);
            }
            changed(&dir, module, want).map(|changed| Some(changed.map(|path| src.join(path))))
        });
        let mut proven = Proven::default();
        for (module, found) in modules.iter().zip(found) {
            match found? {
                None => {}
                Some(None) => {
                    proven.right.insert(module.hash);
                }
                Some(Some(path)) => {
                    proven.changed.insert(module.hash);
                    proven
                        .first
                        .get_or_insert_with(|| (module.name.to_string(), path));
                }
            }
        }
        Ok(proven)
    }

    /// Write the lines after a `get` of `modules`. `found` has the digests
    /// that the `get` made while it read the traces. A module that is not
    /// there keeps its line, because the `get` did not touch its files.
    /// With `add`, for a `get` of some modules, the other modules keep
    /// their lines too.
    ///
    /// Without this file, a later `get` downloads the `.ltar` files, so a
    /// failure to write it is not an error.
    pub(crate) fn save(mut self, root: &Path, modules: &[Module], found: &Digests, add: bool) {
        let lines = modules.iter().map(|module| {
            let new = found.get(&module.name.to_string());
            new.map(|digest| digest.text.as_str())
                .or_else(|| self.digest(module))
                .map(str::to_owned)
        });
        let mut new: HashMap<String, (u64, String)> = modules
            .iter()
            .zip(lines)
            .filter_map(|(module, digest)| Some((module.name.to_string(), (module.hash, digest?))))
            .collect();
        if add {
            for module in modules {
                self.0.remove(&module.name.to_string());
            }
            new.extend(self.0.drain());
        }
        let mut lines: Vec<String> = new
            .iter()
            .map(|(module, (hash, digest))| format!("{module}\t{hash:016x}\t{digest}\n"))
            .collect();
        lines.sort();
        let text = lines.concat();
        let path = root.join(FILE);
        if fs::read(&path).is_ok_and(|old| old == text.as_bytes()) {
            return;
        }
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let _ = zan_fs::write_atomic(&path, text.as_bytes());
    }
}

/// The digests of the modules whose build files are the files of their
/// `.ltar` files, by the name of the module.
pub(crate) type Digests = HashMap<String, Digest>;

/// What a trace says about the build files that are on the disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Digest {
    /// The `depHash` of the trace.
    pub(crate) dep_hash: u64,
    /// The text for the line of the module.
    pub(crate) text: String,
}

impl Digest {
    /// The digest of a trace with the hash `dep_hash`. `present` has the
    /// outputs that the trace names and that are on the disk, each with its
    /// key.
    pub(crate) fn new(dep_hash: u64, present: &[(String, Artifact)]) -> Self {
        let mut names: Vec<String> = present
            .iter()
            .map(|(key, artifact)| format!("{key}\t{}.{}\n", artifact.hash, artifact.ext))
            .collect();
        names.sort();
        let mut hasher = blake3::Hasher::new();
        hasher.update(format!("{dep_hash:016x}\n").as_bytes());
        for name in &names {
            hasher.update(name.as_bytes());
        }
        Self {
            dep_hash,
            text: hasher.finalize().to_hex().to_string(),
        }
    }
}

/// The digests of `modules` after zan linked a build tree into the project.
/// The `get` read no trace then, so zan reads them here. A module whose
/// `.ltar` file is not in `cache_dir`, or whose trace has another hash than
/// the header of that file, gets no digest.
pub(crate) fn of_linked(
    project: &Project,
    modules: &[Module],
    cache_dir: &Path,
    jobs: usize,
) -> Digests {
    let found = parallel::map(modules, jobs, |module| {
        let dep_hash = ltar_dep_hash(&cache_dir.join(ltar_name(module.hash)))?;
        let dir = project.root().join(project.source_dir(&module.name)?);
        let digest = read(&dir, module)?;
        (digest.dep_hash == dep_hash).then(|| (module.name.to_string(), digest))
    });
    found.into_iter().flatten().collect()
}

/// The first build file of `module` in the package at `dir` that is not as
/// in the line with the digest `want`, relative to the package. `None` when
/// all files are right.
fn changed(dir: &Path, module: &Module, want: &str) -> Result<Option<PathBuf>, Error> {
    let trace = trace_path(module);
    let name = module.name.to_string();
    let (report, digests) = verify::check_and_digest(dir, &[&name], 1)
        .map_err(|e| Error::io("check", &dir.join(&trace), e))?;
    let right = digests
        .into_iter()
        .flatten()
        .any(|digest| digest.text == want);
    // A missing file is wrong only if it was there when zan wrote the line,
    // and then the digest differs.
    let mut bad = report.bad.into_iter();
    if right {
        return Ok(bad
            .find(|bad| bad.kind != verify::BadKind::Missing)
            .map(|bad| bad.path));
    }
    Ok(Some(bad.next().map_or(trace, |bad| bad.path)))
}

/// The digest of `module` in the package at `dir`. `None` if zan cannot
/// read the trace, or if the trace has no hashes of the outputs.
fn read(dir: &Path, module: &Module) -> Option<Digest> {
    let json = unpack::read_trace(&dir.join(trace_path(module)))?;
    let dep_hash = unpack::dep_hash(&json)?;
    let mut outputs = zan_trace::output_artifacts(json.get("outputs")?).ok()??;
    outputs.retain(|(_, artifact)| is_there(dir, module, artifact));
    Some(Digest::new(dep_hash, &outputs))
}

/// The trace of `module`, relative to its package.
fn trace_path(module: &Module) -> PathBuf {
    Path::new(LIB_DIR).join(module_path(&module.name, "trace"))
}

/// The file of `artifact` is in one of the places of a build file.
fn is_there(dir: &Path, module: &Module, artifact: &Artifact) -> bool {
    let name = module_path(&module.name, &artifact.ext);
    [LIB_DIR, verify::IR_DIR]
        .iter()
        .any(|place| dir.join(place).join(&name).is_file())
}
