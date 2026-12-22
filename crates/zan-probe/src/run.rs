//! Run a process with a CPU time limit, a wall time limit and a memory
//! limit (spec 8.6.5).
//!
//! The CPU limit stops a lakefile that loops. On Unix it is `RLIMIT_CPU` of
//! the process, and the kernel stops the process with `SIGXCPU`. On Windows
//! it is the user time limit of a job object. A probe that waits for a busy
//! disk uses little CPU time, so this limit does not stop it.
//!
//! The wall limit is only for a lakefile that waits for something forever,
//! for example for the network.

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
    /// `lakefile.probe-timeout`: the most CPU time that one run can use.
    ///
    /// Lake has no time limit, so this limit is only for a lakefile that
    /// loops. zan sets it in whole seconds, at least 1.
    pub cpu: Duration,
    /// `lakefile.probe-wait`: the longest wall time that one run can take.
    ///
    /// This limit is only for a lakefile that waits for something forever.
    /// A probe that reads a large toolchain from a busy disk can wait for
    /// minutes and use only a few seconds of CPU time.
    pub wall: Duration,
    /// `lakefile.probe-memory`: the most resident memory, in bytes.
    ///
    /// zan reads the resident memory of the probe every 100 ms. It can do
    /// this on Linux only, so on other systems only the time limit applies.
    pub memory: u64,
    /// After this wall time, zan tells the progress callback one time that
    /// the run goes on, with [`crate::Step::Slow`].
    pub slow: Duration,
}

impl Default for Limits {
    /// 5 minutes of CPU time, 30 minutes of wall time, 4 GiB, and a
    /// notice after 10 seconds.
    fn default() -> Self {
        Self {
            cpu: Duration::from_mins(5),
            wall: Duration::from_mins(30),
            memory: 4 * 1024 * 1024 * 1024,
            slow: Duration::from_secs(10),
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

/// Run `cmd` to its end, or stop it at a limit. Call `slow` one time if the
/// run takes longer than `limits.slow`.
pub(crate) fn run(
    mut cmd: Command,
    limits: Limits,
    slow: &mut dyn FnMut(),
) -> Result<Finished, Stopped> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cpu::limit(&mut cmd, limits.cpu);
    let mut child = cmd.spawn().map_err(Stopped::Spawn)?;
    let job = cpu::Job::start(&child, limits.cpu);
    let stdout = child.stdout.take().map(|s| Pipe::read(s, MAX_OUTPUT));
    let stderr = child.stderr.take().map(|s| Pipe::read(s, MAX_OUTPUT));

    let start = Instant::now();
    let mut next_memory_check = start;
    let mut told = false;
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
        let elapsed = now.duration_since(start);
        if elapsed > limits.wall {
            stop(&mut child);
            return Err(Stopped::Limit(Limit::Wall(limits.wall)));
        }
        if !told && elapsed >= limits.slow {
            told = true;
            slow();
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
    if cpu::stopped(&child, &job, status, limits.cpu) {
        return Err(Stopped::Limit(Limit::Cpu(limits.cpu)));
    }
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

/// The CPU time limit on Unix: `RLIMIT_CPU`, set in the child before it
/// runs the program.
#[cfg(unix)]
mod cpu {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Child, Command, ExitStatus};
    use std::time::Duration;

    /// The kernel sends `SIGXCPU` at the soft limit, and `SIGKILL` this
    /// many seconds later, if the process ignores `SIGXCPU`.
    const GRACE: u64 = 2;

    /// Nothing to keep on Unix: the limit is part of the process.
    #[derive(Debug)]
    pub(super) struct Job;

    impl Job {
        pub(super) fn start(_child: &Child, _cpu: Duration) -> Job {
            Job
        }
    }

    /// Set the limit in the child. zan cannot raise the hard limit that it
    /// has itself, so the limit is at most that one.
    pub(super) fn limit(cmd: &mut Command, cpu: Duration) {
        let mut now = libc::rlimit {
            rlim_cur: libc::RLIM_INFINITY,
            rlim_max: libc::RLIM_INFINITY,
        };
        #[allow(unsafe_code, reason = "libc has no safe wrapper for getrlimit")]
        // SAFETY: `now` is a valid rlimit that getrlimit writes.
        let got = unsafe { libc::getrlimit(libc::RLIMIT_CPU, &raw mut now) };
        if got != 0 {
            return;
        }
        let soft = libc::rlim_t::from(cpu.as_secs().max(1));
        let hard = now.rlim_max.min(soft.saturating_add(GRACE));
        let new = libc::rlimit {
            rlim_cur: soft.min(hard),
            rlim_max: hard,
        };
        #[allow(unsafe_code, reason = "pre_exec has no safe form")]
        // SAFETY: the closure only calls setrlimit, which is safe to call
        // between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                if libc::setrlimit(libc::RLIMIT_CPU, &raw const new) == 0 {
                    Ok(())
                } else {
                    Err(std::io::Error::last_os_error())
                }
            });
        }
    }

    /// `true` if the kernel stopped the process at the CPU limit.
    pub(super) fn stopped(_child: &Child, _job: &Job, status: ExitStatus, _cpu: Duration) -> bool {
        status.signal() == Some(libc::SIGXCPU)
    }
}

/// The CPU time limit on Windows: the user time limit of a job object.
#[cfg(windows)]
mod cpu {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::process::{Child, Command, ExitStatus};
    use std::time::Duration;

    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_PROCESS_TIME,
        JOBOBJECT_BASIC_LIMIT_INFORMATION, JobObjectBasicLimitInformation, SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::GetProcessTimes;

    /// Nothing to set before the process starts on Windows.
    pub(super) fn limit(_cmd: &mut Command, _cpu: Duration) {}

    /// A job object with a user time limit for each process in it, or
    /// `None` if Windows refused one. Closing the job does not stop the
    /// processes in it.
    #[derive(Debug)]
    pub(super) struct Job(Option<OwnedHandle>);

    /// The time in units of 100 ns, as Windows counts it.
    fn ticks(d: Duration) -> i64 {
        i64::try_from(d.as_nanos() / 100).unwrap_or(i64::MAX)
    }

    impl Job {
        /// Put the child in a new job with the limit. The child runs for a
        /// short time before this, and that time counts in its user time
        /// too. If Windows refuses, the child runs with no CPU limit.
        pub(super) fn start(child: &Child, cpu: Duration) -> Job {
            #[allow(unsafe_code, reason = "windows-sys has no safe wrappers")]
            // SAFETY: zan owns the new job handle, and the child handle is
            // open. `info` lives across the call that reads it.
            unsafe {
                let raw = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if raw.is_null() {
                    return Job(None);
                }
                let job = OwnedHandle::from_raw_handle(raw);
                let mut info: JOBOBJECT_BASIC_LIMIT_INFORMATION = std::mem::zeroed();
                info.PerProcessUserTimeLimit = ticks(cpu);
                info.LimitFlags = JOB_OBJECT_LIMIT_PROCESS_TIME;
                let Ok(size) = u32::try_from(size_of::<JOBOBJECT_BASIC_LIMIT_INFORMATION>()) else {
                    return Job(None);
                };
                let set = SetInformationJobObject(
                    job.as_raw_handle(),
                    JobObjectBasicLimitInformation,
                    (&raw const info).cast(),
                    size,
                );
                if set == 0
                    || AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) == 0
                {
                    return Job(None);
                }
                Job(Some(job))
            }
        }
    }

    /// `true` if Windows stopped the process at the CPU limit: it failed,
    /// and its user time reached the limit.
    pub(super) fn stopped(child: &Child, job: &Job, status: ExitStatus, cpu: Duration) -> bool {
        if job.0.is_none() || status.success() {
            return false;
        }
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        #[allow(unsafe_code, reason = "windows-sys has no safe wrappers")]
        // SAFETY: the child handle stays open until `child` drops.
        let got = unsafe {
            GetProcessTimes(
                child.as_raw_handle(),
                &raw mut created,
                &raw mut exited,
                &raw mut kernel,
                &raw mut user,
            )
        };
        let user = (i64::from(user.dwHighDateTime) << 32) | i64::from(user.dwLowDateTime);
        got != 0 && user >= ticks(cpu)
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
    fn the_default_limits() {
        let l = Limits::default();
        assert_eq!(l.cpu, Duration::from_secs(300));
        assert_eq!(l.wall, Duration::from_mins(30));
        assert_eq!(l.memory, 4 << 30);
        assert_eq!(l.slow, Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[test]
    fn keeps_both_outputs() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo out; echo err >&2; exit 3"]);
        let f = run(cmd, Limits::default(), &mut || {}).unwrap();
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
        let f = run(cmd, Limits::default(), &mut || {}).unwrap();
        assert!(start.elapsed() < Duration::from_secs(10));
        assert_eq!(f.stdout, b"first\n");
    }

    #[cfg(unix)]
    #[test]
    fn keeps_the_end_of_long_output() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "head -c 100000 /dev/zero; echo end"]);
        let f = run(cmd, Limits::default(), &mut || {}).unwrap();
        assert_eq!(f.stdout.len(), MAX_OUTPUT);
        assert!(f.stdout.ends_with(b"end\n"));
    }

    #[cfg(unix)]
    #[test]
    fn stops_at_the_wall_limit() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30"]);
        let limits = Limits {
            wall: Duration::from_millis(200),
            ..Limits::default()
        };
        let start = Instant::now();
        let e = run(cmd, limits, &mut || {}).unwrap_err();
        assert!(matches!(e, Stopped::Limit(Limit::Wall(_))), "{e:?}");
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    /// A process that loops, and one that waits, with one second of CPU
    /// time each.
    #[cfg(unix)]
    fn spin_and_nap() -> (Command, Command) {
        let mut spin = Command::new("sh");
        spin.args(["-c", "while :; do :; done"]);
        let mut nap = Command::new("sh");
        nap.args(["-c", "sleep 2; echo awake"]);
        (spin, nap)
    }

    #[cfg(windows)]
    fn spin_and_nap() -> (Command, Command) {
        let mut spin = Command::new("cmd");
        spin.args(["/d", "/c", "for /l %i in (0,0,1) do rem"]);
        let mut nap = Command::new("cmd");
        nap.args(["/d", "/c", "ping -n 3 127.0.0.1 >nul && echo awake"]);
        (spin, nap)
    }

    #[test]
    fn stops_a_loop_at_the_cpu_limit() {
        let limits = Limits {
            cpu: Duration::from_secs(1),
            ..Limits::default()
        };
        let (spin, _) = spin_and_nap();
        let e = run(spin, limits, &mut || {}).unwrap_err();
        assert!(matches!(e, Stopped::Limit(Limit::Cpu(_))), "{e:?}");
    }

    #[test]
    fn a_wait_longer_than_the_cpu_limit_is_not_stopped() {
        let limits = Limits {
            cpu: Duration::from_secs(1),
            slow: Duration::from_millis(500),
            ..Limits::default()
        };
        let (_, nap) = spin_and_nap();
        let mut told = 0;
        let f = run(nap, limits, &mut || told += 1).unwrap();
        assert!(f.status.success());
        assert_eq!(String::from_utf8_lossy(&f.stdout).trim(), "awake");
        assert_eq!(told, 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_quick_run_gives_no_notice() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exit 0"]);
        let mut told = 0;
        run(cmd, Limits::default(), &mut || told += 1).unwrap();
        assert_eq!(told, 0);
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
        let e = run(cmd, limits, &mut || {}).unwrap_err();
        assert!(matches!(e, Stopped::Limit(Limit::Memory(1))), "{e:?}");
    }
}
