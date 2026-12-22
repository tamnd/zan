//! Checks a package checkout as Lake checks it, without starting git.

use std::fs;
use std::path::{Path, PathBuf};

use crate::config;
use crate::error::Error;
use crate::repo::{BUCKET, GitStore};
use crate::rev::Rev;

/// The state of a package directory, `.lake/packages/<name>`.
///
/// The notes tell what Lake does in each state. They come from tests with
/// Lake of Lean v4.32.0, v4.36.0, v4.37.1 and v4.38.0-rc2.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Verdict {
    /// A zan checkout at the right commit and URL, and its store
    /// repository is in place. Lake uses it with no fetch.
    Ok,
    /// The directory or its `.git` is missing. Lake clones the package
    /// again.
    NoGit,
    /// `HEAD` is not the commit of the manifest. Lake fetches and checks
    /// out the commit of the manifest.
    HeadMoved {
        /// The text of `HEAD`.
        head: String,
    },
    /// `remote.origin.url` is not the URL of the manifest. Lake of Lean
    /// v4.35 and newer sets the URL. Lake of Lean v4.34 and older prints
    /// "URL has changed; deleting ... and cloning again" and clones again,
    /// when `HEAD` is not the commit of the manifest too.
    UrlChanged {
        /// The URL in `.git/config`, or empty if it has none.
        url: String,
    },
    /// A `.git` that zan did not write, for example a clone by Lake. It
    /// has the right commit and URL.
    NotZan,
    /// The store repository that the alternates name is missing, for
    /// example after `zan cache clean` or a move of the store. The checks of
    /// Lake still pass, because they read only `HEAD` and the config. Then:
    /// - with network, git prints "unable to normalize alternate object
    ///   path", fetches the objects again into the package, and
    ///   `git status` is clean after that;
    /// - offline, `git diff HEAD` fails with "bad object HEAD", and
    ///   `lake build` builds but warns "repository '...' has local changes".
    ///
    /// `zan sync` checks out the package again.
    StoreMissing {
        /// The path in `objects/info/alternates`.
        alternates: PathBuf,
    },
    /// The alternates name a directory that exists but is not the store
    /// repository of this store, for example the old place of a store that
    /// was copied. [`crate::Repo::relink`] repairs it.
    StoreMoved {
        /// The path in `objects/info/alternates`.
        alternates: PathBuf,
    },
}

impl GitStore {
    /// Checks the package directory `dir` against the commit `rev` and
    /// the URL `manifest_url` of the manifest. It reads files only.
    pub fn verify(&self, dir: &Path, rev: &Rev, manifest_url: &str) -> Result<Verdict, Error> {
        let git_dir = dir.join(".git");
        let Some(head) = read(&git_dir.join("HEAD"))? else {
            return Ok(Verdict::NoGit);
        };
        let head = head.trim();
        if head != rev.as_str() {
            return Ok(Verdict::HeadMoved {
                head: head.to_owned(),
            });
        }
        let entries = config::parse(&read(&git_dir.join("config"))?.unwrap_or_default());
        let url = config::get(&entries, "remote", "origin", "url").unwrap_or_default();
        if url != manifest_url {
            return Ok(Verdict::UrlChanged { url });
        }
        let store = config::get(&entries, "zan", "", "store");
        let Some(id) = store
            .as_deref()
            .and_then(|s| s.strip_prefix(BUCKET)?.strip_prefix('/'))
            .filter(|id| id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        else {
            return Ok(Verdict::NotZan);
        };
        let line = read(&git_dir.join("objects/info/alternates"))?.unwrap_or_default();
        let alternates = PathBuf::from(line.lines().next().unwrap_or_default());
        if !alternates.is_dir() {
            return Ok(Verdict::StoreMissing { alternates });
        }
        let want = self.dir().join(id).join("objects");
        if !same_dir(&alternates, &want) {
            return Ok(Verdict::StoreMoved { alternates });
        }
        Ok(Verdict::Ok)
    }
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn read(path: &Path) -> Result<Option<String>, Error> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(Error::io("read", path)(e)),
    }
}
