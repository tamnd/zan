//! How Lake chooses the commit of a Git dependency.
//!
//! This is a translation of `materializeGitRepo` in
//! `src/lake/Lake/Load/Materialize.lean` and of the revision helpers in
//! `src/lake/Lake/Util/Git.lean`, from Lean 4 (Copyright (c) 2017
//! Microsoft Corporation, Apache-2.0), with the ref rules of `git fetch`
//! and `git rev-parse`.

use std::collections::BTreeMap;

use crate::error::Error;
use crate::source::{Ref, Refs, Source};

/// The branch that Lake uses when a `require` has no revision (from Lean
/// v4.35), and when it updates a clone that already exists (before).
const UPSTREAM_BRANCH: &str = "master";

/// The rules of Git to turn a short ref name into a full name, best
/// first (`ref_rev_parse_rules` in Git's `refs.c`).
const RULES: [&str; 6] = [
    "%s",
    "refs/%s",
    "refs/tags/%s",
    "refs/heads/%s",
    "refs/remotes/%s",
    "refs/remotes/%s/HEAD",
];

/// A Git clone in the packages directory before `lake update` starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingClone {
    /// The URL of the remote `origin`.
    pub url: String,
    /// The commit at `HEAD`, if the clone has one.
    pub commit: Option<String>,
}

/// Whether a revision is a full SHA-1 hash, as `GitRev.isFullSha1` says.
pub(crate) fn is_full_sha(rev: &str) -> bool {
    rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit())
}

/// What a checkout needs.
pub(crate) struct Checkout<'a> {
    /// The package name for messages.
    pub(crate) name: &'a str,
    /// The directory of the clone, relative to the workspace.
    pub(crate) dir: &'a str,
    /// The URL to fetch from.
    pub(crate) url: &'a str,
    /// The revision, if there is one.
    pub(crate) rev: Option<&'a str>,
}

/// The commit that `git fetch origin REV` and a checkout of `FETCH_HEAD`
/// give, as Lake does from Lean v4.35.
pub(crate) fn fetch_revision(source: &mut dyn Source, c: &Checkout<'_>) -> Result<String, Error> {
    let rev = c.rev.unwrap_or(UPSTREAM_BRANCH);
    let failed = |cause| Error::FetchFailed {
        name: c.name.to_owned(),
        rev: rev.to_owned(),
        url: c.url.to_owned(),
        cause,
    };
    if is_full_sha(rev) {
        return match source.commit(c.url, rev) {
            Ok(Some(commit)) => Ok(commit),
            Ok(None) => Err(failed(None)),
            Err(e) => Err(failed(Some(e))),
        };
    }
    if let Some(found) = branch_or_tag(source, c.url, rev) {
        return Ok(found);
    }
    let refs = source.refs(c.url).map_err(|e| failed(Some(e)))?;
    match find_ref(&refs, rev) {
        Some(found) => Ok(found.commit().to_owned()),
        None => Err(failed(None)),
    }
}

/// The commit of the tag or branch `rev` in the remote at `url`, from the
/// branches and tags alone. `None` if zan needs all refs to tell.
///
/// Of the rules in [`RULES`], `%s` finds only `HEAD`, and `refs/%s` finds
/// a ref such as `refs/pull/1/head` for a `rev` with a `/`. A name with
/// no `/` would need a ref with one level under `refs/`, and `git push`
/// cannot make such a ref, because `receive-pack` refuses it. So for a
/// `rev` with no `/`, a tag or a branch is the ref that `git fetch` takes
/// from a remote that gets its refs by push. A local remote can have any
/// ref, so the source gives no branches for it.
fn branch_or_tag(source: &mut dyn Source, url: &str, rev: &str) -> Option<String> {
    if rev.is_empty() || rev == "HEAD" || rev.contains('/') {
        return None;
    }
    // A failure is shown when the resolver asks for all refs.
    let refs = source.branches_and_tags(url).ok()??;
    ["refs/tags/", "refs/heads/"]
        .iter()
        .find_map(|kind| refs.get(&format!("{kind}{rev}")))
        .map(|found| found.commit().to_owned())
}

/// The ref of a remote that a short name means.
pub(crate) fn find_ref<'a>(refs: &'a Refs, rev: &str) -> Option<&'a Ref> {
    RULES
        .iter()
        .find_map(|rule| refs.get(&rule.replace("%s", rev)))
}

/// The commit that a clone and `git rev-parse` give, as Lake does before
/// Lean v4.35.
///
/// A clone that exists with the same URL is fetched, and a missing
/// revision is `master`. Else Lake makes a new clone, and a missing
/// revision is the default branch of the remote. `clones` changes to show
/// the clone after the checkout.
pub(crate) fn clone_revision(
    source: &mut dyn Source,
    c: &Checkout<'_>,
    clones: &mut BTreeMap<String, ExistingClone>,
) -> Result<String, Error> {
    let failed = |cause| Error::CloneFailed {
        name: c.name.to_owned(),
        url: c.url.to_owned(),
        cause,
    };
    let old = clones.get(c.dir).filter(|old| old.url == c.url).cloned();
    let refs = source.refs(c.url).map_err(failed)?;
    let commit = match (&old, c.rev) {
        (None, None) => refs
            .get("HEAD")
            .map(|r| r.commit().to_owned())
            .ok_or_else(|| Error::NoHead {
                dir: c.dir.to_owned(),
            })?,
        (Some(_), None) => resolve_remote(source, c, &refs, old.as_ref(), UPSTREAM_BRANCH)?,
        (_, Some(rev)) => resolve_remote(source, c, &refs, old.as_ref(), rev)?,
    };
    clones.insert(
        c.dir.to_owned(),
        ExistingClone {
            url: c.url.to_owned(),
            commit: Some(commit.clone()),
        },
    );
    Ok(commit)
}

/// `GitRepo.resolveRemoteRevision`: a full hash, then `origin/REV`, then
/// `REV`, each read with `git rev-parse`, then a checkout.
fn resolve_remote(
    source: &mut dyn Source,
    c: &Checkout<'_>,
    refs: &Refs,
    old: Option<&ExistingClone>,
    rev: &str,
) -> Result<String, Error> {
    let not_found = || Error::RevisionNotFound {
        dir: c.dir.to_owned(),
        rev: rev.to_owned(),
    };
    let commit = |source: &mut dyn Source, oid: &str| match source.commit(c.url, oid) {
        Ok(Some(commit)) => Ok(commit),
        Ok(None) => Err(not_found()),
        Err(cause) => Err(Error::CloneFailed {
            name: c.name.to_owned(),
            url: c.url.to_owned(),
            cause,
        }),
    };
    if is_full_sha(rev) {
        return commit(source, rev);
    }
    let local = LocalRefs { refs, old };
    if let Some(found) = local.dwim(&format!("origin/{rev}")) {
        return Ok(found);
    }
    if let Some(found) = local.dwim(rev) {
        return Ok(found);
    }
    match source.short_commit(c.url, rev) {
        Ok(Some(found)) => commit(source, &found),
        Ok(None) => Err(not_found()),
        Err(cause) => Err(Error::CloneFailed {
            name: c.name.to_owned(),
            url: c.url.to_owned(),
            cause,
        }),
    }
}

/// The refs of a clone after `git clone` or `git fetch --tags --force`:
/// a remote branch for each branch of the remote, the tags, the local
/// branch of the default branch, and `HEAD`.
struct LocalRefs<'a> {
    refs: &'a Refs,
    old: Option<&'a ExistingClone>,
}

impl LocalRefs<'_> {
    fn get(&self, name: &str) -> Option<String> {
        let remote = |name: &str| self.refs.get(name).map(|r| r.commit().to_owned());
        if name == "HEAD" {
            return match self.old {
                Some(old) => old.commit.clone(),
                None => remote("HEAD"),
            };
        }
        if name == "refs/remotes/origin/HEAD" {
            return remote("HEAD");
        }
        if let Some(branch) = name.strip_prefix("refs/remotes/origin/") {
            return remote(&format!("refs/heads/{branch}"));
        }
        if name.starts_with("refs/tags/") {
            return remote(name);
        }
        if name.starts_with("refs/heads/") && self.refs.head.as_deref() == Some(name) {
            return remote(name);
        }
        None
    }

    fn dwim(&self, rev: &str) -> Option<String> {
        RULES
            .iter()
            .find_map(|rule| self.get(&rule.replace("%s", rev)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::{Location, SourceError};
    use crate::{ConfigLang, Require};

    /// A remote with all its refs, and the branches and tags that
    /// [`Source::branches_and_tags`] gives, if any.
    struct Remote {
        all: Refs,
        branches: Option<Refs>,
        /// How many times the resolver asked for all refs.
        asked_all: usize,
    }

    impl Source for Remote {
        fn refs(&mut self, _: &str) -> Result<Refs, SourceError> {
            self.asked_all += 1;
            Ok(self.all.clone())
        }
        fn branches_and_tags(&mut self, _: &str) -> Result<Option<Refs>, SourceError> {
            Ok(self.branches.clone())
        }
        fn commit(&mut self, _: &str, oid: &str) -> Result<Option<String>, SourceError> {
            Ok(Some(oid.to_owned()))
        }
        fn read(&mut self, _: &Location) -> Result<Option<Vec<u8>>, SourceError> {
            Ok(None)
        }
        fn exists(&mut self, _: &Location) -> Result<bool, SourceError> {
            Ok(false)
        }
        fn requires(
            &mut self,
            _: &zan_imports::Name,
            _: &Location,
            _: ConfigLang,
        ) -> Result<Vec<Require>, SourceError> {
            Ok(Vec::new())
        }
        fn reservoir_package(
            &mut self,
            _: &str,
            _: &str,
        ) -> Result<Option<zan_reservoir::Package>, SourceError> {
            Ok(None)
        }
        fn reservoir_versions(
            &mut self,
            _: &str,
            _: &str,
        ) -> Result<Vec<zan_reservoir::Version>, SourceError> {
            Ok(Vec::new())
        }
    }

    fn r(name: &str, oid: &str) -> Ref {
        Ref {
            name: name.to_owned(),
            oid: oid.to_owned(),
            peeled: None,
        }
    }

    fn remote() -> Remote {
        Remote {
            all: Refs {
                head: Some("refs/heads/main".to_owned()),
                refs: vec![
                    r("refs/heads/main", "m"),
                    r("refs/heads/v1", "branch"),
                    r("refs/tags/v1", "tag"),
                ],
            },
            branches: None,
            asked_all: 0,
        }
    }

    fn checkout(rev: Option<&str>) -> Checkout<'_> {
        Checkout {
            name: "a",
            dir: ".lake/packages/a",
            url: "u",
            rev,
        }
    }

    #[test]
    fn fetch_prefers_tags() {
        let mut source = remote();
        assert_eq!(
            fetch_revision(&mut source, &checkout(Some("v1"))).unwrap(),
            "tag"
        );
        assert!(matches!(
            fetch_revision(&mut source, &checkout(None)),
            Err(Error::FetchFailed { .. })
        ));
    }

    #[test]
    fn fetch_takes_a_branch_or_a_tag_from_the_branches_and_tags() {
        let mut source = remote();
        source.all.refs.push(r("refs/pull/1/head", "pull"));
        source.all.refs.push(r("refs/remotes/x", "remote"));
        source.branches = Some(Refs {
            head: None,
            refs: source.all.refs[..3].to_vec(),
        });
        let mut fetch = |rev| fetch_revision(&mut source, &checkout(Some(rev))).unwrap();
        assert_eq!(fetch("v1"), "tag");
        assert_eq!(fetch("main"), "m");
        // These need all refs.
        assert_eq!(fetch("pull/1/head"), "pull");
        assert_eq!(fetch("x"), "remote");
        assert_eq!(fetch("HEAD"), "m");
        assert_eq!(source.asked_all, 3);
    }

    #[test]
    fn clone_prefers_branches() {
        let mut source = remote();
        let mut clones = BTreeMap::new();
        let c = checkout(Some("v1"));
        assert_eq!(
            clone_revision(&mut source, &c, &mut clones).unwrap(),
            "branch"
        );
        assert_eq!(
            clone_revision(&mut source, &checkout(None), &mut clones),
            Err(Error::RevisionNotFound {
                dir: ".lake/packages/a".to_owned(),
                rev: "master".to_owned(),
            })
        );
        clones.clear();
        assert_eq!(
            clone_revision(&mut source, &checkout(None), &mut clones).unwrap(),
            "m"
        );
    }
}
