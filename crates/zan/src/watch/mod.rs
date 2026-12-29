//! `zan watch TARGETS`: build the targets, then build them again each
//! time an input changes. This is a preview.
//!
//! Each round is the same as `zan build TARGETS`: zan plans the build,
//! checks it with the build gate, and runs `lake build TARGETS`. When a
//! `.lean` file, a lakefile, the manifest, `lean-toolchain` or `zan.toml`
//! changes, zan waits until the files are quiet for the debounce time
//! (50 ms) and starts a new round. A change while Lake runs stops Lake and
//! all its `lean` processes first. A change while zan plans starts the
//! plan again. Lake keeps an output only when it is complete, so the next
//! round builds again what the stopped round did not finish.
//!
//! zan skips `.lake`, each other name that starts with a dot, and the
//! directories `build` and `lake-packages` in the root. One `zan watch`
//! runs in a project at a time: it holds `.lake/zan/watch.lock`.
//! Ctrl-C stops Lake and zan, and zan exits with 0.
//!
//! zan does not watch a package by path outside the root, such as
//! `require foo from "../foo"`, or a directory behind a link. A change
//! there starts no round. The next round after another change builds it.
//! The module `source` tells on which file systems zan uses the events of
//! the system, and where it looks at the files each second.
//!
//! In a project with no `lake-manifest.json`, Lake writes one at the start
//! of the first build. zan then stops that build once and starts it again.
//! From then on the manifest stays the same.

pub(crate) mod child;
mod files;
mod source;

use std::path::{Path, PathBuf};
use std::process::{ExitCode, ExitStatus};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime};

use notify::Event as FileEvent;
use zan_cli::args::{GlobalArgs, WatchArgs};
use zan_errors::{Code, Diagnostic, Exit};
use zan_fs::{LockError, LockFile, LockOptions};
use zan_output::Event;

use crate::Output;
use child::Build;
use files::Snapshot;
use source::Source;

/// The time to wait after the last event before zan looks at the files.
const DEBOUNCE: Duration = Duration::from_millis(50);

/// How often zan checks for Ctrl-C and for the end of Lake.
const TICK: Duration = Duration::from_millis(50);

/// How often zan looks at the files when it has no file events.
const POLL: Duration = Duration::from_secs(1);

/// The lock of `zan watch` in the project.
const LOCK: &str = ".lake/zan/watch.lock";

/// `zan watch TARGETS`.
pub(crate) fn run(args: &WatchArgs, global: &GlobalArgs, out: &Output) -> ExitCode {
    match watch(args, global, out) {
        Ok(()) => Exit::Success.into(),
        Err(diagnostic) => out.finish(Err(diagnostic)),
    }
}

fn watch(args: &WatchArgs, global: &GlobalArgs, out: &Output) -> Result<(), Diagnostic> {
    let root = crate::build::root(global)?;
    crate::build::hold(&root, global, "`zan watch`")?;
    // A toolchain that zan cannot get is an error now, not a warning in
    // each round.
    crate::proxy::lake_command_in(&root, global.toolchain.as_deref(), &["build"], &[], global)?;
    if !crate::gate::is_off() {
        let allow = crate::gate::Allow::load(None, &root)?;
        crate::fetch::before_build(&root, &allow, global, out)?;
    }
    let _lock = lock(&root)?;
    child::catch_stop();
    let files = zan_toolchain::canonical_dir(&root);
    let (sender, events) = mpsc::channel();
    let (source, warning) = Source::open(&files, sender);
    if let Some(warning) = warning {
        out.warn_diagnostic(&warning);
    }
    let last = Snapshot::take(&files);
    out.summary("Watching for changes (preview). Press Ctrl-C to stop.");
    if global.verbose > 0 {
        let count = last.len();
        let noun = if count == 1 { "file" } else { "files" };
        out.note(&format!(
            "zan watches {count} input {noun} in {} with {}",
            root.display(),
            source.name()
        ));
    }
    out.event(
        &Event::new("watch.started", out.elapsed_ms())
            .field("root", root.display().to_string())
            .field("source", source.name())
            .field("files", last.len()),
    );
    let mut watching = Watching {
        root,
        files,
        source,
        events,
        last,
        pending: Debounce::default(),
        debounce: args.debounce.map_or(DEBOUNCE, Duration::from_millis),
        targets: &args.targets,
        global,
        out,
    };
    watching.run();
    Ok(())
}

/// Take the lock of `zan watch` in the project at `root`.
fn lock(root: &Path) -> Result<LockFile, Diagnostic> {
    let path = root.join(LOCK);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| {
            Diagnostic::new(
                Code::of_io(&e),
                format!("zan could not make the directory `{}`", dir.display()),
            )
            .cause(e.to_string())
        })?;
    }
    LockOptions::exclusive()
        .try_lock(&path)
        .map_err(|e| match e {
            LockError::Io(e) => {
                Diagnostic::new(Code::of_io(e.io()), e.to_string()).cause(e.io().to_string())
            }
            LockError::WouldBlock { holder, .. } | LockError::Timeout { holder, .. } => {
                let who = holder.map_or_else(String::new, |pid| format!(" (process {pid})"));
                Diagnostic::new(
                    Code::LockTimeout,
                    format!("another `zan watch`{who} runs in {}", root.display()),
                )
                .hint("Stop the other `zan watch`, or use it")
            }
        })
}

/// What happened while zan waited.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    /// These input files changed.
    Changed(Vec<PathBuf>),
    /// No input changed, and no event waits.
    Quiet,
    /// Lake exited.
    Exited,
    /// zan got Ctrl-C or a signal to end.
    Stop,
}

/// The time to look at the files after events. Each new event moves the
/// time later.
#[derive(Debug, Default)]
struct Debounce {
    at: Option<Instant>,
}

impl Debounce {
    /// An event came at `now`.
    fn event(&mut self, now: Instant, wait: Duration) {
        self.at = Some(now + wait);
    }

    /// Whether the time to look has come at `now`. Then the time is
    /// cleared.
    fn due(&mut self, now: Instant) -> bool {
        if self.at.is_some_and(|at| now >= at) {
            self.at = None;
            true
        } else {
            false
        }
    }

    /// Whether events wait for a look.
    fn waiting(&self) -> bool {
        self.at.is_some()
    }

    /// How long zan can sleep at `now` before the next look, at most
    /// `tick`.
    fn sleep(&self, now: Instant, tick: Duration) -> Duration {
        self.at
            .map_or(tick, |at| at.saturating_duration_since(now).min(tick))
    }
}

/// The state of `zan watch`.
struct Watching<'a> {
    /// The root of the workspace, as zan found it.
    root: PathBuf,
    /// The root of the workspace as the system names it, for the watcher
    /// and the looks.
    files: PathBuf,
    source: Source,
    events: Receiver<notify::Result<FileEvent>>,
    /// The inputs at the start of the last round.
    last: Snapshot,
    /// The time of the next look. It stays from one call of
    /// [`Watching::next`] to the next, so that an event that comes just
    /// before the end of Lake still gives a look.
    pending: Debounce,
    debounce: Duration,
    targets: &'a [String],
    global: &'a GlobalArgs,
    out: &'a Output,
}

impl Watching<'_> {
    /// Run rounds until Ctrl-C.
    fn run(&mut self) {
        let mut changed: Option<Vec<PathBuf>> = None;
        loop {
            if let Some(paths) = &changed {
                self.show_change(paths, false);
            }
            changed = match self.round() {
                Some(Next::Changed(paths)) => Some(paths),
                Some(Next::Stop) => return,
                _ => match self.next(None, false) {
                    Next::Changed(paths) => Some(paths),
                    _ => return,
                },
            };
        }
    }

    /// One round: plan, check, then run Lake. The result is the change
    /// that ended the round early, or [`Next::Stop`], or `None` when the
    /// round ran to its end.
    fn round(&mut self) -> Option<Next> {
        let root =
            match crate::build::checked(&self.root, self.targets, None, self.global, self.out) {
                Ok((root, _)) => root,
                Err(diagnostic) => {
                    self.out.warn_diagnostic(&diagnostic);
                    self.out.summary("Waiting for a change");
                    return None;
                }
            };
        // A change during the plan starts the plan again.
        match self.next(None, true) {
            Next::Quiet => {}
            next => return Some(next),
        }
        let mut words = vec!["build"];
        words.extend(self.targets.iter().map(String::as_str));
        let toolchain = self.global.toolchain.as_deref();
        let vars = crate::build::frozen_vars(self.global);
        let command =
            match crate::proxy::lake_command_in(&root, toolchain, &words, vars, self.global) {
                Ok(command) => command,
                Err(diagnostic) => {
                    self.out.warn_diagnostic(&diagnostic);
                    self.out.summary("Waiting for a change");
                    return None;
                }
            };
        let start = Instant::now();
        let mut build = match Build::start(command) {
            Ok(build) => build,
            Err(e) => {
                let diagnostic = Diagnostic::new(Code::of_io(&e), "zan could not start Lake")
                    .cause(e.to_string());
                self.out.warn_diagnostic(&diagnostic);
                self.out.summary("Waiting for a change");
                return None;
            }
        };
        match self.next(Some(&mut build), false) {
            Next::Exited => {
                let status = build.finish();
                self.show_end(start.elapsed(), status.ok());
                None
            }
            Next::Changed(paths) => {
                let _ = build.stop();
                self.show_change(&paths, true);
                self.build_event("stopped", start.elapsed(), None);
                // The change is shown, so the next round does not show it.
                Some(Next::Changed(Vec::new()))
            }
            next => {
                let _ = build.stop();
                Some(next)
            }
        }
    }

    /// Wait for a change of the inputs, for Ctrl-C, or for the end of
    /// `build`. With `quick`, give [`Next::Quiet`] when no event waits.
    fn next(&mut self, mut build: Option<&mut Build>, quick: bool) -> Next {
        let mut poll = Instant::now() + POLL;
        loop {
            if child::stopped() {
                return Next::Stop;
            }
            if let Some(build) = build.as_deref_mut()
                && build.exited()
            {
                return Next::Exited;
            }
            let now = Instant::now();
            let wait = if quick && !self.pending.waiting() {
                Duration::ZERO
            } else {
                self.pending.sleep(now, TICK)
            };
            // Whether no event waits in the channel now.
            let mut empty = true;
            match self.events.recv_timeout(wait) {
                Ok(event) => {
                    if self.wants(&event) {
                        self.pending.event(Instant::now(), self.debounce);
                    }
                    empty = false;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    // The watcher stopped: look at the files each second.
                    if !self.source.polls() {
                        self.source = Source::Poll;
                    }
                    if quick && !self.pending.waiting() {
                        return Next::Quiet;
                    }
                    std::thread::sleep(wait);
                }
            }
            // zan also checks the time after each event. Lake writes in
            // `.lake` all the time, and these events must not hold back a
            // look.
            let now = Instant::now();
            if self.source.polls() && now >= poll {
                poll = now + POLL;
                self.pending.event(now, Duration::ZERO);
            }
            if self.pending.due(now) {
                let snapshot = Snapshot::take(&self.files);
                let changed = self.last.changed(&snapshot);
                if !changed.is_empty() {
                    self.last = snapshot;
                    return Next::Changed(changed);
                }
            }
            if quick && empty && !self.pending.waiting() {
                return Next::Quiet;
            }
        }
    }

    /// Whether zan must look at the files after `event`.
    fn wants(&mut self, event: &notify::Result<FileEvent>) -> bool {
        match event {
            Ok(event) => {
                if event.need_rescan() {
                    return true;
                }
                let mut wants = false;
                for path in &event.paths {
                    if let Some(warning) = self.source.saw(&self.files, path) {
                        self.out.warn_diagnostic(&warning);
                    }
                    let skipped = path.strip_prefix(&self.files).is_ok_and(files::skipped);
                    wants |= !skipped;
                }
                wants
            }
            Err(e) => {
                if let Some(warning) = self.source.fail(e) {
                    self.out.warn_diagnostic(&warning);
                }
                // An event can be lost, so zan looks.
                true
            }
        }
    }

    /// Show a change. With `stopped`, it stopped a build.
    fn show_change(&self, changed: &[PathBuf], stopped: bool) {
        if changed.is_empty() {
            return;
        }
        let time = crate::clock::time_of_day(SystemTime::now());
        let what = files::describe(changed);
        if stopped {
            self.out
                .summary(&format!("[{time}] {what}. zan stopped the build."));
        } else {
            self.out.summary(&format!("[{time}] {what}"));
        }
        let paths: Vec<String> = changed.iter().map(|path| files::show(path)).collect();
        self.out.event(
            &Event::new("watch.changed", self.out.elapsed_ms())
                .field("paths", paths)
                .field("stopped_build", stopped),
        );
    }

    /// Show the end of a build.
    fn show_end(&self, took: Duration, status: Option<ExitStatus>) {
        let time = zan_output::format::duration(took);
        match status {
            Some(status) if status.success() => {
                self.out.summary(&format!("Build finished in {time}"));
                self.build_event("finished", took, status.code());
            }
            Some(status) => {
                self.out
                    .summary(&format!("Build failed in {time} ({})", how(status)));
                self.build_event("failed", took, status.code());
            }
            None => {
                self.out.summary(&format!("Build failed in {time}"));
                self.build_event("failed", took, None);
            }
        }
    }

    fn build_event(&self, result: &str, took: Duration, code: Option<i32>) {
        self.out.event(
            &Event::new("watch.build", self.out.elapsed_ms())
                .field("result", result)
                .field("exit_code", code)
                .field("ms", u64::try_from(took.as_millis()).unwrap_or(u64::MAX)),
        );
    }
}

/// How Lake ended, for example `exit code 1`.
fn how(status: ExitStatus) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        if let Some(signal) = status.signal() {
            return format!("signal {signal}");
        }
    }
    status.code().map_or_else(
        || "no exit code".to_owned(),
        |code| format!("exit code {code}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_event_moves_the_look_later() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut debounce = Debounce::default();
        assert!(!debounce.waiting());
        assert!(!debounce.due(start + ms(1000)));
        assert_eq!(debounce.sleep(start, TICK), TICK);
        debounce.event(start, ms(50));
        assert_eq!(debounce.sleep(start + ms(30), TICK), ms(20));
        assert!(!debounce.due(start + ms(40)));
        debounce.event(start + ms(40), ms(50));
        assert!(!debounce.due(start + ms(60)));
        assert!(debounce.due(start + ms(90)));
        // A look clears the time.
        assert!(!debounce.waiting());
        assert!(!debounce.due(start + ms(200)));
    }

    #[test]
    fn the_end_of_lake_has_plain_words() {
        let status = |code: i32| {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt as _;
                ExitStatus::from_raw(code << 8)
            }
            #[cfg(windows)]
            {
                use std::os::windows::process::ExitStatusExt as _;
                ExitStatus::from_raw(code.cast_unsigned())
            }
        };
        assert_eq!(how(status(1)), "exit code 1");
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt as _;
            assert_eq!(how(ExitStatus::from_raw(9)), "signal 9");
        }
    }
}
