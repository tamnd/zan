//! The `lean` processes that run now, and how the engine stops them.
//!
//! With `fail_fast`, the first module that fails stops the build
//! ([`Children::stop`]): no new process starts, and the running ones get
//! `SIGTERM`. A process that still runs after [`GRACE`] gets `SIGKILL`.
//! Windows has no such signals, so the engine ends the processes at once.
//! Lake lets the running processes finish.

use std::io::{self, Read as _};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// The time that a process has to end after `SIGTERM`.
const GRACE: Duration = Duration::from_secs(2);

/// The processes that run now.
#[derive(Debug, Default)]
pub(crate) struct Children {
    state: Mutex<State>,
    /// Wakes [`Children::stop`] when a process ends.
    ended: Condvar,
}

#[derive(Debug, Default)]
struct State {
    stopping: bool,
    /// The process IDs. The engine waits for a process only after it is
    /// out of this list, so an ID here is never the ID of a new process.
    running: Vec<u32>,
}

/// What a process used. Each value is `None` where the system does not
/// give it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// The time of the CPU in the program.
    pub user: Option<Duration>,
    /// The time of the CPU in the system for the program.
    pub system: Option<Duration>,
    /// The most memory that the process had at one time, in bytes (the peak
    /// resident set).
    pub peak_memory: Option<u64>,
}

/// What a process gave.
#[derive(Debug)]
pub(crate) struct Output {
    pub(crate) status: ExitStatus,
    pub(crate) usage: Usage,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

impl Children {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Run `command` to its end and keep its output. `None` if
    /// [`Children::stop`] ended the process, or if it came first. `on_id`
    /// gets the ID of the process when it starts, and `None` when it is
    /// about to end.
    pub(crate) fn run(
        &self,
        command: &mut Command,
        on_id: &dyn Fn(Option<u32>),
    ) -> io::Result<Option<Output>> {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = {
            let mut state = self.lock();
            if state.stopping {
                return Ok(None);
            }
            let child = command.spawn()?;
            state.running.push(child.id());
            child
        };
        on_id(Some(child.id()));
        let output = read(&mut child);
        on_id(None);
        // A process that closed its output is about to end, so `stop` does
        // not need it any more.
        let stopping = {
            let mut state = self.lock();
            state.running.retain(|&id| id != child.id());
            self.ended.notify_all();
            state.stopping
        };
        let (status, usage) = wait(&mut child)?;
        let (stdout, stderr) = output?;
        if stopping && is_stopped(status) {
            return Ok(None);
        }
        Ok(Some(Output {
            status,
            usage,
            stdout,
            stderr,
        }))
    }

    /// Stop the running processes, and let no new one start.
    pub(crate) fn stop(&self) {
        let mut state = self.lock();
        state.stopping = true;
        signal(&state.running, End::Ask);
        let (state, _) = self
            .ended
            .wait_timeout_while(state, GRACE, |state| !state.running.is_empty())
            .unwrap_or_else(PoisonError::into_inner);
        signal(&state.running, End::Force);
    }
}

/// Read all that `child` writes to its two pipes.
fn read(child: &mut Child) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let (out, err) = (child.stdout.take(), child.stderr.take());
    std::thread::scope(|scope| {
        let errors = scope.spawn(|| match err {
            Some(mut pipe) => pipe.read_to_end(&mut stderr),
            None => Ok(0),
        });
        let read = match out {
            Some(mut pipe) => pipe.read_to_end(&mut stdout),
            None => Ok(0),
        };
        let errors = errors
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("the reader of stderr panicked")));
        read.and(errors)
    })?;
    Ok((stdout, stderr))
}

/// Wait for `child`, and get what it used. `Child::wait` does not give it.
#[cfg(unix)]
fn wait(child: &mut Child) -> io::Result<(ExitStatus, Usage)> {
    use std::os::unix::process::ExitStatusExt as _;
    let pid = libc::pid_t::try_from(child.id()).map_err(io::Error::other)?;
    let mut status: libc::c_int = 0;
    #[allow(unsafe_code, reason = "libc has no safe wrapper for wait4")]
    // SAFETY: `rusage` is plain data, so all zero bytes are a valid value.
    let mut used: libc::rusage = unsafe { std::mem::zeroed() };
    loop {
        #[allow(unsafe_code, reason = "libc has no safe wrapper for wait4")]
        // SAFETY: the pointers point to local values that live for the call.
        let done = unsafe { libc::wait4(pid, &raw mut status, 0, &raw mut used) };
        if done == pid {
            break;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    let time = |t: libc::timeval| {
        let secs = Duration::from_secs(u64::try_from(t.tv_sec).unwrap_or(0));
        secs + Duration::from_micros(u64::try_from(t.tv_usec).unwrap_or(0))
    };
    // Linux gives kilobytes and macOS gives bytes.
    let unit = if cfg!(target_os = "macos") { 1 } else { 1024 };
    let usage = Usage {
        user: Some(time(used.ru_utime)),
        system: Some(time(used.ru_stime)),
        peak_memory: u64::try_from(used.ru_maxrss).ok().map(|n| n * unit),
    };
    Ok((ExitStatus::from_raw(status), usage))
}

#[cfg(windows)]
fn wait(child: &mut Child) -> io::Result<(ExitStatus, Usage)> {
    let status = child.wait()?;
    Ok((status, crate::windows::usage(child)))
}

/// How to end a process.
#[derive(Debug, Clone, Copy)]
enum End {
    /// `SIGTERM`.
    Ask,
    /// `SIGKILL`.
    Force,
}

#[cfg(unix)]
fn signal(ids: &[u32], end: End) {
    use rustix::process::{Pid, Signal, kill_process};
    let signal = match end {
        End::Ask => Signal::TERM,
        End::Force => Signal::KILL,
    };
    let ids = ids.iter().filter_map(|&id| i32::try_from(id).ok());
    for pid in ids.filter_map(Pid::from_raw) {
        // The process can be gone already.
        let _ = kill_process(pid, signal);
    }
}

/// Whether a signal of [`signal`] ended the process.
#[cfg(unix)]
fn is_stopped(status: ExitStatus) -> bool {
    use rustix::process::Signal;
    use std::os::unix::process::ExitStatusExt as _;
    let signals = [Signal::TERM, Signal::KILL].map(Signal::as_raw);
    status.signal().is_some_and(|n| signals.contains(&n))
}

/// The exit code of a process that [`signal`] ends. Windows gives the same
/// code to a program that stops at Ctrl+C (`STATUS_CONTROL_C_EXIT`).
#[cfg(windows)]
const STOPPED: u32 = 0xC000_013A;

#[cfg(windows)]
fn signal(ids: &[u32], _end: End) {
    // The handle of the child is open until the engine waited for it, so
    // the ID does not go to another process.
    for &id in ids {
        crate::windows::terminate(id, STOPPED);
    }
}

/// Whether [`signal`] ended the process.
#[cfg(windows)]
fn is_stopped(status: ExitStatus) -> bool {
    status.code().map(i32::cast_unsigned) == Some(STOPPED)
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    fn cmd(script: &str) -> Command {
        let mut command = Command::new("cmd");
        command.args(["/D", "/C", script]);
        command
    }

    #[test]
    fn a_process_gives_its_output_and_what_it_used() {
        let children = Children::default();
        let output = children
            .run(&mut cmd("echo out& echo err>&2& exit 3"), &|_| ())
            .unwrap()
            .unwrap();
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(output.stdout, b"out\r\n");
        assert_eq!(output.stderr, b"err\r\n");
        let usage = output.usage;
        assert!(usage.user.is_some() && usage.system.is_some());
        let memory = usage.peak_memory.unwrap();
        assert!((100_000..1_000_000_000).contains(&memory), "{memory}");
    }

    #[test]
    fn a_stop_ends_the_running_process_and_lets_no_other_start() {
        let children = Children::default();
        let mut ping = Command::new("ping");
        ping.args(["-n", "600", "127.0.0.1"]);
        std::thread::scope(|scope| {
            let run = scope.spawn(|| children.run(&mut ping, &|_| ()));
            while children.lock().running.is_empty() {
                std::thread::yield_now();
            }
            children.stop();
            assert!(run.join().unwrap().unwrap().is_none());
        });
        assert!(children.run(&mut cmd("exit 0"), &|_| ()).unwrap().is_none());
    }

    #[test]
    fn a_process_that_ends_by_itself_is_not_stopped() {
        assert!(!is_stopped(cmd("exit 1").status().unwrap()));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    #[test]
    fn the_output_of_both_pipes_is_kept() {
        let children = Children::default();
        let ids = Mutex::new(Vec::new());
        let output = children
            .run(&mut sh("echo out; echo err >&2; exit 3"), &|id| {
                ids.lock().unwrap().push(id);
            })
            .unwrap()
            .unwrap();
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(output.stdout, b"out\n");
        assert_eq!(output.stderr, b"err\n");
        let usage = output.usage;
        assert!(usage.user.is_some() && usage.system.is_some());
        // A shell needs more than 100 KB and less than 1 GB.
        let memory = usage.peak_memory.unwrap();
        assert!((100_000..1_000_000_000).contains(&memory), "{memory}");
        assert_eq!(children.lock().running, [0_u32; 0]);
        let ids = ids.into_inner().unwrap();
        assert!(matches!(ids[..], [Some(_), None]), "{ids:?}");
    }

    #[test]
    fn a_stop_ends_the_running_process_and_lets_no_other_start() {
        let children = Children::default();
        std::thread::scope(|scope| {
            let run = scope.spawn(|| children.run(&mut sh("exec sleep 600"), &|_| ()));
            while children.lock().running.is_empty() {
                std::thread::yield_now();
            }
            children.stop();
            assert!(run.join().unwrap().unwrap().is_none());
        });
        assert!(children.run(&mut sh("exit 0"), &|_| ()).unwrap().is_none());
    }

    #[test]
    fn a_process_that_ignores_the_first_signal_is_killed() {
        let children = Children::default();
        let dir = tempfile::tempdir().unwrap();
        let ready = dir.path().join("ready");
        // A signal that a shell ignores stays ignored after `exec`.
        let script = format!("trap '' TERM; : > '{}'; exec sleep 600", ready.display());
        std::thread::scope(|scope| {
            let run = scope.spawn(|| children.run(&mut sh(&script), &|_| ()));
            while !ready.exists() {
                std::thread::yield_now();
            }
            children.stop();
            assert!(run.join().unwrap().unwrap().is_none());
        });
    }

    #[test]
    fn a_process_that_ends_by_itself_keeps_its_result() {
        let children = Children::default();
        children.lock().stopping = true;
        assert!(!is_stopped(sh("exit 1").status().unwrap()));
        assert!(is_stopped(sh("kill -TERM $$").status().unwrap()));
    }
}
