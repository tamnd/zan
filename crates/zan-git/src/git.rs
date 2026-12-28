//! The `git` program: find it, check its version and run it with safe
//! settings.

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::error::Error;
use crate::lock::RepoLock;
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
/// - no automatic `gc` and maintenance in the store;
/// - on Windows, paths over 260 characters (`core.longpaths`). zan gives it
///   on the command line of each git command, and writes it in no config.
#[derive(Debug, Clone)]
pub struct Git {
    program: PathBuf,
    version: GitVersion,
    env: Vec<(OsString, OsString)>,
    /// Set for [`Git::unattended`]: git stops when this is `true`.
    stop: Option<Arc<AtomicBool>>,
    /// Set for [`Git::with_time_limit`].
    time_limit: Option<Duration>,
    offline: bool,
    mirrors: Option<Mirrors>,
}

/// Gives the URL to ask in place of an upstream URL, or `None`.
type FindMirror = dyn Fn(&str) -> Result<Option<String>, String> + Send + Sync;

/// The mirrors of the remotes.
#[derive(Clone)]
struct Mirrors(Arc<FindMirror>);

impl fmt::Debug for Mirrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Mirrors")
    }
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
            stop: None,
            time_limit: None,
            offline: false,
            mirrors: None,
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
                needed: MIN_VERSION,
            });
        }
        git.version = version;
        Ok(git)
    }

    /// This git for work that nobody waits for, such as a fetch before
    /// the resolver asks for it. git asks for no password: it uses no
    /// credential helper and no `askpass` program, so a remote that wants
    /// one fails at once. When `stop` becomes `true`, zan kills the git
    /// that runs and starts no new one, and the command gives
    /// [`Error::Stopped`].
    #[must_use]
    pub fn unattended(mut self, stop: Arc<AtomicBool>) -> Self {
        self.stop = Some(stop);
        self
    }

    /// This git for data that another person made. zan kills a git process
    /// that runs longer than `limit`, and the command gives
    /// [`Error::TimeLimit`].
    #[must_use]
    pub(crate) fn with_time_limit(mut self, limit: Duration) -> Self {
        self.time_limit = Some(limit);
        self
    }

    /// Sets offline mode. Then no git process uses the network:
    /// - git may use no protocol, only `file` for a remote on the disk, so
    ///   it starts no `ssh` and no credential helper;
    /// - git does not run the filter of Git LFS, which downloads files.
    #[must_use]
    pub fn offline(mut self, offline: bool) -> Self {
        self.offline = offline;
        self
    }

    /// Sets the mirrors of the remotes. `find` gets the URL of a remote
    /// with no user name and no password, and with `ssh://` for the short
    /// ssh form. It gives the URL to ask in place of it, or `None`.
    ///
    /// Then git asks only the mirror. The URLs in the checkouts do not
    /// change.
    ///
    /// If `find` cannot read the URL, it gives the reason as an error. Then
    /// git asks no remote for that URL, and a command that has to ask one
    /// is [`Error::BadUrl`]. There are such URLs, because
    /// [`RemoteUrl::parse`] accepts each port and nearly each host.
    #[must_use]
    pub fn mirrors(
        mut self,
        find: impl Fn(&str) -> Result<Option<String>, String> + Send + Sync + 'static,
    ) -> Self {
        self.mirrors = Some(Mirrors(Arc::new(find)));
        self
    }

    /// The remote that git asks for `from`: its mirror, or `from`.
    pub(crate) fn asked<'u>(&self, from: &'u RemoteUrl) -> Cow<'u, RemoteUrl> {
        match self.find_mirror(from) {
            Ok(Some(url)) => Cow::Owned(RemoteUrl::of_mirror(url)),
            _ => Cow::Borrowed(from),
        }
    }

    fn find_mirror(&self, from: &RemoteUrl) -> Result<Option<String>, String> {
        match (&self.mirrors, from.address()) {
            (Some(mirrors), Some(address)) => (mirrors.0)(&address),
            _ => Ok(None),
        }
    }

    /// The error for a remote that git must not ask, because the mirrors
    /// cannot read its URL.
    fn unreadable(&self, from: &RemoteUrl) -> Option<Error> {
        let reason = self.find_mirror(from).err()?;
        Some(Error::BadUrl {
            url: from.redacted(),
            reason: format!("zan cannot tell if a mirror covers it ({reason})"),
        })
    }

    /// The URL that git asks for `from`, with no password, for messages.
    pub(crate) fn shown(&self, from: &RemoteUrl) -> String {
        self.asked(from).redacted()
    }

    /// Whether offline mode is on.
    pub fn is_offline(&self) -> bool {
        self.offline
    }

    /// Whether git can ask the remote `from`: it is on the disk, or offline
    /// mode is off.
    pub(crate) fn can_ask(&self, from: &RemoteUrl) -> bool {
        !self.offline || self.asked(from).scheme() == Scheme::File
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
        if cfg!(windows) {
            // Without it, git for Windows cannot write or read a file with
            // a path over 260 characters, also when Windows allows it.
            cmd.args(["-c", "core.longpaths=true"]);
        }
        if self.stop.is_some() {
            // git skips an empty `askpass` program. The Git Credential
            // Manager reads `GCM_INTERACTIVE`.
            cmd.args(["-c", "credential.helper=", "-c", "core.askPass="])
                .env("GIT_ASKPASS", "")
                .env("SSH_ASKPASS", "")
                .env("GCM_INTERACTIVE", "never");
        }
        cmd
    }

    /// A command for local work.
    pub(crate) fn local(&self) -> Command {
        let mut cmd = self.base();
        self.protocols(&mut cmd, None);
        cmd
    }

    /// A command for local work that also fetches no missing object of a
    /// partial clone. git 2.45 and the security fixes of older versions
    /// know `GIT_NO_LAZY_FETCH`. The other versions fetch, for example when
    /// zan asks if a commit is there, so git may use no protocol.
    pub(crate) fn local_no_fetch(&self) -> Command {
        let mut cmd = self.base();
        if self.offline {
            no_network(&mut cmd, None);
        } else {
            protocols(&mut cmd, &[]);
        }
        cmd.env("GIT_NO_LAZY_FETCH", "1");
        cmd
    }

    /// Sets the protocols that git may use: https and ssh, and the one of
    /// `from`. In offline mode this is only `file`, if `from` uses it.
    fn protocols(&self, cmd: &mut Command, from: Option<Scheme>) {
        if self.offline {
            no_network(cmd, from);
            return;
        }
        let mut allowed = vec![Scheme::Https, Scheme::Ssh];
        allowed.extend(from.filter(|scheme| !allowed.contains(scheme)));
        protocols(cmd, &allowed);
    }

    /// A command that can fetch from `from`, or from its mirror. It allows
    /// https and ssh, and the protocol of that remote when it is http, git
    /// or file. The rule holds after `insteadOf` and for the fetches that
    /// git starts by itself, because `-c` and the environment go to each
    /// git child process.
    ///
    /// The command uses protocol version 2, which git before 2.26 does not
    /// use by default. With version 0, a server gives only the commits at
    /// the tip of a branch or tag, unless its config allows more. With
    /// version 2, git's server gives each commit that it has. If the
    /// server has no version 2, git uses version 0.
    pub(crate) fn remote(&self, from: &RemoteUrl) -> Command {
        let mut cmd = self.base();
        let readable = self.unreadable(from).is_none();
        let from = self.asked(from);
        if readable {
            self.protocols(&mut cmd, Some(from.scheme()));
        } else {
            no_network(&mut cmd, None);
        }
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

    /// Like [`Git::run`], for a git that writes what `lock` protects. git
    /// has a handle of the lock as its standard input, so the lock stays
    /// held while git runs, also if zan is killed. In a store that zan
    /// cannot write, git only reads the store and has no handle.
    pub(crate) fn run_locked(
        &self,
        cmd: Command,
        op: &'static str,
        url: Option<&RemoteUrl>,
        lock: &RepoLock,
    ) -> Result<Output, Error> {
        self.run_with_stdin(cmd, op, url, lock.for_child()?)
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
        let output = if self.stop.is_some() || self.time_limit.is_some() {
            self.output_until(cmd, op)?
        } else {
            cmd.output().map_err(|source| Error::GitMissing {
                program: self.program.clone(),
                source,
            })?
        };
        if output.status.success() {
            return Ok(output);
        }
        let asked = url.map(|url| self.asked(url));
        let error = Error::Git {
            op,
            url: asked.as_deref().map(RemoteUrl::redacted),
            status: output.status.code(),
            stderr: clean_stderr(&output.stderr, asked.as_deref()),
        };
        Err(url
            .filter(|_| !self.offline && error.has_no_network())
            .and_then(|url| self.unreadable(url))
            .unwrap_or(error))
    }
}

impl Git {
    /// Runs `cmd` and gives its output, or kills it when `stop` becomes
    /// `true` or the time limit is over. Threads read the output, so that git does not wait for a
    /// full pipe. zan does not wait for them after a kill: a child of git,
    /// such as `git-remote-https`, can hold the pipes open for a moment.
    fn output_until(&self, mut cmd: Command, op: &'static str) -> Result<Output, Error> {
        let stopped = || {
            let stop = self.stop.as_ref();
            stop.is_some_and(|stop| stop.load(Ordering::Relaxed))
        };
        if stopped() {
            return Err(Error::Stopped { op });
        }
        let missing = |source| Error::GitMissing {
            program: self.program.clone(),
            source,
        };
        let start = Instant::now();
        let mut child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(missing)?;
        let stdout = child.stdout.take().map(read_all);
        let stderr = child.stderr.take().map(read_all);
        let mut pause = Duration::from_millis(1);
        let status = loop {
            if let Some(status) = child.try_wait().map_err(missing)? {
                break status;
            }
            let late = self.time_limit.filter(|limit| start.elapsed() > *limit);
            if late.is_some() || stopped() {
                let _ = child.kill();
                let _ = child.wait();
                return Err(
                    late.map_or(Error::Stopped { op }, |limit| Error::TimeLimit {
                        op,
                        limit,
                    }),
                );
            }
            thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(20));
        };
        let joined = |reader: Option<thread::JoinHandle<Vec<u8>>>| {
            reader.and_then(|r| r.join().ok()).unwrap_or_default()
        };
        Ok(Output {
            status,
            stdout: joined(stdout),
            stderr: joined(stderr),
        })
    }
}

/// Reads all of `pipe` on a new thread.
fn read_all(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        bytes
    })
}

/// Lets git use no protocol, or only `file` if `from` uses it.
fn no_network(cmd: &mut Command, from: Option<Scheme>) {
    let file = from.filter(|scheme| *scheme == Scheme::File);
    protocols(cmd, file.as_slice());
    // With no command for a filter that the user's config requires, git
    // stops at the first LFS file.
    cmd.args(["-c", "filter.lfs.process=", "-c", "filter.lfs.smudge="]);
}

/// Sets the allowed protocols. All other protocols, also `ext`, are not
/// allowed. `GIT_ALLOW_PROTOCOL` wins over the config of git, so the user's
/// config cannot allow more.
fn protocols(cmd: &mut Command, allowed: &[Scheme]) {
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
    let mut list: Vec<&str> = allowed.iter().map(|s| s.as_str()).collect();
    if list.is_empty() {
        // No protocol has this name, so git allows none.
        list.push("none");
    }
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
            stop: None,
            time_limit: None,
            offline: false,
            mirrors: None,
        }
    }

    #[test]
    fn an_unattended_git_asks_for_no_password() {
        let cmd = git().unattended(Arc::new(AtomicBool::new(false))).local();
        let given = args(&cmd);
        assert!(given.windows(2).any(|w| w == ["-c", "credential.helper="]));
        assert!(given.windows(2).any(|w| w == ["-c", "core.askPass="]));
        assert_eq!(env(&cmd, "GIT_ASKPASS").as_deref(), Some(""));
        assert_eq!(env(&cmd, "GIT_TERMINAL_PROMPT").as_deref(), Some("0"));
        assert_eq!(env(&cmd, "GCM_INTERACTIVE").as_deref(), Some("never"));
        let plain = args(&git().local());
        assert!(!plain.iter().any(|a| a.starts_with("credential.helper")));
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
    fn a_command_with_no_fetch_allows_no_protocol() {
        for git in [git(), git().offline(true)] {
            let cmd = git.local_no_fetch();
            assert_eq!(env(&cmd, "GIT_ALLOW_PROTOCOL").unwrap(), "none");
            assert_eq!(env(&cmd, "GIT_NO_LAZY_FETCH").unwrap(), "1");
            let args = args(&cmd);
            assert!(!args.iter().any(|a| a.contains("allow=always")), "{args:?}");
            assert_eq!(
                args.contains(&"filter.lfs.process=".to_owned()),
                git.is_offline()
            );
        }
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
    fn an_offline_command_allows_only_a_remote_on_the_disk() {
        let git = git().offline(true);
        let none = |cmd: &Command| {
            assert_eq!(env(cmd, "GIT_ALLOW_PROTOCOL").unwrap(), "none");
            let args = args(cmd);
            assert!(!args.iter().any(|a| a.contains("allow=always")), "{args:?}");
            assert!(args.contains(&"filter.lfs.process=".to_owned()));
        };
        none(&git.local());
        for url in ["https://h/a", "http://h/a", "git://h/a", "git@host:a"] {
            none(&git.remote(&RemoteUrl::parse(url, Origin::User).unwrap()));
        }
        let cmd = git.remote(&RemoteUrl::parse("/a", Origin::User).unwrap());
        assert_eq!(env(&cmd, "GIT_ALLOW_PROTOCOL").unwrap(), "file");
        assert!(args(&cmd).contains(&"protocol.https.allow=never".to_owned()));
    }

    #[test]
    fn a_git_that_takes_too_long() {
        let limit = Duration::from_millis(50);
        let git = Git::find("git").unwrap().with_time_limit(limit);
        // The pipe has no end, so this git waits.
        let mut cmd = git.local();
        cmd.args(["hash-object", "--stdin"]);
        let e = git
            .run_with_stdin(cmd, "hash-object", None, Stdio::piped())
            .unwrap_err();
        let Error::TimeLimit { op, limit: found } = e else {
            panic!("{e:?}");
        };
        assert_eq!((op, found), ("hash-object", limit));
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
