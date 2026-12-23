//! The questions that the resolver asks about the world.
//!
//! The resolver does no I/O. It asks a [`Source`] for the refs of Git
//! remotes, for files in commits and in the workspace, for the `require`s
//! of lakefiles, and for Reservoir answers. A real source clones and reads
//! files. A test source answers from a table.

use std::fmt;

use zan_errors::Code;
use zan_imports::Name;
use zan_reservoir::{Package, Version};

use crate::Require;

/// A file or a directory that the resolver reads.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Location {
    /// A path in the workspace, relative to the workspace directory, or
    /// absolute if it starts with `/`. The path is normal (see
    /// [`crate::path::normalize`]); `.` is the workspace directory.
    Workspace(String),
    /// A path in a commit of a Git repository.
    Git {
        /// The URL of the repository.
        url: String,
        /// The full hash of the commit.
        commit: String,
        /// The normal path in the commit; `.` is the top directory.
        path: String,
    },
}

impl Location {
    /// The location of a path under this location. `rest` is a normal
    /// relative path.
    pub(crate) fn child(&self, rest: &str) -> Location {
        let join = |base: &str| {
            if rest == "." {
                base.to_owned()
            } else if base == "." {
                rest.to_owned()
            } else if base == "/" {
                format!("/{rest}")
            } else {
                format!("{base}/{rest}")
            }
        };
        match self {
            Location::Workspace(path) => Location::Workspace(join(path)),
            Location::Git { url, commit, path } => Location::Git {
                url: url.clone(),
                commit: commit.clone(),
                path: join(path),
            },
        }
    }
}

/// A ref that a Git remote has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ref {
    /// The full name, for example `refs/heads/main` or `refs/tags/v1`.
    pub name: String,
    /// The object that the ref points to.
    pub oid: String,
    /// The commit of an annotated tag. `None` for a ref that points to a
    /// commit.
    pub peeled: Option<String>,
}

impl Ref {
    /// The commit that a checkout of the ref gives.
    pub fn commit(&self) -> &str {
        self.peeled.as_deref().unwrap_or(&self.oid)
    }
}

/// The refs of a Git remote, as `git ls-remote` gives them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Refs {
    /// The branch that `HEAD` of the remote points to, for example
    /// `refs/heads/main`. A clone checks out this branch.
    pub head: Option<String>,
    /// The refs of the remote.
    pub refs: Vec<Ref>,
}

impl Refs {
    /// The ref with this full name. `HEAD` is the branch of
    /// [`Refs::head`], unless the list has a ref with the name `HEAD`.
    pub fn get(&self, name: &str) -> Option<&Ref> {
        if let Some(found) = self.refs.iter().find(|r| r.name == name) {
            return Some(found);
        }
        if name == "HEAD" {
            let head = self.head.as_deref()?;
            return self.refs.iter().find(|r| r.name == head);
        }
        None
    }
}

/// A failure of a [`Source`], with the zan code that fits it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceError {
    /// The code, for example [`Code::RequestFailed`].
    pub code: Code,
    /// What went wrong, as one sentence.
    pub message: String,
    /// What the user can do, for example the Lake command that runs a
    /// lakefile in a sandbox. The error of the resolver shows them. A boxed
    /// slice keeps the errors of the resolver small.
    pub hints: Box<[String]>,
}

impl SourceError {
    /// Make an error.
    pub fn new(code: Code, message: impl Into<String>) -> Self {
        SourceError {
            code,
            message: message.into(),
            hints: Box::default(),
        }
    }

    /// The same error with one more hint.
    #[must_use]
    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        let mut hints = self.hints.into_vec();
        hints.push(hint.into());
        self.hints = hints.into_boxed_slice();
        self
    }
}

impl fmt::Display for SourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SourceError {}

/// The language of a lakefile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConfigLang {
    /// `lakefile.lean`.
    Lean,
    /// `lakefile.toml`.
    Toml,
}

/// The answers that the resolver needs.
///
/// Each method can fail. The resolver then stops with an error that has
/// the [`SourceError`] as its cause, or, where Lake goes on after the same
/// failure, it goes on too.
pub trait Source {
    /// The refs of the Git remote at `url`.
    /// They can be only `HEAD`, the branches and the tags.
    fn refs(&mut self, url: &str) -> Result<Refs, SourceError>;

    /// The refs of the Git remote at `url`, for a search of `rev` in them.
    /// If [`names_other_ref`] is true for `rev`, a source whose
    /// [`Source::refs`] gives only the branches and the tags must give all
    /// refs here. If `rev` is not `HEAD` and the refs have it, the answer
    /// can have no [`Refs::head`]. The default answer is [`Source::refs`].
    ///
    /// [`names_other_ref`]: crate::names_other_ref
    fn refs_for(&mut self, url: &str, rev: &str) -> Result<Refs, SourceError> {
        let _ = rev;
        self.refs(url)
    }

    /// The commit of the object `oid` in the remote at `url`, if the remote
    /// has the object. `oid` is a full hash. For an annotated tag the
    /// answer is the commit of the tag. Lake fetches a full hash with
    /// `git fetch origin HASH`.
    fn commit(&mut self, url: &str, oid: &str) -> Result<Option<String>, SourceError>;

    /// The commit of a short hash in the remote at `url`. Lake before
    /// Lean v4.35 lets `git rev-parse` read short hashes in a new clone.
    /// The default answer is `None`.
    fn short_commit(&mut self, url: &str, rev: &str) -> Result<Option<String>, SourceError> {
        let _ = (url, rev);
        Ok(None)
    }

    /// The error for a revision that is not in the answer of
    /// [`Source::refs`], when that answer can be old. The remote can have
    /// the revision now, so the resolver gives this error in place of "not
    /// found". The default answer is `None`: the refs are the refs of now.
    fn missing_ref(&mut self, url: &str, rev: &str) -> Option<SourceError> {
        let _ = (url, rev);
        None
    }

    /// The bytes of a file, or `None` if there is no file.
    fn read(&mut self, at: &Location) -> Result<Option<Vec<u8>>, SourceError>;

    /// Whether a file or a directory exists.
    fn exists(&mut self, at: &Location) -> Result<bool, SourceError>;

    /// The `require`s of the lakefile at `at`, in the order of the file.
    /// `name` is the name that the workspace gives the package, as in the
    /// manifest. Lake gives it to the lakefile, which can read it with
    /// `__name__`. The error is the message of the lakefile reader.
    fn requires(
        &mut self,
        name: &Name,
        at: &Location,
        lang: ConfigLang,
    ) -> Result<Vec<Require>, SourceError>;

    /// The Reservoir package `scope/name`, or `None` if Reservoir does not
    /// have it.
    fn reservoir_package(
        &mut self,
        scope: &str,
        name: &str,
    ) -> Result<Option<Package>, SourceError>;

    /// The versions of the Reservoir package `scope/name`, newest first.
    fn reservoir_versions(&mut self, scope: &str, name: &str) -> Result<Vec<Version>, SourceError>;
}
