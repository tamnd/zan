//! Uploads to an S3 cache service, for `zan cache put` and
//! `zan cache put-staged`.
//!
//! zan uploads the artifacts first and the mappings file last, as Lake
//! does, so that a reader who finds the mappings can expect the
//! artifacts. Each request is signed with AWS Signature Version 4, as
//! `curl --aws-sigv4 aws:amz:auto:s3` signs it for Lake.
//!
//! zan differs from Lake v4.38 in these points:
//!
//! - Without `--force-overwrite`, zan does not replace a mappings file
//!   that is on the service. It compares the file on the service with
//!   the new one and tells if they are the same. Lake always replaces it.
//! - 409 (Conflict) does not count as "already there", because S3 sends
//!   it while another request on the same name is in progress, and that
//!   request can still fail. zan tries again, and then asks with `HEAD`.
//!   Lake counts 409 as "already there".
//! - zan does not follow a redirect with a signed request. Lake (curl
//!   `-L`) follows it for the artifacts.
//! - zan does not send the key over plain HTTP, except to this computer.
//! - zan checks the Lake hash of each artifact before it uploads it.
//! - zan shows only the S3 error code and message of a failure, without
//!   the credentials. Lake shows the whole body.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use zan_http::header::{CONTENT_TYPE, HeaderValue, IF_NONE_MATCH};
use zan_http::{Bytes, Client, Credentials, Method, Reply, redact_url};

use crate::descr::ArtifactDescr;
use crate::error::Error;
use crate::get::{ARTIFACT_LIMIT, REVISION_LIMIT};
use crate::layout::LakeCache;
use crate::service::{Scope, Service};
use crate::stage::{Problem, StagingDir, check, read_limited};

/// The content type of an artifact, as Lake sends it.
pub const ARTIFACT_CONTENT_TYPE: &str = "application/vnd.reservoir.artifact";
/// The content type of a mappings file, as Lake sends it.
pub const MAPPINGS_CONTENT_TYPE: &str = "application/vnd.reservoir.outputs+json-lines";

/// The number of uploads at the same time, as in Lake.
const DEFAULT_TRANSFERS: usize = 16;
/// The number of attempts of an upload that gets 409 (Conflict).
const CONFLICT_ATTEMPTS: u32 = 3;

/// Where the artifacts to upload are.
#[derive(Debug, Clone, Copy)]
pub enum Artifacts<'a> {
    /// The Lake cache, for `zan cache put`.
    Cache(&'a LakeCache),
    /// A staging directory, for `zan cache put-staged`.
    Staging(&'a StagingDir),
}

impl Artifacts<'_> {
    /// The file of an artifact.
    pub fn path(&self, descr: &ArtifactDescr) -> PathBuf {
        match self {
            Artifacts::Cache(cache) => cache.artifact_path(descr),
            Artifacts::Staging(dir) => dir.dir().join(descr.file_name()),
        }
    }

    /// Read an artifact and check its Lake hash.
    fn read(&self, descr: &ArtifactDescr) -> Result<Vec<u8>, Problem> {
        let path = self.path(descr);
        let bytes = match self {
            Artifacts::Cache(_) => read_limited(&path, ARTIFACT_LIMIT),
            Artifacts::Staging(dir) => dir.read(&path, ARTIFACT_LIMIT),
        }?;
        check(descr, bytes)
    }

    /// Whether the artifact is a regular file, as far as zan can tell
    /// without reading it.
    fn find(&self, descr: &ArtifactDescr) -> Result<(), Problem> {
        match std::fs::metadata(self.path(descr)) {
            Ok(meta) if meta.is_file() => Ok(()),
            Ok(_) => Err(Problem::NotFile),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(Problem::Missing),
            Err(source) => Err(Problem::Io { op: "read", source }),
        }
    }
}

/// What happened to the mappings file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MappingsOutcome {
    /// zan uploaded it. There was no mappings file on the service.
    Uploaded,
    /// zan replaced the file on the service, as `--force-overwrite` asks.
    Replaced,
    /// A file with the same bytes was on the service.
    Same,
    /// A different file was on the service. zan did not replace it.
    Different,
    /// A file was on the service, but zan could not read it to compare.
    NotCompared {
        /// The status of the `GET`.
        status: u16,
    },
}

/// What [`Putter::put`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Put {
    /// The number of different artifacts that the mappings name.
    pub artifacts: usize,
    /// The number of artifacts that zan uploaded.
    pub uploaded: usize,
    /// The number of artifacts that were on the service.
    pub present: usize,
    /// The number of bytes of the artifacts that zan uploaded.
    pub bytes: u64,
    /// What happened to the mappings file.
    pub mappings: MappingsOutcome,
}

/// What happened to one artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stored {
    Uploaded,
    Present,
}

/// Uploads build outputs to an S3 cache service.
#[derive(Debug)]
pub struct Putter<'a> {
    client: &'a Client,
    credentials: Credentials,
    overwrite: bool,
    max_transfers: usize,
    conflict_wait: Duration,
    /// Set when the service does not know `If-None-Match`.
    no_conditional: AtomicBool,
}

impl<'a> Putter<'a> {
    /// A putter that signs each request with `credentials`.
    pub fn new(client: &'a Client, credentials: Credentials) -> Self {
        Self {
            client,
            credentials,
            overwrite: false,
            max_transfers: DEFAULT_TRANSFERS,
            conflict_wait: Duration::from_secs(1),
            no_conditional: AtomicBool::new(false),
        }
    }

    /// Replace the objects that are on the service, as `--force-overwrite`
    /// does.
    #[must_use]
    pub fn overwrite(mut self, overwrite: bool) -> Self {
        self.overwrite = overwrite;
        self
    }

    /// The most uploads at the same time. The default is 16, as in Lake.
    #[must_use]
    pub fn max_transfers(mut self, max: usize) -> Self {
        self.max_transfers = max.max(1);
        self
    }

    /// The wait after the first 409 (Conflict). The next wait is twice as
    /// long. The default is one second.
    #[must_use]
    pub fn conflict_wait(mut self, wait: Duration) -> Self {
        self.conflict_wait = wait;
        self
    }

    /// Upload the artifacts that `descrs` names from `artifacts`, then the
    /// mappings file `mappings` to `revision_url`.
    ///
    /// zan first checks that each artifact is a file, and uploads nothing
    /// if one is not. It reads each artifact and checks its Lake hash just
    /// before the upload. It uploads the mappings only if each artifact is
    /// on the service.
    ///
    /// # Errors
    ///
    /// The service is Reservoir or a URL is plain HTTP to another
    /// computer, an artifact is missing or damaged, or a request failed.
    pub fn put(
        &self,
        service: &Service,
        scope: &Scope,
        artifacts: Artifacts<'_>,
        descrs: &[ArtifactDescr],
        mappings: &[u8],
        revision_url: &str,
    ) -> Result<Put, Error> {
        if service.is_reservoir() {
            return Err(Error::Config {
                file: "--service".to_owned(),
                message: "Reservoir services do not support uploads".to_owned(),
            });
        }
        let mut seen = BTreeSet::new();
        let jobs: Vec<(ArtifactDescr, String)> = descrs
            .iter()
            .filter(|descr| seen.insert(descr.hash))
            .map(|descr| (descr.clone(), service.artifact_url(descr.hash, scope)))
            .collect();
        for url in jobs
            .iter()
            .map(|(_, url)| url.as_str())
            .chain([revision_url])
        {
            refuse_plain_http(url)?;
        }
        let failed: Vec<(PathBuf, Problem)> = jobs
            .iter()
            .filter_map(|(descr, _)| {
                artifacts
                    .find(descr)
                    .err()
                    .map(|problem| (artifacts.path(descr), problem))
            })
            .collect();
        if !failed.is_empty() {
            return Err(Error::Unreadable {
                total: jobs.len(),
                failed,
            });
        }

        let mut done = self.upload_all(artifacts, &jobs)?;
        done.mappings = self.put_mappings(revision_url, &Bytes::copy_from_slice(mappings))?;
        Ok(done)
    }

    /// Upload the artifacts, `max_transfers` at a time.
    fn upload_all(
        &self,
        artifacts: Artifacts<'_>,
        jobs: &[(ArtifactDescr, String)],
    ) -> Result<Put, Error> {
        let next = AtomicUsize::new(0);
        let results = Mutex::new(Vec::with_capacity(jobs.len()));
        let threads = self.max_transfers.min(jobs.len()).max(1);
        thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some((descr, url)) = jobs.get(i) else {
                            break;
                        };
                        let result = self.upload_one(artifacts, descr, url);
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
        let mut done = Put {
            artifacts: jobs.len(),
            uploaded: 0,
            present: 0,
            bytes: 0,
            mappings: MappingsOutcome::Uploaded,
        };
        let mut failed = Vec::new();
        for (i, result) in results {
            match result {
                Ok((Stored::Uploaded, bytes)) => {
                    done.uploaded += 1;
                    done.bytes += bytes;
                }
                Ok((Stored::Present, _)) => done.present += 1,
                Err(e) => failed.push((jobs[i].0.clone(), e)),
            }
        }
        if failed.is_empty() {
            Ok(done)
        } else {
            Err(Error::Uploads {
                total: jobs.len(),
                failed,
            })
        }
    }

    fn upload_one(
        &self,
        artifacts: Artifacts<'_>,
        descr: &ArtifactDescr,
        url: &str,
    ) -> Result<(Stored, u64), Error> {
        let bytes = artifacts.read(descr).map_err(|problem| Error::BadFile {
            path: artifacts.path(descr),
            problem,
        })?;
        let len = bytes.len() as u64;
        // A retry shares these bytes and does not copy them.
        Ok((self.put_artifact(url, &Bytes::from(bytes))?, len))
    }

    /// Upload one artifact. Its name is its hash, so an object with the
    /// name has the same bytes.
    fn put_artifact(&self, url: &str, bytes: &Bytes) -> Result<Stored, Error> {
        let mut conflicts = 0;
        loop {
            let conditional = !self.overwrite && !self.no_conditional.load(Ordering::Relaxed);
            let reply = self.send_put(url, ARTIFACT_CONTENT_TYPE, bytes.clone(), conditional)?;
            match reply.status {
                _ if reply.is_success() => return Ok(Stored::Uploaded),
                412 if conditional => return Ok(Stored::Present),
                409 => {
                    conflicts += 1;
                    if conflicts < CONFLICT_ATTEMPTS {
                        thread::sleep(self.conflict_wait * conflicts);
                        continue;
                    }
                    let head = self.send(Method::HEAD, url, REVISION_LIMIT)?;
                    return match head.status {
                        _ if head.is_success() => Ok(Stored::Present),
                        404 => Err(Error::Conflict {
                            url: redact_url(url),
                        }),
                        _ => Err(self.status_error(url, &head)),
                    };
                }
                _ if conditional && not_implemented(&reply) => {
                    // The service does not know `If-None-Match`. The name
                    // of an artifact is its hash, so a plain upload can
                    // replace only the same bytes.
                    self.no_conditional.store(true, Ordering::Relaxed);
                }
                _ => return Err(self.status_error(url, &reply)),
            }
        }
    }

    /// Upload the mappings file. Without overwrite, a file that is on the
    /// service stays, and zan compares it with `bytes`.
    fn put_mappings(&self, url: &str, bytes: &Bytes) -> Result<MappingsOutcome, Error> {
        if self.overwrite {
            let reply = self.send_put(url, MAPPINGS_CONTENT_TYPE, bytes.clone(), false)?;
            return if reply.is_success() {
                Ok(MappingsOutcome::Replaced)
            } else {
                Err(self.status_error(url, &reply))
            };
        }
        let mut conflicts = 0;
        loop {
            if self.no_conditional.load(Ordering::Relaxed) {
                return self.put_mappings_after_head(url, bytes);
            }
            let reply = self.send_put(url, MAPPINGS_CONTENT_TYPE, bytes.clone(), true)?;
            match reply.status {
                _ if reply.is_success() => return Ok(MappingsOutcome::Uploaded),
                412 => return self.compare(url, bytes, false),
                409 => {
                    conflicts += 1;
                    if conflicts < CONFLICT_ATTEMPTS {
                        thread::sleep(self.conflict_wait * conflicts);
                        continue;
                    }
                    return self.compare(url, bytes, true);
                }
                _ if not_implemented(&reply) => {
                    self.no_conditional.store(true, Ordering::Relaxed);
                }
                _ => return Err(self.status_error(url, &reply)),
            }
        }
    }

    /// For a service that does not know `If-None-Match`: ask with `HEAD`
    /// first, and upload only if there is no file.
    fn put_mappings_after_head(&self, url: &str, bytes: &Bytes) -> Result<MappingsOutcome, Error> {
        let head = self.send(Method::HEAD, url, REVISION_LIMIT)?;
        match head.status {
            404 => {
                let reply = self.send_put(url, MAPPINGS_CONTENT_TYPE, bytes.clone(), false)?;
                if reply.is_success() {
                    Ok(MappingsOutcome::Uploaded)
                } else {
                    Err(self.status_error(url, &reply))
                }
            }
            _ if head.is_success() => self.compare(url, bytes, false),
            _ => Err(self.status_error(url, &head)),
        }
    }

    /// Compare the mappings file on the service with `bytes`. After a
    /// conflict, a missing file is an error: the other upload failed.
    fn compare(
        &self,
        url: &str,
        bytes: &[u8],
        after_conflict: bool,
    ) -> Result<MappingsOutcome, Error> {
        let reply = self.send(Method::GET, url, REVISION_LIMIT)?;
        match reply.status {
            _ if reply.is_success() && reply.body[..] == *bytes => Ok(MappingsOutcome::Same),
            _ if reply.is_success() => Ok(MappingsOutcome::Different),
            404 if after_conflict => Err(Error::Conflict {
                url: redact_url(url),
            }),
            _ if reply.is_redirect() => Err(self.status_error(url, &reply)),
            status => Ok(MappingsOutcome::NotCompared { status }),
        }
    }

    fn send_put(
        &self,
        url: &str,
        content_type: &'static str,
        bytes: Bytes,
        conditional: bool,
    ) -> Result<Reply, Error> {
        let mut request = self
            .client
            .exchange(Method::PUT, url)
            .header(CONTENT_TYPE, HeaderValue::from_static(content_type))
            .body(bytes)
            .sign(&self.credentials);
        if conditional {
            request = request.header(IF_NONE_MATCH, HeaderValue::from_static("*"));
        }
        Ok(request.send()?)
    }

    fn send(&self, method: Method, url: &str, limit: u64) -> Result<Reply, Error> {
        Ok(self
            .client
            .exchange(method, url)
            .limit(limit)
            .sign(&self.credentials)
            .send()?)
    }

    /// The error for a status that zan does not accept. It has only the
    /// S3 error code and message of the body, without the credentials.
    fn status_error(&self, url: &str, reply: &Reply) -> Error {
        let url = redact_url(url);
        if reply.is_redirect() {
            return Error::Redirect {
                url,
                status: reply.status,
            };
        }
        let body = String::from_utf8_lossy(&reply.body);
        let field = |name: &str| xml_field(&body, name).map(|v| self.clean(v));
        Error::Upload {
            url,
            status: reply.status,
            code: field("Code"),
            message: field("Message"),
        }
    }

    /// The text without the credentials and without control characters,
    /// at most 200 characters long.
    fn clean(&self, text: &str) -> String {
        let text = self.credentials.redact(text);
        let mut out: String = text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(200)
            .collect();
        if text.chars().count() > 200 {
            out.push_str("...");
        }
        out
    }
}

/// Refuse a plain HTTP URL of another computer.
fn refuse_plain_http(url: &str) -> Result<(), Error> {
    let plain = url
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("http://"));
    if plain && !zan_http::is_loopback(url) {
        return Err(Error::PlainHttp {
            url: redact_url(url),
        });
    }
    Ok(())
}

/// Whether the service does not know `If-None-Match`: 501, or 400 with the
/// S3 error code `NotImplemented`.
fn not_implemented(reply: &Reply) -> bool {
    match reply.status {
        501 => true,
        400 => xml_field(&String::from_utf8_lossy(&reply.body), "Code")
            .is_some_and(|code| code.trim() == "NotImplemented"),
        _ => false,
    }
}

/// The text of the first `<name>` element of an S3 error body.
fn xml_field<'t>(body: &'t str, name: &str) -> Option<&'t str> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = body.find(&open)? + open.len();
    let len = body[start..].find(&close)?;
    Some(body[start..start + len].trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn s3_error_fields() {
        let body = "<?xml version=\"1.0\"?><Error><Code>AccessDenied</Code>\
                    <Message>Access Denied</Message></Error>";
        assert_eq!(xml_field(body, "Code"), Some("AccessDenied"));
        assert_eq!(xml_field(body, "Message"), Some("Access Denied"));
        assert_eq!(xml_field(body, "RequestId"), None);
        assert_eq!(xml_field("<Code>x", "Code"), None);
    }

    #[test]
    fn plain_http_only_to_this_computer() {
        assert!(refuse_plain_http("https://c.example/a").is_ok());
        assert!(refuse_plain_http("http://127.0.0.1:9/a").is_ok());
        assert!(refuse_plain_http("http://localhost/a").is_ok());
        assert!(matches!(
            refuse_plain_http("http://u:p@c.example/a?x=1"),
            Err(Error::PlainHttp { url }) if url == "http://c.example/a"
        ));
    }
}
