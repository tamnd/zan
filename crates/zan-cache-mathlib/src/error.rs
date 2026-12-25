//! The error type of `zan-cache-mathlib`.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use zan_errors::{Code, Diagnostic};

/// A shared dependency that the project and Mathlib pin to different
/// sources.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mismatch {
    /// The name of the package.
    pub name: String,
    /// The source in the manifest of the project.
    pub project: String,
    /// The source in the manifest of Mathlib.
    pub mathlib: String,
    /// The project gets the package from another dependency, not from its
    /// own lakefile.
    pub inherited: bool,
}

/// An error from `zan cache get` for the Mathlib cache.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The project has no `lake-manifest.json`.
    NoManifest(PathBuf),
    /// A manifest cannot be read.
    Manifest {
        /// The manifest file.
        path: PathBuf,
        /// The cause.
        source: zan_manifest::Error,
    },
    /// A package of the manifest is not on disk.
    PackageMissing {
        /// The name of the package.
        name: String,
        /// The directory where Lake puts the package.
        dir: PathBuf,
    },
    /// No entry of the search path has the `Mathlib` module.
    NoMathlib,
    /// No entry of the search path has the root of a module.
    UnknownPrefix {
        /// The module.
        module: String,
        /// The search path.
        search_path: Vec<PathBuf>,
    },
    /// A source file is not UTF-8.
    NotUtf8(PathBuf),
    /// The import header of a source file cannot be parsed.
    Header {
        /// The source file.
        path: PathBuf,
        /// The cause.
        source: zan_imports::ParseError,
    },
    /// The imports form a cycle.
    Cycle(String),
    /// An argument does not name a module, a file or a directory.
    BadArgument {
        /// The argument.
        argument: String,
        /// Why the argument is not valid.
        reason: String,
    },
    /// The project and Mathlib use different toolchains.
    ToolchainMismatch {
        /// The toolchain of the project.
        project: String,
        /// The toolchain of Mathlib.
        mathlib: String,
        /// The `lean-toolchain` file of Mathlib.
        file: PathBuf,
    },
    /// The project pins shared dependencies to other sources than Mathlib.
    ManifestMismatch(Vec<Mismatch>),
    /// A setting has a value that is not valid.
    Setting {
        /// The flag or the environment variable.
        name: &'static str,
        /// The value.
        value: String,
        /// The values that are valid.
        expected: &'static str,
    },
    /// Some downloads failed.
    Download {
        /// The number of files that failed.
        failed: usize,
        /// The first failure.
        first: Box<Error>,
    },
    /// The request failed.
    Http(zan_http::Error),
    /// The download is not an `.ltar` file.
    NotLtar {
        /// The URL.
        url: String,
        /// The first bytes, as hex.
        start: String,
    },
    /// The toolchain has no `leantar`.
    NoLeantar(PathBuf),
    /// There is no toolchain, so there is no `leantar`. The caller of
    /// [`crate::Leantar::later`] knows why.
    NoToolchain,
    /// A file that zan unpacked does not have the hash in its trace, also
    /// after zan downloaded the `.ltar` file again.
    Damaged {
        /// The module, for example `Mathlib.Algebra.Group.Defs`.
        module: String,
        /// The file, relative to the project.
        path: PathBuf,
        /// What is wrong, for example `has the hash 0000000000000001, but
        /// the trace says 47b9a79f0c14f079`.
        why: String,
    },
    /// A `.ltar` file in the cache is damaged (see [`crate::trial`]).
    BadArchive {
        /// The module, for example `Mathlib.Algebra.Group.Defs`.
        module: String,
        /// The `.ltar` file in the cache.
        path: PathBuf,
        /// What is wrong, for example `its header has no hash`.
        why: String,
    },
    /// `leantar` cannot unpack a `.ltar` file, and zan is offline, so it
    /// keeps the file and does not download it again.
    Unreadable {
        /// The module, for example `Mathlib.Algebra.Group.Defs`.
        module: String,
        /// The `.ltar` file in the cache.
        path: PathBuf,
    },
    /// `leantar` failed.
    Leantar {
        /// The exit status, as text.
        status: String,
        /// The number of files in the batch.
        files: usize,
    },
    /// zan cannot read the cache key from the Mathlib checkout (see
    /// [`crate::key`]), so it cannot name the `.ltar` files. Mathlib's own
    /// `lake exe cache get` can.
    CacheKey {
        /// What zan did not find, for example ``Mathlib has no
        /// `Cache/IO.lean` ``.
        why: String,
    },
    /// The store failed, for example while it built or locked a tree.
    Store(zan_store::Error),
    /// zan could not take the lock of the links of the project (see
    /// [`crate::tree::LOCK`]).
    ProjectLock(zan_fs::LockError),
    /// A file system operation failed.
    Io {
        /// The operation, for example `read`.
        op: &'static str,
        /// The path.
        path: PathBuf,
        /// The cause.
        source: io::Error,
    },
}

impl Error {
    /// Make an [`Error::Io`].
    pub(crate) fn io(op: &'static str, path: &Path, source: io::Error) -> Self {
        Error::Io {
            op,
            path: path.to_path_buf(),
            source,
        }
    }

    /// Make an [`Error::Io`] from an error of `zan-fs`.
    pub(crate) fn fs(error: &zan_fs::Error) -> Self {
        let source = io::Error::new(error.kind(), error.io().to_string());
        Error::io(error.op(), error.path(), source)
    }

    /// The zan error code for this error.
    pub fn code(&self) -> Code {
        match self {
            Error::NoManifest(_) | Error::Manifest { .. } => Code::ManifestUnreadable,
            Error::PackageMissing { .. } | Error::NoMathlib => Code::UnknownPackage,
            Error::UnknownPrefix { .. }
            | Error::NotUtf8(_)
            | Error::Header { .. }
            | Error::BadArgument { .. } => Code::UnknownModule,
            Error::Cycle(_) => Code::ImportCycle,
            Error::ToolchainMismatch { .. } => Code::ToolchainConflict,
            Error::ManifestMismatch(_) => Code::NameConflict,
            Error::Setting { .. } => Code::SettingInvalid,
            Error::Download { first, .. } => first.code(),
            Error::Http(e) => e.code(),
            Error::Store(e) => e.code(),
            Error::ProjectLock(zan_fs::LockError::Io(e)) => Code::of_io(e.io()),
            Error::ProjectLock(_) => Code::LockTimeout,
            Error::NotLtar { .. }
            | Error::Damaged { .. }
            | Error::BadArchive { .. }
            | Error::Unreadable { .. } => Code::VerifyFailed,
            Error::NoLeantar(_) | Error::NoToolchain => Code::ArtifactMissing,
            Error::Leantar { .. } | Error::CacheKey { .. } => Code::ToolOutput,
            Error::Io { source, .. } => Code::of_io(source),
        }
    }

    /// Make a diagnostic with the code, the message, the causes and the
    /// hints.
    pub fn to_diagnostic(&self) -> Diagnostic {
        match self {
            Error::Http(e) => return e.to_diagnostic(),
            Error::Store(e) => return e.to_diagnostic(),
            Error::Manifest { path, source } => {
                return source.to_diagnostic(&path.display().to_string());
            }
            _ => {}
        }
        let mut diagnostic = Diagnostic::new(self.code(), self.to_string());
        if let Some(source) = std::error::Error::source(self) {
            diagnostic = diagnostic.cause_chain(source);
        }
        match self {
            Error::NoManifest(_) => diagnostic.hint("Run `lake update` to write the manifest"),
            Error::PackageMissing { .. } => {
                diagnostic.hint("Run `lake env` to let Lake clone the packages of the manifest")
            }
            Error::NoMathlib => diagnostic.hint("Add `require mathlib` to the lakefile"),
            Error::UnknownPrefix { search_path, .. } => {
                for entry in search_path {
                    diagnostic = diagnostic.detail(entry.display().to_string());
                }
                diagnostic
            }
            Error::ToolchainMismatch { file, .. } => diagnostic.hint(format!(
                "Run `cp {} lean-toolchain` to use the toolchain of Mathlib",
                file.display()
            )),
            Error::ManifestMismatch(list) => {
                for m in list {
                    diagnostic = diagnostic.detail(format!(
                        "{}: project {}, Mathlib {}",
                        m.name, m.project, m.mathlib
                    ));
                }
                if list.iter().any(|m| !m.inherited) {
                    diagnostic = diagnostic.hint(
                        "Remove these packages from the lakefile, so that they come from Mathlib",
                    );
                }
                if list.iter().any(|m| m.inherited) {
                    diagnostic = diagnostic
                        .hint("Put `require mathlib` last in the lakefile, then run `lake update`");
                }
                diagnostic
            }
            Error::Download { first, .. } => {
                let inner = first.to_diagnostic();
                for cause in std::iter::once(inner.message())
                    .chain(inner.causes().iter().map(String::as_str))
                {
                    diagnostic = diagnostic.cause(cause);
                }
                diagnostic.hint("Run the command again. zan keeps the files that it downloaded")
            }
            Error::NotLtar { .. } => {
                diagnostic.hint("Check the proxy settings, or set `HTTPS_PROXY`")
            }
            Error::Damaged { why, .. } => diagnostic.cause(why.clone()).hint(
                "zan removed the files. Run the command again later, or build the module with `lake build`",
            ),
            Error::BadArchive { why, .. } => diagnostic
                .cause(why.clone())
                .hint("Run `zan cache get --force`, then run the same command again"),
            Error::Unreadable { .. } => diagnostic.hint(
                "zan is offline, so it kept the file. Run `zan cache get` when you are online, and zan downloads the file again",
            ),
            Error::NoLeantar(_) => diagnostic
                .hint("Lean v4.30.0-rc1 and later have `leantar`, and zan has its own for Lean v4.25.0-rc2 to v4.29.x. For older releases and for nightly toolchains before March 2026, zan cannot unpack the Mathlib cache. Run Mathlib's own get with the Lake of the toolchain: `\"$(zan toolchain which lake)\" exe cache get`"),
            Error::ProjectLock(
                zan_fs::LockError::Timeout { .. } | zan_fs::LockError::WouldBlock { .. },
            ) => diagnostic
                .hint("Wait for the other zan process to finish, then run the command again"),
            Error::Io { path, source, .. } => diagnostic.in_use_hint(path, source),
            _ => diagnostic,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NoManifest(path) => {
                write!(f, "the project has no manifest `{}`", path.display())
            }
            Error::Manifest { path, .. } => {
                write!(f, "failed to read the manifest `{}`", path.display())
            }
            Error::PackageMissing { name, dir } => {
                write!(f, "the package `{name}` is not in `{}`", dir.display())
            }
            Error::NoMathlib => f.write_str("Mathlib is not a dependency of this project"),
            Error::UnknownPrefix { module, .. } => {
                let root = module.split('.').next().unwrap_or(module);
                write!(
                    f,
                    "unknown module prefix `{root}`: no entry of the search path has a directory `{root}` or a file `{root}.lean`"
                )
            }
            Error::NotUtf8(path) => write!(f, "the file `{}` is not UTF-8", path.display()),
            Error::Header { path, .. } => {
                write!(f, "failed to parse the imports of `{}`", path.display())
            }
            Error::Cycle(module) => write!(f, "the imports of `{module}` form a cycle"),
            Error::BadArgument { argument, reason } => {
                write!(f, "the argument `{argument}` is not valid: {reason}")
            }
            Error::ToolchainMismatch {
                project, mathlib, ..
            } => write!(
                f,
                "the project uses the toolchain {project}, but Mathlib uses {mathlib}"
            ),
            Error::ManifestMismatch(list) => write!(
                f,
                "the project pins {} to other versions than Mathlib",
                if list.len() == 1 {
                    "1 shared package".to_owned()
                } else {
                    format!("{} shared packages", list.len())
                }
            ),
            Error::Setting {
                name,
                value,
                expected,
            } => write!(f, "`{name}` is `{value}`, but it must be {expected}"),
            Error::Download { failed, .. } => {
                if *failed == 1 {
                    f.write_str("1 download failed")
                } else {
                    write!(f, "{failed} downloads failed")
                }
            }
            Error::Http(e) => e.fmt(f),
            Error::NotLtar { url, start } if start.is_empty() => {
                write!(f, "the download from {url} is empty")
            }
            Error::NotLtar { url, start } => write!(
                f,
                "the download from {url} is not an .ltar file (it starts with {start})"
            ),
            Error::NoLeantar(path) => {
                write!(f, "the toolchain has no `leantar` at `{}`", path.display())
            }
            Error::NoToolchain => write!(f, "there is no toolchain to unpack the files with"),
            Error::CacheKey { why } => write!(
                f,
                "zan cannot compute the names of the Mathlib cache files: {why}"
            ),
            Error::Damaged { module, path, .. } => write!(
                f,
                "the file `{}` of `{module}` does not match its trace, also after a new download",
                path.display()
            ),
            Error::BadArchive { module, path, .. } => write!(
                f,
                "the file `{}` with the build files of `{module}` is damaged",
                path.display()
            ),
            Error::Unreadable { module, path } => write!(
                f,
                "`leantar` cannot unpack the file `{}` of `{module}`",
                path.display()
            ),
            Error::Leantar { status, files } => {
                write!(
                    f,
                    "leantar failed with {status} on a batch of {files} files"
                )
            }
            Error::Store(e) => e.fmt(f),
            Error::ProjectLock(_) => f.write_str("failed to lock the build files of the project"),
            Error::Io { op, path, .. } => write!(f, "failed to {op} `{}`", path.display()),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Manifest { source, .. } => Some(source),
            Error::Header { source, .. } => Some(source),
            Error::Http(e) => e.source(),
            Error::Store(e) => e.source(),
            Error::ProjectLock(e) => Some(e),
            Error::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}
