//! `zan tool run` and `zanx`: run a tool that must be built with the
//! toolchain of the project.
//!
//! zan builds a tool one time for each toolchain and each version of the
//! tool. The program is a shared directory of the store (see
//! [`zan_store::SharedDir`]):
//!
//! ```text
//! tools-v1/run/<toolchain>/<owner>+<repository>+<version>[+<executable>]
//! ```
//!
//! The version is a tag or a commit. zan resolves a tag to a commit when it
//! builds, and the marker has the commit. When the tag moves later, the
//! built tool stays.
//!
//! A build runs the lakefile of the tool. zan knows some tools by name and
//! builds them with no question. For each other repository on GitHub, the
//! user must allow each commit (see [`consent`]). Before that, zan only
//! reads the files (see [`source`]).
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
use std::io::{self, IsTerminal as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, SystemTime};

use zan_cli::args::GlobalArgs;
use zan_errors::{Code, Diagnostic, Exit};
use zan_fs::LockFile;
use zan_git::{Origin, RemoteRefs, RemoteUrl, Rev};
use zan_manifest::Manifest;
use zan_probe::SandboxAsk;
use zan_store::{SharedDir, SharedSweep, Store, StoreLock, TOOL_RUNS, WorkDir};
use zan_toolchain::Settings;
use zan_version::{DEFAULT_ORIGIN, LeanRelease, Pre, Remote, ToolchainName};

use crate::gc_data::io_error;
use crate::toolchain::{Context, open_store};
use crate::update::LazyGit;
use crate::watch::child::{self, Build};
use crate::{Output, active, cache_get, proxy};

mod ask;
mod consent;
mod mathlib;
mod source;

use ask::{Ask, MAX_VERSION, Tool, encode, printable};
use source::Exe;

/// The directory in a [`zan_store::WorkDir`] for the source of the tool.
const SOURCE: &str = "src";

/// The most characters of the repository in the name of a work directory.
const MAX_WORK_NAME: usize = 20;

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

/// The answer to the question before the first build.
#[derive(Debug, Clone, Copy)]
struct Consent {
    /// The user gave `--yes`.
    yes: bool,
    /// zan can ask on the terminal.
    can_ask: bool,
}

/// `zan tool run TOOL -- ARGS`, with `--exe` and `--yes`.
pub(crate) fn run(
    tool: &str,
    (exe, yes): (Option<&str>, bool),
    args: &[OsString],
    global: &GlobalArgs,
) -> ExitCode {
    let consent = Consent {
        yes,
        can_ask: !global.json && io::stdin().is_terminal() && io::stderr().is_terminal(),
    };
    // stdout is for the tool only.
    let global = GlobalArgs {
        json: false,
        ..global.clone()
    };
    let out = Output::new(&global);
    Ask::parse(tool, exe, &global)
        .and_then(|ask| run_tool(&ask, consent, args, &global, &out))
        .unwrap_or_else(|diagnostic| out.finish(Err(diagnostic)))
}

fn run_tool(
    ask: &Ask,
    consent: Consent,
    args: &[OsString],
    global: &GlobalArgs,
    out: &Output,
) -> Result<ExitCode, Diagnostic> {
    let ready = match prepare(ask, consent, "`zan tool run`", global, out)? {
        Prepared::Ready(ready) => ready,
        Prepared::End(code) => return Ok(code),
    };
    let mut command = Command::new(&ready.program);
    command.args(args).current_dir(&ready.cwd);
    for (name, value) in ready.env {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    #[cfg(unix)]
    ready
        .lock
        .keep_over_exec()
        .map_err(|e| io_error("keep the lock", ready.lock.path(), e))?;
    let done = proxy::exec(command);
    drop(ready.lock);
    done
}

/// A tool that can start.
pub(crate) struct Ready {
    /// The tool stays in the store while this lives.
    pub(crate) lock: LockFile,
    pub(crate) program: PathBuf,
    /// The changes of `lake env` in the project.
    pub(crate) env: Changes,
    /// The directory of the user.
    pub(crate) cwd: PathBuf,
}

pub(crate) enum Prepared {
    Ready(Box<Ready>),
    /// The user stopped zan or said no, and saw it.
    End(ExitCode),
}

/// The REPL of leanprover-community for the project. zan builds it if this
/// is the first use. `command` is for messages.
pub(crate) fn repl(
    command: &str,
    global: &GlobalArgs,
    out: &Output,
) -> Result<Prepared, Diagnostic> {
    let ask = Ask::parse("repl", None, global)?;
    // The REPL is a known tool, so there is no question.
    let consent = Consent {
        yes: false,
        can_ask: false,
    };
    prepare(&ask, consent, command, global, out)
}

/// Build the tool if it is not in the store, and find the environment of
/// the project.
fn prepare(
    ask: &Ask,
    consent: Consent,
    command: &str,
    global: &GlobalArgs,
    out: &Output,
) -> Result<Prepared, Diagnostic> {
    let cx = Context::new(global)?;
    let root = match zan_workspace::find_root(&cx.cwd, global.project.as_deref()) {
        Ok(found) => Some(found.dir),
        Err(zan_workspace::Error::NoProject { .. }) => None,
        Err(e) => return Err(e.to_diagnostic()),
    };
    if let Some(root) = &root {
        // `lake env` writes the manifest if there is none.
        crate::build::hold(root, global, command)?;
    }
    // The toolchain is the one of the project, also with `--project`.
    let base = GlobalArgs {
        directory: Some(root.clone().unwrap_or_else(|| cx.cwd.clone())),
        project: None,
        ..global.clone()
    };
    let remote = toolchain(&base, ask)?;
    let store = open_store(&cx.dirs)?;

    // The tag of a version is for the Lean release with the same name.
    // A nightly, or the Lean of another repository, has no such tag.
    let official = remote.origin == DEFAULT_ORIGIN && packed(&remote.release).is_some();
    // zan chooses another version only for a tool that it knows.
    let earlier = if official && ask.version.is_none() && ask.tool.known.is_some() {
        patches_before(&remote.release)
    } else {
        Vec::new()
    };
    let mut job = Job {
        tool: &ask.tool,
        given: ask.version.as_deref(),
        version: ask.version.as_deref().unwrap_or(&remote.release),
        remote: &remote,
        earlier: &earlier,
        exact: ask.version.is_some() || official,
        consent,
        store: &store,
        global: &base,
        out,
    };
    let is_built = |version: &str| Job::program(&job.dir(version)).is_some();
    if !is_built(job.version)
        && let Some(built) = earlier.iter().find(|version| is_built(version))
    {
        job.version = built;
    }
    let (lock, program) = loop {
        let dir = job.dir(job.version);
        if job.exact
            && let Some(ready) = job.ready(&dir)?
        {
            break ready;
        }
        match job.build(&dir)? {
            Built::Done => {}
            Built::Earlier(at) => job.version = &earlier[at],
            Built::Stopped => return Ok(Prepared::End(Exit::Interrupted.into())),
            Built::Refused => {
                out.summary("zan built nothing");
                return Ok(Prepared::End(Exit::Failure.into()));
            }
        }
    };
    let env = environment(root.as_deref(), &base);
    // After a build, a signal only sets the flag of `stopped`.
    if child::stopped() {
        return Ok(Prepared::End(Exit::Interrupted.into()));
    }
    Ok(Prepared::Ready(Box::new(Ready {
        lock,
        program,
        env: env?,
        cwd: cx.cwd,
    })))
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
        ToolchainName::Remote(remote) => {
            if ask.tool.known.is_none() {
                // zan reads the lakefile of the tool with the rules of Lake.
                zan_workspace::lake_version(Some(&remote.to_string()))
                    .map_err(|e| e.to_diagnostic())?;
            }
            Ok(remote)
        }
        ToolchainName::Local(_) | ToolchainName::Path(_) => Err(Diagnostic::new(
            Code::UnknownToolchain,
            format!(
                "zan can build `{}` only for a release of Lean, and `{}` is a local toolchain",
                ask.tool.name, found.name
            ),
        )
        .detail(active::why(&found.resolution.active.reason, &cx))
        .hint(format!(
            "Choose a release for one run, for example `{}`",
            ask.tool.command_on("v4.36.0", ask.version.as_deref())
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
    /// The user said no.
    Refused,
    /// Nothing is built: the tool has only this version of [`Job::earlier`].
    Earlier(usize),
}

/// What Lake builds.
struct Target {
    exe: Exe,
    /// The directory of the program, in the source.
    bin: PathBuf,
    manifest: Option<Manifest>,
}

/// What is next after zan read the source.
enum Next {
    Build(LockFile, Box<Target>),
    /// There is nothing to build.
    End(Built),
}

/// One tool for one toolchain.
struct Job<'a> {
    tool: &'a Tool,
    /// The version that the user gave.
    given: Option<&'a str>,
    /// The tag or the commit.
    version: &'a str,
    remote: &'a Remote,
    /// The versions that zan can use if there is no `version`.
    earlier: &'a [String],
    /// The version can be used for this toolchain. If not, zan only looks
    /// for the versions that the user can choose.
    exact: bool,
    consent: Consent,
    store: &'a Store,
    /// The options with the directory of the project.
    global: &'a GlobalArgs,
    out: &'a Output,
}

impl Job<'_> {
    /// The place of this version of the tool in the store.
    fn dir(&self, version: &str) -> SharedDir {
        self.store.shared_dir(
            &format!("{TOOL_RUNS}/{}", self.remote.dir_name()),
            &self.tool.file_name(version),
        )
    }

    /// The tool with its version, for messages.
    fn label(&self) -> String {
        format!("{} {}", self.tool.name, printable(self.version))
    }

    /// The command of the user again.
    fn command(&self) -> String {
        self.tool.command(self.given)
    }

    /// The program in `dir`, if its build is complete. The marker has the
    /// name.
    fn program(dir: &SharedDir) -> Option<PathBuf> {
        if !dir.is_complete() {
            return None;
        }
        let marker: serde_json::Value = serde_json::from_slice(&dir.marker()?).ok()?;
        let name = marker["program"]
            .as_str()
            .filter(|name| source::is_file_name(name))?;
        let program = dir.path().join(file_of(name));
        program.is_file().then_some(program)
    }

    /// The shared lock of the tool and its program, if it is built. The
    /// time of the use is now.
    fn ready(&self, dir: &SharedDir) -> Result<Option<(LockFile, PathBuf)>, Diagnostic> {
        if Self::program(dir).is_none() {
            return Ok(None);
        }
        let lock = dir
            .lock_shared(|pid| self.waiting(pid))
            .map_err(|e| e.to_diagnostic())?;
        // gc can remove the tool before zan has the lock.
        let Some(program) = Self::program(dir) else {
            return Ok(None);
        };
        dir.touch();
        Ok(Some((lock, program)))
    }

    fn waiting(&self, pid: Option<u32>) {
        self.out.summary(&format!(
            "Waiting for {}, which has the lock of {}",
            cache_get::who(pid),
            self.label()
        ));
    }

    /// The lock for a build in `dir`, or `None` if the tool is built.
    fn lock(&self, dir: &SharedDir) -> Result<Option<LockFile>, Diagnostic> {
        let lock = dir
            .lock_exclusive(|pid| self.waiting(pid))
            .map_err(|e| e.to_diagnostic())?;
        Ok((!self.exact || Self::program(dir).is_none()).then_some(lock))
    }

    /// Stop if the options or the environment do not allow a build.
    fn can_build(&self) -> Result<(), Diagnostic> {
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
            .detail(format!(
                "the build runs the lakefile of {}",
                self.tool.url()
            ))
            .hint("Build the tool one time without `LAKE_SANDBOX`. A built tool runs with it."));
        }
        Ok(())
    }

    /// Build the tool and put it into the store.
    fn build(&self, dir: &SharedDir) -> Result<Built, Diagnostic> {
        self.can_build()?;
        let Some(lock) = self.lock(dir)? else {
            return Ok(Built::Done);
        };
        let git = LazyGit::for_command(self.store, self.global)?;
        let repos = git.repos().map_err(|e| e.to_diagnostic())?;
        let url =
            RemoteUrl::parse(&self.tool.url(), Origin::User).map_err(|e| e.to_diagnostic())?;
        let repo = repos.open(&url).map_err(|e| e.to_diagnostic())?;
        let commit = if let Ok(commit) = Rev::parse(self.version) {
            commit
        } else {
            let refs = repo.ls_remote(&url).map_err(|e| e.to_diagnostic())?;
            if let Some(at) = self.earlier(&refs) {
                return Ok(Built::Earlier(at));
            }
            self.commit_of_tag(&refs)?
        };
        let from = format!("  from {} at {}", self.tool.url(), commit.as_str());
        if self.tool.usual().is_some() {
            self.say_building();
            self.out.summary(&from);
            self.install()?;
        } else {
            self.out
                .summary(&format!("Getting the source of {}", self.label()));
            self.out.summary(&from);
        }

        let mut name = self.tool.repo.to_ascii_lowercase();
        name.truncate(MAX_WORK_NAME);
        let work = self
            .store
            .work_dir(&format!("tool-{name}"))
            .map_err(|e| e.to_diagnostic())?;
        let source = work.path().join(SOURCE);
        repo.checkout(&commit, &source, &self.tool.url(), &url)
            .map_err(|e| e.to_diagnostic())?;
        self.note_toolchain(&source);
        let (lock, target) = if let Some(exe) = self.tool.usual() {
            let target = Box::new(Target {
                exe: Exe::named(exe)?,
                bin: source::usual_bin(),
                manifest: None,
            });
            (lock, target)
        } else {
            match self.look(&source, dir, lock, &commit)? {
                Next::Build(lock, target) => (lock, target),
                Next::End(built) => return Ok(built),
            }
        };
        if let Some(manifest) = &target.manifest
            && crate::gate::has_mathlib(manifest)
        {
            self.mathlib(&source, &target.exe.name, manifest)?;
        }
        if self.lake(&source, &target.exe.name, &work)? == Built::Stopped {
            return Ok(Built::Stopped);
        }
        self.publish(&source, &target, (dir, &lock), &commit)?;
        Ok(Built::Done)
    }

    fn say_building(&self) {
        self.out.summary(&format!(
            "Building {} for {}. zan does this one time, and it can take some minutes.",
            self.label(),
            self.remote
        ));
    }

    /// Install the toolchain here: Lake below has it as an argument, and
    /// the note would say that the user gave it on the command line. The
    /// result is its directory.
    fn install(&self) -> Result<PathBuf, Diagnostic> {
        let argv0 = [std::env::args_os().next().unwrap_or_default()];
        Ok(proxy::prepare("lean", &argv0, self.global)?.dir)
    }

    /// Read the source, ask the user, and choose the executable.
    fn look(
        &self,
        source: &Path,
        dir: &SharedDir,
        mut lock: LockFile,
        commit: &Rev,
    ) -> Result<Next, Diagnostic> {
        let found = source::read(source, &self.remote.to_string())?;
        let exe = match &found.config {
            Some(config) => Some(config.choose(self.tool, self.given)?),
            None => None,
        };
        if self.tool.known.is_none() {
            let record = consent::Record::of(self.store, self.tool, commit);
            if !record.is_there() {
                let toolchain = self.remote.to_string();
                let question = consent::Question {
                    tool: self.tool,
                    version: self.version,
                    commit,
                    toolchain: &toolchain,
                    exe: exe.as_ref(),
                    manifest: found.manifest.as_ref(),
                };
                if self.consent.yes {
                    record.write(self.tool, commit)?;
                } else if self.consent.can_ask {
                    // Another zan does not have to wait for the answer.
                    drop(lock);
                    if !question.ask() {
                        return Ok(Next::End(Built::Refused));
                    }
                    record.write(self.tool, commit)?;
                    let Some(again) = self.lock(dir)? else {
                        return Ok(Next::End(Built::Done));
                    };
                    lock = again;
                } else {
                    return Err(question.refuse());
                }
            }
        }
        self.say_building();
        let toolchain = self.install()?;
        let (exe, bin) = match (exe, found.config) {
            (Some(exe), Some(config)) => (exe, config.bin),
            _ => self.probe(source, &toolchain, found.manifest.as_ref())?,
        };
        Ok(Next::Build(
            lock,
            Box::new(Target {
                exe,
                bin,
                manifest: found.manifest,
            }),
        ))
    }

    /// Run the `lakefile.lean` to choose the executable. The result is the
    /// executable and the directory of its program.
    fn probe(
        &self,
        source: &Path,
        toolchain: &Path,
        manifest: Option<&Manifest>,
    ) -> Result<(Exe, PathBuf), Diagnostic> {
        let error = match source::probe(self.store, source, toolchain, manifest) {
            Ok(config) => return Ok((config.choose(self.tool, self.given)?, config.bin)),
            Err(error) => error,
        };
        match &self.tool.exe {
            // Lake says if there is no such executable.
            Some(exe) if manifest.is_some() => Ok((Exe::named(exe)?, source::usual_bin())),
            Some(_) => Err(error),
            None => Err(error.hint("Give the name of the executable with `--exe`")),
        }
    }

    /// The version to use in place of this one, if this one has no tag: a
    /// tool often has no tag for a patch release of Lean, and the one for
    /// the patch release before it works. The result is an index in
    /// `earlier`.
    fn earlier(&self, refs: &RemoteRefs) -> Option<usize> {
        let has = |version: &str| {
            let tag = format!("refs/tags/{version}");
            refs.refs.iter().any(|r| r.name == tag)
        };
        if has(self.version) {
            return None;
        }
        let at = self.earlier.iter().position(|version| has(version))?;
        self.out.note(&format!(
            "{} has no version `{}`, so zan uses its version `{}`",
            self.tool.name, self.version, self.earlier[at]
        ));
        Some(at)
    }

    /// The commit of the tag with the name of the version.
    fn commit_of_tag(&self, refs: &RemoteRefs) -> Result<Rev, Diagnostic> {
        let find = |name: &str| refs.refs.iter().find(|r| r.name == name);
        if self.exact
            && let Some(found) = find(&format!("refs/tags/{}", self.version))
        {
            let commit = found.peeled.as_ref().unwrap_or(&found.oid);
            return Rev::parse(commit).map_err(|e| e.to_diagnostic());
        }
        let mut error = Diagnostic::new(
            Code::VersionNotFound,
            if self.exact {
                format!(
                    "{} has no version `{}`",
                    self.tool.name,
                    printable(self.version)
                )
            } else {
                format!("{} has no version for {}", self.tool.name, self.remote)
            },
        );
        error = error.detail(if self.exact {
            format!("{} has no tag with this name", self.tool.url())
        } else {
            "only the releases of leanprover/lean4 have a version of their own".to_owned()
        });
        if self.given.is_some() {
            if let Some(branch) = find(&format!("refs/heads/{}", self.version))
                && let Ok(commit) = Rev::parse(&branch.oid)
            {
                return Err(error
                    .detail("this is a branch, and a branch moves, so it is not a version")
                    .hint(format!(
                        "Run `{}` to use the newest commit of the branch",
                        self.tool.command(Some(commit.as_str()))
                    )));
            }
            if (7..40).contains(&self.version.len())
                && self.version.bytes().all(|b| b.is_ascii_hexdigit())
            {
                error = error.detail("a commit needs all of its 40 characters");
            }
        }
        let names: Vec<&str> = refs
            .refs
            .iter()
            .filter_map(|r| r.name.strip_prefix("refs/tags/"))
            .filter(|name| is_plain(name))
            .collect();
        let near = nearest(&names, self.version, &self.remote.release);
        if let Some(first) = near.first() {
            return Err(error
                .detail(format!("the nearest versions are {}", near.join(" and ")))
                .hint(format!(
                    "Run `{}`. zan builds it with {}, and this can fail if Lean changed.",
                    self.tool.command(Some(first)),
                    self.remote
                )));
        }
        error = error.detail("it has no tag with the name of a Lean release");
        if let Some(head) = refs.head.as_deref().and_then(find)
            && let Ok(commit) = Rev::parse(&head.oid)
        {
            error = error.hint(format!(
                "Run `{}` to use the newest commit of its default branch",
                self.tool.command(Some(commit.as_str()))
            ));
        }
        Err(error)
    }

    /// Say that the source of the tool is for another toolchain.
    fn note_toolchain(&self, source: &Path) {
        let ours = self.remote.to_string();
        if let Some(theirs) = toolchain_of(source).filter(|theirs| *theirs != ours) {
            self.out.note(&format!(
                "the source of {} is for {}, and zan builds it with {ours}",
                self.label(),
                source::cut(&theirs)
            ));
        }
    }

    /// The command with the toolchain of the source, if this is another
    /// release of Lean.
    fn on_own_toolchain(&self, source: &Path) -> Option<String> {
        let theirs = toolchain_of(source)?;
        let release = theirs.strip_prefix("leanprover/lean4:")?;
        (packed(release).is_some() && is_plain(release) && theirs != self.remote.to_string())
            .then(|| self.tool.command_on(release, Some(self.version)))
    }

    /// Run `lake build` for the executable `exe` in `source`.
    fn lake(&self, source: &Path, exe: &str, work: &WorkDir) -> Result<Built, Diagnostic> {
        let mut command = proxy::lake_command_in(
            source,
            Some(&self.remote.to_string()),
            &["build", exe],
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
        if status.success() {
            return Ok(Built::Done);
        }
        let error = Diagnostic::new(
            Code::BuildFailed,
            format!("Lake cannot build {} with {}", self.label(), self.remote),
        )
        .detail("the output of Lake is above");
        // The tag of a release compiles with this release.
        let own = if packed(self.version).is_some() {
            (self.version != self.remote.release).then(|| self.tool.command_on(self.version, None))
        } else {
            self.on_own_toolchain(source)
        };
        Err(match own {
            Some(own) => error.hint(format!(
                "Run `{own}` to use this version with its own toolchain. It can then import only Lean itself and projects of that toolchain."
            )),
            None => error,
        })
    }

    /// Move the program into the store. The marker comes last.
    fn publish(
        &self,
        source: &Path,
        target: &Target,
        (dir, lock): (&SharedDir, &LockFile),
        commit: &Rev,
    ) -> Result<(), Diagnostic> {
        let program = file_of(&target.exe.program);
        let made = source.join(&target.bin).join(&program);
        if !fs::symlink_metadata(&made).is_ok_and(|meta| meta.is_file()) {
            return Err(Diagnostic::new(
                Code::ToolOutput,
                format!("Lake built {}, but its program is missing", self.label()),
            )
            .detail(format!(
                "`{}` is not a file",
                printable(&made.display().to_string())
            )));
        }
        if self.store.syncs() {
            fs::File::options()
                .write(true)
                .open(&made)
                .and_then(|file| file.sync_all())
                .map_err(|e| io_error("sync", &made, e))?;
        }
        let build = dir.build(self.store, lock).map_err(|e| e.to_diagnostic())?;
        let place = build.path().join(&program);
        zan_fs::rename(&made, &place).map_err(|e| io_error("rename", &made, e))?;
        build.seal().map_err(|e| e.to_diagnostic())?;
        let marker = serde_json::json!({
            "url": self.tool.url(),
            "version": self.version,
            "commit": commit.as_str(),
            "toolchain": self.remote.to_string(),
            "program": target.exe.program,
        });
        build
            .publish(marker.to_string().as_bytes())
            .map_err(|e| e.to_diagnostic())
    }
}

/// The file name of a program on this system.
fn file_of(program: &str) -> String {
    format!("{program}{}", std::env::consts::EXE_SUFFIX)
}

/// The toolchain of the source of a tool.
fn toolchain_of(source: &Path) -> Option<String> {
    // The repository can have a link to a file of the user here.
    let text = source::file(source, "lean-toolchain").ok()??;
    let name = String::from_utf8_lossy(&text).trim().to_owned();
    (!name.is_empty()).then_some(name)
}

/// `name` is a tag that a message and a command can have as it is.
fn is_plain(name: &str) -> bool {
    name.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"._-+/".contains(&b))
        && encode(name).len() <= MAX_VERSION
}

/// The patch releases of Lean before the stable release `release`, with the
/// newest one first: v4.36.1 and v4.36.0 for v4.36.2.
fn patches_before(release: &str) -> Vec<String> {
    match LeanRelease::parse(release) {
        LeanRelease::Version {
            major,
            minor,
            patch,
            pre: Pre::Release,
        } => (0..patch)
            .rev()
            .map(|patch| format!("v{major}.{minor}.{patch}"))
            .collect(),
        _ => Vec::new(),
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
pub(crate) type Changes = BTreeMap<OsString, Option<OsString>>;

/// The environment for a program. In a project it is the one of `lake env`.
/// Outside one, it is the one of a program of the toolchain, with
/// `LEAN_SYSROOT`.
pub(crate) fn environment(root: Option<&Path>, global: &GlobalArgs) -> Result<Changes, Diagnostic> {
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
    if !dry_run {
        consent::sweep(store, keep, now);
    }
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

    #[test]
    fn the_patch_releases_before() {
        assert_eq!(patches_before("v4.36.2"), ["v4.36.1", "v4.36.0"]);
        for release in ["v4.37.0", "v4.37.1-rc1", "nightly-2026-12-01", "x"] {
            assert_eq!(patches_before(release), [""; 0], "{release}");
        }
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
