//! Errors of `zan self`.

use std::fmt;
use std::io;
use std::path::PathBuf;

use zan_errors::{Code, Diagnostic};

use crate::receipt::Manager;

/// An error of `zan self update` or `zan self uninstall`.
#[derive(Debug)]
pub enum Error {
    /// zan found no home directory. The value is the variable that is not set.
    NoHome(&'static str),
    /// There is no install receipt, so the installer did not install zan.
    NoReceipt {
        /// The path of the receipt that zan looked for.
        path: PathBuf,
        /// The running zan.
        exe: PathBuf,
        /// The package manager that installed zan, if zan can tell.
        manager: Option<Manager>,
        /// The command was `zan self uninstall`, not `zan self update`.
        uninstall: bool,
    },
    /// The install receipt is not valid.
    Receipt {
        /// The receipt file.
        path: PathBuf,
        /// What is wrong.
        message: String,
    },
    /// The receipt is for a zan in a different directory.
    OtherInstall {
        /// The directory in the receipt.
        receipt_dir: PathBuf,
        /// The running executable.
        exe: PathBuf,
    },
    /// zan refuses to change a directory of elan.
    ElanDir(PathBuf),
    /// zan refuses to purge this directory, because it is the root, the
    /// home directory, a relative path or a directory that holds zan.
    UnsafePurge(PathBuf),
    /// zan has no release build for the platform of this binary.
    UnsupportedTarget,
    /// The text is not a zan version.
    BadVersion(String),
    /// The release list has no release that zan can install.
    NoRelease,
    /// The release does not exist, or it has no archive for the platform.
    UnknownVersion(String),
    /// The release list is not valid JSON or has an unknown form.
    ReleaseList {
        /// The URL of the list.
        url: String,
        /// What is wrong.
        message: String,
    },
    /// The checksum file has no line for the archive.
    NoChecksum {
        /// The file name of the archive.
        asset: String,
    },
    /// The SHA-256 of the archive is not the one in the checksum file.
    Checksum {
        /// The file name of the archive.
        asset: String,
        /// The SHA-256 in the checksum file.
        expected: String,
        /// The SHA-256 of the download.
        actual: String,
    },
    /// The archive is damaged or does not contain the binary.
    Archive {
        /// The file name of the archive.
        asset: String,
        /// What is wrong.
        message: String,
    },
    /// The new binary did not run, or it gave a different version.
    BadBinary {
        /// The version that zan expected.
        version: String,
        /// What the binary did.
        output: String,
    },
    /// A request failed.
    Http(zan_http::Error),
    /// A file operation of `zan-fs` failed.
    Fs(zan_fs::Error),
    /// Another `zan self` command holds the lock.
    Lock(zan_fs::LockError),
    /// A file operation failed.
    Io {
        /// The operation, for example "rename".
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

    /// The zan error code for this error.
    pub fn code(&self) -> Code {
        match self {
            Error::NoHome(_) => Code::Internal,
            Error::NoReceipt { .. }
            | Error::Receipt { .. }
            | Error::OtherInstall { .. }
            | Error::ElanDir(_)
            | Error::UnsafePurge(_) => Code::SettingInvalid,
            Error::UnsupportedTarget => Code::NoPlatformBuild,
            Error::BadVersion(_) | Error::NoRelease | Error::UnknownVersion(_) => {
                Code::VersionNotFound
            }
            Error::ReleaseList { .. }
            | Error::NoChecksum { .. }
            | Error::Checksum { .. }
            | Error::Archive { .. }
            | Error::BadBinary { .. } => Code::VerifyFailed,
            Error::Http(e) => e.code(),
            Error::Lock(zan_fs::LockError::Io(e)) | Error::Fs(e) => io_code(e.kind()),
            Error::Io { source, .. } => io_code(source.kind()),
            Error::Lock(_) => Code::LockTimeout,
        }
    }

    /// Make a diagnostic with the code, the message, the causes and a hint.
    pub fn to_diagnostic(&self) -> Diagnostic {
        if let Error::Http(e) = self {
            return e.to_diagnostic();
        }
        let mut diagnostic = Diagnostic::new(self.code(), self.to_string());
        if let Some(source) = std::error::Error::source(self) {
            diagnostic = diagnostic.cause_chain(source);
        }
        match self {
            Error::NoHome(var) => diagnostic.hint(format!(
                "Set `{var}`, or set `ZAN_HOME` to the data directory of zan"
            )),
            Error::NoReceipt {
                manager: Some(Manager::Cargo),
                uninstall: false,
                ..
            } => diagnostic
                .cause(format!("{} installed this zan", Manager::Cargo.name()))
                .hint(format!(
                    "Run `{}`, then `zan self install` to link the proxies to the new zan",
                    Manager::Cargo.update_command()
                )),
            Error::NoReceipt {
                manager: Some(manager),
                uninstall,
                ..
            } => diagnostic
                .cause(format!("{} installed this zan", manager.name()))
                .hint(format!(
                    "Run `{}`",
                    if *uninstall {
                        manager.uninstall_command()
                    } else {
                        manager.update_command()
                    }
                )),
            Error::NoReceipt {
                manager: None,
                uninstall: false,
                ..
            } => diagnostic
                .cause("the installer of zan writes the receipt, and a package manager does not")
                .hint("Update zan with the tool that installed it, or install zan again with the installer from https://zan.tamnd.com"),
            Error::NoReceipt {
                manager: None,
                uninstall: true,
                exe,
                ..
            } => diagnostic
                .cause("the installer of zan writes the receipt, and a package manager does not")
                .hint(format!(
                    "Remove `{}`, or remove zan with the tool that installed it",
                    exe.display()
                )),
            Error::Receipt { .. } => diagnostic
                .hint("Install zan again with the installer from https://zan.tamnd.com"),
            Error::OtherInstall { receipt_dir, .. } => diagnostic
                .cause("more than one zan is installed")
                .hint(format!(
                    "Use `{}` for this command, or remove the other zan",
                    receipt_dir.join(exe_name()).display()
                )),
            Error::ElanDir(_) => diagnostic
                .cause("zan never changes the files of elan")
                .hint("Install zan in a different directory, or set `ZAN_CACHE_DIR` and `ZAN_HOME` outside the home of elan"),
            Error::UnsafePurge(_) => diagnostic
                .hint("Set `ZAN_CACHE_DIR`, `ZAN_CONFIG_DIR` and `ZAN_HOME` to directories that only zan uses, or run the command without `--purge`"),
            Error::UnsupportedTarget => diagnostic
                .hint("Build zan from source with `cargo install --locked zan`"),
            Error::BadVersion(_) | Error::UnknownVersion(_) => diagnostic
                .hint("See the releases at https://github.com/tamnd/zan/releases"),
            Error::Checksum { .. } | Error::Archive { .. } | Error::BadBinary { .. } => {
                diagnostic.cause("zan did not change the installed files")
                    .hint("Run the command again. If it fails again, report it")
            }
            Error::Lock(zan_fs::LockError::Timeout { .. }) => {
                diagnostic.hint("Wait for the other zan process to finish")
            }
            _ => diagnostic,
        }
    }
}

fn io_code(kind: io::ErrorKind) -> Code {
    match kind {
        io::ErrorKind::PermissionDenied => Code::PermissionDenied,
        _ => Code::Internal,
    }
}

/// The file name of the zan executable on this platform.
pub(crate) fn exe_name() -> &'static str {
    if cfg!(windows) { "zan.exe" } else { "zan" }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NoHome(var) => write!(
                f,
                "cannot find the data directory of zan, because `{var}` is not set"
            ),
            Error::NoReceipt { path, .. } => write!(
                f,
                "zan cannot change this installation, because `{}` does not exist",
                path.display()
            ),
            Error::Receipt { path, message } => {
                write!(
                    f,
                    "the install receipt `{}` is not valid: {message}",
                    path.display()
                )
            }
            Error::OtherInstall { receipt_dir, exe } => write!(
                f,
                "the install receipt is for the zan in `{}`, but this zan is `{}`",
                receipt_dir.display(),
                exe.display()
            ),
            Error::ElanDir(path) => {
                write!(f, "`{}` is a directory of elan", path.display())
            }
            Error::UnsafePurge(path) => {
                write!(f, "zan refuses to remove `{}`", path.display())
            }
            Error::UnsupportedTarget => {
                f.write_str("zan publishes no release build for this platform")
            }
            Error::BadVersion(text) => write!(f, "`{text}` is not a zan version"),
            Error::NoRelease => f.write_str("the release list of zan has no release"),
            Error::UnknownVersion(version) => {
                write!(
                    f,
                    "zan {version} does not exist, or it has no build for this platform"
                )
            }
            Error::ReleaseList { url, message } => {
                write!(f, "the release list at {url} is not valid: {message}")
            }
            Error::NoChecksum { asset } => {
                write!(
                    f,
                    "the checksum file of the release has no line for `{asset}`"
                )
            }
            Error::Checksum {
                asset,
                expected,
                actual,
            } => write!(
                f,
                "`{asset}` has SHA-256 {actual}, but the checksum file has {expected}"
            ),
            Error::Archive { asset, message } => write!(f, "`{asset}` is not valid: {message}"),
            Error::BadBinary { version, output } => write!(
                f,
                "the new binary of zan {version} did not give its version: {output}"
            ),
            Error::Http(e) => e.fmt(f),
            Error::Fs(e) => e.fmt(f),
            Error::Lock(e) => e.fmt(f),
            Error::Io { op, path, .. } => write!(f, "cannot {op} `{}`", path.display()),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io { source, .. } => Some(source),
            Error::Lock(e) => std::error::Error::source(e),
            Error::Fs(e) => std::error::Error::source(e),
            _ => None,
        }
    }
}

impl From<zan_http::Error> for Error {
    fn from(e: zan_http::Error) -> Self {
        Error::Http(e)
    }
}

impl From<zan_fs::Error> for Error {
    fn from(e: zan_fs::Error) -> Self {
        Error::Fs(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes() {
        assert_eq!(Error::UnsupportedTarget.code(), Code::NoPlatformBuild);
        assert_eq!(Error::NoRelease.code(), Code::VersionNotFound);
        let e = Error::Checksum {
            asset: "a".into(),
            expected: "1".into(),
            actual: "2".into(),
        };
        assert_eq!(e.code(), Code::VerifyFailed);
        assert_eq!(e.to_diagnostic().hints().len(), 1);
        let no_receipt = |manager, uninstall| {
            Error::NoReceipt {
                path: "/h/receipt.json".into(),
                exe: "/h/bin/zan".into(),
                manager,
                uninstall,
            }
            .to_diagnostic()
        };
        let d = no_receipt(Some(Manager::Homebrew), false);
        assert_eq!(d.code(), Code::SettingInvalid);
        assert_eq!(d.hints(), ["Run `brew upgrade zan`"]);
        let d = no_receipt(Some(Manager::Scoop), false);
        assert_eq!(d.hints(), ["Run `scoop update zan`"]);
        let d = no_receipt(Some(Manager::Cargo), false);
        assert_eq!(
            d.hints(),
            [
                "Run `cargo install --locked zan`, then `zan self install` to link the proxies to the new zan"
            ]
        );
        let d = no_receipt(Some(Manager::Cargo), true);
        assert_eq!(d.hints(), ["Run `cargo uninstall zan`"]);
        let d = no_receipt(None, true);
        assert_eq!(
            d.hints(),
            ["Remove `/h/bin/zan`, or remove zan with the tool that installed it"]
        );
    }
}
