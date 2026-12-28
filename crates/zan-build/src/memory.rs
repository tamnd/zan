//! What the system says of the memory: how much new processes can use, and
//! how much a process has.
//!
//! The processes of a build map the same `.olean` files, and the pages of
//! these files are in the memory one time for all of them. The resident set
//! counts them for each process. So zan counts the private memory of each
//! process, and the shared memory one time.

/// The memory that a build can use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    /// A size in bytes.
    Bytes(u64),
    /// A percentage of the memory that is available, from 1 to 100.
    Percent(u8),
}

impl Limit {
    /// The limit in bytes for processes that start now. `None` when the
    /// system does not say how much is free.
    #[must_use]
    pub fn now(self) -> Option<u64> {
        self.bytes(system().map(|system| system.available))
    }

    /// The limit in bytes when `free` is available to the whole build.
    /// `None` when zan cannot tell.
    pub(crate) fn bytes(self, free: Option<u64>) -> Option<u64> {
        match self {
            Limit::Bytes(n) => Some(n),
            Limit::Percent(p) => free.map(|free| free / 100 * u64::from(p)),
        }
    }
}

/// The memory of the system, or of the container that zan runs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct System {
    pub(crate) total: u64,
    /// What new processes can use without swap.
    pub(crate) available: u64,
}

impl System {
    /// Less than 5% is available.
    fn is_short(self) -> bool {
        self.available < self.total / 20
    }

    #[cfg(any(target_os = "linux", test))]
    fn min(self, other: System) -> System {
        if other.available < self.available {
            other
        } else {
            self
        }
    }
}

/// The memory of a process.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Process {
    /// The memory that only this process uses.
    pub private: u64,
    /// The pages of files that it maps.
    pub shared: u64,
}

/// Whether the system is short of memory now, so that no more processes
/// can start.
pub(crate) fn is_short(system: Option<System>) -> bool {
    system.is_some_and(System::is_short) || os::has_pressure()
}

pub(crate) use os::system;

/// The memory of the process `pid`. `None` when it is gone, or when the
/// system does not say.
#[must_use]
pub fn process(pid: u32) -> Option<Process> {
    os::process(pid)
}

#[cfg(target_os = "linux")]
mod os {
    use super::{Process, System, linux};
    use std::path::Path;

    pub(crate) fn system() -> Option<System> {
        let system = linux::meminfo(&std::fs::read_to_string("/proc/meminfo").ok()?)?;
        Some(match linux::container(Path::new("/")) {
            Some(container) => system.min(container),
            None => system,
        })
    }

    pub(super) fn has_pressure() -> bool {
        std::fs::read_to_string("/proc/pressure/memory")
            .ok()
            .and_then(|text| linux::pressure(&text))
            .is_some_and(|percent| percent > 10.0)
    }

    pub(super) fn process(pid: u32) -> Option<Process> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
        linux::statm(&text, u64::try_from(rustix::param::page_size()).ok()?)
    }
}

/// The files of Linux. Other systems compile this only for the tests.
#[cfg(any(target_os = "linux", test))]
mod linux {
    use super::{Process, System};
    use std::path::Path;

    /// `/proc/meminfo`.
    pub(super) fn meminfo(text: &str) -> Option<System> {
        let field = |name: &str| {
            let line = text.lines().find_map(|line| line.strip_prefix(name))?;
            let kib: u64 = line.split_whitespace().next()?.parse().ok()?;
            kib.checked_mul(1024)
        };
        Some(System {
            total: field("MemTotal:")?,
            available: field("MemAvailable:")?,
        })
    }

    /// The control group of this process (version 2) that has the least
    /// memory available: its own group or one above it. `None` without a
    /// limit. `root` is `/`.
    pub(super) fn container(root: &Path) -> Option<System> {
        let groups = std::fs::read_to_string(root.join("proc/self/cgroup")).ok()?;
        let own = groups.lines().find_map(|line| line.strip_prefix("0::/"))?;
        let mount = root.join("sys/fs/cgroup");
        let own = mount.join(own);
        own.ancestors()
            .take_while(|dir| dir.starts_with(&mount))
            .filter_map(group)
            .min_by_key(|system| system.available)
    }

    /// The memory of one control group. The pages of files that it has are
    /// available, because the system can drop them.
    fn group(dir: &Path) -> Option<System> {
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).ok();
        // A group without a limit has the text `max`.
        let total: u64 = read("memory.max")?.trim().parse().ok()?;
        let used: u64 = read("memory.current")?.trim().parse().ok()?;
        let stat = read("memory.stat").unwrap_or_default();
        let files: u64 = stat
            .lines()
            .filter_map(|line| line.split_once(' '))
            .filter(|(name, _)| ["active_file", "inactive_file"].contains(name))
            .filter_map(|(_, n)| n.trim().parse::<u64>().ok())
            .sum();
        Some(System {
            total,
            available: total.saturating_sub(used.saturating_sub(files)),
        })
    }

    /// `/proc/pressure/memory`: the part of the last 10 seconds, in
    /// percent, in which a process waited for memory.
    pub(super) fn pressure(text: &str) -> Option<f64> {
        let some = text.lines().find_map(|line| line.strip_prefix("some "))?;
        let value = some
            .split_whitespace()
            .find_map(|word| word.strip_prefix("avg10="))?;
        value.parse().ok()
    }

    /// `/proc/PID/statm`: the size, the resident pages and the resident
    /// pages of files, and more fields.
    pub(super) fn statm(text: &str, page: u64) -> Option<Process> {
        let mut fields = text.split(' ').skip(1).map(str::parse::<u64>);
        let resident = fields.next()?.ok()?;
        let shared = fields.next()?.ok()?;
        Some(Process {
            private: resident.saturating_sub(shared).checked_mul(page)?,
            shared: shared.checked_mul(page)?,
        })
    }
}

#[cfg(target_os = "macos")]
mod os {
    use super::{Process, System};
    use std::ffi::CStr;

    pub(crate) fn system() -> Option<System> {
        let total: u64 = sysctl(c"hw.memsize")?;
        // The part of the memory in percent that is free or that the
        // system can free, as `memory_pressure` shows it.
        let level: u32 = sysctl(c"kern.memorystatus_level")?;
        Some(System {
            total,
            available: total / 100 * u64::from(level.min(100)),
        })
    }

    /// The level of the memory already has the pressure.
    pub(super) fn has_pressure() -> bool {
        false
    }

    /// Read a number. `T` must have the size that the system gives.
    fn sysctl<T: Default>(name: &CStr) -> Option<T> {
        let mut value = T::default();
        let mut size = size_of::<T>();
        #[allow(unsafe_code, reason = "rustix has no sysctlbyname")]
        // SAFETY: `name` ends with a zero byte. `value` has `size` bytes,
        // and the callers use integers, for which all bytes are valid.
        let result = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                (&raw mut value).cast(),
                &raw mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        (result == 0 && size == size_of::<T>()).then_some(value)
    }

    pub(super) fn process(pid: u32) -> Option<Process> {
        let pid = libc::c_int::try_from(pid).ok()?;
        #[allow(unsafe_code, reason = "rustix has no proc_pid_rusage")]
        // SAFETY: `rusage_info_v0` is plain data, so all zero bytes are a
        // valid value.
        let mut info: libc::rusage_info_v0 = unsafe { std::mem::zeroed() };
        #[allow(unsafe_code, reason = "rustix has no proc_pid_rusage")]
        // SAFETY: the pointer is to a value of the type of the flavor.
        let result =
            unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V0, (&raw mut info).cast()) };
        // The footprint has no pages of files.
        (result == 0).then(|| Process {
            private: info.ri_phys_footprint,
            shared: info.ri_resident_size.saturating_sub(info.ri_phys_footprint),
        })
    }
}

#[cfg(windows)]
mod os {
    use super::{Process, System};
    use crate::windows;

    pub(crate) fn system() -> Option<System> {
        windows::system().ok()
    }

    /// Windows gives no number for the pressure.
    pub(super) fn has_pressure() -> bool {
        false
    }

    pub(super) fn process(pid: u32) -> Option<Process> {
        windows::memory(pid)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod os {
    use super::{Process, System};

    pub(crate) fn system() -> Option<System> {
        None
    }

    pub(super) fn has_pressure() -> bool {
        false
    }

    pub(super) fn process(_pid: u32) -> Option<Process> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    #[test]
    fn a_limit_in_percent_needs_the_free_memory() {
        assert_eq!(Limit::Bytes(5).bytes(None), Some(5));
        assert_eq!(Limit::Percent(80).bytes(Some(1000)), Some(800));
        assert_eq!(Limit::Percent(80).bytes(None), None);
    }

    #[test]
    fn the_files_of_linux() {
        let text = "MemTotal:       16384 kB\nMemFree:    12 kB\nMemAvailable:    8192 kB\n";
        let system = linux::meminfo(text).unwrap();
        assert_eq!((system.total, system.available), (16 << 20, 8 << 20));
        assert_eq!(linux::meminfo("MemTotal: 5 kB\n"), None);
        let text = "some avg10=12.50 avg60=0.00 avg300=0.00 total=1\nfull avg10=0.00 total=0\n";
        assert_eq!(linux::pressure(text), Some(12.5));
        assert_eq!(linux::pressure(""), None);
        let process = linux::statm("900 300 100 1 0 200 0\n", 4096).unwrap();
        assert_eq!((process.private, process.shared), (200 * 4096, 100 * 4096));
        assert_eq!(linux::statm("", 4096), None);
    }

    #[test]
    fn the_least_control_group_counts() {
        let root = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let file = root.path().join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        };
        assert_eq!(linux::container(root.path()), None);
        write("proc/self/cgroup", "0::/a/b\n");
        assert_eq!(linux::container(root.path()), None);
        write("sys/fs/cgroup/a/b/memory.max", "max\n");
        write("sys/fs/cgroup/a/b/memory.current", "1\n");
        assert_eq!(linux::container(root.path()), None);
        write("sys/fs/cgroup/a/memory.max", "1000\n");
        write("sys/fs/cgroup/a/memory.current", "900\n");
        write(
            "sys/fs/cgroup/a/memory.stat",
            "anon 100\nfile 800\ninactive_file 500\nactive_file 200\n",
        );
        let system = linux::container(root.path()).unwrap();
        assert_eq!((system.total, system.available), (1000, 800));
    }

    #[test]
    fn little_memory_is_short() {
        let system = |available| System {
            total: 100 * GIB,
            available,
        };
        assert!(system(4 * GIB).is_short());
        assert!(!system(6 * GIB).is_short());
        assert_eq!(system(5).min(system(3)), system(3));
        assert_eq!(system(3).min(system(5)), system(3));
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn this_system_gives_its_memory() {
        let system = system().unwrap();
        assert!(system.total > 1 << 28, "{system:?}");
        assert!(system.available <= system.total, "{system:?}");
        let own = process(std::process::id()).unwrap();
        assert!(own.private > 0 && own.private < system.total, "{own:?}");
        assert_eq!(process(u32::MAX), None);
    }
}
