//! Errors of the toolchain commands.

use std::fmt;
use std::io;
use std::path::PathBuf;

use zan_catalogue::Platform;
use zan_errors::{Code, Diagnostic};
use zan_version::{Channel, NameError};

use crate::channel_file::ChannelFileError;

/// How many installed toolchains [`Error::Offline`] names.
const OFFLINE_INSTALLED: usize = 5;

/// An error of a toolchain command.
#[derive(Debug)]
pub enum Error {
    /// zan found no home directory. The value is the variable that is not set.
    NoHome(&'static str),
    /// The name does not follow the grammar of toolchain names.
    Name(NameError),
    /// The name is a path or a linked toolchain, not a release.
    NotRelease(String),
    /// The catalogue has no such origin.
    UnknownOrigin(String),
    /// The catalogue has no such release.
    UnknownRelease(String),
    /// zan cannot resolve this channel for the origin.
    Channel {
        /// The origin.
        origin: String,
        /// The channel.
        channel: Channel,
    },
    /// The release has no archive for the platform.
    NoPlatformBuild {
        /// The canonical toolchain name.
        name: String,
        /// The platform.
        platform: Platform,
    },
    /// The catalogue has no SHA-256 for the archive.
    NoChecksum {
        /// The canonical toolchain name.
        name: String,
        /// The file name of the archive.
        asset: String,
    },
    /// The extracted toolchain is not the tree in the catalogue.
    TreeMismatch {
        /// The canonical toolchain name.
        name: String,
        /// The tree in the catalogue.
        expected: String,
        /// The tree of the extracted files.
        actual: String,
    },
    /// zan did not install this toolchain.
    NotInstalled {
        /// The canonical toolchain name.
        name: String,
        /// The directory of the toolchain in elan's home, if elan has it.
        elan: Option<PathBuf>,
    },
    /// The toolchain is not installed, and zan is offline, so it cannot
    /// install it or resolve its channel.
    Offline {
        /// The toolchain or the channel.
        name: String,
        /// The URL of the archive, if the catalogue knows it.
        url: Option<String>,
        /// The installed toolchains of the same origin, newest first.
        installed: Vec<String>,
    },
    /// A linked toolchain of elan points to a directory that is missing or
    /// has no `bin/lean`.
    BrokenLink {
        /// The name of the link.
        name: String,
        /// The link in the toolchains of elan.
        link: PathBuf,
        /// The target of the link.
        target: PathBuf,
        /// Whether the target exists. It has no `bin/lean` then.
        exists: bool,
        /// The release, if the target was a toolchain of zan.
        release: Option<String>,
    },
    /// Links of elan point to the toolchain, so zan does not remove it.
    Linked {
        /// The canonical toolchain name.
        name: String,
        /// The links in the toolchains of elan.
        links: Vec<PathBuf>,
    },
    /// No setting names a toolchain for the directory.
    NoToolchain,
    /// A `lean-toolchain` file is empty or has a name that is not valid.
    ToolchainFile {
        /// The file.
        path: PathBuf,
        /// The first line, trimmed.
        line: String,
        /// Why the name is not valid. `None` for an empty file or a file
        /// that is not UTF-8.
        error: Option<NameError>,
    },
    /// A `leanpkg.toml` file is not valid.
    Leanpkg {
        /// The file.
        path: PathBuf,
        /// What is wrong.
        message: String,
    },
    /// A settings file is not valid.
    Setting {
        /// The file.
        path: PathBuf,
        /// What is wrong.
        message: String,
    },
    /// No directory from the start to the root has a lakefile.
    NoProject(PathBuf),
    /// zan cannot read its record of projects, so it cannot tell which
    /// projects exist.
    Projects {
        /// The file.
        path: PathBuf,
        /// What is wrong.
        message: String,
    },
    /// The toolchain has no such program.
    NoProgram {
        /// The toolchain.
        name: String,
        /// The program.
        program: String,
        /// The `bin` directory of the toolchain.
        dir: PathBuf,
    },
    /// `<origin>:lean-toolchain` names no toolchain.
    ChannelFile(ChannelFileError),
    /// The caller asked [`install_until`](crate::install_until) to stop,
    /// and the install stopped before the end. Nothing new is in the
    /// store. The caller asked for it, so it does not show this error.
    Stopped(String),
    /// A lock was not free.
    Lock(zan_fs::LockError),
    /// The download or the extraction failed.
    Fetch(zan_fetch::Error),
    /// The store failed.
    Store(zan_store::Error),
    /// A file operation failed.
    Io {
        /// The operation, for example "read directory".
        op: &'static str,
        /// The path.
        path: PathBuf,
        /// The error.
        source: io::Error,
    },
}

impl Error {
    pub(crate) fn io(op: &'static str, path: impl Into<PathBuf>) -> impl FnOnce(io::Error) -> Self {
        let path = path.into();
        move |source| Error::Io { op, path, source }
    }

    /// The error for a lock in the store. If the user cannot write there,
    /// the hint says so.
    pub fn store_lock(e: zan_fs::LockError) -> Self {
        if e.is_not_writable() {
            Error::Store(e.into())
        } else {
            Error::Lock(e)
        }
    }

    /// The zan error code for this error.
    pub fn code(&self) -> Code {
        match self {
            Error::NoHome(_) | Error::Stopped(_) => Code::Internal,
            Error::Io { source, .. } => Code::of_io(source),
            Error::Name(_)
            | Error::NotRelease(_)
            | Error::UnknownOrigin(_)
            | Error::UnknownRelease(_)
            | Error::Channel { .. }
            | Error::NotInstalled { .. }
            | Error::NoProgram { .. } => Code::UnknownToolchain,
            Error::NoToolchain | Error::ToolchainFile { .. } | Error::Leanpkg { .. } => {
                Code::ToolchainFileInvalid
            }
            Error::Setting { .. } => Code::SettingInvalid,
            Error::Offline { .. } => Code::OfflineMissing,
            Error::BrokenLink { .. } => Code::LinkTargetMissing,
            Error::Linked { .. } => Code::ToolchainLinked,
            Error::NoProject(_) => Code::NoProject,
            Error::Projects { .. } => Code::ProjectsUnreadable,
            Error::NoPlatformBuild { .. } => Code::NoPlatformBuild,
            Error::NoChecksum { .. } => Code::ChecksumMismatch,
            Error::TreeMismatch { .. } => Code::VerifyFailed,
            Error::Lock(zan_fs::LockError::Io(e)) => Code::of_io(e.io()),
            Error::Lock(_) => Code::LockTimeout,
            Error::ChannelFile(e) => e.code(),
            Error::Fetch(e) => e.code(),
            Error::Store(e) => e.code(),
        }
    }

    /// Make a diagnostic with the code, the message, the causes and a hint.
    pub fn to_diagnostic(&self) -> Diagnostic {
        match self {
            Error::ChannelFile(e) => return e.to_diagnostic(),
            Error::Fetch(e) => return e.to_diagnostic(),
            Error::Store(e) => return e.to_diagnostic(),
            _ => {}
        }
        let mut diagnostic = Diagnostic::new(self.code(), self.to_string());
        if let Some(source) = std::error::Error::source(self) {
            diagnostic = diagnostic.cause_chain(source);
        }
        match self {
            Error::NoHome(_) => diagnostic.hint("Set `ZAN_CACHE_DIR` to the directory of the store"),
            Error::UnknownRelease(_) | Error::UnknownOrigin(_) => diagnostic
                .cause("this zan knows the releases of `leanprover/lean4` and the nightly builds of the last 120 days")
                .hint("Run `zan toolchain list` to see the newest releases. A newer zan knows newer releases"),
            Error::NoChecksum { .. } => diagnostic
                .cause("GitHub publishes no SHA-256 for releases before v4.20.0, so zan cannot verify the download")
                .hint("Use v4.20.0 or a newer release"),
            Error::TreeMismatch { .. } => {
                diagnostic.hint("Run the command again. If it fails again, report it")
            }
            Error::NotInstalled { elan: Some(_), name } => diagnostic
                .cause("elan installed this toolchain, and zan does not remove the toolchains of elan")
                .hint(format!("Run `elan toolchain uninstall {name}`")),
            Error::NotInstalled { elan: None, .. } => {
                diagnostic.hint("Run `zan toolchain list` to see the installed toolchains")
            }
            Error::BrokenLink {
                link,
                release: Some(release),
                ..
            } => diagnostic.hint(format!(
                "Run `zan toolchain install {release}` to install the target again, or remove the link `{}`",
                link.display()
            )),
            Error::BrokenLink { link, .. } => diagnostic.hint(format!(
                "Build the toolchain at the target again, or remove the link `{}`",
                link.display()
            )),
            Error::Linked { links, .. } => {
                let names: Vec<String> = links
                    .iter()
                    .map(|l| format!("`{}`", l.display()))
                    .collect();
                diagnostic
                    .cause("the toolchain would stop working through these links")
                    .hint(format!("Remove the links first: {}", names.join(", ")))
            }
            Error::NoToolchain => diagnostic
                .cause("no `+toolchain` argument, `ZAN_TOOLCHAIN`, `ELAN_TOOLCHAIN`, override, `lean-toolchain` file or default names a toolchain")
                .hint("Run `zan toolchain default stable`, or `zan new` to make a project"),
            Error::ToolchainFile { error, .. } => {
                let diagnostic = match error {
                    Some(e) => diagnostic.cause(e.to_string()),
                    None => diagnostic,
                };
                diagnostic.hint(
                    "Write one toolchain name on the first line, for example `leanprover/lean4:v4.37.1`, `v4.37.1`, `stable` or the path of a toolchain",
                )
            }
            Error::Setting { .. } => diagnostic.hint("Correct the file, or remove it"),
            Error::Projects { .. } => diagnostic
                .cause("zan cannot tell which projects use which toolchain, so no toolchain is unused, and `zan gc` removes nothing")
                .hint("Correct the file, or remove it and the directory `projects-used` next to it. zan records each project again when you next use it"),
            Error::Offline { url, installed, .. } => {
                if let Some(url) = url {
                    diagnostic = diagnostic.detail(format!("zan would download it from {url}"));
                }
                if !installed.is_empty() {
                    let newest = &installed[..installed.len().min(OFFLINE_INSTALLED)];
                    let more = match installed.len() - newest.len() {
                        0 => String::new(),
                        more => format!(" and {more} more"),
                    };
                    diagnostic =
                        diagnostic.detail(format!("installed toolchains of the same origin: {}{more}", newest.join(", ")));
                }
                diagnostic.hint("Run the same command once without --offline")
            }
            Error::NoProject(_) => diagnostic.hint(
                "Run the command in a project, or use `zan toolchain pin --override` to set the toolchain of a directory",
            ),
            Error::NoProgram { dir, .. } => diagnostic
                .hint(format!("See the programs in `{}`", dir.display())),
            Error::Lock(zan_fs::LockError::Timeout { .. }) => {
                diagnostic.hint(
                    "Wait for the other zan process to finish, or set a longer wait, for example `ZAN_LOCK_TIMEOUT=30m`",
                )
            }
            Error::Io { path, source, .. } => diagnostic.in_use_hint(path, source),
            _ => diagnostic,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NoHome(var) => write!(f, "cannot find the store, because `{var}` is not set"),
            Error::Name(e) => e.fmt(f),
            Error::NotRelease(name) => {
                write!(
                    f,
                    "`{name}` is not a release, so zan cannot install or remove it"
                )
            }
            Error::UnknownOrigin(origin) => {
                write!(f, "zan cannot install toolchains from `{origin}` yet")
            }
            Error::UnknownRelease(name) => write!(f, "`{name}` is not a known release"),
            Error::Channel { origin, channel } => {
                write!(f, "zan cannot find a `{channel}` release of `{origin}`")
            }
            Error::NoPlatformBuild { name, platform } => {
                write!(f, "`{name}` has no build for `{platform}`")
            }
            Error::NoChecksum { name, asset } => {
                write!(f, "`{name}` has no published SHA-256 for `{asset}`")
            }
            Error::TreeMismatch {
                name,
                expected,
                actual,
            } => write!(
                f,
                "the files of `{name}` have tree {actual}, but the catalogue has tree {expected}"
            ),
            Error::NotInstalled { name, .. } => write!(f, "zan did not install `{name}`"),
            Error::Offline { name, .. } => {
                write!(f, "toolchain {name} is not installed and --offline is set")
            }
            Error::BrokenLink {
                name,
                target,
                exists,
                ..
            } => {
                if *exists {
                    write!(
                        f,
                        "the linked toolchain `{name}` points to `{}`, which has no `bin/lean`",
                        target.display()
                    )
                } else {
                    write!(
                        f,
                        "the linked toolchain `{name}` points to `{}`, which does not exist",
                        target.display()
                    )
                }
            }
            Error::Linked { name, links } => {
                if links.len() == 1 {
                    write!(f, "an elan link points to `{name}`, so zan keeps it")
                } else {
                    write!(
                        f,
                        "{} elan links point to `{name}`, so zan keeps it",
                        links.len()
                    )
                }
            }
            Error::NoToolchain => f.write_str("no toolchain is set for this directory"),
            Error::ToolchainFile { path, line, .. } if line.is_empty() => {
                write!(f, "`{}` has no toolchain name", path.display())
            }
            Error::ToolchainFile { path, line, .. } => write!(
                f,
                "`{}` names `{line}`, which is not a toolchain",
                path.display()
            ),
            Error::Leanpkg { path, message } | Error::Setting { path, message } => {
                write!(f, "`{}` is not valid: {message}", path.display())
            }
            Error::NoProject(dir) => write!(
                f,
                "no project in `{}` or in a parent directory",
                dir.display()
            ),
            Error::Projects { path, message } => write!(
                f,
                "zan cannot use its record of projects `{}`: {message}",
                path.display()
            ),
            Error::NoProgram { name, program, .. } => {
                write!(f, "`{name}` has no program `{program}`")
            }
            Error::Stopped(name) => write!(f, "zan stopped the install of `{name}`"),
            Error::Lock(e) => e.fmt(f),
            Error::ChannelFile(e) => e.fmt(f),
            Error::Fetch(e) => e.fmt(f),
            Error::Store(e) => e.fmt(f),
            Error::Io { op, path, .. } => write!(f, "failed to {op} `{}`", path.display()),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Lock(e) => e.source(),
            Error::ChannelFile(e) => e.source(),
            Error::Fetch(e) => e.source(),
            Error::Store(e) => e.source(),
            Error::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<zan_fetch::Error> for Error {
    fn from(e: zan_fetch::Error) -> Self {
        Error::Fetch(e)
    }
}

impl From<zan_store::Error> for Error {
    fn from(e: zan_store::Error) -> Self {
        Error::Store(e)
    }
}

impl From<zan_fs::LockError> for Error {
    fn from(e: zan_fs::LockError) -> Self {
        Error::Lock(e)
    }
}

impl From<zan_fs::Error> for Error {
    fn from(e: zan_fs::Error) -> Self {
        Error::Store(zan_store::Error::Fs(e))
    }
}
