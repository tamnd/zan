//! Run a program and measure it. Describe the machine and its load.
//!
//! `zan-dev bench` and `zan-dev replay-setup-file` both use this module.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// One run of a program.
#[derive(Debug)]
pub(crate) struct Run {
    /// The time from the start of the process to its end.
    pub(crate) wall: Duration,
    /// The user and system time of the process and of the processes that
    /// it waited for. `None` where zan-dev cannot get it.
    pub(crate) cpu: Option<Duration>,
    /// The peak resident set of the largest process in the tree, in bytes.
    pub(crate) max_rss: Option<u64>,
    /// The exit code, or `None` if a signal stopped the process.
    pub(crate) code: Option<i32>,
    /// The output, if the caller asked for it.
    pub(crate) stdout: Vec<u8>,
    /// The error output, if the caller asked for it.
    pub(crate) stderr: Vec<u8>,
}

/// Run `command` to its end. Write `stdin` to the process, if given. Keep
/// the output only if `capture` is `true`, else discard it.
pub(crate) fn run(command: &mut Command, stdin: Option<&[u8]>, capture: bool) -> io::Result<Run> {
    command.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    if capture {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
    } else {
        command.stdout(Stdio::null()).stderr(Stdio::null());
    }
    let started = Instant::now();
    let mut child = command.spawn()?;
    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        // A program can stop before it reads all of stdin. Its exit code
        // tells why.
        let _ = pipe.write_all(bytes);
    }
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    if capture {
        let mut err_pipe = child.stderr.take();
        let reader = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(pipe) = err_pipe.as_mut() {
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        });
        if let Some(mut pipe) = child.stdout.take() {
            pipe.read_to_end(&mut stdout)?;
        }
        stderr = reader.join().unwrap_or_default();
    }
    let (code, cpu, max_rss) = wait(&mut child)?;
    Ok(Run {
        wall: started.elapsed(),
        cpu,
        max_rss,
        code,
        stdout,
        stderr,
    })
}

/// Wait for `child` and get its resource use from `wait4`.
#[cfg(unix)]
fn wait(child: &mut Child) -> io::Result<(Option<i32>, Option<Duration>, Option<u64>)> {
    let pid = libc::pid_t::try_from(child.id()).map_err(io::Error::other)?;
    let mut status: libc::c_int = 0;
    #[allow(unsafe_code, reason = "libc has no safe wrapper for wait4")]
    // SAFETY: `rusage` is plain data, so all zero bytes are a valid value.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    loop {
        #[allow(unsafe_code, reason = "libc has no safe wrapper for wait4")]
        // SAFETY: the pointers point to local values that live for the call.
        let done = unsafe { libc::wait4(pid, &raw mut status, 0, &raw mut usage) };
        if done == pid {
            break;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    let code = if libc::WIFEXITED(status) {
        Some(libc::WEXITSTATUS(status))
    } else {
        None
    };
    let time = |t: libc::timeval| {
        Duration::from_secs(u64::try_from(t.tv_sec).unwrap_or(0))
            + Duration::from_micros(u64::try_from(t.tv_usec).unwrap_or(0))
    };
    let cpu = time(usage.ru_utime) + time(usage.ru_stime);
    // Linux gives kilobytes and macOS gives bytes.
    let unit = if cfg!(target_os = "macos") { 1 } else { 1024 };
    let rss = u64::try_from(usage.ru_maxrss).unwrap_or(0) * unit;
    Ok((code, Some(cpu), Some(rss)))
}

/// The peak resident set of zan-dev itself, in bytes.
#[cfg(unix)]
pub(crate) fn own_peak() -> Option<u64> {
    #[allow(unsafe_code, reason = "libc has no safe wrapper for getrusage")]
    // SAFETY: `rusage` is plain data, so all zero bytes are a valid value.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    #[allow(unsafe_code, reason = "libc has no safe wrapper for getrusage")]
    // SAFETY: the pointer points to a local value that lives for the call.
    let done = unsafe { libc::getrusage(libc::RUSAGE_SELF, &raw mut usage) };
    // Linux gives kilobytes and macOS gives bytes.
    let unit = if cfg!(target_os = "macos") { 1 } else { 1024 };
    (done == 0).then(|| u64::try_from(usage.ru_maxrss).unwrap_or(0) * unit)
}

/// The peak resident set of zan-dev. Windows gives none here.
#[cfg(not(unix))]
pub(crate) fn own_peak() -> Option<u64> {
    None
}

/// Wait for `child`. Windows gives no resource use here.
#[cfg(not(unix))]
fn wait(child: &mut Child) -> io::Result<(Option<i32>, Option<Duration>, Option<u64>)> {
    let status = child.wait()?;
    Ok((status.code(), None, None))
}

/// The load averages over 1, 5 and 15 minutes, where the system has them.
#[cfg(unix)]
pub(crate) fn load() -> Option<[f64; 3]> {
    let mut loads = [0.0f64; 3];
    #[allow(unsafe_code, reason = "libc has no safe wrapper for getloadavg")]
    // SAFETY: the buffer has room for the 3 values that we ask for.
    let got = unsafe { libc::getloadavg(loads.as_mut_ptr(), 3) };
    (got == 3).then_some(loads)
}

/// The load averages. Windows has none.
#[cfg(not(unix))]
pub(crate) fn load() -> Option<[f64; 3]> {
    None
}

/// The number of processors that this process can use.
pub(crate) fn cores() -> usize {
    std::thread::available_parallelism().map_or(1, std::num::NonZero::get)
}

/// The load as JSON, with the mark `loaded` if the 1-minute load is above
/// 0.5 for each core (spec 13.9).
pub(crate) fn load_json(load: Option<[f64; 3]>) -> Value {
    match load {
        Some(load) => json!({ "1m": load[0], "5m": load[1], "15m": load[2] }),
        None => Value::Null,
    }
}

/// `true` if the 1-minute load is above 0.5 for each core.
#[allow(clippy::cast_precision_loss, reason = "the number of cores is small")]
pub(crate) fn is_loaded(load: Option<[f64; 3]>) -> bool {
    load.is_some_and(|load| load[0] > 0.5 * cores() as f64)
}

/// The load in the form of `uptime`, such as `0.41, 0.29, 0.25`.
pub(crate) fn load_text(load: Option<[f64; 3]>) -> String {
    load.map_or_else(
        || "unknown".to_owned(),
        |l| format!("{:.2}, {:.2}, {:.2}", l[0], l[1], l[2]),
    )
}

/// The host, the system, the processor and the memory.
pub(crate) fn machine() -> Value {
    let hostname = output(Command::new("hostname")).map_or_default(|text| text.trim().to_owned());
    let kernel = fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|text| text.trim().to_owned())
        .ok();
    let cpu = fs::read_to_string("/proc/cpuinfo").ok().and_then(|text| {
        text.lines()
            .find_map(|line| line.strip_prefix("model name"))
            .and_then(|rest| rest.split_once(':'))
            .map(|(_, name)| name.trim().to_owned())
    });
    let memory = fs::read_to_string("/proc/meminfo").ok().and_then(|text| {
        text.lines()
            .find_map(|line| line.strip_prefix("MemTotal:"))
            .and_then(|rest| rest.trim().strip_suffix("kB"))
            .and_then(|kb| kb.trim().parse::<u64>().ok())
            .map(|kb| kb * 1024)
    });
    json!({
        "hostname": hostname,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "kernel": kernel,
        "cpu": cpu,
        "cores": cores(),
        "memory_bytes": memory,
    })
}

/// The first line of the output of `program --version`, or `None` if the
/// program does not run.
pub(crate) fn version(program: &Path, cwd: &Path) -> Option<String> {
    let mut command = Command::new(program);
    command.arg("--version").current_dir(cwd);
    output(command).and_then(|text| text.lines().next().map(str::to_owned))
}

/// The output of `command`, if it ends with exit code 0.
pub(crate) fn output(mut command: Command) -> Option<String> {
    let out = command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Times in milliseconds, sorted.
#[derive(Debug, Clone, Default)]
pub(crate) struct Samples {
    ms: Vec<f64>,
}

impl Samples {
    /// The samples of `times`.
    pub(crate) fn new(times: impl IntoIterator<Item = Duration>) -> Self {
        let mut ms: Vec<f64> = times
            .into_iter()
            .map(|time| time.as_secs_f64() * 1000.0)
            .collect();
        ms.sort_by(f64::total_cmp);
        Self { ms }
    }

    /// The number of samples.
    pub(crate) fn len(&self) -> usize {
        self.ms.len()
    }

    /// The value below which the part `p` of the samples is, with linear
    /// interpolation between two samples.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the number of samples is small"
    )]
    pub(crate) fn quantile(&self, p: f64) -> Option<f64> {
        let last = self.ms.len().checked_sub(1)?;
        let at = p.clamp(0.0, 1.0) * last as f64;
        let low = at.floor() as usize;
        let high = at.ceil() as usize;
        let part = at - low as f64;
        Some(self.ms[low] + (self.ms[high] - self.ms[low]) * part)
    }

    /// The median.
    pub(crate) fn median(&self) -> Option<f64> {
        self.quantile(0.5)
    }

    /// The median, the 95% interval, the minimum and the maximum as JSON.
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "n": self.len(),
            "median": self.median(),
            "p2.5": self.quantile(0.025),
            "p95": self.quantile(0.95),
            "p97.5": self.quantile(0.975),
            "min": self.ms.first(),
            "max": self.ms.last(),
        })
    }
}

/// A time in milliseconds for a person to read, such as `2.31 ms` or
/// `1.92 s`.
pub(crate) fn ms_text(ms: Option<f64>) -> String {
    match ms {
        None => "-".to_owned(),
        Some(ms) if ms >= 1000.0 => format!("{:.2} s", ms / 1000.0),
        Some(ms) if ms >= 100.0 => format!("{ms:.0} ms"),
        Some(ms) if ms >= 10.0 => format!("{ms:.1} ms"),
        Some(ms) => format!("{ms:.2} ms"),
    }
}

/// `PATH` with `first` before the directories of `PATH` that are not in
/// `remove`.
pub(crate) fn path_with(first: Option<&Path>, remove: &[&Path]) -> std::ffi::OsString {
    let old = std::env::var_os("PATH").unwrap_or_default();
    let same = |a: &Path, b: &Path| {
        a == b || matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
    };
    let mut dirs: Vec<PathBuf> = first.map(Path::to_path_buf).into_iter().collect();
    dirs.extend(std::env::split_paths(&old).filter(|dir| !remove.iter().any(|r| same(dir, r))));
    std::env::join_paths(dirs).unwrap_or_else(|_| OsStr::new("").to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantiles_interpolate() {
        let samples = Samples::new([4, 1, 3, 2].map(Duration::from_millis));
        assert_eq!(samples.median(), Some(2.5));
        assert_eq!(samples.quantile(0.0), Some(1.0));
        assert_eq!(samples.quantile(1.0), Some(4.0));
        assert_eq!(Samples::default().median(), None);
    }

    #[test]
    fn times_read_well() {
        assert_eq!(ms_text(Some(2.314)), "2.31 ms");
        assert_eq!(ms_text(Some(12.34)), "12.3 ms");
        assert_eq!(ms_text(Some(1920.0)), "1.92 s");
        assert_eq!(ms_text(None), "-");
    }
}
