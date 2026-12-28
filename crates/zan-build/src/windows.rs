//! The calls of the Windows API that the engine needs: what a process used,
//! how to end it, and the memory of the system.

use std::io;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle, RawHandle};
use std::process::Child;
use std::time::Duration;

use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    TerminateProcess,
};

use crate::children::Usage;
use crate::memory::{Process, System};

/// What the process `child` used. Its handle stays open after it ended.
pub(crate) fn usage(child: &Child) -> Usage {
    let times = times(child.as_raw_handle());
    Usage {
        user: times.map(|(user, _)| user),
        system: times.map(|(_, system)| system),
        peak_memory: counters(child.as_raw_handle())
            .and_then(|c| u64::try_from(c.PeakWorkingSetSize).ok()),
    }
}

/// The time of the CPU in the program, and in the system for the program.
fn times(process: RawHandle) -> Option<(Duration, Duration)> {
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    #[allow(unsafe_code, reason = "windows-sys has no safe wrappers")]
    // SAFETY: the callers give an open handle, and the pointers point to
    // local values that live for the call.
    let got = unsafe {
        GetProcessTimes(
            process,
            &raw mut created,
            &raw mut exited,
            &raw mut kernel,
            &raw mut user,
        )
    };
    // Windows counts in units of 100 ns.
    let time = |t: FILETIME| {
        let ticks = (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
        Duration::from_micros(ticks / 10)
    };
    (got != 0).then(|| (time(user), time(kernel)))
}

fn counters(process: RawHandle) -> Option<PROCESS_MEMORY_COUNTERS_EX> {
    let size = u32::try_from(size_of::<PROCESS_MEMORY_COUNTERS_EX>()).ok()?;
    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb: size,
        ..Default::default()
    };
    let to = (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>();
    #[allow(unsafe_code, reason = "windows-sys has no safe wrappers")]
    // SAFETY: the callers give an open handle. `counters` has `size` bytes,
    // and Windows takes this larger form of the type.
    let got = unsafe { GetProcessMemoryInfo(process, to, size) };
    (got != 0).then_some(counters)
}

/// Open the process `id`. `None` when it is gone.
fn open(id: u32, access: u32) -> Option<OwnedHandle> {
    #[allow(unsafe_code, reason = "windows-sys has no safe wrappers")]
    // SAFETY: the call has no pointers, and zan owns the new handle.
    unsafe {
        let raw = OpenProcess(access, 0, id);
        (!raw.is_null()).then(|| OwnedHandle::from_raw_handle(raw))
    }
}

/// End the process `id` with the exit code `code`.
pub(crate) fn terminate(id: u32, code: u32) {
    let Some(process) = open(id, PROCESS_TERMINATE) else {
        return;
    };
    #[allow(unsafe_code, reason = "windows-sys has no safe wrappers")]
    // SAFETY: the handle is open. The process can have ended already, and
    // the call then fails and does nothing.
    let _ = unsafe { TerminateProcess(process.as_raw_handle(), code) };
}

/// The memory of the process `id`. Windows does not say how much of the
/// memory of files is resident, so this is the working set with no private
/// memory.
pub(crate) fn memory(id: u32) -> Option<Process> {
    let process = open(id, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let counters = counters(process.as_raw_handle())?;
    let private = u64::try_from(counters.PrivateUsage).ok()?;
    let resident = u64::try_from(counters.WorkingSetSize).ok()?;
    Some(Process {
        private,
        shared: resident.saturating_sub(private),
    })
}

/// The memory of the system.
pub(crate) fn system() -> io::Result<System> {
    let size = u32::try_from(size_of::<MEMORYSTATUSEX>()).map_err(io::Error::other)?;
    let mut status = MEMORYSTATUSEX {
        dwLength: size,
        ..Default::default()
    };
    #[allow(unsafe_code, reason = "windows-sys has no safe wrappers")]
    // SAFETY: `status` has the length that it says.
    let got = unsafe { GlobalMemoryStatusEx(&raw mut status) };
    if got == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(System {
        total: status.ullTotalPhys,
        available: status.ullAvailPhys,
    })
}
