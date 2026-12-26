//! What `lake build` does with one module whose input hash is known:
//! Lake's `fetchCore`.
//!
//! The sources are `Module.recBuildElabArts` (v4.36 and later) and
//! `Module.recBuildLean` (v4.32 to v4.35), with `fetchCore`,
//! `fetchFromCache?`, `Module.checkArtifactsExist`,
//! `Module.computeArtifacts` and `resolveModuleOutputs`, in
//! `src/lake/Lake/Build/Module.lean`, and
//! `readTraceFile`, `fetchFileHash`, `getArtifacts?` and `resolveArtifact`
//! in `src/lake/Lake/Build/Common.lean`, of each tag from v4.32.0 to
//! v4.38.0-rc2 in [`Epoch::tested_tags`]. The rules are the same in each
//! tag, except where this text says so.
//!
//! # The rules
//!
//! 1. The module is up to date if the `depHash` of its trace is the input
//!    hash and the artifacts are there: the `.olean` and `.ilean` files,
//!    the `.c` file, and for a module file the `.olean.server`,
//!    `.olean.private` and `.ir` files, and from v4.36 the `.ir.sig` file.
//!    An `.ltar` archive in the IR directory also counts as "there".
//! 2. Up to date, but an artifact is missing: Lake unpacks the `.ltar`
//!    archive of the build directory.
//! 3. Not up to date: if the package can read Lake's artifact cache, Lake
//!    looks for the outputs of the input hash. First it takes the
//!    `outputs` of the trace, if the `depHash` of the trace is the input
//!    hash. Then it reads `outputs/<scope>/<input hash>.json` in the
//!    cache. The outputs must name each artifact, and each artifact must
//!    be in `artifacts/` of the cache. Else Lake builds the module.
//! 4. An outputs value with an `.ltar` archive (`l`) restores from the
//!    other artifacts if they are all in the cache, and else unpacks the
//!    archive, if it is in the cache.
//! 5. A cache file that names a cache service (`service`) downloads an
//!    artifact that is not in the cache. zan does not use the network, so
//!    this is unknown.
//! 6. A package that can write to the cache (`enableArtifactCache = true`)
//!    looks in the cache first (rule 3), then checks rule 1. If the cache
//!    has the artifacts, Lake uses them from there. Of the files that are
//!    not in the build directory, it copies there only the `.ilean` file
//!    (`Module.restoreNeededArtifacts`), or each file if the package has
//!    `restoreAllArtifacts = true`. So a module with a missing `.olean`
//!    file can be up to date.
//!
//! # The hashes that the importers get
//!
//! The trace of an importer takes the hashes of the artifacts of each
//! import. They are not the `outputs` of the trace of the import:
//!
//! - Up to date: Lake reads `<file>.hash` (`fetchFileHash`). If the file
//!   is not there or `Hash.load?` cannot read it, Lake hashes the bytes of
//!   the artifact (`Hash.ofByteArray`, binary, also for `.c` and `.ir`) and
//!   writes the `.hash` file. zan does the same, and writes nothing. A
//!   `.hash` file that does not match the trace is used all the same, so
//!   the importers then build. `--rehash` makes Lake ignore the `.hash`
//!   files; `zan plan` models `lake build` without it.
//! - Up to date, and the package writes to the cache: Lake hashes the
//!   bytes of each artifact (`cacheOutputArtifacts`) and does not read the
//!   `.hash` files.
//! - Restored from the cache: the hashes of the outputs that Lake found.
//! - Unpacked from an archive or built: zan does not know the hashes, so
//!   the importers may build.
//!
//! zan hashes only the files that the importers take: the `.olean` file,
//! and for a module file also the `.olean.server`, `.olean.private`,
//! `.ir.sig` and `.ir` files. zan assumes a toolchain without the LLVM
//! back end, so there are no `.bc` files.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use zan_hash::Hash;
use zan_imports::Name;

use crate::ahead::Files;
use crate::epoch::Epoch;
use crate::file::{TraceFile, parse_hash, read_hash_file};
use crate::import::ModuleArtifacts;
use crate::module::Unknown;
use crate::probe;
use crate::workspace::{Copies, Package, module_path};

/// What `lake build` does with a module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// The trace is up to date and the artifacts are there. Lake only
    /// replays the log.
    UpToDate,
    /// Lake restores the artifacts. It does not build the module.
    Restores(Restore),
    /// Lake builds the module. The value says why.
    Builds(String),
    /// zan cannot compute the trace before these imports have their
    /// artifacts. Lake builds the module if one of them gets other
    /// artifacts. Each import builds, unpacks an archive, or may build.
    ///
    /// If an input of the module itself changed, such as its source, its
    /// options or the toolchain, the module builds, whatever the imports
    /// get. It only may build if Lake's artifact cache has outputs of its
    /// package, because Lake can then restore it.
    MayBuild(Vec<Name>),
    /// The input hash that zan computes does not give the saved
    /// `depHash`, and only the job of a custom target that zan computes
    /// can explain it (see [`crate::KnownDep`]): a file of the target
    /// changed, and Lake builds the module, or zan computes the job
    /// wrongly. The value says why. This is an error of zan until a test
    /// expects it.
    Mismatch(String),
    /// zan does not know what Lake does. Ask Lake.
    Unknown(Unknown),
}

/// Where Lake restores the artifacts of a module from, and the verb of
/// the job line that Lake then prints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Restore {
    /// Lake unpacks this `.ltar` archive: the archive in the build
    /// directory, or one in Lake's artifact cache. zan does not read the
    /// archive, so the importers may build.
    Archive(PathBuf, Shown),
    /// Lake takes the artifacts from its artifact cache. The value is the
    /// file that names them: the `.trace` file of the module or an outputs
    /// file of the cache.
    Cache(PathBuf, Shown),
}

impl Restore {
    /// The verb of the job line of the module.
    #[must_use]
    pub fn shown(&self) -> Shown {
        match self {
            Restore::Archive(_, shown) | Restore::Cache(_, shown) => *shown,
        }
    }
}

/// The verb of the job line of a restored module in the output of
/// `lake build -v` (`JobAction` in `Build/Job/Basic.lean`).
///
/// - An archive in the build directory: `replayIfUpToDate'` sets
///   `.replay`, and `unpackLtar` does not change it.
/// - An archive in the cache: `fetchFromCache?` sets `.unpack`.
/// - Artifacts in the cache: `replayCachedIfUpToDate` sets `.replay` if
///   the `depHash` of the trace is the input hash and the trace is not a
///   synthetic trace with an empty log, and else `.reuse`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    /// `Replayed`.
    Replayed,
    /// `Reused`.
    Reused,
    /// `Unpacked`.
    Unpacked,
}

impl Shown {
    /// The verb, as Lake prints it.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Shown::Replayed => "Replayed",
            Shown::Reused => "Reused",
            Shown::Unpacked => "Unpacked",
        }
    }
}

/// The trace file of a module, as Lake's `readTraceFile` reads it.
#[derive(Debug)]
pub(crate) enum Saved {
    /// There is no trace file.
    Missing,
    /// The trace file is not valid. Lake warns and builds.
    Invalid(String),
    /// The trace file.
    Ok(TraceFile),
}

impl Saved {
    /// Read the trace file at `path`. A trace that is there but cannot be
    /// read, such as a directory, is a Lake error, not a missing trace.
    pub(crate) fn read(path: &Path) -> Result<Saved, Unknown> {
        match probe::read(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Saved::Missing),
            Err(e) => Err(Unknown::Trace(format!("{}: {e}", path.display()))),
            Ok(bytes) => Ok(match TraceFile::parse(&bytes) {
                Ok(file) => Saved::Ok(file),
                Err(e) => Saved::Invalid(e.to_string()),
            }),
        }
    }

    pub(crate) fn file(&self) -> Option<&TraceFile> {
        match self {
            Saved::Ok(file) => Some(file),
            Saved::Missing | Saved::Invalid(_) => None,
        }
    }

    /// Why Lake builds the module if the trace is not up to date.
    pub(crate) fn why_not(&self) -> String {
        match self {
            Saved::Missing => "it has no trace".to_owned(),
            Saved::Invalid(e) => format!("Lake cannot read its trace: {e}"),
            Saved::Ok(_) => "its trace differs".to_owned(),
        }
    }
}

/// A module of a package, with the facts that `fetchCore` needs.
pub(crate) struct Item<'a> {
    pub(crate) name: &'a Name,
    pub(crate) is_module: bool,
    pub(crate) pkg: &'a Package,
    pub(crate) epoch: Epoch,
    /// The `.trace` file.
    pub(crate) trace: &'a Path,
}

/// The result of `fetchCore` for one module.
#[derive(Debug)]
pub(crate) struct Fetched {
    pub(crate) action: Action,
    /// The hashes that the importers get, or `None` if they are not known
    /// before Lake runs.
    pub(crate) artifacts: Option<ModuleArtifacts>,
    /// Why the hashes that the importers get are not the `outputs` of the
    /// trace, if they are not.
    pub(crate) note: Option<String>,
}

impl Fetched {
    /// A result with no hashes for the importers.
    pub(crate) fn of(action: Action) -> Fetched {
        Fetched {
            action,
            artifacts: None,
            note: None,
        }
    }
}

/// Follow `fetchCore` for a module with a known input hash. `differs` says
/// why the trace is not the same, for the reason of a build.
pub(crate) fn fetch(
    m: &Item<'_>,
    cache: &Path,
    input_hash: Hash,
    saved: &Saved,
    differs: impl FnOnce() -> String,
) -> Result<Fetched, Unknown> {
    let hash_ok = saved.file().is_some_and(|f| f.dep_hash == input_hash);
    if m.pkg.cache_write
        && let Some(found) = lookup(m, cache, input_hash, saved)?
    {
        return Ok(found.into_fetched(hash_ok && !copies(m), replays(saved, input_hash)));
    }
    let why = if hash_ok {
        match missing(m) {
            None => return up_to_date(m, saved),
            Some(_) if probe::exists(&m.ltar()) => {
                let archive = Restore::Archive(m.ltar(), Shown::Replayed);
                return Ok(Fetched::of(Action::Restores(archive)));
            }
            Some(file) => format!("{} is missing", file.display()),
        }
    } else if saved.file().is_some() {
        differs()
    } else {
        saved.why_not()
    };
    if m.pkg.cache_read
        && !m.pkg.cache_write
        && let Some(found) = lookup(m, cache, input_hash, saved)?
    {
        return Ok(found.into_fetched(false, replays(saved, input_hash)));
    }
    Ok(Fetched::of(Action::Builds(why)))
}

impl Item<'_> {
    fn lib(&self, ext: &str) -> PathBuf {
        module_path(&self.pkg.lib_dir, self.name, Some(ext))
    }

    fn ir(&self, ext: &str) -> PathBuf {
        module_path(&self.pkg.ir_dir, self.name, Some(ext))
    }

    /// `Module.ltarFile`.
    fn ltar(&self) -> PathBuf {
        self.ir("ltar")
    }

    /// The files that [`fetch`] reads for an up-to-date module, and the
    /// paths that it looks for, to read them ahead.
    pub(crate) fn files(&self) -> Files {
        let mut reads = vec![self.trace.to_path_buf()];
        if !self.pkg.cache_write {
            let mut exts = vec!["olean"];
            if self.is_module {
                exts.extend(["olean.server", "olean.private"]);
                if self.epoch.has_ir_sig() {
                    exts.push("ir.sig");
                }
                exts.push("ir");
            }
            reads.extend(exts.into_iter().map(|ext| hash_file(&self.lib(ext))));
        }
        Files {
            reads,
            stats: self.required(),
        }
    }

    /// `Module.checkArtifactsExist`, in the order of v4.36.
    fn required(&self) -> Vec<PathBuf> {
        let mut files = vec![self.lib("olean"), self.lib("ilean")];
        if self.is_module {
            files.push(self.lib("olean.server"));
            files.push(self.lib("olean.private"));
        }
        files.push(self.ir("c"));
        if self.is_module {
            if self.epoch.has_ir_sig() {
                files.push(self.lib("ir.sig"));
            }
            files.push(self.lib("ir"));
        }
        files
    }
}

/// The first artifact of `Module.checkArtifactsExist` that is not there.
fn missing(m: &Item<'_>) -> Option<PathBuf> {
    m.required().into_iter().find(|f| !probe::exists(f))
}

/// Whether Lake copies a file from its artifact cache to the build
/// directory for a module with its artifacts in the cache, if the package
/// writes to the cache.
fn copies(m: &Item<'_>) -> bool {
    match m.pkg.copies {
        Copies::Needed => !probe::exists(&m.lib("ilean")),
        Copies::All => missing(m).is_some(),
    }
}

/// Why the module is not up to date whatever its input hash is: an
/// artifact is missing and there is no `.ltar` archive to unpack.
pub(crate) fn stale(m: &Item<'_>) -> Option<String> {
    let file = missing(m)?;
    (!probe::exists(&m.ltar())).then(|| format!("{} is missing", file.display()))
}

/// An up-to-date module: the hashes come from `fetchFileHash`, or from
/// the bytes if the package writes to the cache.
fn up_to_date(m: &Item<'_>, saved: &Saved) -> Result<Fetched, Unknown> {
    let trust = !m.pkg.cache_write;
    let mut note = None;
    let recorded = saved
        .file()
        .and_then(|f| f.outputs.as_ref())
        .and_then(ModuleArtifacts::from_outputs);
    let mut hash = |ext: &str, disk: Option<Hash>| -> Result<Hash, Unknown> {
        let file = m.lib(ext);
        let (hash, from_hash_file) = file_hash(&file, trust)?;
        if note.is_none() && disk.is_some_and(|d| d != hash) {
            note = Some(if from_hash_file {
                format!(
                    "the .hash file of {} does not match its trace",
                    file.display()
                )
            } else {
                format!("{} does not match its trace", file.display())
            });
        }
        Ok(hash)
    };
    let r = recorded.as_ref();
    let olean = hash("olean", r.map(|a| a.olean))?;
    let mut arts = ModuleArtifacts {
        is_module: m.is_module,
        olean,
        olean_server: None,
        olean_private: None,
        ir: None,
        ir_sig: None,
    };
    if m.is_module {
        arts.olean_server = Some(hash("olean.server", r.and_then(|a| a.olean_server))?);
        arts.olean_private = Some(hash("olean.private", r.and_then(|a| a.olean_private))?);
        if m.epoch.has_ir_sig() {
            arts.ir_sig = Some(hash("ir.sig", r.and_then(|a| a.ir_sig))?);
        }
        arts.ir = Some(hash("ir", r.and_then(|a| a.ir))?);
    }
    Ok(Fetched {
        action: Action::UpToDate,
        artifacts: Some(arts),
        note,
    })
}

/// `fetchFileHash`: the hash in `<file>.hash` if `trust` and Lake can read
/// it, or else the hash of the bytes. The flag says if the hash came from
/// the `.hash` file.
pub(crate) fn file_hash(file: &Path, trust: bool) -> Result<(Hash, bool), Unknown> {
    if trust {
        // `Hash.load?` gives `none` on any error.
        if let Some(hash) = probe::read(&hash_file(file))
            .ok()
            .and_then(|b| read_hash_file(&b))
        {
            return Ok((hash, true));
        }
    }
    let bytes =
        probe::read(file).map_err(|e| Unknown::Artifact(format!("{}: {e}", file.display())))?;
    Ok((Hash::of_bytes(&bytes), false))
}

/// `<file>.hash`.
fn hash_file(file: &Path) -> PathBuf {
    let mut path = file.as_os_str().to_owned();
    path.push(".hash");
    PathBuf::from(path)
}

/// What Lake finds in its artifact cache.
#[derive(Debug)]
enum Found {
    /// All artifacts, from the outputs in this file.
    Artifacts(ModuleArtifacts, PathBuf),
    /// An `.ltar` archive.
    Archive(PathBuf),
}

impl Found {
    fn into_fetched(self, up_to_date: bool, replays: bool) -> Fetched {
        match self {
            Found::Artifacts(arts, from) => Fetched {
                action: if up_to_date {
                    Action::UpToDate
                } else {
                    let shown = if replays {
                        Shown::Replayed
                    } else {
                        Shown::Reused
                    };
                    Action::Restores(Restore::Cache(from, shown))
                },
                artifacts: Some(arts),
                note: None,
            },
            Found::Archive(path) => {
                Fetched::of(Action::Restores(Restore::Archive(path, Shown::Unpacked)))
            }
        }
    }
}

/// `replayCachedIfUpToDate`: whether Lake replays the trace (`true`) or
/// reuses the cache (`false`).
fn replays(saved: &Saved, input_hash: Hash) -> bool {
    saved.file().is_some_and(|f| {
        let empty_log = f.log.is_null() || f.log.as_array().is_some_and(Vec::is_empty);
        f.dep_hash == input_hash && !(f.synthetic && empty_log)
    })
}

/// Why Lake cannot take the outputs from the cache.
enum Miss {
    /// Lake goes on as if the cache had no outputs.
    Absent,
    /// zan does not know.
    Unknown(Unknown),
}

/// [`search`] for the outputs of a module.
fn lookup(
    m: &Item<'_>,
    cache: &Path,
    input_hash: Hash,
    saved: &Saved,
) -> Result<Option<Found>, Unknown> {
    let of = |data: &Value, service| resolve_outputs(m.epoch, cache, data, service);
    let hit = search((cache, m.pkg, m.trace), input_hash, saved, of)?;
    Ok(hit.map(|(arts, from)| found(arts, &from)))
}

/// `getArtifacts?`: the outputs of the trace, then the outputs file of
/// the cache. `resolve` finds the artifacts of an outputs value in the
/// cache; the flag says whether a cache service is named. The path is the
/// file with the outputs.
fn search<T>(
    (cache, pkg, trace): (&Path, &Package, &Path),
    input_hash: Hash,
    saved: &Saved,
    resolve: impl Fn(&Value, bool) -> Result<Option<T>, Miss>,
) -> Result<Option<(T, PathBuf)>, Unknown> {
    if let Some(out) = saved
        .file()
        .filter(|f| f.dep_hash == input_hash)
        .and_then(|f| f.outputs.as_ref())
    {
        match resolve(out, false) {
            Ok(Some(arts)) => return Ok(Some((arts, trace.to_path_buf()))),
            Ok(None) | Err(Miss::Absent) => {}
            Err(Miss::Unknown(why)) => return Err(why),
        }
    }
    let file = cache
        .join("outputs")
        .join(pkg.name.to_string_unescaped())
        .join(format!("{input_hash}.json"));
    let bytes = match probe::read(&file) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Unknown::Artifact(format!("{}: {e}", file.display()))),
    };
    // Lake logs an outputs file that it cannot read and builds.
    let Ok(json) = serde_json::from_slice::<Value>(&bytes) else {
        return Ok(None);
    };
    let Some((data, service)) = cache_output(&json) else {
        return Ok(None);
    };
    match resolve(data, service) {
        Ok(Some(arts)) => Ok(Some((arts, file))),
        Ok(None) | Err(Miss::Absent) => Ok(None),
        Err(Miss::Unknown(why)) => Err(why),
    }
}

/// The hash of a file with one artifact, such as an object file, in the
/// cache: its outputs value is the name of the artifact.
pub(crate) fn one_in_cache(
    at: (&Path, &Package, &Path),
    input_hash: Hash,
    saved: &Saved,
) -> Result<Option<Hash>, Unknown> {
    let of = |data: &Value, service| {
        let Some(descr) = data.as_str().and_then(descr) else {
            return Ok(None);
        };
        resolve(at.0, &descr, service)?;
        Ok(Some(descr.0))
    };
    Ok(search(at, input_hash, saved, of)?.map(|(hash, _)| hash))
}

/// The hash of the `.c` file of a module that has its artifacts in the
/// cache. `None` if the cache has only an `.ltar` archive, or nothing.
pub(crate) fn c_in_cache(
    m: &Item<'_>,
    cache: &Path,
    input_hash: Hash,
    saved: &Saved,
) -> Result<Option<Hash>, Unknown> {
    let of = |data: &Value, service| {
        let Some(d) = Descrs::parse(m.epoch, data) else {
            return Ok(None);
        };
        d.all()
            .try_for_each(|a| resolve(cache, a, service).map(drop))?;
        Ok(d.c.map(|(hash, _)| hash))
    };
    let hit = search((cache, m.pkg, m.trace), input_hash, saved, of)?;
    Ok(hit.map(|(hash, _)| hash))
}

fn found(arts: Resolved, from: &Path) -> Found {
    match arts {
        Resolved::Artifacts(arts) => Found::Artifacts(arts, from.to_path_buf()),
        Resolved::Archive(path) => Found::Archive(path),
    }
}

/// `CacheOutput.fromJson?`: the data, and whether a cache service is
/// named. `None` if Lake cannot read it.
fn cache_output(json: &Value) -> Option<(&Value, bool)> {
    match json {
        Value::Object(obj) if obj.contains_key("schemaVersion") => {
            let data = obj.get("data")?;
            let service = match obj.get("service") {
                None | Some(Value::Null) => false,
                Some(Value::String(_)) => true,
                Some(_) => return None,
            };
            for key in ["repo", "scope"] {
                if !matches!(obj.get(key), None | Some(Value::Null | Value::String(_))) {
                    return None;
                }
            }
            Some((data, service))
        }
        _ => Some((json, false)),
    }
}

/// The outputs that Lake resolved.
enum Resolved {
    Artifacts(ModuleArtifacts),
    Archive(PathBuf),
}

/// `resolveModuleOutputs`. `Ok(None)` if Lake cannot read the outputs.
fn resolve_outputs(
    epoch: Epoch,
    cache: &Path,
    data: &Value,
    service: bool,
) -> Result<Option<Resolved>, Miss> {
    if let Value::String(s) = data {
        let Some(descr) = descr(s) else {
            return Ok(None);
        };
        return Ok(Some(Resolved::Archive(resolve(cache, &descr, service)?)));
    }
    let Some(d) = Descrs::parse(epoch, data) else {
        return Ok(None);
    };
    let all = d
        .all()
        .try_for_each(|a| resolve(cache, a, service).map(drop));
    match (all, &d.ltar) {
        (Ok(()), _) => Ok(Some(Resolved::Artifacts(d.artifacts()))),
        (Err(Miss::Absent), Some(ltar)) => {
            Ok(Some(Resolved::Archive(resolve(cache, ltar, service)?)))
        }
        (Err(miss), _) => Err(miss),
    }
}

/// `resolveArtifact`: the path of an artifact in the cache.
fn resolve(cache: &Path, descr: &(Hash, String), service: bool) -> Result<PathBuf, Miss> {
    let (hash, ext) = descr;
    let name = if ext.is_empty() {
        hash.to_string()
    } else {
        format!("{hash}.{ext}")
    };
    let path = cache.join("artifacts").join(name);
    match probe::look(&path) {
        Ok(()) => Ok(path),
        Err(e) if e.kind() == ErrorKind::NotFound && service => Err(Miss::Unknown(
            Unknown::CacheService(path.display().to_string()),
        )),
        Err(e) if e.kind() == ErrorKind::NotFound => Err(Miss::Absent),
        Err(e) => Err(Miss::Unknown(Unknown::Artifact(format!(
            "{}: {e}",
            path.display()
        )))),
    }
}

/// `ArtifactDescr.ofFilePath?`: a hash, then the extension after the
/// first dot, if there is one.
fn descr(s: &str) -> Option<(Hash, String)> {
    match s.split_once('.') {
        Some((hash, ext)) => Some((parse_hash(hash)?, ext.to_owned())),
        None => Some((parse_hash(s)?, String::new())),
    }
}

/// `ModuleOutputDescrs`.
struct Descrs {
    is_module: bool,
    olean: Vec<(Hash, String)>,
    ilean: (Hash, String),
    ir_sig: Option<(Hash, String)>,
    ir: Option<(Hash, String)>,
    c: Option<(Hash, String)>,
    ltar: Option<(Hash, String)>,
}

impl Descrs {
    /// `ModuleOutputDescrs.fromJson?`. v4.32 has no `rs`, and before v4.36
    /// `c` must be there.
    fn parse(epoch: Epoch, data: &Value) -> Option<Descrs> {
        let obj = data.as_object()?;
        let olean = obj
            .get("o")?
            .as_array()?
            .iter()
            .map(|v| descr(v.as_str()?))
            .collect::<Option<Vec<_>>>()?;
        if olean.is_empty() {
            return None;
        }
        let is_module = match obj.get("m") {
            None | Some(Value::Null) => olean.len() > 1,
            Some(v) => v.as_bool()?,
        };
        let c = optional(obj, "c").ok()?;
        if c.is_none() && !epoch.c_is_optional() {
            return None;
        }
        Some(Descrs {
            is_module,
            ilean: optional(obj, "i").ok()??,
            ir_sig: if epoch.has_ir_sig() {
                optional(obj, "rs").ok()?
            } else {
                None
            },
            ir: optional(obj, "r").ok()?,
            c,
            ltar: optional(obj, "l").ok()?,
            olean,
        })
    }

    /// The artifacts that `ModuleOutputDescrs.resolve` resolves: the
    /// first three `o`, then `rs`, `r`, `i`, `c` and `l`.
    fn all(&self) -> impl Iterator<Item = &(Hash, String)> {
        self.olean
            .iter()
            .take(3)
            .chain(&self.ir_sig)
            .chain(&self.ir)
            .chain(std::iter::once(&self.ilean))
            .chain(&self.c)
            .chain(&self.ltar)
    }

    fn artifacts(&self) -> ModuleArtifacts {
        ModuleArtifacts {
            is_module: self.is_module,
            olean: self.olean[0].0,
            olean_server: self.olean.get(1).map(|d| d.0),
            olean_private: self.olean.get(2).map(|d| d.0),
            ir: self.ir.as_ref().map(|d| d.0),
            ir_sig: self.ir_sig.as_ref().map(|d| d.0),
        }
    }
}

/// A value that Lake cannot read.
struct Unreadable;

/// `JsonObject.get?` of an artifact: `Ok(None)` if it is not there or
/// `null`.
fn optional(obj: &Map<String, Value>, key: &str) -> Result<Option<(Hash, String)>, Unreadable> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_str().and_then(descr).map(Some).ok_or(Unreadable),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_descr_is_a_hash_and_the_rest_after_the_first_dot() {
        let h = "0123456789abcdef";
        assert_eq!(
            descr(&format!("{h}.olean.server")),
            Some((Hash(0x0123_4567_89ab_cdef), "olean.server".to_owned()))
        );
        assert_eq!(descr(h), Some((Hash(0x0123_4567_89ab_cdef), String::new())));
        assert_eq!(descr("0123456789ABCDEF.olean"), None);
        assert_eq!(descr("123.olean"), None);
    }

    #[test]
    fn module_outputs_read_as_in_lake() {
        let h = |n: u64| format!("{n:016x}");
        let data = serde_json::json!({
            "o": [format!("{}.olean", h(1)), format!("{}.olean.server", h(2)),
                  format!("{}.olean.private", h(3))],
            "i": format!("{}.ilean", h(4)),
            "rs": format!("{}.ir.sig", h(5)),
            "r": format!("{}.ir", h(6)),
            "c": format!("{}.c", h(7)),
        });
        let d = Descrs::parse(Epoch::V4_36, &data).unwrap_or_else(|| panic!("not read"));
        assert!(d.is_module);
        assert_eq!(d.all().count(), 7);
        let arts = d.artifacts();
        assert_eq!(arts.olean_private, Some(Hash(3)));
        assert_eq!(arts.ir_sig, Some(Hash(5)));
        // v4.32 has no `.ir.sig` and needs `c`.
        let d = Descrs::parse(Epoch::V4_32, &data).unwrap_or_else(|| panic!("not read"));
        assert_eq!(d.ir_sig, None);
        let mut no_c = data.clone();
        if let Some(o) = no_c.as_object_mut() {
            o.remove("c");
        }
        assert!(Descrs::parse(Epoch::V4_32, &no_c).is_none());
        // v4.33 to v4.35 read `rs`, but still need `c`.
        let d = Descrs::parse(Epoch::V4_33, &data).unwrap_or_else(|| panic!("not read"));
        assert_eq!(d.ir_sig, Some((Hash(5), "ir.sig".to_owned())));
        assert!(Descrs::parse(Epoch::V4_33, &no_c).is_none());
        assert!(Descrs::parse(Epoch::V4_36, &no_c).is_some());
        // No `o`, an empty `o`, or no `i`: Lake cannot read it.
        for key in ["o", "i"] {
            let mut bad = data.clone();
            if let Some(o) = bad.as_object_mut() {
                o.remove(key);
            }
            assert!(Descrs::parse(Epoch::V4_36, &bad).is_none(), "{key}");
        }
        let one =
            serde_json::json!({"o": [format!("{}.olean", h(1))], "i": format!("{}.ilean", h(4))});
        let d = Descrs::parse(Epoch::V4_36, &one).unwrap_or_else(|| panic!("not read"));
        assert!(!d.is_module);
    }

    #[test]
    fn a_cache_output_has_data_or_is_data() {
        let new = serde_json::json!({"schemaVersion": "2026-02-25", "service": "s",
                                     "scope": "x/y", "data": "a"});
        assert_eq!(cache_output(&new), Some((&Value::from("a"), true)));
        let no_data = serde_json::json!({"schemaVersion": "2026-02-25"});
        assert_eq!(cache_output(&no_data), None);
        let old = serde_json::json!({"o": []});
        assert_eq!(cache_output(&old), Some((&old, false)));
    }

    #[test]
    fn a_hash_file_comes_first_if_lake_can_read_it() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let file = dir.path().join("A.olean");
        fs::write(&file, b"olean").unwrap_or_else(|e| panic!("{e}"));
        let bytes = Hash::of_bytes(b"olean");
        assert_eq!(file_hash(&file, true).ok(), Some((bytes, false)));
        let hash_file = dir.path().join("A.olean.hash");
        fs::write(&hash_file, "00000000000000ff").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(file_hash(&file, true).ok(), Some((Hash(255), true)));
        assert_eq!(file_hash(&file, false).ok(), Some((bytes, false)));
        // 15 digits: Lake cannot read it, so it hashes the bytes.
        fs::write(&hash_file, "0000000000000ff").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(file_hash(&file, true).ok(), Some((bytes, false)));
        assert!(file_hash(&dir.path().join("B.olean"), true).is_err());
    }
}
