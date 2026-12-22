//! Download mappings files and artifacts.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use zan_fs::{LinkMode, Linker};
use zan_hash::Hash;
use zan_http::header::{CONTENT_TYPE, HeaderName, HeaderValue};
use zan_http::{Client, ErrorKind};
use zan_manifest::json::{self, Value};
use zan_store::{ObjectId, Store};

use crate::descr::ArtifactDescr;
use crate::error::Error;
use crate::layout::LakeCache;
use crate::map::{CacheMap, Loaded};
use crate::profile::LakeCacheProfile;
use crate::service::{RESERVOIR_HEADERS, Scope, Service};

/// The largest mappings file that zan reads. Mathlib's file is about 400 KB.
const REVISION_LIMIT: u64 = 256 << 20;
/// The largest artifact that zan downloads.
const ARTIFACT_LIMIT: u64 = 2 << 30;
/// The largest answer to a Reservoir URL request.
const URLS_LIMIT: u64 = 64 << 20;
/// The most hashes in one Reservoir URL request. zan sends fewer if the
/// server answers 413.
const URLS_BATCH: usize = 1000;
/// How many times zan downloads an artifact with the wrong hash.
const ATTEMPTS: u32 = 3;
/// How many revisions zan asks for at the same time.
const REVISION_WINDOW: usize = 8;
/// Lake's `defaultMaxTransfers`.
const DEFAULT_TRANSFERS: usize = 16;

/// Downloads from a Lake cache service into the store of zan and the Lake
/// cache.
#[derive(Debug)]
pub struct Getter<'a> {
    client: &'a Client,
    store: &'a Store,
    cache: LakeCache,
    profile: LakeCacheProfile,
    linker: Linker,
    max_transfers: usize,
    force: bool,
}

/// The mappings file to download: one revision of one package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevisionQuery {
    /// The Git revision, a full commit hash.
    pub rev: String,
    /// The scope on the service.
    pub scope: Scope,
    /// The name of the package in the Lake cache, Lake's `cacheScope`.
    pub package: String,
    /// The platform, for example `x86_64-unknown-linux-gnu`. Empty means
    /// that the outputs do not depend on the platform.
    pub platform: String,
    /// The toolchain, for example `leanprover/lean4:v4.38.0`. Empty means
    /// that the outputs do not depend on the toolchain.
    pub toolchain: String,
}

/// A mappings file that zan found.
#[derive(Debug, Clone)]
pub struct Fetched {
    /// The file in the Lake cache.
    pub path: PathBuf,
    /// The mappings and the warnings.
    pub loaded: Loaded,
    /// Whether zan downloaded the file. It is `false` if the file was in
    /// the Lake cache before.
    pub downloaded: bool,
    /// The store object with the bytes of a downloaded file.
    pub object: Option<ObjectId>,
}

/// What [`Getter::download`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Downloaded {
    /// The number of artifacts in the list.
    pub wanted: usize,
    /// The number of artifacts that were in the Lake cache before.
    pub present: usize,
    /// The number of artifacts that zan put in the Lake cache.
    pub placed: usize,
    /// The number of bytes that zan downloaded.
    pub bytes: u64,
}

/// The artifacts with one hash that are not in the Lake cache.
#[derive(Debug)]
struct Job {
    hash: Hash,
    /// The names to make. There is one or more.
    names: Vec<ArtifactDescr>,
    /// A file in the Lake cache with the same hash, if there is one.
    sibling: Option<PathBuf>,
    url: String,
}

/// A job that is done: the store objects, ready to link.
#[derive(Debug)]
struct Done {
    links: Vec<(ArtifactDescr, ObjectId)>,
    bytes: u64,
}

impl<'a> Getter<'a> {
    /// A getter that downloads with `client`, keeps the files in `store`
    /// and puts them in `cache`. Files are hard links to the store objects
    /// where the file system allows it, else copies.
    pub fn new(client: &'a Client, store: &'a Store, cache: LakeCache) -> Self {
        Self {
            client,
            store,
            cache,
            profile: LakeCacheProfile::default(),
            linker: Linker::new(LinkMode::Hardlink),
            max_transfers: DEFAULT_TRANSFERS,
            force: false,
        }
    }

    /// Use the file formats of this profile.
    #[must_use]
    pub fn profile(mut self, profile: LakeCacheProfile) -> Self {
        self.profile = profile;
        self
    }

    /// Download at most `n` artifacts at the same time. The default is 16,
    /// as in Lake.
    #[must_use]
    pub fn max_transfers(mut self, n: usize) -> Self {
        self.max_transfers = n.max(1);
        self
    }

    /// Download the files again, also if they are in the Lake cache, as
    /// `lake cache get --force-download` does.
    #[must_use]
    pub fn force(mut self, force: bool) -> Self {
        self.force = force;
        self
    }

    /// The first mode to try when zan puts a store object in the Lake cache.
    #[must_use]
    pub fn link_mode(mut self, mode: LinkMode) -> Self {
        self.linker = Linker::new(mode);
        self
    }

    /// The Lake cache.
    pub fn cache(&self) -> &LakeCache {
        &self.cache
    }

    /// Get the mappings file of one revision, as Lake's
    /// `downloadRevisionOutputs?` does. A file that is in the Lake cache is
    /// used without a request. The result is `None` if the service answers
    /// 404, because it has no outputs for this revision.
    ///
    /// zan keeps a downloaded file in the store and writes a copy to
    /// `revisions/<package>/<rev>.jsonl`.
    pub fn fetch_revision(
        &self,
        service: &Service,
        query: &RevisionQuery,
    ) -> Result<Option<Fetched>, Error> {
        let path = self.cache.revision_path(&query.package, &query.rev)?;
        let shown = path.display().to_string();
        if !self.force {
            match fs::read(&path) {
                Ok(bytes) => {
                    let text = utf8(&shown, bytes)?;
                    let loaded = CacheMap::parse(&shown, &text, self.profile.cache_map_schema)?;
                    return Ok(Some(Fetched {
                        path,
                        loaded,
                        downloaded: false,
                        object: None,
                    }));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(Error::io("read", &path)(e)),
            }
        }
        let url = service.revision_url(&query.rev, &query.scope, &query.platform, &query.toolchain);
        let mut request = self.client.get(&url).limit(REVISION_LIMIT);
        if service.is_reservoir() {
            request = reservoir_headers(request);
        }
        let bytes = match request.bytes() {
            Ok(bytes) => bytes,
            Err(e) if *e.kind() == ErrorKind::NotFound(404) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let text = utf8(&url, bytes)?;
        let text = text.trim_ascii();
        let object = self.store.put_bytes(text.as_bytes(), false)?;
        self.store.flush()?;
        let parent = path.parent().unwrap_or(self.cache.dir());
        fs::create_dir_all(parent).map_err(Error::io("create directory", parent))?;
        zan_fs::write_atomic(&path, text.as_bytes())?;
        let loaded = CacheMap::parse(&shown, text, self.profile.cache_map_schema)?;
        Ok(Some(Fetched {
            path,
            loaded,
            downloaded: true,
            object: Some(object.id),
        }))
    }

    /// Get the mappings file of the first revision in `queries` that the
    /// service has. zan asks for 8 revisions at the same time, but the
    /// order of `queries` decides. Returns the index of the query and the
    /// file.
    ///
    /// An error for a revision stops the search if no earlier revision
    /// has a file.
    pub fn fetch_first(
        &self,
        service: &Service,
        queries: &[RevisionQuery],
    ) -> Result<Option<(usize, Fetched)>, Error> {
        for (window, chunk) in queries.chunks(REVISION_WINDOW).enumerate() {
            let results: Vec<_> = thread::scope(|s| {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|query| s.spawn(move || self.fetch_revision(service, query)))
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
                    .collect()
            });
            for (i, result) in results.into_iter().enumerate() {
                if let Some(fetched) = result? {
                    return Ok(Some((window * REVISION_WINDOW + i, fetched)));
                }
            }
        }
        Ok(None)
    }

    /// Write the outputs files of `map` for `package`, as Lake's
    /// `Cache.writeMap` does. `scope` is the scope of the artifacts on the
    /// service. Returns the number of files.
    pub fn write_outputs(
        &self,
        service: &Service,
        package: &str,
        scope: &Scope,
        map: &CacheMap,
    ) -> Result<usize, Error> {
        self.cache.write_outputs(
            package,
            map,
            service.name.as_deref(),
            scope,
            self.profile.cache_output_schema,
        )
    }

    /// Download the artifacts that are not in the Lake cache, as Lake's
    /// `downloadArtifacts` does.
    ///
    /// zan checks the Lake hash of each download before it keeps the
    /// bytes. A file with the wrong hash is downloaded again, up to 3
    /// times. Each good artifact goes into the store and then into the
    /// Lake cache. An executable artifact is an executable store object.
    ///
    /// If some artifacts fail, the others are still put in place, and the
    /// result is [`Error::Downloads`].
    pub fn download(
        &self,
        service: &Service,
        scope: &Scope,
        descrs: &[ArtifactDescr],
    ) -> Result<Downloaded, Error> {
        let mut summary = Downloaded {
            wanted: descrs.len(),
            ..Downloaded::default()
        };
        let mut groups: BTreeMap<Hash, (Vec<ArtifactDescr>, Option<PathBuf>)> = BTreeMap::new();
        for descr in descrs {
            let path = self.cache.artifact_path(descr);
            let group = groups.entry(descr.hash).or_default();
            if self.force {
                match fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(Error::io("remove", &path)(e)),
                }
                group.0.push(descr.clone());
            } else if path.exists() {
                summary.present += 1;
                group.1.get_or_insert(path);
            } else {
                group.0.push(descr.clone());
            }
        }
        let mut jobs: Vec<Job> = groups
            .into_iter()
            .filter(|(_, (names, _))| !names.is_empty())
            .map(|(hash, (names, sibling))| Job {
                hash,
                names,
                sibling,
                url: service.artifact_url(hash, scope),
            })
            .collect();
        if jobs.is_empty() {
            return Ok(summary);
        }
        if let Some(endpoint) = service.artifact_urls_endpoint(scope) {
            let hashes: Vec<Hash> = jobs
                .iter()
                .filter(|job| job.sibling.is_none())
                .map(|job| job.hash)
                .collect();
            let mut urls = self.resolve_urls(&endpoint, &hashes)?.into_iter();
            for job in jobs.iter_mut().filter(|job| job.sibling.is_none()) {
                if let Some(url) = urls.next() {
                    job.url = url;
                }
            }
        }

        let next = AtomicUsize::new(0);
        let results = Mutex::new(Vec::with_capacity(jobs.len()));
        let threads = self.max_transfers.min(jobs.len()).max(1);
        thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(job) = jobs.get(i) else { break };
                        let result = self.run(job);
                        results
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push((i, result));
                    }
                });
            }
        });
        let mut results = results
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        results.sort_by_key(|(i, _)| *i);

        // The objects must be on disk before the Lake cache points to them.
        self.store.flush()?;
        fs::create_dir_all(self.cache.artifacts_dir())
            .map_err(Error::io("create directory", self.cache.artifacts_dir()))?;
        let mut failed = Vec::new();
        for (i, result) in results {
            match result {
                Ok(done) => {
                    summary.bytes += done.bytes;
                    for (descr, id) in done.links {
                        match self.place(&descr, &id) {
                            Ok(()) => summary.placed += 1,
                            Err(e) => failed.push((descr, e)),
                        }
                    }
                }
                Err(e) => failed.push((jobs[i].names[0].clone(), e)),
            }
        }
        if failed.is_empty() {
            Ok(summary)
        } else {
            Err(Error::Downloads {
                total: jobs.iter().map(|job| job.names.len()).sum(),
                failed,
            })
        }
    }

    /// Get the bytes of one hash and add them to the store.
    fn run(&self, job: &Job) -> Result<Done, Error> {
        let mut bytes_read = 0;
        let local = job.sibling.as_ref().and_then(|path| {
            fs::read(path)
                .ok()
                .filter(|bytes| Hash::of_bytes(bytes) == job.hash)
        });
        let bytes = if let Some(bytes) = local {
            bytes
        } else {
            let bytes = self.fetch_artifact(&job.url, job.hash)?;
            bytes_read = bytes.len() as u64;
            bytes
        };
        let mut links = Vec::with_capacity(job.names.len());
        for descr in &job.names {
            let object = self.store.put_bytes(&bytes, descr.is_exec())?;
            links.push((descr.clone(), object.id));
        }
        Ok(Done {
            links,
            bytes: bytes_read,
        })
    }

    /// Download one artifact and check its Lake hash.
    fn fetch_artifact(&self, url: &str, hash: Hash) -> Result<Vec<u8>, Error> {
        let mut attempt = 1;
        loop {
            let bytes = self.client.get(url).limit(ARTIFACT_LIMIT).bytes()?;
            let actual = Hash::of_bytes(&bytes);
            if actual == hash {
                return Ok(bytes);
            }
            if attempt >= ATTEMPTS {
                return Err(Error::Mismatch {
                    url: strip_query(url).to_owned(),
                    expected: hash,
                    actual,
                });
            }
            attempt += 1;
        }
    }

    /// Put a store object at its name in the Lake cache.
    ///
    /// On macOS a program or a library that dyld loads is a clone or a
    /// copy, never a hard link, as in a toolchain (see
    /// [`zan_store::Store::adopt`]).
    fn place(&self, descr: &ArtifactDescr, id: &ObjectId) -> Result<(), Error> {
        let src = self.store.object_path(id, descr.is_exec());
        let dst = self.cache.artifact_path(descr);
        let name = dst.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let placed = if cfg!(target_os = "macos") && zan_fs::loaded_by_dyld(name, descr.is_exec()) {
            zan_fs::clone_or_copy(&src, &dst)
        } else {
            self.linker.link(&src, &dst)
        };
        match placed {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                // Another process put the file there first.
                let theirs = fs::read(&dst).map_err(Error::io("read", &dst))?;
                let ours = fs::read(&src).map_err(Error::io("read", &src))?;
                if theirs == ours {
                    Ok(())
                } else {
                    Err(Error::Collision { path: dst })
                }
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Ask a Reservoir service for the download URLs of `hashes`. zan
    /// sends at most 1000 hashes in one request, and fewer if the server
    /// answers 413.
    fn resolve_urls(&self, endpoint: &str, hashes: &[Hash]) -> Result<Vec<String>, Error> {
        let mut urls = Vec::with_capacity(hashes.len());
        let mut batch = URLS_BATCH;
        let mut rest = hashes;
        while !rest.is_empty() {
            let n = batch.min(rest.len());
            match self.resolve_batch(endpoint, &rest[..n]) {
                Ok(mut got) => {
                    urls.append(&mut got);
                    rest = &rest[n..];
                }
                Err(Error::Http(e)) if *e.kind() == ErrorKind::Status(413) && n > 1 => {
                    batch = n / 2;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(urls)
    }

    fn resolve_batch(&self, endpoint: &str, hashes: &[Hash]) -> Result<Vec<String>, Error> {
        // Lake sends the list as compact JSON: `["8afce0754b09a180",...]`.
        let names: Vec<String> = hashes.iter().map(|h| format!("\"{h}\"")).collect();
        let body = format!("[{}]", names.join(","));
        let request = self
            .client
            .post(endpoint, body)
            .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
            .limit(URLS_LIMIT);
        let bytes = reservoir_headers(request).bytes()?;
        let text = utf8(endpoint, bytes)?;
        let value = json::parse(&text)
            .map_err(|e| Error::bad_data(endpoint, format!("invalid JSON: {e}")))?;
        let urls = reservoir_data(endpoint, value)?;
        let Value::Array(items) = urls else {
            return Err(Error::bad_data(endpoint, "expected a JSON array of URLs"));
        };
        if items.len() != hashes.len() {
            return Err(Error::bad_data(
                endpoint,
                format!("expected {} URLs, got {}", hashes.len(), items.len()),
            ));
        }
        items
            .into_iter()
            .map(|item| match item {
                Value::String(url) => Ok(url),
                _ => Err(Error::bad_data(endpoint, "expected a JSON array of URLs")),
            })
            .collect()
    }
}

/// Lake's `ReservoirResp`: `{"error": {"status", "message"}}`, or
/// `{"data": ...}`, or the data with no object around it.
fn reservoir_data(endpoint: &str, value: Value) -> Result<Value, Error> {
    let Value::Object(mut object) = value else {
        return Ok(value);
    };
    if let Some(error) = object.get("error") {
        let field = |name: &str| match error {
            Value::Object(e) => e.get(name).map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.render(),
            }),
            _ => None,
        };
        let status = field("status").unwrap_or_else(|| "unknown".to_owned());
        let message = field("message").unwrap_or_else(|| error.render());
        return Err(Error::bad_data(
            endpoint,
            format!("Reservoir error (status code: {status}): {message}"),
        ));
    }
    Ok(object.remove("data").unwrap_or(Value::Object(object)))
}

fn reservoir_headers(mut request: zan_http::Get<'_>) -> zan_http::Get<'_> {
    for (name, value) in RESERVOIR_HEADERS {
        request = request.header(
            HeaderName::from_static(name),
            HeaderValue::from_static(value),
        );
    }
    request
}

fn utf8(source: &str, bytes: Vec<u8>) -> Result<String, Error> {
    String::from_utf8(bytes)
        .map_err(|_| Error::bad_data(strip_query(source), "the file is not UTF-8"))
}

fn strip_query(url: &str) -> &str {
    url.split_once('?').map_or(url, |(base, _)| base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservoir_response_shapes() {
        let data = |text: &str| reservoir_data("u", json::parse(text).unwrap());
        assert_eq!(data(r#"["a"]"#).unwrap().render(), r#"["a"]"#);
        assert_eq!(data(r#"{"data": ["a"]}"#).unwrap().render(), r#"["a"]"#);
        assert_eq!(data(r#"{"x": 1}"#).unwrap().render(), r#"{"x": 1}"#);
        let err = data(r#"{"error": {"status": 500, "message": "down"}}"#).unwrap_err();
        assert_eq!(
            err.to_string(),
            "u: Reservoir error (status code: 500): down"
        );
    }

    #[test]
    fn queries_are_removed_from_urls() {
        assert_eq!(strip_query("https://a/b?rev=1"), "https://a/b");
        assert_eq!(strip_query("https://a/b"), "https://a/b");
    }
}
