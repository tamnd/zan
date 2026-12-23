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
    let refs = source.refs_for(c.url, rev).map_err(|e| failed(Some(e)))?;
    match find_ref(&refs, rev) {
        Some(found) => Ok(found.commit().to_owned()),
        None => Err(failed(source.missing_ref(c.url, rev))),
    }
}

/// Whether `rev` can name a ref that is not `HEAD`, a branch or a tag, for
/// example `refs/pull/7/head` or `pull/7/head`. A branch such as `fix/a`
/// gives `true` too, because git looks for `refs/fix/a` first.
///
/// ```
/// use zan_resolver::names_other_ref;
/// assert!(names_other_ref("refs/pull/7/head"));
/// assert!(names_other_ref("fix/a"));
/// assert!(!names_other_ref("main"));
/// assert!(!names_other_ref("refs/heads/fix/a"));
/// ```
pub fn names_other_ref(rev: &str) -> bool {
    let rest = rev.strip_prefix("refs/");
    let name = rest.unwrap_or(rev);
    let known = name.starts_with("heads/") || name.starts_with("tags/");
    !known && (rest.is_some() || name.contains('/'))
}

/// The ref of a remote that a short name means, as `git fetch` finds it:
/// the name itself, then under `refs/`, `refs/tags/`, `refs/heads/` and
/// `refs/remotes/`. Only the name `HEAD` needs [`Refs::head`].
///
/// ```
/// use zan_resolver::{Ref, Refs, find_ref};
/// let tag = Ref {
///     name: "refs/tags/v1".to_owned(),
///     oid: "1".repeat(40),
///     peeled: None,
/// };
/// let refs = Refs { head: None, refs: vec![tag] };
/// assert_eq!(find_ref(&refs, "v1").map(|r| r.name.as_str()), Some("refs/tags/v1"));
/// assert_eq!(find_ref(&refs, "HEAD"), None);
/// ```
pub fn find_ref<'a>(refs: &'a Refs, rev: &str) -> Option<&'a Ref> {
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
    // A clone has `HEAD` of the remote, also when the search of the
    // revision does not need it.
    let head = source.refs(c.url).map_err(failed)?.head;
    let mut refs = source
        .refs_for(c.url, c.rev.unwrap_or(UPSTREAM_BRANCH))
        .map_err(failed)?;
    refs.head = head;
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
        Ok(None) => Err(match source.missing_ref(c.url, rev) {
            Some(cause) => Error::CloneFailed {
                name: c.name.to_owned(),
                url: c.url.to_owned(),
                cause,
            },
            None => not_found(),
        }),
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

    /// The refs, and the error for a revision that they do not have.
    struct Remote(Refs, Option<SourceError>);

    impl Source for Remote {
        fn refs(&mut self, _: &str) -> Result<Refs, SourceError> {
            Ok(self.0.clone())
        }
        fn missing_ref(&mut self, _: &str, _: &str) -> Option<SourceError> {
            self.1.clone()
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
        let refs = Refs {
            head: Some("refs/heads/main".to_owned()),
            refs: vec![
                r("refs/heads/main", "m"),
                r("refs/heads/v1", "branch"),
                r("refs/tags/v1", "tag"),
            ],
        };
        Remote(refs, None)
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

    /// A remote whose short answer has only the branches and the tags.
    struct Short {
        all: Remote,
        /// The revisions for which the resolver got all refs.
        asked_all: Vec<String>,
    }

    impl Source for Short {
        fn refs(&mut self, url: &str) -> Result<Refs, SourceError> {
            let mut refs = self.all.refs(url)?;
            refs.refs
                .retain(|r| r.name.starts_with("refs/heads/") || r.name.starts_with("refs/tags/"));
            Ok(refs)
        }
        fn refs_for(&mut self, url: &str, rev: &str) -> Result<Refs, SourceError> {
            if !names_other_ref(rev) {
                return self.refs(url);
            }
            self.asked_all.push(rev.to_owned());
            self.all.refs(url)
        }
        fn commit(&mut self, url: &str, oid: &str) -> Result<Option<String>, SourceError> {
            self.all.commit(url, oid)
        }
        fn read(&mut self, at: &Location) -> Result<Option<Vec<u8>>, SourceError> {
            self.all.read(at)
        }
        fn exists(&mut self, at: &Location) -> Result<bool, SourceError> {
            self.all.exists(at)
        }
        fn requires(
            &mut self,
            name: &zan_imports::Name,
            at: &Location,
            lang: ConfigLang,
        ) -> Result<Vec<Require>, SourceError> {
            self.all.requires(name, at, lang)
        }
        fn reservoir_package(
            &mut self,
            scope: &str,
            name: &str,
        ) -> Result<Option<zan_reservoir::Package>, SourceError> {
            self.all.reservoir_package(scope, name)
        }
        fn reservoir_versions(
            &mut self,
            scope: &str,
            name: &str,
        ) -> Result<Vec<zan_reservoir::Version>, SourceError> {
            self.all.reservoir_versions(scope, name)
        }
    }

    #[test]
    fn fetch_asks_for_all_refs_only_when_it_needs_them() {
        let mut all = remote();
        all.0.refs.push(r("refs/pull/1/head", "pull"));
        let mut source = Short {
            all,
            asked_all: Vec::new(),
        };
        let mut fetch = |rev| fetch_revision(&mut source, &checkout(Some(rev))).unwrap();
        assert_eq!(fetch("v1"), "tag");
        assert_eq!(fetch("main"), "m");
        assert_eq!(fetch("refs/heads/v1"), "branch");
        assert_eq!(fetch("pull/1/head"), "pull");
        assert_eq!(fetch("refs/pull/1/head"), "pull");
        assert_eq!(source.asked_all, ["pull/1/head", "refs/pull/1/head"]);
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

    // The refs can be old, so the source says why the revision is missing.
    #[test]
    fn the_source_can_explain_a_missing_ref() {
        let old = SourceError::new(zan_errors::Code::OfflineMissing, "the refs are old");
        let mut source = remote();
        source.1 = Some(old.clone());
        let c = checkout(Some("v2"));
        let Err(Error::FetchFailed { cause, .. }) = fetch_revision(&mut source, &c) else {
            panic!("the revision is not in the refs");
        };
        assert_eq!(cause, Some(old.clone()));
        let clone = clone_revision(&mut source, &c, &mut BTreeMap::new());
        let Err(Error::CloneFailed { cause, .. }) = clone else {
            panic!("the revision is not in the refs");
        };
        assert_eq!(cause, old);
    }
}
