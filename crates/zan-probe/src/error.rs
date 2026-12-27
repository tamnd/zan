//! The error type of `zan-probe`.

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use zan_errors::{Code, Diagnostic};

/// The most bytes of the probe's standard output, and of its standard
/// error, that zan keeps.
pub(crate) const MAX_OUTPUT: usize = 16 * 1024;

/// A limit that stopped the probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    /// The probe used more than this CPU time. The lakefile can loop.
    Cpu(Duration),
    /// The probe ran longer than this wall time. The lakefile can wait for
    /// something that does not come.
    Wall(Duration),
    /// The resident memory of the probe went above this many bytes.
    Memory(u64),
}

impl fmt::Display for Limit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Limit::Cpu(d) => write!(
                f,
                "the CPU time limit `lakefile.probe-timeout` ({}s)",
                d.as_secs()
            ),
            Limit::Wall(d) => write!(
                f,
                "the wall time limit `lakefile.probe-wait` ({}s)",
                d.as_secs()
            ),
            Limit::Memory(bytes) => {
                write!(f, "`lakefile.probe-memory` ({} MiB)", bytes / (1024 * 1024))
            }
        }
    }
}

/// An error from the probe.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// No probe epoch fits this toolchain: zan does not know the toolchain,
    /// and no known toolchain is older. zan asks Lake in place of the probe
    /// (spec 8.6.6).
    UnknownToolchain {
        /// The Git commit of the toolchain's Lean.
        githash: String,
        /// The Lean release, if zan knows it.
        release: Option<String>,
    },
    /// The directory is not a toolchain that zan can read.
    Toolchain {
        /// The toolchain directory.
        dir: PathBuf,
        /// What is wrong.
        message: String,
    },
    /// A step of the probe's build failed.
    Compile {
        /// The step, for example `lean -c`.
        step: &'static str,
        /// The exit code, if the step exited.
        status: Option<i32>,
        /// The end of the step's standard error.
        stderr: String,
    },
    /// The probe did not start, so it did not read the lakefile. For
    /// example, the loader did not find the toolchain's shared libraries.
    Start {
        /// The probe program.
        program: PathBuf,
        /// The exit code, if the probe exited.
        status: Option<i32>,
        /// The end of the probe's standard error.
        stderr: String,
    },
    /// zan could not build or start the probe a short time ago, so it asks
    /// Lake and does not try again yet.
    Later {
        /// What failed at the last try.
        why: String,
    },
    /// The probe could not evaluate the lakefile.
    Eval {
        /// The lakefile.
        file: PathBuf,
        /// The exit code, if the probe exited.
        status: Option<i32>,
        /// The end of the probe's standard error with Lean's messages, then
        /// the end of anything that the lakefile wrote to standard output.
        stderr: String,
    },
    /// Lake's `translate-config` failed. zan runs it when the probe cannot
    /// run.
    Lake {
        /// The configuration file.
        file: PathBuf,
        /// The exit code, if Lake exited.
        status: Option<i32>,
        /// The end of Lake's standard error, then the end of its standard
        /// output.
        stderr: String,
    },
    /// The probe went above a limit and zan stopped it.
    Limit {
        /// The lakefile.
        file: PathBuf,
        /// The limit.
        limit: Limit,
    },
    /// `LAKE_SANDBOX=1` asks for a sandbox, and zan has none for the code
    /// of a `lakefile.lean`. See [`crate::check_unsandboxed`].
    Sandbox {
        /// The package, for example `mathlib` or `lakefile.lean`. Empty if
        /// the caller names it.
        package: String,
        /// The directory where the user runs the Lake command.
        dir: PathBuf,
        /// The Lake command that does the same work, for example `update`.
        /// Empty if no one command does it.
        command: String,
        /// `true` if the Lake of the toolchain has `--sandbox`.
        lake_has_sandbox: bool,
    },
    /// The probe printed something that is not `zan-probe/1` output.
    Output {
        /// What is wrong.
        message: String,
    },
    /// The request cannot go to the probe.
    Request {
        /// What is wrong.
        message: String,
    },
    /// zan could not take the lock of the probe build.
    Lock(zan_fs::LockError),
    /// A write to the cache or to the tool directory failed.
    Fs(zan_fs::Error),
    /// A file operation failed.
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
    pub(crate) fn io(op: &'static str, path: impl Into<PathBuf>) -> impl FnOnce(io::Error) -> Self {
        let path = path.into();
        move |source| Error::Io { op, path, source }
    }

    /// The zan error code for this error.
    pub fn code(&self) -> Code {
        match self {
            Error::UnknownToolchain { .. }
            | Error::Eval { .. }
            | Error::Lake { .. }
            | Error::Limit { .. } => Code::LakefileEval,
            // These are not errors in the lakefile.
            Error::Compile { .. } => Code::NativeFailed,
            Error::Sandbox { .. } => Code::LakefileSandbox,
            Error::Output { .. } => Code::ToolOutput,
            Error::Toolchain { .. }
            | Error::Start { .. }
            | Error::Later { .. }
            | Error::Request { .. } => Code::Internal,
            Error::Lock(zan_fs::LockError::Io(e)) | Error::Fs(e) => Code::of_io(e.io()),
            Error::Lock(_) => Code::LockTimeout,
            Error::Io { source, .. } => Code::of_io(source),
        }
    }

    /// Make a diagnostic with the code, the message, the causes and a hint.
    pub fn to_diagnostic(&self) -> Diagnostic {
        let mut diagnostic = Diagnostic::new(self.code(), self.to_string());
        if let Some(source) = std::error::Error::source(self) {
            diagnostic = diagnostic.cause_chain(source);
        }
        match self {
            Error::Compile { stderr, .. }
            | Error::Eval { stderr, .. }
            | Error::Lake { stderr, .. } => details(diagnostic, stderr),
            Error::Start {
                program, stderr, ..
            } => {
                let dir = program.parent().unwrap_or(program);
                details(diagnostic, stderr).hint(format!(
                    "The probe loads the libraries in the toolchain's `lib/lean` directory \
                     through the link `{}`. Check that the toolchain is complete. To build \
                     the probe again, remove `{}`",
                    dir.join("lib").display(),
                    dir.display()
                ))
            }
            Error::Limit { limit, .. } => diagnostic.hint(match limit {
                Limit::Cpu(_) => {
                    "The lakefile can loop. Set a higher limit in the `[lakefile]` table of \
                     zan.toml if the lakefile needs more CPU time"
                }
                Limit::Wall(_) => {
                    "The probe used little CPU time, so the lakefile can wait for input or for \
                     the network. Set a higher limit in the `[lakefile]` table of zan.toml if \
                     the lakefile needs it"
                }
                Limit::Memory(_) => {
                    "Set a higher limit in the `[lakefile]` table of zan.toml if the lakefile \
                     needs it"
                }
            }),
            Error::Sandbox {
                dir,
                command,
                lake_has_sandbox,
                ..
            } => diagnostic
                .hint(match (lake_has_sandbox, command.is_empty()) {
                    (false, _) => {
                        "The Lake of this toolchain has no sandbox. Lake has one from v4.38"
                            .to_owned()
                    }
                    (true, true) => "Lake can run the lakefile in a sandbox: give `--sandbox` \
                                     to the Lake command"
                        .to_owned(),
                    (true, false) => format!(
                        "Lake can run the lakefile in a sandbox: run `lake --sandbox {command}` \
                         in {}",
                        dir.display()
                    ),
                })
                .hint("If you trust this lakefile, set LAKE_INADVISABLY_NO_SANDBOX=1"),
            Error::Lock(zan_fs::LockError::Io(_)) => diagnostic.store_hint(),
            Error::Fs(e) => diagnostic.in_use_hint(e.path(), e.io()),
            Error::Io { path, source, .. } => diagnostic.in_use_hint(path, source),
            _ => diagnostic,
        }
    }
}

fn details(mut diagnostic: Diagnostic, stderr: &str) -> Diagnostic {
    for line in stderr.lines().filter(|l| !l.trim().is_empty()) {
        diagnostic = diagnostic.detail(line);
    }
    diagnostic
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::UnknownToolchain { githash, release } => match release {
                Some(release) => write!(
                    f,
                    "zan has no lakefile probe for Lean {release} (commit {githash})"
                ),
                None => write!(
                    f,
                    "zan has no lakefile probe for the toolchain with Lean commit {githash}"
                ),
            },
            Error::Toolchain { dir, message } => {
                write!(
                    f,
                    "cannot use the toolchain in {}: {message}",
                    dir.display()
                )
            }
            Error::Compile { step, status, .. } => match status {
                Some(code) => write!(
                    f,
                    "the build of the lakefile probe failed: `{step}` exited with code {code}"
                ),
                None => write!(
                    f,
                    "the build of the lakefile probe failed: `{step}` was stopped"
                ),
            },
            Error::Start {
                program, status, ..
            } => match status {
                Some(code) => write!(
                    f,
                    "the lakefile probe `{}` did not start (exit code {code})",
                    program.display()
                ),
                None => write!(
                    f,
                    "the lakefile probe `{}` did not start",
                    program.display()
                ),
            },
            Error::Later { why } => write!(
                f,
                "zan tries its lakefile probe again later. The last try failed: {why}"
            ),
            Error::Eval { file, status, .. } => match status {
                Some(code) => write!(
                    f,
                    "{}: evaluation failed (exit code {code})",
                    file.display()
                ),
                None => write!(f, "{}: evaluation was stopped", file.display()),
            },
            Error::Lake { file, status, .. } => match status {
                Some(code) => write!(
                    f,
                    "{}: Lake could not read the configuration (exit code {code})",
                    file.display()
                ),
                None => write!(
                    f,
                    "{}: Lake could not read the configuration",
                    file.display()
                ),
            },
            Error::Limit { file, limit } => {
                write!(
                    f,
                    "{}: zan stopped the evaluation at {limit}",
                    file.display()
                )
            }
            Error::Sandbox { package, .. } => {
                if !package.is_empty() {
                    write!(f, "{package}: ")?;
                }
                f.write_str(
                    "LAKE_SANDBOX is set, and zan has no sandbox for the code of this lakefile",
                )
            }
            Error::Output { message } => write!(f, "the lakefile probe gave bad output: {message}"),
            Error::Request { message } => f.write_str(message),
            Error::Lock(e) => write!(f, "cannot build the lakefile probe: {e}"),
            Error::Fs(e) => e.fmt(f),
            Error::Io { op, path, .. } => write!(f, "failed to {op} `{}`", path.display()),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Lock(e) => Some(e),
            Error::Fs(e) => Some(e),
            Error::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<zan_fs::Error> for Error {
    fn from(e: zan_fs::Error) -> Self {
        Error::Fs(e)
    }
}

/// Keep the end of a process's standard error, as text.
pub(crate) fn tail(bytes: &[u8]) -> String {
    let start = bytes.len().saturating_sub(MAX_OUTPUT);
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluation_errors_are_z0306() {
        let e = Error::Limit {
            file: PathBuf::from("lakefile.lean"),
            limit: Limit::Cpu(Duration::from_secs(60)),
        };
        assert_eq!(e.code(), Code::LakefileEval);
        assert_eq!(
            e.to_string(),
            "lakefile.lean: zan stopped the evaluation at the CPU time limit \
             `lakefile.probe-timeout` (60s)"
        );
        let d = e.to_diagnostic();
        assert_eq!(d.code(), Code::LakefileEval);
        assert!(d.hints()[0].starts_with("The lakefile can loop"));
        let e = Error::Limit {
            file: PathBuf::from("lakefile.lean"),
            limit: Limit::Wall(Duration::from_mins(30)),
        };
        assert_eq!(e.code(), Code::LakefileEval);
        assert_eq!(
            e.to_string(),
            "lakefile.lean: zan stopped the evaluation at the wall time limit \
             `lakefile.probe-wait` (1800s)"
        );
        assert!(e.to_diagnostic().hints()[0].contains("wait for input"));
    }

    #[test]
    fn lean_messages_become_details() {
        let e = Error::Eval {
            file: PathBuf::from("lakefile.lean"),
            status: Some(1),
            stderr: "lakefile.lean:3:0: error: unknown identifier 'x'\n\n".to_owned(),
        };
        let d = e.to_diagnostic();
        assert_eq!(
            d.details(),
            ["lakefile.lean:3:0: error: unknown identifier 'x'"]
        );
    }

    #[test]
    fn a_probe_that_did_not_start_is_not_a_lakefile_error() {
        let e = Error::Start {
            program: PathBuf::from("/tools/probe/1/abc/zan-probe"),
            status: Some(127),
            stderr: "zan-probe: error while loading shared libraries: libLake_shared.so: \
                     cannot open shared object file"
                .to_owned(),
        };
        assert_eq!(e.code(), Code::Internal);
        assert_eq!(
            e.to_string(),
            "the lakefile probe `/tools/probe/1/abc/zan-probe` did not start (exit code 127)"
        );
        let d = e.to_diagnostic();
        assert_eq!(d.details().len(), 1);
        // `join` gives `\` on Windows, so the expected text uses it too.
        let lib = PathBuf::from("/tools/probe/1/abc").join("lib");
        assert!(d.hints()[0].contains(&lib.display().to_string()));
    }

    #[test]
    fn a_failed_lake_is_a_lakefile_error() {
        let e = Error::Lake {
            file: PathBuf::from("lakefile.lean"),
            status: Some(1),
            stderr: "error: lakefile.lean:3:0: unknown identifier 'x'\n".to_owned(),
        };
        assert_eq!(e.code(), Code::LakefileEval);
        assert_eq!(
            e.to_string(),
            "lakefile.lean: Lake could not read the configuration (exit code 1)"
        );
        assert_eq!(e.to_diagnostic().details().len(), 1);
        let e = Error::UnknownToolchain {
            githash: "abc".to_owned(),
            release: Some("v4.31.0".to_owned()),
        };
        assert_eq!(
            e.to_string(),
            "zan has no lakefile probe for Lean v4.31.0 (commit abc)"
        );
    }

    #[test]
    fn a_failed_build_is_not_a_lakefile_error() {
        let e = Error::Compile {
            step: "leanc -o",
            status: Some(1),
            stderr: String::new(),
        };
        assert_eq!(e.code(), Code::NativeFailed);
    }

    #[test]
    fn tail_keeps_the_end() {
        let long = vec![b'a'; MAX_OUTPUT + 10];
        assert_eq!(tail(&long).len(), MAX_OUTPUT);
        assert_eq!(tail(b"short"), "short");
    }
}
