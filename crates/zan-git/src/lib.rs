//! Git sources for zan.
//!
//! zan keeps one bare repository for each remote in the store, in
//! `git-v1/<16 hex digits>/`. The name is the start of the BLAKE3 hash of
//! the normalized URL ([`RemoteUrl::normalized`]). Each fetch asks for one
//! commit and no trees or files ([`FILTER`]). git fetches the trees and the
//! files of a commit when zan checks it out or reads a file.
//!
//! A package in `.lake/packages/<name>` is a checkout with a small `.git`
//! of its own ([`Repo::checkout`]). Its pack holds the objects of the
//! revision and the commits of its history. The pack is a hard link to the
//! pack of the revision in the store, so on one file system no object is
//! stored twice. The package does not need the store: a removal of the
//! store or of zan leaves it valid for Lake and git. `HEAD` and
//! `remote.origin.url` match the manifest, so Lake finds the package up to
//! date and does not clone it.
//!
//! On Unix the store also keeps the checked-out files of each revision in
//! `git-v1/<id>/zan-trees/<rev>/`. A later checkout copies them, as clones
//! where the file system can clone, and writes the git index with the stat
//! data of the copies, so `git status` reads no file. A package gets
//! copies and not hard links, so an edit in one project does not change
//! the store or another project.
//!
//! zan runs the `git` program ([`Git`]). It keeps the user's git config
//! and sets only the allowed protocols and a few settings of the store. A
//! URL from a dependency can use only https and ssh ([`Origin`]).
//!
//! With [`Git::offline`], git uses no network. The commits and the files
//! come from the store, and the refs from the last answer of the remote
//! ([`RemoteRefs::saved`]). Data that is not there is [`Error::Offline`].
//!
//! ```no_run
//! use std::path::Path;
//! use zan_git::{Git, GitStore, Origin, RemoteUrl, Rev};
//!
//! let store = zan_store::Store::open("/home/me/.cache/zan")?;
//! let git = Git::find("git")?;
//! let repos = GitStore::new(&store, git);
//! let url = "https://github.com/leanprover-community/batteries";
//! let remote = RemoteUrl::parse(url, Origin::User)?;
//! let rev: Rev = "8d6c853f11a5172efa0e96b9f2be1a83d861cdd9".parse()?;
//! let repo = repos.open(&remote)?;
//! repo.checkout(&rev, Path::new(".lake/packages/batteries"), url, &remote)?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

mod clone;
mod config;
mod error;
mod files;
mod git;
#[cfg(unix)]
mod index;
mod lock;
mod pack;
mod peek;
mod quarantine;
mod refs;
mod repo;
mod rev;
mod toolchain_file;
#[cfg(unix)]
mod tree;
mod url;
mod verify;

pub use clone::{Change, ChangedPath, CloneState};
pub use error::{Error, NotInStore};
pub use files::Files;
pub use git::{Git, GitVersion, MIN_VERSION};
pub use pack::{
    DamagedPack, PACK_THREADS, PACKS, RemovedPacks, TREES, UnreadablePack, VerifiedPacks,
    remove_unused_packs, verify_packs,
};
pub use peek::{PEEK_FILTER, Peek};
pub use quarantine::Quarantine;
pub use repo::{BUCKET, FILTER, GitStore, NotRemoved, RemoteRef, RemoteRefs, Repo};
pub use rev::Rev;
pub use toolchain_file::{SavedFile, TOOLCHAIN_FILES};
#[cfg(unix)]
pub use tree::{VerifiedTrees, verify_trees};
pub use url::{Origin, RemoteUrl, RepoId, Scheme, redact};
pub use verify::{Verdict, verify};
