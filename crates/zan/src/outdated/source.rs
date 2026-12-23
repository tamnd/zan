//! The [`Source`] of `zan outdated`: a [`Peek`] at one remote, and
//! Reservoir.

use std::collections::HashMap;

use zan_errors::Code;
use zan_git::{Peek, Rev};
use zan_imports::Name;
use zan_reservoir::{Package, Reservoir, Version};
use zan_resolver::select::{TAGS_TO_CHECK, sorted_tags};
use zan_resolver::{ConfigLang, Location, Ref, Refs, Require, Source, SourceError};
use zan_version::lake::ToolchainVer;

use crate::update::{git_error, reservoir_error};

/// The answers for one package. The commits come from a [`Peek`], so
/// zan fetches no history and writes nothing to the Git store.
///
/// [`select`](zan_resolver::select::select) reads `lean-toolchain` at
/// one commit after the other. A fetch for each would cost one round
/// trip each, so the first read also fetches the commits that zan
/// expects next: the release tag of the toolchain, the newest tag and the
/// tip of the default branch. A read of another commit fetches the
/// commits of rule 3 together. A commit whose `lean-toolchain` the store
/// saved is not fetched, and zan reads each file once.
pub(super) struct PeekSource<'p, 'r> {
    peek: Peek<'p>,
    reservoir: &'r Reservoir<'r>,
    /// The toolchain of the project.
    have: &'r ToolchainVer,
    /// The refs of the remote, after the first question.
    refs: Option<Result<Refs, SourceError>>,
    /// The time of the refs, if they are saved refs.
    saved: Option<u64>,
    /// The commits to fetch with the next read of a commit that zan does
    /// not have yet, first batch first.
    batches: Vec<Vec<Rev>>,
    /// The files that zan read, by commit and path.
    files: HashMap<(Rev, String), Option<Vec<u8>>>,
}

impl<'p, 'r> PeekSource<'p, 'r> {
    /// A source for the remote of `peek`.
    pub(super) fn new(
        peek: Peek<'p>,
        reservoir: &'r Reservoir<'r>,
        have: &'r ToolchainVer,
    ) -> Self {
        PeekSource {
            peek,
            reservoir,
            have,
            refs: None,
            saved: None,
            batches: Vec::new(),
            files: HashMap::new(),
        }
    }

    /// The size of the packs that the fetches got, in bytes.
    pub(super) fn pack_bytes(&self) -> u64 {
        self.peek.pack_bytes()
    }

    /// The time of the saved refs that zan used offline, in seconds since
    /// the Unix epoch.
    pub(super) fn saved(&self) -> Option<u64> {
        self.saved
    }

    /// The commits that `select` and `newest` read, in the order of the
    /// rules.
    fn plan(&self, refs: &Refs) -> Vec<Vec<Rev>> {
        let tags = sorted_tags(refs);
        let tip = refs
            .head
            .as_deref()
            .and_then(|head| refs.get(head))
            .map(Ref::commit);
        let release = match self.have {
            ToolchainVer::Release(v) => {
                let name = format!("refs/tags/v{v}");
                tags.iter().find(|r| r.name == name).map(|r| r.commit())
            }
            _ => None,
        };
        let first: Vec<&str> = [release, tags.first().map(|r| r.commit()), tip]
            .into_iter()
            .flatten()
            .collect();
        let rest: Vec<&str> = tags
            .iter()
            .take(TAGS_TO_CHECK + 1)
            .map(|r| r.commit())
            .chain(tip)
            .collect();
        [first, rest]
            .into_iter()
            .map(|batch| {
                batch
                    .into_iter()
                    .filter_map(|c| Rev::parse(c).ok())
                    .collect()
            })
            .collect()
    }

    /// Fetch `rev` and the next batch, if the peek does not have `rev`.
    /// The batch has no commit whose file `path` the store saved. If the
    /// fetch of the batch fails, zan fetches `rev` alone, so that one bad
    /// commit does not stop the others.
    fn fetch_for(&mut self, rev: &Rev, path: &str) {
        if self.peek.has(rev) || self.batches.is_empty() {
            return;
        }
        let mut batch = self.batches.remove(0);
        batch.retain(|r| self.peek.saved_file(r, path).is_none());
        batch.push(rev.clone());
        // An error here comes again from the fetch of `rev` alone.
        let _ = self.peek.fetch(&batch);
    }
}

impl Source for PeekSource<'_, '_> {
    fn refs(&mut self, _url: &str) -> Result<Refs, SourceError> {
        if let Some(refs) = &self.refs {
            return refs.clone();
        }
        let listed = self.peek.ls_remote().map_err(|e| git_error(&e));
        self.saved = listed.as_ref().ok().and_then(|l| l.saved);
        let refs = listed.map(|listed| Refs {
            head: listed.head,
            refs: listed
                .refs
                .into_iter()
                .map(|r| Ref {
                    name: r.name,
                    oid: r.oid,
                    peeled: r.peeled,
                })
                .collect(),
        });
        if let Ok(refs) = &refs {
            self.batches = self.plan(refs);
        }
        self.refs = Some(refs.clone());
        refs
    }

    fn commit(&mut self, _url: &str, oid: &str) -> Result<Option<String>, SourceError> {
        let Ok(rev) = Rev::parse(oid) else {
            return Ok(None);
        };
        let commit = self.peek.commit_of(&rev).map_err(|e| git_error(&e))?;
        Ok(commit.map(|c| c.as_str().to_owned()))
    }

    fn read(&mut self, at: &Location) -> Result<Option<Vec<u8>>, SourceError> {
        let Location::Git { commit, path, .. } = at else {
            return Err(not_here("read a file of the workspace"));
        };
        let rev = Rev::parse(commit).map_err(|e| git_error(&e))?;
        let key = (rev, path.clone());
        if let Some(bytes) = self.files.get(&key) {
            return Ok(bytes.clone());
        }
        let (rev, path) = &key;
        let bytes = if let Some(saved) = self.peek.saved_file(rev, path) {
            saved.into_bytes()
        } else {
            self.fetch_for(rev, path);
            self.peek.read_file(rev, path).map_err(|e| git_error(&e))?
        };
        self.files.insert(key, bytes.clone());
        Ok(bytes)
    }

    fn exists(&mut self, at: &Location) -> Result<bool, SourceError> {
        Ok(self.read(at)?.is_some())
    }

    fn requires(
        &mut self,
        _name: &Name,
        _at: &Location,
        _lang: ConfigLang,
    ) -> Result<Vec<Require>, SourceError> {
        Err(not_here("read a lakefile"))
    }

    fn reservoir_package(
        &mut self,
        scope: &str,
        name: &str,
    ) -> Result<Option<Package>, SourceError> {
        self.reservoir
            .package(scope, name)
            .map_err(|e| reservoir_error(&e))
    }

    fn reservoir_versions(&mut self, scope: &str, name: &str) -> Result<Vec<Version>, SourceError> {
        self.reservoir
            .versions(scope, name)
            .map_err(|e| reservoir_error(&e))
    }
}

/// The error for a question that `zan outdated` does not ask.
fn not_here(what: &str) -> SourceError {
    SourceError::new(
        Code::Internal,
        format!("zan outdated does not {what}; this is a bug of zan"),
    )
}
