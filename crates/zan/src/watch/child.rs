//! The run of Lake for `zan watch` and `zan tool run`, and the way to stop
//! it with all the processes that it started.
//!
//! On Unix, Lake runs in a new process group, and zan sends each signal to
//! the whole group, so the `lean` processes of Lake stop too. Ctrl-C in
//! the terminal goes only to zan, which then stops the group. On Windows,
//! Lake runs in a job object, and zan ends the job.

use std::io;
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::time::{Duration, Instant};

/// Set when zan must stop: Ctrl-C, or a signal to end.
static STOP: AtomicBool = AtomicBool::new(false);

/// How long Lake has to stop after the first signal, before zan kills it.
#[cfg(unix)]
const GRACE: Duration = Duration::from_secs(5);

/// Whether zan got Ctrl-C or a signal to end.
pub(crate) fn stopped() -> bool {
    STOP.load(Ordering::Relaxed)
}

/// Catch Ctrl-C, `SIGTERM` and `SIGHUP`: they set the flag of
/// [`stopped`], and zan then stops Lake and exits. A signal that was
/// ignored when zan started, as with `nohup`, stays ignored.
#[cfg(unix)]
pub(crate) fn catch_stop() {
    let catch = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        #[allow(unsafe_code, reason = "libc has no safe wrapper for signal")]
        // SAFETY: the handler only stores to an atomic, which is safe in a
        // signal handler.
        let old = unsafe { libc::signal(signal, catch) };
        if old == libc::SIG_IGN {
            #[allow(unsafe_code, reason = "libc has no safe wrapper for signal")]
            // SAFETY: this sets one signal back to ignored.
            unsafe {
                libc::signal(signal, libc::SIG_IGN);
            }
        }
    }
}

/// The handler of [`catch_stop`].
#[cfg(unix)]
extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

/// Catch Ctrl-C, Ctrl-Break and the close of the console: they set the
/// flag of [`stopped`].
#[cfg(windows)]
pub(crate) fn catch_stop() {
    #[allow(unsafe_code, reason = "the console API of Windows has no safe wrapper")]
    // SAFETY: the handler only stores to an atomic. Windows calls it on
    // its own thread.
    unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(on_console), 1);
    }
}

/// The handler of [`catch_stop`].
#[cfg(windows)]
extern "system" fn on_console(kind: u32) -> windows_sys::core::BOOL {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT};
    if matches!(kind, CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT) {
        STOP.store(true, Ordering::Relaxed);
        1
    } else {
        0
    }
}

/// Other systems: Ctrl-C stops zan, and Lake can go on.
#[cfg(not(any(unix, windows)))]
pub(crate) fn catch_stop() {}

/// A running Lake.
#[derive(Debug)]
pub(crate) struct Build {
    child: Child,
    #[cfg(windows)]
    job: Option<Job>,
}

impl Build {
    /// Start `command` in a new process group (Unix) or a job (Windows).
    pub(crate) fn start(mut command: Command) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            command.process_group(0);
            Ok(Self {
                child: command.spawn()?,
            })
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            // Ctrl-C goes to zan only. zan then ends the job.
            command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP);
            let child = command.spawn()?;
            // Lake starts a `lean` only after it loads the workspace, so the
            // job has Lake before any child of Lake starts.
            let job = Job::new().filter(|job| job.assign(&child));
            Ok(Self { child, job })
        }
        #[cfg(not(any(unix, windows)))]
        Ok(Self {
            child: command.spawn()?,
        })
    }

    /// Whether Lake has exited. On Unix, zan does not collect the exit
    /// yet, so the process group stays for [`Build::finish`].
    pub(crate) fn exited(&mut self) -> bool {
        #[cfg(unix)]
        {
            self.exited_unix()
        }
        #[cfg(not(unix))]
        {
            !matches!(self.child.try_wait(), Ok(None))
        }
    }

    #[cfg(unix)]
    fn exited_unix(&self) -> bool {
        let pid = libc::id_t::from(self.child.id());
        loop {
            #[allow(unsafe_code, reason = "libc has no safe wrapper for waitid")]
            // SAFETY: `siginfo_t` is plain data, so all zeros is a valid
            // value. With `WNOWAIT`, `waitid` only reads the state of the
            // child: the child stays a zombie, and `Child::wait` collects
            // it later.
            let (rc, pid_of) = unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                let rc = libc::waitid(
                    libc::P_PID,
                    pid,
                    &raw mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                );
                (rc, info.si_pid())
            };
            if rc == 0 {
                return pid_of != 0;
            }
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return true;
            }
        }
    }

    /// After Lake exited: end the processes that it left, and give its
    /// exit status.
    pub(crate) fn finish(mut self) -> io::Result<ExitStatus> {
        self.kill_all();
        self.child.wait()
    }

    /// Stop Lake and all the processes that it started, and give its exit
    /// status. On Unix, the group first gets `SIGTERM`. If Lake does not
    /// exit in 5 s, or other processes stay, they get `SIGKILL`.
    pub(crate) fn stop(mut self) -> io::Result<ExitStatus> {
        #[cfg(unix)]
        {
            self.signal(libc::SIGTERM);
            let end = Instant::now() + GRACE;
            while !self.exited_unix() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        self.kill_all();
        self.child.wait()
    }

    /// Kill all the processes of the group or the job.
    fn kill_all(&mut self) {
        #[cfg(unix)]
        self.signal(libc::SIGKILL);
        #[cfg(windows)]
        match &self.job {
            Some(job) => job.terminate(),
            None => {
                let _ = self.child.kill();
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = self.child.kill();
        }
    }

    /// Send `signal` to the process group of Lake. The group stays while
    /// Lake is not collected, so the signal cannot reach another group.
    #[cfg(unix)]
    fn signal(&self, signal: libc::c_int) {
        if let Ok(pid) = libc::pid_t::try_from(self.child.id()) {
            #[allow(unsafe_code, reason = "libc has no safe wrapper for kill")]
            // SAFETY: a negative pid sends the signal to the group of Lake,
            // which zan made for it. An error means that no process is left.
            unsafe {
                libc::kill(-pid, signal);
            }
        }
    }
}

/// A job object of Windows that kills its processes when zan closes it.
#[cfg(windows)]
#[derive(Debug)]
struct Job(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl Job {
    /// A new job with `KILL_ON_JOB_CLOSE`, or `None` if Windows cannot
    /// make one.
    fn new() -> Option<Self> {
        use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        let size = u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()).ok()?;
        #[allow(unsafe_code, reason = "the job API of Windows has no safe wrapper")]
        // SAFETY: null attributes and a null name make an unnamed job, and
        // zan owns the new handle. `info` lives across the call that reads
        // it.
        unsafe {
            let raw = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if raw.is_null() {
                return None;
            }
            let job = OwnedHandle::from_raw_handle(raw);
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let set = SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size,
            );
            (set != 0).then_some(Self(job))
        }
    }

    /// Put `child` in the job. Its new processes are then in the job too.
    fn assign(&self, child: &Child) -> bool {
        use std::os::windows::io::AsRawHandle as _;
        #[allow(unsafe_code, reason = "the job API of Windows has no safe wrapper")]
        // SAFETY: both handles are open while `self` and `child` live.
        unsafe {
            windows_sys::Win32::System::JobObjects::AssignProcessToJobObject(
                self.0.as_raw_handle(),
                child.as_raw_handle(),
            ) != 0
        }
    }

    /// End all the processes of the job.
    fn terminate(&self) {
        use std::os::windows::io::AsRawHandle as _;
        #[allow(unsafe_code, reason = "the job API of Windows has no safe wrapper")]
        // SAFETY: the handle is open while `self` lives.
        unsafe {
            windows_sys::Win32::System::JobObjects::TerminateJobObject(self.0.as_raw_handle(), 1);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[allow(
        clippy::print_stderr,
        reason = "a failed test shows the state of the process"
    )]
    #[test]
    fn stop_ends_lake_and_its_children() {
        let tmp = tempfile::tempdir().unwrap();
        let pids = tmp.path().join("pids");
        // A Lake that starts a child that ignores SIGTERM, as a busy
        // `lean` can, and then waits.
        let script = format!(
            "sh -c 'trap \"\" TERM; echo $$ >> {pids}; while :; do sleep 1; done' &\necho $$ >> {pids}\nwait\n",
            pids = pids.display()
        );
        let mut command = Command::new("sh");
        command.arg("-c").arg(script);
        let mut build = Build::start(command).unwrap();
        let start = Instant::now();
        while std::fs::read_to_string(&pids).map_or(0, |t| t.lines().count()) < 2 {
            assert!(start.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!build.exited());
        let status = build.stop().unwrap();
        assert!(!status.success());
        for line in std::fs::read_to_string(&pids).unwrap().lines() {
            // A killed process can stay a zombie for a moment, until its
            // new parent collects it. A zombie runs no code.
            let start = Instant::now();
            loop {
                let ps = Command::new("ps")
                    .args(["-o", "stat=", "-p", line])
                    .output()
                    .unwrap();
                let state = String::from_utf8_lossy(&ps.stdout).trim().to_owned();
                if state.is_empty() || state.starts_with('Z') {
                    break;
                }
                if start.elapsed() > Duration::from_secs(5) {
                    eprintln!("process {line} has the state {state}");
                    panic!("process {line} is still there");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    #[test]
    fn a_finished_build_gives_its_exit_code() {
        let mut command = Command::new("sh");
        command.arg("-c").arg("exit 3");
        let mut build = Build::start(command).unwrap();
        let start = Instant::now();
        while !build.exited() {
            assert!(start.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(build.finish().unwrap().code(), Some(3));
    }
}
