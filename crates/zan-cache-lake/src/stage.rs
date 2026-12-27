//! Staging directories, for `zan cache stage` and `zan cache unstage`.
//!
//! A cache producer can build in one job without credentials and upload in
//! another job. The first job copies the artifacts that a mappings file
//! names into a staging directory ([`stage`]). The directory has the
//! mappings file as `outputs.jsonl` and each artifact as `<hash>.<ext>`,
//! as Lake's `lake cache stage` makes it. [`Unstager`] copies the
//! artifacts of such a directory back into a Lake cache and writes the
//! outputs files, as `lake cache unstage` does.
//!
//! A staging directory can come from another job, so zan does not trust
//! it. zan checks the Lake hash of each artifact, does not follow a
//! symbolic link out of the directory, and copies only names with a plain
//! extension (see [`ArtifactDescr::is_plain`]). It writes the outputs files
//! only after each artifact is in place.

use std::fmt;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use zan_errors::Code;
use zan_fs::{AtomicOptions, LinkMode, Linker};
use zan_hash::Hash;
use zan_store::{ObjectId, Store};

use crate::descr::ArtifactDescr;
use crate::error::Error;
use crate::get::{ARTIFACT_LIMIT, REVISION_LIMIT, place};
use crate::layout::LakeCache;
use crate::map::CacheMap;
use crate::profile::LakeCacheProfile;
use crate::service::Scope;

/// The name of the mappings file in a staging directory.
pub const STAGING_OUTPUTS_FILE: &str = "outputs.jsonl";

/// Why zan did not use one file of a staging directory or of the Lake
/// cache.
#[derive(Debug)]
#[non_exhaustive]
pub enum Problem {
    /// The file does not exist.
    Missing,
    /// The bytes do not have the Lake hash in the name.
    Damaged {
        /// The hash in the name.
        expected: Hash,
        /// The hash of the bytes.
        actual: Hash,
    },
    /// The name is a symbolic link to a file outside the staging directory.
    LinkOutside,
    /// The name is not a regular file, for example a directory.
    NotFile,
    /// The file is larger than zan reads.
    TooBig {
        /// The size of the file.
        size: u64,
        /// The largest size that zan reads.
        limit: u64,
    },
    /// A file system operation failed.
    Io {
        /// The operation, for example `read`.
        op: &'static str,
        /// The cause.
        source: io::Error,
    },
}

impl Problem {
    /// The zan error code for this problem.
    pub fn code(&self) -> Code {
        match self {
            Problem::Missing => Code::ArtifactMissing,
            Problem::Damaged { .. } => Code::VerifyFailed,
            Problem::LinkOutside | Problem::NotFile | Problem::TooBig { .. } => Code::UnsafeArchive,
            Problem::Io { source, .. } => Code::of_io(source),
        }
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Problem::Missing => f.write_str("the file does not exist"),
            Problem::Damaged { expected, actual } => write!(
                f,
                "the bytes have the Lake hash {actual}, not {expected}, so the file is damaged"
            ),
            Problem::LinkOutside => {
                f.write_str("the symbolic link points outside the staging directory")
            }
            Problem::NotFile => f.write_str("it is not a regular file"),
            Problem::TooBig { size, limit } => write!(
                f,
                "the file has {size} bytes, and zan reads at most {limit} bytes"
            ),
            Problem::Io { op, source } => write!(f, "failed to {op}: {source}"),
        }
    }
}

/// What [`stage`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Staged {
    /// The number of artifacts that the mappings name.
    pub artifacts: usize,
    /// The number of artifacts that zan copied.
    pub copied: usize,
    /// The number of artifacts that were in the staging directory before.
    pub kept: usize,
    /// The number of bytes that zan copied.
    pub bytes: u64,
}

/// What [`Unstager::unstage`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Unstaged {
    /// The number of artifacts that the mappings name.
    pub artifacts: usize,
    /// The number of artifacts that zan put in the Lake cache.
    pub placed: usize,
    /// The number of artifacts that were in the Lake cache before.
    pub kept: usize,
    /// The number of bytes that zan read from the staging directory.
    pub bytes: u64,
    /// The number of outputs files that zan wrote.
    pub outputs: usize,
    /// The number of outputs files that were there before and stayed.
    pub outputs_kept: usize,
}

/// Where the outputs of an unstaged mappings file came from.
#[derive(Debug, Clone, Copy)]
pub struct OutputsOrigin<'s> {
    /// The name of the package in the Lake cache, Lake's `cacheScope`.
    pub package: &'s str,
    /// The cache service, from `--service`.
    pub service: Option<&'s str>,
    /// The scope on the service. `None` writes no `scope` key, as Lake
    /// before v4.37 does when there is no `--scope`.
    pub scope: Option<&'s Scope>,
}

/// Read a mappings file for [`stage`]. zan reads at most 256 MiB.
pub fn read_mappings(path: &Path) -> Result<String, Error> {
    let bytes = read_limited(path, REVISION_LIMIT).map_err(|problem| match problem {
        Problem::Io { op, source } => Error::Io {
            op,
            path: path.to_path_buf(),
            source,
        },
        problem => Error::BadFile {
            path: path.to_path_buf(),
            problem,
        },
    })?;
    utf8(path, bytes)
}

/// The artifacts that a mappings file names, as Lake's
/// `collectOutputDescrs` finds them. zan also refuses a name whose
/// extension is not plain. `source` is the file name for the messages.
pub fn staged_artifacts(source: &str, map: &CacheMap) -> Result<Vec<ArtifactDescr>, Error> {
    let descrs = map.descriptors().map_err(|messages| Error::BadData {
        source: source.to_owned(),
        messages,
    })?;
    let messages: Vec<String> = descrs
        .iter()
        .filter(|descr| !descr.is_plain())
        .map(|descr| {
            format!("unsupported output: the file extension of `{descr}` is not plain, so zan does not copy it")
        })
        .collect();
    if messages.is_empty() {
        Ok(descrs)
    } else {
        Err(Error::BadData {
            source: source.to_owned(),
            messages,
        })
    }
}

/// Copy the artifacts that a mappings file names from the Lake cache into
/// a staging directory, as `lake cache stage` does.
///
/// `text` is the mappings file and `map` is what [`CacheMap::parse`] read
/// from it. zan writes `text` as `outputs.jsonl` in `dir`, and each
/// artifact as `<hash>.<ext>`. An artifact that is in `dir` already stays,
/// unless `overwrite` is set.
///
/// zan checks the Lake hash of each artifact that it copies. Lake does
/// not.
///
/// # Errors
///
/// A name is not one that Lake accepts or is not plain: zan writes
/// nothing. An artifact is missing or damaged in the Lake cache: zan
/// copies the others and gives [`Error::Staging`].
pub fn stage(
    cache: &LakeCache,
    text: &str,
    map: &CacheMap,
    source: &str,
    dir: &Path,
    overwrite: bool,
) -> Result<Staged, Error> {
    let descrs = staged_artifacts(source, map)?;
    fs::create_dir_all(dir).map_err(Error::io("create directory", dir))?;
    let options = AtomicOptions::new().sync(false).sync_dir(false);
    write_file(&options, &dir.join(STAGING_OUTPUTS_FILE), text.as_bytes())?;
    let mut done = Staged {
        artifacts: descrs.len(),
        ..Staged::default()
    };
    let mut failed = Vec::new();
    for descr in &descrs {
        let dst = dir.join(descr.file_name());
        if !overwrite && dst.exists() {
            done.kept += 1;
            continue;
        }
        let src = cache.artifact_path(descr);
        let bytes = match read_limited(&src, ARTIFACT_LIMIT).and_then(|b| check(descr, b)) {
            Ok(bytes) => bytes,
            Err(problem) => {
                failed.push((src, problem));
                continue;
            }
        };
        write_file(&options, &dst, &bytes)?;
        done.copied += 1;
        done.bytes += bytes.len() as u64;
    }
    if failed.is_empty() {
        Ok(done)
    } else {
        Err(Error::Staging {
            to_staging: true,
            total: descrs.len(),
            failed,
        })
    }
}

/// A staging directory to unstage. zan reads only the files in it, and a
/// symbolic link only if its target is in it too.
#[derive(Debug, Clone)]
pub struct StagingDir {
    dir: PathBuf,
    /// The directory with each symbolic link resolved.
    real: PathBuf,
}

impl StagingDir {
    /// Open the staging directory `dir`.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, Error> {
        let dir = dir.into();
        let real = fs::canonicalize(&dir).map_err(Error::io("open staging directory", &dir))?;
        if !real.is_dir() {
            return Err(Error::BadFile {
                path: dir,
                problem: Problem::Io {
                    op: "open staging directory",
                    source: io::Error::other("it is not a directory"),
                },
            });
        }
        Ok(Self { dir, real })
    }

    /// The directory, as the caller gave it.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The mappings file, `outputs.jsonl`.
    pub fn outputs_path(&self) -> PathBuf {
        self.dir.join(STAGING_OUTPUTS_FILE)
    }

    /// Read the mappings file. zan reads at most 256 MiB.
    pub fn read_outputs(&self) -> Result<String, Error> {
        let path = self.outputs_path();
        let bytes = self
            .read(&path, REVISION_LIMIT)
            .map_err(|problem| Error::BadFile {
                path: path.clone(),
                problem,
            })?;
        utf8(&path, bytes)
    }

    /// Read a file of the directory.
    pub(crate) fn read(&self, path: &Path, limit: u64) -> Result<Vec<u8>, Problem> {
        let meta = match zan_fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(Problem::Missing),
            Err(source) => return Err(Problem::Io { op: "read", source }),
        };
        if meta.file_type().is_symlink() {
            let target = match fs::canonicalize(path) {
                Ok(target) => target,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(Problem::Missing),
                Err(source) => {
                    return Err(Problem::Io {
                        op: "resolve",
                        source,
                    });
                }
            };
            if !target.starts_with(&self.real) {
                return Err(Problem::LinkOutside);
            }
            read_limited(&target, limit)
        } else {
            read_limited(path, limit)
        }
    }
}

/// Copies the artifacts of a staging directory into a Lake cache, as
/// `lake cache unstage` does.
///
/// Each artifact goes into the store of zan, and the Lake cache gets a
/// hard link to the store object where the file system allows it, as
/// `zan cache get` does.
#[derive(Debug)]
pub struct Unstager<'a> {
    store: &'a Store,
    cache: LakeCache,
    profile: LakeCacheProfile,
    linker: Linker,
    overwrite: bool,
}

impl<'a> Unstager<'a> {
    /// An unstager that keeps the files in `store` and puts them in
    /// `cache`.
    pub fn new(store: &'a Store, cache: LakeCache) -> Self {
        Self {
            store,
            cache,
            profile: LakeCacheProfile::default(),
            linker: Linker::new(LinkMode::Hardlink),
            overwrite: false,
        }
    }

    /// Use the file formats of this profile.
    #[must_use]
    pub fn profile(mut self, profile: LakeCacheProfile) -> Self {
        self.profile = profile;
        self
    }

    /// The first mode to try when zan puts a store object in the Lake cache.
    #[must_use]
    pub fn link_mode(mut self, mode: LinkMode) -> Self {
        self.linker = Linker::new(mode);
        self
    }

    /// Replace the artifacts and the outputs files that are in the Lake
    /// cache, as `--force-overwrite` does. Without it, they stay.
    #[must_use]
    pub fn overwrite(mut self, overwrite: bool) -> Self {
        self.overwrite = overwrite;
        self
    }

    /// The Lake cache.
    pub fn cache(&self) -> &LakeCache {
        &self.cache
    }

    /// Copy the artifacts that `map` names from `staging` into the Lake
    /// cache, then write the outputs files of `map` for `origin`.
    ///
    /// An artifact that is in the Lake cache stays and zan does not read
    /// its staged copy, unless overwrite is set. zan checks the Lake hash
    /// of each other artifact before it goes into the Lake cache.
    ///
    /// # Errors
    ///
    /// A name is not one that Lake accepts or is not plain: zan copies
    /// nothing. An artifact is missing, damaged or a link out of the
    /// directory: zan puts the good artifacts in place, writes no outputs
    /// files, and gives [`Error::Staging`].
    pub fn unstage(
        &self,
        staging: &StagingDir,
        map: &CacheMap,
        origin: &OutputsOrigin<'_>,
    ) -> Result<Unstaged, Error> {
        // Check the package name before the first copy.
        self.cache.outputs_path(origin.package, Hash(0))?;
        let source = staging.outputs_path().display().to_string();
        let descrs = staged_artifacts(&source, map)?;
        let mut done = Unstaged {
            artifacts: descrs.len(),
            ..Unstaged::default()
        };
        let mut ready: Vec<(&ArtifactDescr, ObjectId)> = Vec::new();
        let mut failed = Vec::new();
        for descr in &descrs {
            if !self.overwrite && self.cache.artifact_path(descr).exists() {
                done.kept += 1;
                continue;
            }
            let src = staging.dir().join(descr.file_name());
            match staging
                .read(&src, ARTIFACT_LIMIT)
                .and_then(|bytes| check(descr, bytes))
            {
                Ok(bytes) => {
                    let object = self.store.put_bytes(&bytes, descr.is_exec())?;
                    done.bytes += bytes.len() as u64;
                    ready.push((descr, object.id));
                }
                Err(problem) => failed.push((src, problem)),
            }
        }
        self.store.flush()?;
        let artifacts = self.cache.artifacts_dir();
        fs::create_dir_all(&artifacts).map_err(Error::io("create directory", &artifacts))?;
        for (descr, id) in ready {
            if self.overwrite {
                // Lake's artifacts are read-only, so Lake removes the old
                // file first. zan does the same.
                let dst = self.cache.artifact_path(descr);
                match zan_fs::remove_file(&dst) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(Error::io("remove", &dst)(e)),
                }
            }
            place(self.store, &self.linker, &self.cache, descr, &id)?;
            done.placed += 1;
        }
        if !failed.is_empty() {
            return Err(Error::Staging {
                to_staging: false,
                total: descrs.len(),
                failed,
            });
        }
        let (outputs, outputs_kept) = self.cache.write_outputs_with(
            origin.package,
            map,
            origin.service,
            origin.scope,
            self.profile.cache_output_schema,
            self.overwrite,
        )?;
        done.outputs = outputs;
        done.outputs_kept = outputs_kept;
        Ok(done)
    }
}

/// Read a file that must be a regular file of at most `limit` bytes.
pub(crate) fn read_limited(path: &Path, limit: u64) -> Result<Vec<u8>, Problem> {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(Problem::Missing),
        Err(source) => return Err(Problem::Io { op: "read", source }),
    };
    if !meta.is_file() {
        return Err(Problem::NotFile);
    }
    if meta.len() > limit {
        return Err(Problem::TooBig {
            size: meta.len(),
            limit,
        });
    }
    fs::read(path).map_err(|source| Problem::Io { op: "read", source })
}

/// Check the Lake hash of the bytes of an artifact.
pub(crate) fn check(descr: &ArtifactDescr, bytes: Vec<u8>) -> Result<Vec<u8>, Problem> {
    let actual = Hash::of_bytes(&bytes);
    if actual == descr.hash {
        Ok(bytes)
    } else {
        Err(Problem::Damaged {
            expected: descr.hash,
            actual,
        })
    }
}

fn utf8(path: &Path, bytes: Vec<u8>) -> Result<String, Error> {
    String::from_utf8(bytes)
        .map_err(|_| Error::bad_data(path.display().to_string(), "the file is not valid UTF-8"))
}

fn write_file(options: &AtomicOptions, path: &Path, bytes: &[u8]) -> Result<(), Error> {
    let mut file = options.create(path)?;
    file.write_all(bytes).map_err(Error::io("write", path))?;
    file.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCHEMA: &str = "2026-03-17";

    struct Fixture {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        cache: LakeCache,
        store: Store,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let cache = LakeCache::new(root.join("lake-v1"));
        let store = Store::open(root.join("store")).unwrap();
        Fixture {
            _tmp: tmp,
            root,
            cache,
            store,
        }
    }

    fn descr_of(bytes: &[u8], ext: &str) -> ArtifactDescr {
        ArtifactDescr {
            hash: Hash::of_bytes(bytes),
            ext: ext.to_owned(),
        }
    }

    /// Put two artifacts in the Lake cache and give the mappings text.
    fn seed(f: &Fixture) -> (String, ArtifactDescr, ArtifactDescr) {
        let a = descr_of(b"olean bytes", "olean");
        let b = descr_of(b"ilean bytes", "ilean");
        fs::create_dir_all(f.cache.artifacts_dir()).unwrap();
        fs::write(f.cache.artifact_path(&a), b"olean bytes").unwrap();
        fs::write(f.cache.artifact_path(&b), b"ilean bytes").unwrap();
        let text = format!(
            "\"{SCHEMA}\"\n[\"0000000000000001\",{{\"o\":[\"{a}\"],\"i\":\"{b}\",\"m\":true}}]\n"
        );
        (text, a, b)
    }

    fn parse(text: &str) -> CacheMap {
        CacheMap::parse("m.jsonl", text, SCHEMA).unwrap().map
    }

    fn origin(scope: Option<&Scope>) -> OutputsOrigin<'_> {
        OutputsOrigin {
            package: "p",
            service: None,
            scope,
        }
    }

    #[test]
    fn stage_then_unstage_round_trip() {
        let f = fixture();
        let (text, a, b) = seed(&f);
        let map = parse(&text);
        let dir = f.root.join("staging");
        let staged = stage(&f.cache, &text, &map, "m.jsonl", &dir, false).unwrap();
        assert_eq!((staged.artifacts, staged.copied, staged.kept), (2, 2, 0));
        assert_eq!(
            fs::read_to_string(dir.join(STAGING_OUTPUTS_FILE)).unwrap(),
            text
        );
        assert_eq!(fs::read(dir.join(a.file_name())).unwrap(), b"olean bytes");

        // A second stage keeps the files.
        let again = stage(&f.cache, &text, &map, "m.jsonl", &dir, false).unwrap();
        assert_eq!((again.copied, again.kept), (0, 2));

        let other = fixture();
        let staging = StagingDir::open(&dir).unwrap();
        let read = staging.read_outputs().unwrap();
        let unstaged = Unstager::new(&other.store, other.cache.clone())
            .unstage(&staging, &parse(&read), &origin(Some(&Scope::None)))
            .unwrap();
        assert_eq!(
            (unstaged.placed, unstaged.kept, unstaged.outputs),
            (2, 0, 1)
        );
        assert_eq!(
            fs::read(other.cache.artifact_path(&b)).unwrap(),
            b"ilean bytes"
        );
        let outputs = other.cache.outputs_path("p", Hash(1)).unwrap();
        assert!(
            fs::read_to_string(outputs)
                .unwrap()
                .contains("\"scope\": false")
        );
    }

    #[test]
    fn stage_reports_a_missing_or_damaged_artifact() {
        let f = fixture();
        let (text, a, b) = seed(&f);
        fs::remove_file(f.cache.artifact_path(&a)).unwrap();
        fs::write(f.cache.artifact_path(&b), b"changed").unwrap();
        let dir = f.root.join("staging");
        let e = stage(&f.cache, &text, &parse(&text), "m.jsonl", &dir, false).unwrap_err();
        let Error::Staging {
            to_staging: true,
            total: 2,
            failed,
        } = &e
        else {
            panic!("{e:?}");
        };
        let problem = |descr: &ArtifactDescr| {
            let path = f.cache.artifact_path(descr);
            &failed.iter().find(|(p, _)| *p == path).unwrap().1
        };
        assert_eq!(failed.len(), 2, "{failed:?}");
        assert!(matches!(problem(&a), Problem::Missing), "{failed:?}");
        assert!(matches!(problem(&b), Problem::Damaged { .. }), "{failed:?}");
        assert_eq!(e.code(), Code::VerifyFailed);
        // Lake also writes the mappings file first.
        assert!(dir.join(STAGING_OUTPUTS_FILE).exists());
        assert!(!dir.join(b.file_name()).exists());
    }

    #[test]
    fn unstage_refuses_a_damaged_artifact_and_writes_no_outputs() {
        let f = fixture();
        let (text, a, b) = seed(&f);
        let dir = f.root.join("staging");
        stage(&f.cache, &text, &parse(&text), "m.jsonl", &dir, false).unwrap();
        fs::write(dir.join(a.file_name()), b"evil").unwrap();

        let other = fixture();
        let staging = StagingDir::open(&dir).unwrap();
        let e = Unstager::new(&other.store, other.cache.clone())
            .unstage(&staging, &parse(&text), &origin(None))
            .unwrap_err();
        assert_eq!(e.code(), Code::VerifyFailed);
        assert!(e.to_string().contains("1 of 2 artifacts from"), "{e}");
        assert!(!other.cache.artifact_path(&a).exists());
        // The good artifact is in place, as Lake does it.
        assert!(other.cache.artifact_path(&b).exists());
        assert!(!other.cache.dir().join("outputs").exists());
    }

    #[test]
    fn unstage_keeps_what_is_there_unless_overwrite() {
        let f = fixture();
        let (text, a, _) = seed(&f);
        let dir = f.root.join("staging");
        stage(&f.cache, &text, &parse(&text), "m.jsonl", &dir, false).unwrap();
        let staging = StagingDir::open(&dir).unwrap();
        let unstager = Unstager::new(&f.store, f.cache.clone());
        let kept = unstager
            .unstage(&staging, &parse(&text), &origin(None))
            .unwrap();
        assert_eq!((kept.placed, kept.kept, kept.outputs), (0, 2, 1));
        // A damaged staged copy of an artifact that is in the cache is not
        // read, as in Lake. With overwrite it is read and refused.
        fs::write(dir.join(a.file_name()), b"evil").unwrap();
        unstager
            .unstage(&staging, &parse(&text), &origin(None))
            .unwrap();
        let e = Unstager::new(&f.store, f.cache.clone())
            .overwrite(true)
            .unstage(&staging, &parse(&text), &origin(None))
            .unwrap_err();
        assert_eq!(e.code(), Code::VerifyFailed);
        assert_eq!(fs::read(f.cache.artifact_path(&a)).unwrap(), b"olean bytes");
    }

    #[cfg(unix)]
    #[test]
    fn unstage_follows_links_only_inside_the_directory() {
        use std::os::unix::fs::symlink;

        let f = fixture();
        let (text, a, b) = seed(&f);
        let dir = f.root.join("staging");
        stage(&f.cache, &text, &parse(&text), "m.jsonl", &dir, false).unwrap();
        // `a` links to a file in the directory: fine.
        fs::rename(dir.join(a.file_name()), dir.join("inner")).unwrap();
        symlink(dir.join("inner"), dir.join(a.file_name())).unwrap();
        // `b` links out of the directory, to a file with the right bytes.
        fs::write(f.root.join("outside"), b"ilean bytes").unwrap();
        fs::remove_file(dir.join(b.file_name())).unwrap();
        symlink(f.root.join("outside"), dir.join(b.file_name())).unwrap();

        let other = fixture();
        let staging = StagingDir::open(&dir).unwrap();
        let e = Unstager::new(&other.store, other.cache.clone())
            .unstage(&staging, &parse(&text), &origin(None))
            .unwrap_err();
        let Error::Staging { failed, .. } = &e else {
            panic!("{e:?}");
        };
        assert_eq!(failed.len(), 1);
        assert!(matches!(failed[0].1, Problem::LinkOutside), "{failed:?}");
        assert!(other.cache.artifact_path(&a).exists());
        assert!(!other.cache.artifact_path(&b).exists());

        // The mappings file is checked the same way.
        fs::rename(dir.join(STAGING_OUTPUTS_FILE), f.root.join("m.jsonl")).unwrap();
        symlink(f.root.join("m.jsonl"), dir.join(STAGING_OUTPUTS_FILE)).unwrap();
        let e = staging.read_outputs().unwrap_err();
        assert!(
            matches!(
                &e,
                Error::BadFile {
                    problem: Problem::LinkOutside,
                    ..
                }
            ),
            "{e:?}"
        );
    }

    #[test]
    fn names_that_are_not_plain_are_refused_before_any_copy() {
        let f = fixture();
        let hash = Hash::of_bytes(b"x");
        let text =
            format!("\"{SCHEMA}\"\n[\"0000000000000001\",[\"{hash}..olean\",\"{hash}.ok\"]]\n");
        let dir = f.root.join("staging");
        let e = stage(&f.cache, &text, &parse(&text), "m.jsonl", &dir, false).unwrap_err();
        assert!(matches!(e, Error::BadData { .. }), "{e:?}");
        assert!(!dir.exists());

        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(STAGING_OUTPUTS_FILE), &text).unwrap();
        fs::write(dir.join(format!("{hash}.ok")), b"x").unwrap();
        let staging = StagingDir::open(&dir).unwrap();
        let e = Unstager::new(&f.store, f.cache.clone())
            .unstage(&staging, &parse(&text), &origin(None))
            .unwrap_err();
        assert!(matches!(e, Error::BadData { .. }), "{e:?}");
        assert!(!f.cache.artifacts_dir().exists());
    }

    #[test]
    fn an_unsafe_package_name_is_refused() {
        let f = fixture();
        let dir = f.root.join("staging");
        fs::create_dir_all(&dir).unwrap();
        let staging = StagingDir::open(&dir).unwrap();
        let e = Unstager::new(&f.store, f.cache.clone())
            .unstage(
                &staging,
                &CacheMap::default(),
                &OutputsOrigin {
                    package: "..",
                    service: None,
                    scope: None,
                },
            )
            .unwrap_err();
        assert!(matches!(e, Error::UnsafeName { .. }), "{e:?}");
    }
}
