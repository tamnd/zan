//! Run a process with a time limit and a memory limit (spec 8.6.5).

use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::error::{Error, Limit, MAX_OUTPUT};

/// The limits of one probe run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// `lakefile.probe-timeout`: the longest time that one run can take.
    ///
    /// Lake has no time limit, so this limit is only for a lakefile that
    /// never ends. A large lakefile on a busy machine can take more than a
    /// minute.
    pub timeout: Duration,
    /// `lakefile.probe-memory`: the most resident memory, in bytes.
    ///
    /// zan reads the resident memory of the probe every 100 ms. It can do
    /// this on Linux only, so on other systems only the time limit applies.
    pub memory: u64,
}

impl Default for Limits {
    /// 5 minutes and 4 GiB.
    fn default() -> Self {
        Self {
            timeout: Duration::from_mins(5),
            memory: 4 * 1024 * 1024 * 1024,
        }
    }
}

/// How often zan checks if the process exited.
const WAIT_STEP: Duration = Duration::from_millis(10);

/// How often zan reads the resident memory of the process.
const MEMORY_STEP: Duration = Duration::from_millis(100);

/// How long zan reads the pipes after the process exits. A process that
/// the lakefile started can keep a pipe open after the probe exits. zan
/// does not wait for it.
const DRAIN_TIME: Duration = Duration::from_secs(1);

/// What a finished process printed.
#[derive(Debug)]
pub(crate) struct Finished {
    pub(crate) status: ExitStatus,
    /// The end of the standard output.
    pub(crate) stdout: Vec<u8>,
    /// The end of the standard error.
    pub(crate) stderr: Vec<u8>,
}

/// Why zan stopped a process.
#[derive(Debug)]
pub(crate) enum Stopped {
    Limit(Limit),
    Spawn(std::io::Error),
    Wait(std::io::Error),
}

/// Run `cmd` to its end, or stop it at a limit.
pub(crate) fn run(mut cmd: Command, limits: Limits) -> Result<Finished, Stopped> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(Stopped::Spawn)?;
    let stdout = child.stdout.take().map(|s| Pipe::read(s, MAX_OUTPUT));
    let stderr = child.stderr.take().map(|s| Pipe::read(s, MAX_OUTPUT));

    let start = Instant::now();
    let mut next_memory_check = start;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                stop(&mut child);
                return Err(Stopped::Wait(e));
            }
        }
        let now = Instant::now();
        if now.duration_since(start) > limits.timeout {
            stop(&mut child);
            return Err(Stopped::Limit(Limit::Time(limits.timeout)));
        }
        if now >= next_memory_check {
            next_memory_check = now + MEMORY_STEP;
            if resident_bytes(child.id()).is_some_and(|rss| rss > limits.memory) {
                stop(&mut child);
                return Err(Stopped::Limit(Limit::Memory(limits.memory)));
            }
        }
        thread::sleep(WAIT_STEP);
    };
    let until = Instant::now() + DRAIN_TIME;
    let collect = |p: Option<Pipe>| p.map_or_default(|p| p.collect(until));
    Ok(Finished {
        status,
        stdout: collect(stdout),
        stderr: collect(stderr),
    })
}

/// A pipe that a thread reads.
struct Pipe {
    text: Arc<Mutex<Vec<u8>>>,
    done: mpsc::Receiver<()>,
    keep: usize,
}

impl Pipe {
    /// Read a pipe to its end on a thread. Keep only the last `keep` bytes.
    fn read(mut pipe: impl Read + Send + 'static, keep: usize) -> Self {
        let text = Arc::new(Mutex::new(Vec::new()));
        let (tx, done) = mpsc::channel();
        let shared = Arc::clone(&text);
        thread::spawn(move || {
            let mut buf = [0; 8192];
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut out = shared.lock().unwrap_or_else(PoisonError::into_inner);
                        out.extend_from_slice(&buf[..n]);
                        if out.len() > keep.saturating_mul(2) {
                            let extra = out.len() - keep;
                            out.drain(..extra);
                        }
                    }
                }
            }
            let _ = tx.send(());
        });
        Self { text, done, keep }
    }

    /// What the thread read until the end of the pipe or until `until`.
    /// The thread can go on after `until`. It ends when the pipe closes.
    fn collect(self, until: Instant) -> Vec<u8> {
        let _ = self
            .done
            .recv_timeout(until.saturating_duration_since(Instant::now()));
        let mut out =
            std::mem::take(&mut *self.text.lock().unwrap_or_else(PoisonError::into_inner));
        if out.len() > self.keep {
            out.drain(..out.len() - self.keep);
        }
        out
    }
}

fn stop(child: &mut Child) {
    // The process can exit between the check and the kill. Both calls are
    // safe then.
    let _ = child.kill();
    let _ = child.wait();
}

/// The resident memory of a process, from `/proc/<pid>/status`.
#[cfg(target_os = "linux")]
fn resident_bytes(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    parse_vm_rss(&status)
}

#[cfg(not(target_os = "linux"))]
fn resident_bytes(_pid: u32) -> Option<u64> {
    None
}

/// The `VmRSS` line of a `/proc/<pid>/status` file, in bytes.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_vm_rss(status: &str) -> Option<u64> {
    let line = status.lines().find(|l| l.starts_with("VmRSS:"))?;
    let kib: u64 = line
        .trim_start_matches("VmRSS:")
        .trim()
        .trim_end_matches("kB")
        .trim()
        .parse()
        .ok()?;
    kib.checked_mul(1024)
}

/// Turn a stopped run into an error about the lakefile.
pub(crate) fn stopped_error(stopped: Stopped, program: &Path, file: &Path) -> Error {
    match stopped {
        Stopped::Limit(limit) => Error::Limit {
            file: file.to_owned(),
            limit,
        },
        Stopped::Spawn(e) => Error::io("run", program)(e),
        Stopped::Wait(e) => Error::io("wait for", program)(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_vm_rss() {
        let status = "Name:\tzan-probe\nVmPeak:\t  900 kB\nVmRSS:\t  1234 kB\nThreads:\t4\n";
        assert_eq!(parse_vm_rss(status), Some(1234 * 1024));
        assert_eq!(parse_vm_rss("Name:\tx\n"), None);
    }

    #[test]
    fn the_default_time_limit_is_five_minutes() {
        let l = Limits::default();
        assert_eq!(l.timeout, Duration::from_secs(300));
        assert_eq!(l.memory, 4 << 30);
    }

    #[cfg(unix)]
    #[test]
    fn keeps_both_outputs() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo out; echo err >&2; exit 3"]);
        let f = run(cmd, Limits::default()).unwrap();
        assert_eq!(f.status.code(), Some(3));
        assert_eq!(f.stdout, b"out\n");
        assert_eq!(f.stderr, b"err\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_child_that_keeps_the_pipe_does_not_block() {
        // The shell exits at once. Its child holds standard output for
        // 30 seconds.
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo first; sleep 30 & exit 0"]);
        let start = Instant::now();
        let f = run(cmd, Limits::default()).unwrap();
        assert!(start.elapsed() < Duration::from_secs(10));
        assert_eq!(f.stdout, b"first\n");
    }

    #[cfg(unix)]
    #[test]
    fn keeps_the_end_of_long_output() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "head -c 100000 /dev/zero; echo end"]);
        let f = run(cmd, Limits::default()).unwrap();
        assert_eq!(f.stdout.len(), MAX_OUTPUT);
        assert!(f.stdout.ends_with(b"end\n"));
    }

    #[cfg(unix)]
    #[test]
    fn stops_at_the_time_limit() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30"]);
        let limits = Limits {
            timeout: Duration::from_millis(200),
            ..Limits::default()
        };
        let start = Instant::now();
        let e = run(cmd, limits).unwrap_err();
        assert!(matches!(e, Stopped::Limit(Limit::Time(_))), "{e:?}");
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stops_at_the_memory_limit() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30"]);
        let limits = Limits {
            memory: 1,
            ..Limits::default()
        };
        let e = run(cmd, limits).unwrap_err();
        assert!(matches!(e, Stopped::Limit(Limit::Memory(1))), "{e:?}");
    }
}
