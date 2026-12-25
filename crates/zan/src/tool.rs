//! `zan tool run` and `zanx`: run a tool that must be built with the
//! toolchain of the project.
//!
//! zan builds a tool one time for each toolchain and each version of the
//! tool. The program is a shared directory of the store (see
//! [`zan_store::SharedDir`]):
//!
//! ```text
//! tools-v1/run/<toolchain>/<owner>--<repository>--<version>--<program>
//! ```
//!
//! The version is a tag or a commit. zan resolves a tag to a commit when it
//! builds, and the marker has the commit. When the tag moves later, the
//! built tool stays.
//!
//! A build runs in a work directory of its own (see [`zan_store::WorkDir`]),
//! and Lake has a handle of the lock of this directory. So a Lake that
//! still runs after a kill of zan never writes into a later build, and gc
//! keeps its directory until it stops. Only a complete build moves the
//! program into the store, and the marker comes last.
//!
//! The tool gets the stdin, stdout and stderr of zan. zan itself writes
//! only to stderr, also with `--json`. On Unix the tool replaces zan
//! (`execve`), on Windows zan waits for it. The shared lock of the tool is
//! held until the tool stops, so gc does not remove a tool in use.

use std::collections::{BTreeMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, SystemTime};

use zan_cli::args::GlobalArgs;
use zan_errors::{Code, Diagnostic, Exit};
use zan_fs::LockFile;
use zan_git::{Origin, RemoteRefs, RemoteUrl, Rev};
use zan_probe::SandboxAsk;
use zan_store::{SharedDir, SharedSweep, Store, StoreLock, TOOL_RUNS};
use zan_toolchain::Settings;
use zan_version::{DEFAULT_ORIGIN, LeanRelease, Remote, ToolchainName};

use crate::gc_data::io_error;
use crate::toolchain::{Context, open_store};
use crate::update::LazyGit;
use crate::watch::child::{self, Build};
use crate::{Output, active, cache_get, proxy};

/// A tool that zan knows by a short name.
#[derive(Debug)]
struct Known {
    /// The name for the command line.
    name: &'static str,
    /// The owner and the name of the repository on GitHub.
    repo: (&'static str, &'static str),
    /// The executable target of Lake, which is also the name of the
    /// program.
    exe: &'static str,
}

/// The tools that zan knows. Each repository must have a tag with the name
/// of each Lean release that it supports.
const KNOWN: &[Known] = &[Known {
    name: "repl",
    repo: ("leanprover-community", "repl"),
    exe: "repl",
}];

/// The directory in a [`zan_store::WorkDir`] for the source of the tool.
const SOURCE: &str = "src";

/// The longest version that a directory name can have, after
/// [`encode`].
const MAX_VERSION: usize = 100;

/// The variables with a list of directories in the output of `lake env`.
const SEARCH: [&str; 5] = [
    "PATH",
    "LEAN_PATH",
    "LEAN_SRC_PATH",
    "LD_LIBRARY_PATH",
    "DYLD_LIBRARY_PATH",
];

/// The variables that `lake env` sets for the project of the user. The
/// build of a tool must not see them.
const OF_PROJECT: [&str; 9] = [
    "LAKE",
    "LAKE_HOME",
    "LAKE_PKG_URL_MAP",
    "LEAN",
    "LEAN_GITHASH",
    "LEAN_PATH",
    "LEAN_SRC_PATH",
    "LEAN_SYSROOT",
    "LEAN_AR",
];

/// `zan tool run TOOL -- ARGS`.
pub(crate) fn run(tool: &str, args: &[OsString], global: &GlobalArgs) -> ExitCode {
    // stdout is for the tool only.
    let global = GlobalArgs {
        json: false,
        ..global.clone()
    };
    let out = Output::new(&global);
    run_tool(tool, args, &global, &out).unwrap_or_else(|diagnostic| out.finish(Err(diagnostic)))
}

fn run_tool(
    tool: &str,
    args: &[OsString],
    global: &GlobalArgs,
    out: &Output,
) -> Result<ExitCode, Diagnostic> {
    let ask = Ask::parse(tool)?;
    let cx = Context::new(global)?;
    let root = match zan_workspace::find_root(&cx.cwd, global.project.as_deref()) {
        Ok(found) => Some(found.dir),
        Err(zan_workspace::Error::NoProject { .. }) => None,
        Err(e) => return Err(e.to_diagnostic()),
    };
    if let Some(root) = &root {
        // `lake env` writes the manifest if there is none.
        crate::build::hold(root, global, "`zan tool run`")?;
    }
    // The toolchain is the one of the project, also with `--project`.
    let base = GlobalArgs {
        directory: Some(root.clone().unwrap_or_else(|| cx.cwd.clone())),
        project: None,
        ..global.clone()
    };
    let remote = toolchain(&base, &ask)?;
    let store = open_store(&cx.dirs)?;

    let job = Job {
        tool: ask.tool,
        version: ask.version.as_deref().unwrap_or(&remote.release),
        remote: &remote,
        // The tag of a version is for the Lean release with the same name.
        // A nightly, or the Lean of another repository, has no such tag.
        exact: ask.version.is_some()
            || (remote.origin == DEFAULT_ORIGIN && packed(&remote.release).is_some()),
        store: &store,
        global: &base,
        out,
    };
    let dir = job.dir();
    let lock = loop {
        if job.exact
            && let Some(lock) = job.ready(&dir)?
        {
            break lock;
        }
        if job.build(&dir)? == Built::Stopped {
            return Ok(Exit::Interrupted.into());
        }
    };

    let program = dir.path().join(job.program());
    let mut command = Command::new(&program);
    command.args(args).current_dir(&cx.cwd);
    let env = environment(root.as_deref(), &base);
    // After a build, a signal only sets the flag of `stopped`.
    if child::stopped() {
        return Ok(Exit::Interrupted.into());
    }
    for (name, value) in env? {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    #[cfg(unix)]
    lock.keep_over_exec()
        .map_err(|e| io_error("keep the lock", lock.path(), e))?;
    let done = proxy::exec(command);
    drop(lock);
    done
}

/// What the user asks for.
#[derive(Debug)]
struct Ask {
    tool: &'static Known,
    /// The text after `@`.
    version: Option<String>,
}

impl Ask {
    /// Read `NAME[@VERSION]`.
    fn parse(text: &str) -> Result<Self, Diagnostic> {
        let (name, version) = match text.split_once('@') {
            Some((name, version)) => (name, Some(version)),
            None => (text, None),
        };
        let Some(tool) = KNOWN.iter().find(|tool| tool.name == name) else {
            let names: Vec<String> = KNOWN.iter().map(|t| format!("`{}`", t.name)).collect();
            return Err(Diagnostic::new(
                Code::UnknownTarget,
                format!("zan does not know the tool `{}`", printable(name)),
            )
            .detail(format!("zan knows {}", names.join(", ")))
            .hint(format!("Run `zanx {}`", KNOWN[0].name))
            .exit(Exit::Usage));
        };
        // An upper case commit is the same commit.
        let version = version.map(|v| Rev::parse(v).map_or(v.to_owned(), |r| r.as_str().into()));
        if let Some(version) = &version
            && (version.is_empty()
                || version.starts_with('-')
                || version.contains(|c: char| c.is_whitespace() || c.is_control())
                || encode(version).len() > MAX_VERSION)
        {
            return Err(Diagnostic::new(
                Code::VersionNotFound,
                format!("`{}` is not a version of a tool", printable(version)),
            )
            .detail("a version is a tag or a full commit")
            .hint(format!(
                "Run `zanx {name}`. zan then takes the version of the toolchain."
            ))
            .exit(Exit::Usage));
        }
        Ok(Self { tool, version })
    }
}

/// `text` with no control characters, for a message.
fn printable(text: &str) -> String {
    text.escape_debug().to_string()
}

/// `version` as a part of a file name. Two versions that differ only in
/// case get two names on each system.
fn encode(version: &str) -> String {
    use std::fmt::Write as _;
    let mut name = String::new();
    for byte in version.bytes() {
        match byte {
            b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-' => name.push(char::from(byte)),
            _ => {
                let _ = write!(name, "%{byte:02x}");
            }
        }
    }
    name
}

/// The number of a Lean version release, for a sort.
fn packed(name: &str) -> Option<u64> {
    LeanRelease::parse(name).packed()
}

/// The active toolchain. It must be a release, because zan keeps the tool
/// for later runs, and the Lean of a linked toolchain can change.
fn toolchain(global: &GlobalArgs, ask: &Ask) -> Result<Remote, Diagnostic> {
    let cx = Context::new(global)?;
    let settings = Settings::load(&cx.dirs).map_err(|e| e.to_diagnostic())?;
    let found = active::find(&cx, global.toolchain.as_deref(), &settings)?;
    match found.name {
        ToolchainName::Remote(remote) => Ok(remote),
        ToolchainName::Local(_) | ToolchainName::Path(_) => Err(Diagnostic::new(
            Code::UnknownToolchain,
            format!(
                "zan can build `{}` only for a release of Lean, and `{}` is a local toolchain",
                ask.tool.name, found.name
            ),
        )
        .detail(active::why(&found.resolution.active.reason, &cx))
        .hint(format!(
            "Choose a release for one run, for example `zanx +v4.36.0 {}`",
            ask.tool.name
        ))),
    }
}

/// How a build ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Built {
    /// The tool is in the store.
    Done,
    /// The user stopped it.
    Stopped,
}

/// One tool for one toolchain.
struct Job<'a> {
    tool: &'static Known,
    /// The tag or the commit.
    version: &'a str,
    remote: &'a Remote,
    /// The version can be used for this toolchain. If not, zan only looks
    /// for the versions that the user can choose.
    exact: bool,
    store: &'a Store,
    /// The options with the directory of the project.
    global: &'a GlobalArgs,
    out: &'a Output,
}

impl Job<'_> {
    /// The place of the tool in the store.
    fn dir(&self) -> SharedDir {
        let (owner, repo) = self.tool.repo;
        self.store.shared_dir(
            &format!("{TOOL_RUNS}/{}", self.remote.dir_name()),
            &format!(
                "{owner}--{repo}--{}--{}",
                encode(self.version),
                self.tool.exe
            ),
        )
    }

    /// The file name of the program.
    fn program(&self) -> String {
        format!("{}{}", self.tool.exe, std::env::consts::EXE_SUFFIX)
    }

    fn url(&self) -> String {
        let (owner, repo) = self.tool.repo;
        format!("https://github.com/{owner}/{repo}")
    }

    /// The tool with its version, for messages.
    fn label(&self) -> String {
        format!("{} {}", self.tool.name, self.version)
    }

    /// The build of `dir` is complete.
    fn is_complete(&self, dir: &SharedDir) -> bool {
        dir.is_complete() && dir.path().join(self.program()).is_file()
    }

    /// The shared lock of the tool, if it is built. The time of the use is
    /// now.
    fn ready(&self, dir: &SharedDir) -> Result<Option<LockFile>, Diagnostic> {
        if !self.is_complete(dir) {
            return Ok(None);
        }
        let lock = dir
            .lock_shared(|pid| self.waiting(pid))
            .map_err(|e| e.to_diagnostic())?;
        // gc can remove the tool before zan has the lock.
        if !self.is_complete(dir) {
            return Ok(None);
        }
        dir.touch();
        Ok(Some(lock))
    }

    fn waiting(&self, pid: Option<u32>) {
        self.out.summary(&format!(
            "Waiting for {}, which has the lock of {}",
            cache_get::who(pid),
            self.label()
        ));
    }

    /// Build the tool and put it into the store.
    fn build(&self, dir: &SharedDir) -> Result<Built, Diagnostic> {
        if self.global.offline {
            return Err(Diagnostic::new(
                Code::OfflineMissing,
                format!(
                    "{} for {} is not built yet, and zan is offline",
                    self.label(),
                    self.remote
                ),
            )
            .hint("Run the same command once without --offline"));
        }
        if SandboxAsk::from_env() == SandboxAsk::On {
            return Err(Diagnostic::new(
                Code::LakefileSandbox,
                format!(
                    "`LAKE_SANDBOX` is set, and zan would build {} outside a sandbox",
                    self.label()
                ),
            )
            .detail(format!("the build runs the lakefile of {}", self.url()))
            .hint("Build the tool one time without `LAKE_SANDBOX`. A built tool runs with it."));
        }
        let lock = dir
            .lock_exclusive(|pid| self.waiting(pid))
            .map_err(|e| e.to_diagnostic())?;
        if self.exact && self.is_complete(dir) {
            return Ok(Built::Done);
        }

        let git = LazyGit::for_command(self.store, self.global)?;
        let repos = git.repos().map_err(|e| e.to_diagnostic())?;
        let url = RemoteUrl::parse(&self.url(), Origin::User).map_err(|e| e.to_diagnostic())?;
        let repo = repos.open(&url).map_err(|e| e.to_diagnostic())?;
        let commit = if let Ok(commit) = Rev::parse(self.version) {
            commit
        } else {
            let refs = repo.ls_remote(&url).map_err(|e| e.to_diagnostic())?;
            self.commit_of_tag(&refs)?
        };
        self.out.summary(&format!(
            "Building {} for {}. zan does this one time, and it can take some minutes.",
            self.label(),
            self.remote
        ));
        self.out
            .summary(&format!("  from {} at {}", self.url(), commit.as_str()));

        // Install the toolchain here: Lake below has it as an argument, and
        // the note would say that the user gave it on the command line.
        let argv0 = [std::env::args_os().next().unwrap_or_default()];
        proxy::prepare("lean", &argv0, self.global)?;

        let work = self
            .store
            .work_dir(&format!("tool-{}", self.tool.name))
            .map_err(|e| e.to_diagnostic())?;
        let source = work.path().join(SOURCE);
        repo.checkout(&commit, &source, &self.url(), &url)
            .map_err(|e| e.to_diagnostic())?;
        self.note_toolchain(&source);
        if self.lake(&source, &work)? == Built::Stopped {
            return Ok(Built::Stopped);
        }
        self.publish(&source, dir, &lock, &commit)?;
        Ok(Built::Done)
    }

    /// The commit of the tag with the name of the version.
    fn commit_of_tag(&self, refs: &RemoteRefs) -> Result<Rev, Diagnostic> {
        let tags = || {
            refs.refs
                .iter()
                .filter_map(|r| Some((r.name.strip_prefix("refs/tags/")?, r)))
        };
        if self.exact
            && let Some((_, found)) = tags().find(|(name, _)| *name == self.version)
        {
            let commit = found.peeled.as_ref().unwrap_or(&found.oid);
            return Rev::parse(commit).map_err(|e| e.to_diagnostic());
        }
        let names: Vec<&str> = tags().map(|(name, _)| name).collect();
        let near = nearest(&names, self.version, &self.remote.release);
        let mut error = Diagnostic::new(
            Code::VersionNotFound,
            if self.exact {
                format!("{} has no version `{}`", self.tool.name, self.version)
            } else {
                format!("{} has no version for {}", self.tool.name, self.remote)
            },
        );
        error = error.detail(if self.exact {
            format!("{} has no tag with this name", self.url())
        } else {
            "only the releases of leanprover/lean4 have a version of their own".to_owned()
        });
        if let Some(first) = near.first() {
            error = error
                .detail(format!("the nearest versions are {}", near.join(" and ")))
                .hint(format!(
                    "Run `zanx {}@{first}`. zan builds it with {}, and this can fail if Lean changed.",
                    self.tool.name, self.remote
                ));
        }
        Err(error)
    }

    /// Say that the source of the tool is for another toolchain.
    fn note_toolchain(&self, source: &Path) {
        let ours = self.remote.to_string();
        if let Ok(text) = fs::read_to_string(source.join("lean-toolchain"))
            && !text.trim().is_empty()
            && text.trim() != ours
        {
            self.out.note(&format!(
                "the source of {} is for {}, and zan builds it with {ours}",
                self.label(),
                printable(text.trim())
            ));
        }
    }

    /// Run `lake build` in `source`.
    fn lake(&self, source: &Path, work: &zan_store::WorkDir) -> Result<Built, Diagnostic> {
        let mut command = proxy::lake_command_in(
            source,
            Some(&self.remote.to_string()),
            &["build", self.tool.exe],
            // The program must be in the build directory, not in a cache.
            &[("LAKE_ARTIFACT_CACHE", "false")],
            self.global,
        )?;
        for name in OF_PROJECT {
            command.env_remove(name);
        }
        let lock = work.for_child().map_err(|e| e.to_diagnostic())?;
        command
            .env("LAKE_CACHE_DIR", work.path().join("cache"))
            .stdin(Stdio::from(lock));
        child::catch_stop();
        let program = PathBuf::from(command.get_program());
        let failed = |e| io_error("run", &program, e);
        let mut build = Build::start(command).map_err(failed)?;
        while !build.exited() {
            if child::stopped() {
                build.stop().map_err(failed)?;
                return Ok(Built::Stopped);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let status = build.finish().map_err(failed)?;
        if child::stopped() {
            return Ok(Built::Stopped);
        }
        if !status.success() {
            let mut error = Diagnostic::new(
                Code::BuildFailed,
                format!("Lake cannot build {} with {}", self.label(), self.remote),
            )
            .detail("the output of Lake is above");
            // The tag of a release compiles with this release.
            if packed(self.version).is_some() && self.version != self.remote.release {
                error = error.hint(format!(
                    "Run `zanx +{} {}` to use this version with its own toolchain. It can then import only Lean itself and projects of that toolchain.",
                    self.version, self.tool.name
                ));
            }
            return Err(error);
        }
        Ok(Built::Done)
    }

    /// Move the program into the store. The marker comes last.
    fn publish(
        &self,
        source: &Path,
        dir: &SharedDir,
        lock: &LockFile,
        commit: &Rev,
    ) -> Result<(), Diagnostic> {
        let made = source.join(".lake/build/bin").join(self.program());
        if !fs::symlink_metadata(&made).is_ok_and(|meta| meta.is_file()) {
            return Err(Diagnostic::new(
                Code::ToolOutput,
                format!("Lake built {}, but its program is missing", self.label()),
            )
            .detail(format!("`{}` is not a file", made.display())));
        }
        if self.store.syncs() {
            fs::File::options()
                .write(true)
                .open(&made)
                .and_then(|file| file.sync_all())
                .map_err(|e| io_error("sync", &made, e))?;
        }
        let build = dir.build(self.store, lock).map_err(|e| e.to_diagnostic())?;
        let place = build.path().join(self.program());
        zan_fs::rename(&made, &place).map_err(|e| io_error("rename", &made, e))?;
        build.seal().map_err(|e| e.to_diagnostic())?;
        let marker = serde_json::json!({
            "url": self.url(),
            "version": self.version,
            "commit": commit.as_str(),
            "toolchain": self.remote.to_string(),
        });
        build
            .publish(marker.to_string().as_bytes())
            .map_err(|e| e.to_diagnostic())
    }
}

/// The versions next to `wanted` in `tags`: the newest one that is not
/// newer, then the oldest one that is newer. If `wanted` is not a Lean
/// version, `toolchain` is in its place. If that is no version too, the
/// result is the newest version.
fn nearest<'t>(tags: &[&'t str], wanted: &str, toolchain: &str) -> Vec<&'t str> {
    let mut versions: Vec<(u64, &str)> =
        tags.iter().filter_map(|t| Some((packed(t)?, *t))).collect();
    versions.sort_unstable();
    let at = packed(wanted)
        .or_else(|| packed(toolchain))
        .unwrap_or(u64::MAX);
    let split = versions.partition_point(|(number, _)| *number <= at);
    let below = split.checked_sub(1).map(|i| versions[i].1);
    let above = versions.get(split).map(|(_, tag)| *tag);
    below.into_iter().chain(above).collect()
}

/// Changes to the environment. `None` removes the variable.
type Changes = BTreeMap<OsString, Option<OsString>>;

/// The environment for the tool. In a project it is the one of `lake env`.
/// Outside one, it is the one of a program of the toolchain, with
/// `LEAN_SYSROOT`.
fn environment(root: Option<&Path>, global: &GlobalArgs) -> Result<Changes, Diagnostic> {
    let changes = |command: &Command| -> Changes {
        command
            .get_envs()
            .map(|(name, value)| (name.to_owned(), value.map(OsStr::to_owned)))
            .collect()
    };
    let Some(root) = root else {
        let argv0 = [std::env::args_os().next().unwrap_or_default()];
        let lean = proxy::prepare("lean", &argv0, global)?;
        let mut env = changes(&lean.command);
        env.insert("LEAN_SYSROOT".into(), Some(lean.dir.into()));
        return Ok(env);
    };
    let mut lake = proxy::lake_command_in(
        root,
        global.toolchain.as_deref(),
        &["env"],
        crate::build::frozen_vars(global),
        global,
    )?;
    lake.stdout(Stdio::piped()).stderr(Stdio::inherit());
    let output = lake
        .output()
        .map_err(|e| io_error("run", Path::new(lake.get_program()), e))?;
    if !output.status.success() {
        return Err(Diagnostic::new(
            Code::LakefileEval,
            format!("`lake env` failed in {}", root.display()),
        )
        .detail("the tool needs the environment of the project, and the output of Lake is above")
        .hint("Run `lake env` in the project and correct the error, or run the tool outside a project"));
    }
    let given = changes(&lake);
    let printed = String::from_utf8_lossy(&output.stdout);
    let env = add_printed(given, &printed, root, |name| std::env::var_os(name));
    if !env
        .get(OsStr::new("LEAN_PATH"))
        .is_some_and(Option::is_some)
    {
        return Err(Diagnostic::new(
            Code::ToolOutput,
            format!("`lake env` in {} gave no `LEAN_PATH`", root.display()),
        ));
    }
    Ok(env)
}

/// Add the output of `lake env` to `env`, the changes that Lake itself got.
/// `ours` gives the variables of zan.
fn add_printed(
    mut env: Changes,
    printed: &str,
    root: &Path,
    ours: impl Fn(&OsStr) -> Option<OsString>,
) -> Changes {
    for line in printed.lines() {
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            continue;
        }
        let before = match env.get(OsStr::new(name)) {
            Some(change) => change.clone(),
            None => ours(OsStr::new(name)),
        };
        // Lake prints a variable that it removes with no value.
        let value = if value.is_empty() {
            before.filter(|before| before.is_empty())
        } else if SEARCH.contains(&name) {
            Some(absolute(OsStr::new(value), before.as_deref(), root))
        } else {
            Some(value.into())
        };
        env.insert(name.into(), value);
    }
    env
}

/// The list of directories `value`, with the relative ones that Lake added
/// as paths in `root`: the tool does not run in `root`. Lake puts its own
/// ones before the value `before` that it got, and these stay as they are.
fn absolute(value: &OsStr, before: Option<&OsStr>, root: &Path) -> OsString {
    let list: Vec<PathBuf> = std::env::split_paths(value).collect();
    let old: Vec<PathBuf> = before.map_or_else(Vec::new, |b| std::env::split_paths(b).collect());
    let same = list
        .iter()
        .rev()
        .zip(old.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let added = list.len() - same;
    let list = list.iter().enumerate().map(|(i, dir)| {
        if i < added && !dir.as_os_str().is_empty() {
            root.join(dir)
        } else {
            dir.clone()
        }
    });
    std::env::join_paths(list).unwrap_or_else(|_| value.to_owned())
}

/// Remove the tools that nobody used in `keep`, and all tools of a
/// toolchain that is not in `installed`, or count them in a dry run.
/// `installed` has the names of the toolchains. A tool in use stays.
pub(crate) fn sweep(
    store: &Store,
    lock: &StoreLock,
    installed: &HashSet<String>,
    (keep, now): (Duration, SystemTime),
    dry_run: bool,
) -> Result<SharedSweep, Diagnostic> {
    let installed: HashSet<String> = installed.iter().map(|n| zan_version::dir_name(n)).collect();
    let mut swept = SharedSweep::default();
    let dir = store.root().join(TOOL_RUNS);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(swept),
        Err(e) => return Err(io_error("read directory", &dir, e)),
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let keep = if installed.contains(&name) {
            keep
        } else {
            Duration::ZERO
        };
        let bucket = format!("{TOOL_RUNS}/{name}");
        let one = store
            .sweep_shared(lock, &bucket, &|_| false, keep, now, dry_run)
            .map_err(|e| e.to_diagnostic())?;
        swept.removed += one.removed;
        swept.bytes += one.bytes;
        swept.unused += one.unused;
        swept.unused_bytes += one.unused_bytes;
        swept.busy += one.busy;
    }
    Ok(swept)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_with_and_without_a_version() {
        let ask = Ask::parse("repl").unwrap();
        assert_eq!((ask.tool.name, ask.version), ("repl", None));
        let ask = Ask::parse("repl@v4.37.0").unwrap();
        assert_eq!(ask.version.as_deref(), Some("v4.37.0"));
        let ask = Ask::parse(&format!("repl@{}", "AB".repeat(20))).unwrap();
        assert_eq!(ask.version, Some("ab".repeat(20)));
        for bad in [
            "repl@",
            "repl@-x",
            "repl@a b",
            "repl@a\nb",
            &format!("repl@{}", "a".repeat(101)),
        ] {
            let error = Ask::parse(bad).unwrap_err();
            assert_eq!(error.code(), Code::VersionNotFound, "{bad}");
        }
        for unknown in ["", "Repl", "a/b", "--help", "@v1"] {
            let error = Ask::parse(unknown).unwrap_err();
            assert_eq!(error.code(), Code::UnknownTarget, "{unknown}");
        }
    }

    #[test]
    fn names_differ_on_a_system_that_ignores_case() {
        assert_eq!(encode("v4.37.0-rc1"), "v4.37.0-rc1");
        assert_eq!(encode("V1/x%2f"), "%561%2fx%252f");
    }

    #[test]
    fn the_nearest_versions() {
        let tags = [
            "v4.9.0",
            "v4.37.0",
            "v4.37.0-rc1",
            "latest",
            "v4.38.0-rc1",
            "v4.36.0",
        ];
        let near = |wanted: &str, toolchain: &str| nearest(&tags, wanted, toolchain);
        assert_eq!(near("v4.37.1", "v4.37.1"), ["v4.37.0", "v4.38.0-rc1"]);
        assert_eq!(near("v4.8.0", "v4.37.1"), ["v4.9.0"]);
        assert_eq!(near("v5.0.0", "v4.37.1"), ["v4.38.0-rc1"]);
        assert_eq!(near("main", "v4.36.0"), ["v4.36.0", "v4.37.0-rc1"]);
        assert_eq!(
            near("nightly-2026-12-01", "nightly-2026-12-01"),
            ["v4.38.0-rc1"]
        );
        assert_eq!(nearest(&["x"], "v4.36.0", "v4.36.0"), [""; 0]);
    }

    #[cfg(unix)]
    #[test]
    fn the_output_of_lake_env() {
        let given: Changes = [
            ("ELAN", Some("")),
            ("PATH", Some("/tc/bin:rel:/usr/bin")),
            ("LAKE_CACHE_DIR", Some("/cache")),
        ]
        .into_iter()
        .map(|(name, value)| (name.into(), value.map(OsString::from)))
        .collect();
        let printed = "PATH=/tc/bin:rel:/usr/bin\nELAN=\nLEAN_GITHASH=\n\
                       a line = of text\nLEAN_PATH=./.lake/lib:/abs:own\nLEAN_SYSROOT=/tc\n";
        let ours = |name: &OsStr| match name.to_str() {
            Some("LEAN_GITHASH") => Some("123".into()),
            Some("LEAN_PATH") => Some("own".into()),
            _ => None,
        };
        let env = add_printed(given, printed, Path::new("/p"), ours);
        let get = |name: &str| env[OsStr::new(name)].as_ref().map(|v| v.to_str().unwrap());
        assert_eq!(get("PATH"), Some("/tc/bin:rel:/usr/bin"));
        assert_eq!(get("ELAN"), Some(""));
        assert_eq!(get("LEAN_GITHASH"), None);
        assert_eq!(get("LEAN_PATH"), Some("/p/./.lake/lib:/abs:own"));
        assert_eq!(get("LEAN_SYSROOT"), Some("/tc"));
        assert_eq!(get("LAKE_CACHE_DIR"), Some("/cache"));
        assert_eq!(env.len(), 6);
    }
}
