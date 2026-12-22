//! The errors of the resolver.

use std::fmt;

use zan_errors::{Code, Diagnostic};

use crate::path::Refusal;
use crate::require::lean_repr;
use crate::{InputVer, SourceError};

/// A failure of the resolver.
///
/// `Display` gives the text of Lake for the same failure, with paths
/// relative to the workspace directory. When the resolver fails, Lake
/// does not write the manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// `lake update NAME` names a package that is not a `require` of the
    /// root and not an entry of the manifest.
    UnknownPackage {
        /// The name, as the user gave it.
        name: String,
    },
    /// Lake cannot read the manifest of the workspace, and the command
    /// names packages to update.
    ManifestUnreadable {
        /// The manifest.
        file: String,
        /// Why Lake cannot read it.
        reason: String,
    },
    /// The Git remote does not have the revision.
    FetchFailed {
        /// The package.
        name: String,
        /// The revision.
        rev: String,
        /// The remote.
        url: String,
        /// The failure of the source, if the remote did not answer.
        cause: Option<SourceError>,
    },
    /// A new clone (before Lean v4.35) has no ref and no commit with the
    /// name.
    RevisionNotFound {
        /// The directory of the clone.
        dir: String,
        /// The revision.
        rev: String,
    },
    /// A new clone (before Lean v4.35) failed.
    CloneFailed {
        /// The package.
        name: String,
        /// The remote.
        url: String,
        /// The failure of the source.
        cause: SourceError,
    },
    /// The `HEAD` of a new clone (before Lean v4.35) is not a commit.
    NoHead {
        /// The directory of the clone.
        dir: String,
    },
    /// A `require` with no source and no scope.
    MissingSource {
        /// The package.
        name: String,
    },
    /// A `require` from Reservoir has a `version` that Lake before v4.32.0
    /// does not support.
    UnsupportedVersion {
        /// The package, as Lean writes the name.
        name: String,
        /// The text of the version.
        version: String,
    },
    /// Reservoir does not have the package.
    NotIndexed {
        /// The scope.
        scope: String,
        /// The name.
        name: String,
        /// The version that the `require` asks for.
        version: InputVer,
    },
    /// The request for a Reservoir package failed.
    ReservoirFailed {
        /// The scope and the name.
        full_name: String,
        /// The failure.
        cause: SourceError,
    },
    /// The request for the versions of a Reservoir package failed.
    VersionsFailed {
        /// The scope and the name.
        full_name: String,
        /// The failure.
        cause: SourceError,
    },
    /// No Reservoir version is in the range.
    VersionNotFound {
        /// The scope and the name.
        full_name: String,
        /// The range.
        range: String,
    },
    /// The Reservoir package has no Git source.
    NoGitSource {
        /// The full name that Reservoir gives.
        full_name: String,
    },
    /// The directory of a package is not there.
    PackageDirNotFound {
        /// The package.
        name: String,
        /// The directory.
        dir: String,
    },
    /// The directory to copy is not there.
    NoSuchFile {
        /// The directory.
        file: String,
    },
    /// The configuration file of an entry is not there.
    ConfigNotFound {
        /// The package.
        name: String,
        /// The file.
        file: String,
    },
    /// The configuration file of an entry is not `.lean` or `.toml`.
    ConfigExtension {
        /// The package.
        name: String,
        /// The file.
        file: String,
    },
    /// A package has no lakefile.
    NoConfig {
        /// The package.
        name: String,
        /// The Lean file that is not there.
        lean: String,
        /// The TOML file that is not there.
        toml: String,
    },
    /// The lakefile of a package cannot be read.
    Config {
        /// The package.
        name: String,
        /// The lakefile.
        file: String,
        /// The message of the lakefile reader.
        cause: SourceError,
    },
    /// The source cannot read a file.
    Read {
        /// The file.
        file: String,
        /// The failure.
        cause: SourceError,
    },
    /// A path that comes from a lakefile, a manifest or Reservoir leaves
    /// the directory that must hold it, or does not mean the same on
    /// Windows and on Unix. Lake accepts such a path. zan refuses it,
    /// because a step at this path could change files outside the
    /// directory. See [`crate::path::is_inside`].
    UnsafePath {
        /// The package, or the manifest for an old packages directory.
        name: String,
        /// What the path is for.
        kind: PathKind,
        /// The path, as the resolver made it.
        path: String,
        /// The directory that must hold the path.
        dir: String,
        /// Why the path is refused.
        refusal: Refusal,
    },
}

/// What a path that the resolver refuses is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PathKind {
    /// The clone of a Git dependency. It must be in the packages
    /// directory.
    Clone,
    /// The copy of a path dependency with `copy = true`. It must be in
    /// the packages directory.
    Copy,
    /// The `subDir` of a Git dependency. It must be in the clone.
    SubDir,
    /// The `configFile` of a manifest entry. It must be in the package
    /// directory.
    ConfigFile,
    /// The `manifestFile` of a manifest entry. It must be in the package
    /// directory.
    ManifestFile,
    /// The `packagesDir` of the old manifest, which Lake renames. It must
    /// be in the workspace.
    PackagesDir,
}

impl PathKind {
    /// Whether the path must not be the directory itself.
    pub(crate) fn strict(self) -> bool {
        !matches!(self, PathKind::SubDir)
    }

    /// Whether the resolver writes at the path, so that it must not reach
    /// a `.git` directory.
    pub(crate) fn target(self) -> bool {
        matches!(self, PathKind::Clone | PathKind::Copy)
    }
}

impl fmt::Display for PathKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            PathKind::Clone => "package directory",
            PathKind::Copy => "copy target",
            PathKind::SubDir => "`subDir`",
            PathKind::ConfigFile => "`configFile`",
            PathKind::ManifestFile => "`manifestFile`",
            PathKind::PackagesDir => "old packages directory",
        })
    }
}

impl Error {
    /// The zan code of the error.
    pub fn code(&self) -> Code {
        match self {
            Error::UnknownPackage { .. } | Error::NotIndexed { .. } => Code::UnknownPackage,
            Error::ManifestUnreadable { .. } => Code::ManifestUnreadable,
            Error::FetchFailed { cause: Some(c), .. } => c.code,
            Error::FetchFailed { cause: None, .. } | Error::RevisionNotFound { .. } => {
                Code::GitNotFound
            }
            Error::CloneFailed { cause, .. }
            | Error::ReservoirFailed { cause, .. }
            | Error::VersionsFailed { cause, .. }
            | Error::Read { cause, .. } => cause.code,
            // The user set `LAKE_SANDBOX`, and the lakefile is valid.
            Error::Config { cause, .. } if cause.code == Code::LakefileSandbox => cause.code,
            Error::VersionNotFound { .. } => Code::VersionNotFound,
            Error::NoHead { .. }
            | Error::NoGitSource { .. }
            | Error::PackageDirNotFound { .. }
            | Error::NoSuchFile { .. }
            | Error::MissingSource { .. }
            | Error::UnsupportedVersion { .. }
            | Error::ConfigNotFound { .. }
            | Error::ConfigExtension { .. }
            | Error::NoConfig { .. }
            | Error::Config { .. } => Code::LakefileInvalid,
            Error::UnsafePath { .. } => Code::UnsafePackagePath,
        }
    }

    /// Make a diagnostic for the error.
    ///
    /// The message of a [`SourceError`] becomes a cause only when the
    /// headline does not already end with it. For example, the headline
    /// of [`Error::Config`] is `lakefile.lean: <message>`, so a cause line
    /// would say the same sentence again.
    pub fn to_diagnostic(&self) -> Diagnostic {
        let diagnostic = Diagnostic::new(self.code(), self.to_string());
        match self {
            Error::FetchFailed { cause: Some(c), .. }
            | Error::CloneFailed { cause: c, .. }
            | Error::ReservoirFailed { cause: c, .. }
            | Error::VersionsFailed { cause: c, .. }
            | Error::Config { cause: c, .. }
            | Error::Read { cause: c, .. } => {
                let diagnostic = if diagnostic.message().ends_with(c.message.as_str()) {
                    diagnostic
                } else {
                    diagnostic.cause(c.message.clone())
                };
                c.hints.iter().fold(diagnostic, |d, h| d.hint(h.clone()))
            }
            Error::UnknownPackage { .. } => {
                diagnostic.hint("Give the name of a `require` of the root or of a manifest entry")
            }
            Error::ManifestUnreadable { .. } => {
                diagnostic.hint("Run `lake update` with no package names to write a new manifest")
            }
            Error::VersionNotFound { .. } => {
                diagnostic.hint("Change the version range of the `require`")
            }
            Error::UnsafePath { .. } => diagnostic.hint(
                "Change the name or the path. zan accepts only paths that stay inside and \
                 parts that mean the same on Windows and on Unix, also where Lake accepts more",
            ),
            _ => diagnostic,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::UnknownPackage { name } => write!(f, "unknown package `{name}`"),
            Error::ManifestUnreadable { file, reason } => write!(f, "{file}: {reason}"),
            Error::FetchFailed { name, rev, url, .. } => write!(
                f,
                "{name}: failed to fetch the package revision\n  {rev}\nfrom the Git repository at\n  {url}"
            ),
            Error::RevisionNotFound { dir, rev } => {
                write!(f, "{dir}: revision not found '{rev}'")
            }
            Error::CloneFailed { name, url, cause } => {
                write!(f, "{name}: could not clone {url}: {cause}")
            }
            Error::NoHead { dir } => write!(
                f,
                "{dir}: could not resolve 'HEAD' to a commit; the repository may be corrupt, \
                 so you may need to remove it and try again"
            ),
            Error::MissingSource { name } => write!(
                f,
                "{name}: ill-formed dependency: dependency is missing a source and is missing \
                 a scope for Reservoir"
            ),
            Error::UnsupportedVersion { name, version } => write!(
                f,
                "{name}: unsupported dependency version format '{version}' (should be \"git#<rev>\")"
            ),
            Error::NotIndexed {
                scope,
                name,
                version,
            } => not_indexed(f, scope, name, version),
            Error::ReservoirFailed { full_name, .. } => write!(
                f,
                "{full_name}: could not materialize package: this may be a transient error \
                 or a bug in Lake or Reservoir"
            ),
            Error::VersionsFailed { full_name, .. } => write!(
                f,
                "{full_name}: could not fetch package versions: this may be a transient error \
                 or a bug in Lake or Reservoir"
            ),
            Error::VersionNotFound { full_name, range } => {
                write!(f, "{full_name}: version `{range}` not found on Reservoir")
            }
            Error::NoGitSource { full_name } => {
                write!(f, "{full_name}: Git source not found on Reservoir")
            }
            Error::PackageDirNotFound { name, dir } => {
                write!(f, "{name}: package directory not found: {dir}")
            }
            Error::NoSuchFile { file } => {
                write!(
                    f,
                    "no such file or directory (error code: 2)\n  file: {file}"
                )
            }
            Error::ConfigNotFound { name, file } => {
                write!(f, "{name}: configuration file not found: {file}")
            }
            Error::ConfigExtension { name, file } => {
                write!(
                    f,
                    "{name}: configuration has unsupported file extension: {file}"
                )
            }
            Error::NoConfig { name, lean, toml } => write!(
                f,
                "{name}: no configuration file with a supported extension:\n{lean}\n{toml}"
            ),
            Error::Config { file, cause, .. } | Error::Read { file, cause } => {
                write!(f, "{file}: {cause}")
            }
            Error::UnsafePath {
                name,
                kind,
                path,
                dir,
                refusal,
            } => {
                let (name, path) = (Shown(name), Shown(path));
                match refusal {
                    Refusal::Outside => {
                        write!(f, "{name}: {kind} `{path}` is not inside ")?;
                        if dir == "." {
                            f.write_str("the workspace")
                        } else {
                            write!(f, "`{dir}`")
                        }
                    }
                    Refusal::Part { part, problem } => write!(
                        f,
                        "{name}: {kind} `{path}`: the part `{}` {problem}",
                        Shown(part)
                    ),
                }
            }
        }
    }
}

/// Lake's text for a package that Reservoir does not have.
fn not_indexed(
    f: &mut fmt::Formatter<'_>,
    scope: &str,
    name: &str,
    version: &InputVer,
) -> fmt::Result {
    let (lean, toml) = match version {
        InputVer::None => (String::new(), String::new()),
        InputVer::Git(rev) => (
            format!(" @ {}", lean_repr(rev)),
            format!("\n    rev = {}", lean_repr(rev)),
        ),
        InputVer::Ver(_) | InputVer::Unsupported(_) => {
            let text = lean_repr(&version.to_string());
            (format!(" @ {text}"), format!("\n    version = {text}"))
        }
    };
    write!(
        f,
        "{scope}/{name}: package not found on Reservoir.\n\n  \
         If the package is on GitHub, you can add a Git source. For example:\n\n    \
         require ...\n      \
         from git \"https://github.com/{scope}/{name}\"{lean}\n\n  \
         or, if using TOML:\n\n    \
         [[require]]\n    \
         git = \"https://github.com/{scope}/{name}\"{toml}\n    \
         ...\n"
    )
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::FetchFailed { cause: Some(c), .. }
            | Error::CloneFailed { cause: c, .. }
            | Error::ReservoirFailed { cause: c, .. }
            | Error::VersionsFailed { cause: c, .. }
            | Error::Config { cause: c, .. }
            | Error::Read { cause: c, .. } => Some(c),
            _ => None,
        }
    }
}

/// Text from other people in a message, with each control character
/// written as `\u{..}`, so that it cannot change the terminal.
pub(crate) struct Shown<'a>(pub(crate) &'a str);

impl fmt::Display for Shown<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for c in self.0.chars() {
            if c.is_control() {
                write!(f, "{}", c.escape_unicode())?;
            } else {
                fmt::Write::write_char(f, c)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sandbox() -> SourceError {
        SourceError::new(
            Code::LakefileSandbox,
            "LAKE_SANDBOX is set, and zan has no sandbox for the code of this lakefile",
        )
        .hint("If you trust this lakefile, set LAKE_INADVISABLY_NO_SANDBOX=1")
    }

    #[test]
    fn a_headline_that_ends_with_the_cause_has_no_cause_line() {
        let err = Error::Config {
            name: "dep".to_owned(),
            file: ".lake/packages/dep/lakefile.lean".to_owned(),
            cause: sandbox(),
        };
        let d = err.to_diagnostic();
        assert_eq!(
            d.message(),
            ".lake/packages/dep/lakefile.lean: LAKE_SANDBOX is set, and zan has no sandbox \
             for the code of this lakefile"
        );
        assert_eq!(d.causes(), [] as [&str; 0]);
        assert_eq!(
            d.hints(),
            ["If you trust this lakefile, set LAKE_INADVISABLY_NO_SANDBOX=1"]
        );

        let err = Error::CloneFailed {
            name: "dep".to_owned(),
            url: "https://example.com/dep".to_owned(),
            cause: SourceError::new(Code::GitNotFound, "repository not found"),
        };
        assert_eq!(err.to_diagnostic().causes(), [] as [&str; 0]);
    }

    #[test]
    fn a_headline_without_the_cause_keeps_the_cause_line() {
        let err = Error::ReservoirFailed {
            full_name: "leanprover-community/batteries".to_owned(),
            cause: SourceError::new(Code::RequestFailed, "HTTP 503 from reservoir.lean-lang.org"),
        };
        let d = err.to_diagnostic();
        assert_eq!(d.causes(), ["HTTP 503 from reservoir.lean-lang.org"]);
    }
}
