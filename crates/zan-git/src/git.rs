//! The `git` program: find it, check its version and run it with safe
//! settings.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::error::Error;
use crate::url::{RemoteUrl, Scheme};

/// A version of git, for example `2.43.0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitVersion {
    /// The major version.
    pub major: u32,
    /// The minor version.
    pub minor: u32,
    /// The patch version.
    pub patch: u32,
}

impl GitVersion {
    /// Reads the output of `git --version`, for example
    /// `git version 2.39.5 (Apple Git-154)` or
    /// `git version 2.45.1.windows.1`.
    pub fn parse(output: &str) -> Option<Self> {
        let rest = output.trim().strip_prefix("git version ")?;
        let mut parts = rest
            .split(|c: char| !c.is_ascii_digit())
            .map(str::parse::<u32>);
        let major = parts.next()?.ok()?;
        let minor = parts.next()?.ok()?;
        let patch = parts.next().and_then(Result::ok).unwrap_or(0);
        Some(Self {
            major,
            minor,
            patch,
        })
    }
}

impl fmt::Display for GitVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// The oldest git that zan uses. Older git has no `tree:0` filter for a
/// partial fetch.
pub const MIN_VERSION: GitVersion = GitVersion {
    major: 2,
    minor: 20,
    patch: 0,
};

/// Variables that would point git at another repository, index or
/// config. zan removes them from the environment of each git process.
const CLEARED_VARS: [&str; 11] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    "GIT_QUARANTINE_PATH",
    "GIT_SHALLOW_FILE",
    "GIT_REPLACE_REF_BASE",
];

/// The `git` program that zan runs.
///
/// zan keeps the user's git config, so that credential helpers, proxies,
/// `insteadOf` rules, `core.autocrlf` and LFS work as they do for Lake.
/// zan only sets the settings that it needs:
/// - the allowed protocols, for each command, also for the fetches that git
///   starts by itself;
/// - no terminal prompt (`GIT_TERMINAL_PROMPT=0`);
/// - no automatic `gc` and maintenance in the store.
#[derive(Debug, Clone)]
pub struct Git {
    program: PathBuf,
    version: GitVersion,
    env: Vec<(OsString, OsString)>,
}

impl Git {
    /// Finds `program` (for example `git`, which the system looks up on
    /// `PATH`) and checks that it is at least [`MIN_VERSION`].
    pub fn find(program: impl Into<PathBuf>) -> Result<Self, Error> {
        Self::find_with_env(program, Vec::new())
    }

    /// Like [`Git::find`], and each git process gets these extra
    /// environment variables, for example `HOME` or `GIT_CONFIG_GLOBAL`.
    pub fn find_with_env(
        program: impl Into<PathBuf>,
        env: Vec<(OsString, OsString)>,
    ) -> Result<Self, Error> {
        let program = program.into();
        let mut git = Self {
            program,
            version: MIN_VERSION,
            env,
        };
        let output = git
            .base()
            .arg("--version")
            .stdin(Stdio::null())
            .output()
            .map_err(|source| Error::GitMissing {
                program: git.program.clone(),
                source,
            })?;
        let text = String::from_utf8_lossy(&output.stdout);
        let Some(version) = GitVersion::parse(&text) else {
            return Err(Error::GitVersion {
                program: git.program.clone(),
                output: text.trim().chars().take(200).collect(),
            });
        };
        if version < MIN_VERSION {
            return Err(Error::GitTooOld {
                program: git.program.clone(),
                found: version,
            });
        }
        git.version = version;
        Ok(git)
    }

    /// The path or name of the program.
    pub fn program(&self) -> &Path {
        &self.program
    }

    /// The version of the program.
    pub fn version(&self) -> GitVersion {
        self.version
    }

    /// A command with a clean environment and no settings.
    ///
    /// git writes its messages in English (`LC_ALL=C`, no `LANGUAGE`),
    /// because [`Error::code`] reads them. The locale changes only the
    /// messages: git writes file names as the bytes in the tree, and
    /// `working-tree-encoding` names its encodings itself.
    fn base(&self) -> Command {
        let mut cmd = Command::new(&self.program);
        for var in CLEARED_VARS {
            cmd.env_remove(var);
        }
        cmd.env("GIT_TERMINAL_PROMPT", "0");
        cmd.envs(self.env.iter().map(|(k, v)| (k, v)));
        cmd.env("LC_ALL", "C").env_remove("LANGUAGE");
        cmd
    }

    /// A command for local work. It allows no network protocol.
    pub(crate) fn local(&self) -> Command {
        let mut cmd = self.base();
        protocols(&mut cmd, &[]);
        cmd
    }

    /// A command that can fetch from `from`. It allows https and ssh, and
    /// the protocol of `from` when that is http, git or file. The rule holds
    /// after `insteadOf` and for the fetches that git starts by itself,
    /// because `-c` and the environment go to each git child process.
    ///
    /// The command uses protocol version 2, which git before 2.26 does not
    /// use by default. With version 0, a server gives only the commits at
    /// the tip of a branch or tag, unless its config allows more. With
    /// version 2, git's server gives each commit that it has. If the
    /// server has no version 2, git uses version 0.
    pub(crate) fn remote(&self, from: &RemoteUrl) -> Command {
        let mut cmd = self.base();
        protocols(&mut cmd, &[from.scheme()]);
        cmd.args(["-c", "protocol.version=2", "-c"])
            .arg(config_arg("remote.origin.url", from.as_str()));
        cmd
    }

    /// Runs a command and gives its output. A failure is [`Error::Git`],
    /// with the end of the error output. `url` is removed from the output.
    pub(crate) fn run(
        &self,
        cmd: Command,
        op: &'static str,
        url: Option<&RemoteUrl>,
    ) -> Result<Output, Error> {
        self.run_with_stdin(cmd, op, url, Stdio::null())
    }

    /// Like [`Git::run`], and git reads `stdin`, for example a file.
    pub(crate) fn run_with_stdin(
        &self,
        mut cmd: Command,
        op: &'static str,
        url: Option<&RemoteUrl>,
        stdin: Stdio,
    ) -> Result<Output, Error> {
        cmd.stdin(stdin);
        let output = cmd.output().map_err(|source| Error::GitMissing {
            program: self.program.clone(),
            source,
        })?;
        if output.status.success() {
            return Ok(output);
        }
        Err(Error::Git {
            op,
            url: url.map(RemoteUrl::redacted),
            status: output.status.code(),
            stderr: clean_stderr(&output.stderr, url),
        })
    }
}

/// Sets the allowed protocols: https and ssh, and `extra`. All other
/// protocols, also `ext`, are not allowed. `GIT_ALLOW_PROTOCOL` wins over
/// the config of git, so the user's config cannot allow more.
fn protocols(cmd: &mut Command, extra: &[Scheme]) {
    let mut allowed = vec![Scheme::Https, Scheme::Ssh];
    for scheme in extra {
        if !allowed.contains(scheme) {
            allowed.push(*scheme);
        }
    }
    cmd.arg("-c").arg("protocol.allow=never");
    for scheme in Scheme::ALL {
        let value = if allowed.contains(&scheme) {
            "always"
        } else {
            "never"
        };
        cmd.arg("-c")
            .arg(format!("protocol.{}.allow={value}", scheme.as_str()));
    }
    cmd.arg("-c").arg("protocol.ext.allow=never");
    let list: Vec<&str> = allowed.iter().map(|s| s.as_str()).collect();
    cmd.env("GIT_ALLOW_PROTOCOL", list.join(":"));
}

/// `key=value` for `git -c`.
pub(crate) fn config_arg(key: &str, value: impl AsRef<OsStr>) -> OsString {
    let mut arg = OsString::from(key);
    arg.push("=");
    arg.push(value);
    arg
}

/// The last lines of git's error output, at most 2000 bytes, with the URL
/// replaced by its redacted form.
pub(crate) fn clean_stderr(stderr: &[u8], url: Option<&RemoteUrl>) -> String {
    let mut text = String::from_utf8_lossy(stderr).trim().to_owned();
    if let Some(url) = url {
        text = text.replace(url.as_str(), &url.redacted());
    }
    if text.len() > 2000 {
        let mut start = text.len() - 2000;
        while !text.is_char_boundary(start) {
            start += 1;
        }
        text = text[start..].to_owned();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::url::Origin;

    #[test]
    fn reads_git_versions() {
        let v = |major, minor, patch| GitVersion {
            major,
            minor,
            patch,
        };
        assert_eq!(GitVersion::parse("git version 2.43.0\n"), Some(v(2, 43, 0)));
        assert_eq!(
            GitVersion::parse("git version 2.39.5 (Apple Git-154)"),
            Some(v(2, 39, 5))
        );
        assert_eq!(
            GitVersion::parse("git version 2.45.1.windows.1"),
            Some(v(2, 45, 1))
        );
        assert_eq!(GitVersion::parse("git version 3.0"), Some(v(3, 0, 0)));
        assert_eq!(GitVersion::parse("hub version 2.43.0"), None);
        assert_eq!(GitVersion::parse(""), None);
        assert!(v(2, 19, 9) < MIN_VERSION);
        assert!(v(2, 20, 0) >= MIN_VERSION);
    }

    fn args(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    fn env(cmd: &Command, key: &str) -> Option<String> {
        cmd.get_envs()
            .find(|(k, _)| *k == key)
            .and_then(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
    }

    fn git() -> Git {
        Git {
            program: "git".into(),
            version: MIN_VERSION,
            env: Vec::new(),
        }
    }

    #[test]
    fn a_local_command_allows_no_network_protocol_but_https_and_ssh() {
        let cmd = git().local();
        let args = args(&cmd);
        assert!(args.contains(&"protocol.allow=never".to_owned()));
        assert!(args.contains(&"protocol.https.allow=always".to_owned()));
        assert!(args.contains(&"protocol.file.allow=never".to_owned()));
        assert!(args.contains(&"protocol.ext.allow=never".to_owned()));
        assert_eq!(env(&cmd, "GIT_ALLOW_PROTOCOL").unwrap(), "https:ssh");
        assert_eq!(env(&cmd, "GIT_TERMINAL_PROMPT").unwrap(), "0");
        assert_eq!(env(&cmd, "GIT_DIR"), None);
        assert!(cmd.get_envs().any(|(k, v)| k == "GIT_DIR" && v.is_none()));
    }

    #[test]
    fn a_remote_command_allows_the_protocol_of_the_user_url() {
        let url = RemoteUrl::parse("http://h/a", Origin::User).unwrap();
        let cmd = git().remote(&url);
        let args = args(&cmd);
        assert!(args.contains(&"protocol.http.allow=always".to_owned()));
        assert!(args.contains(&"protocol.git.allow=never".to_owned()));
        assert!(args.contains(&"remote.origin.url=http://h/a".to_owned()));
        assert!(args.contains(&"protocol.version=2".to_owned()));
        assert_eq!(env(&cmd, "GIT_ALLOW_PROTOCOL").unwrap(), "https:ssh:http");
        assert_eq!(env(&cmd, "LC_ALL").unwrap(), "C");
        assert!(cmd.get_envs().any(|(k, v)| k == "LANGUAGE" && v.is_none()));
    }

    #[test]
    fn error_output_hides_the_password() {
        let url = RemoteUrl::parse("https://me:secret@h/a", Origin::User).unwrap();
        let text = clean_stderr(
            b"fatal: unable to access 'https://me:secret@h/a/': 403\n",
            Some(&url),
        );
        assert_eq!(text, "fatal: unable to access 'https://h/a/': 403");
        let long = "x".repeat(5000);
        assert_eq!(clean_stderr(long.as_bytes(), None).len(), 2000);
    }
}
