//! The local time of day, for messages such as "Run `zan gc` again after
//! 09:58". The standard library has no time zones, so zan asks the system.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The local time of the first full minute at or after `time`, as `HH:MM`.
/// If the system gives no local time, the result is the UTC time with
/// `UTC` after it, for example `08:58 UTC`.
pub(crate) fn minute_after(time: SystemTime) -> String {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    let mut secs = since.as_secs();
    if !secs.is_multiple_of(60) || since.subsec_nanos() != 0 {
        secs = secs - secs % 60 + 60;
    }
    match local(secs) {
        Some((hour, minute, _)) => format!("{hour:02}:{minute:02}"),
        None => format!("{:02}:{:02} UTC", secs / 3600 % 24, secs / 60 % 60),
    }
}

/// The local time of day of `time`, as `HH:MM:SS`, for the lines of
/// `zan watch`. If the system gives no local time, the result is the UTC
/// time with `UTC` after it.
pub(crate) fn time_of_day(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs();
    match local(secs) {
        Some((hour, minute, second)) => format!("{hour:02}:{minute:02}:{second:02}"),
        None => format!(
            "{:02}:{:02}:{:02} UTC",
            secs / 3600 % 24,
            secs / 60 % 60,
            secs % 60
        ),
    }
}

/// The local hour, minute and second of a time in seconds after the Unix
/// epoch.
#[cfg(unix)]
fn local(secs: u64) -> Option<(u32, u32, u32)> {
    #[allow(
        deprecated,
        reason = "musl marks the name `time_t` as deprecated, but `localtime_r` takes this type"
    )]
    let time = libc::time_t::try_from(secs).ok()?;
    #[allow(unsafe_code, reason = "libc has no safe wrapper for localtime_r")]
    // SAFETY: `tm` is plain data, so all zeros is a valid value, and
    // `localtime_r` writes only into it.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&raw const time, &raw mut tm).is_null() {
            return None;
        }
        tm
    };
    Some((
        u32::try_from(tm.tm_hour).ok()?,
        u32::try_from(tm.tm_min).ok()?,
        u32::try_from(tm.tm_sec).ok()?,
    ))
}

/// The local hour, minute and second of a time in seconds after the Unix
/// epoch.
#[cfg(windows)]
fn local(secs: u64) -> Option<(u32, u32, u32)> {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    // A FILETIME counts 100 ns steps from 1601-01-01.
    let ticks = secs.checked_add(11_644_473_600)?.checked_mul(10_000_000)?;
    let file = FILETIME {
        dwLowDateTime: u32::try_from(ticks & 0xFFFF_FFFF).ok()?,
        dwHighDateTime: u32::try_from(ticks >> 32).ok()?,
    };
    #[allow(unsafe_code, reason = "the time API of Windows has no safe wrapper")]
    // SAFETY: SYSTEMTIME is plain data, so all zeros is a valid value. The
    // calls read `file` and `utc` and write only into `utc` and `local`.
    // A null time zone means the current time zone.
    let local = unsafe {
        let mut utc: SYSTEMTIME = std::mem::zeroed();
        let mut local: SYSTEMTIME = std::mem::zeroed();
        if FileTimeToSystemTime(&raw const file, &raw mut utc) == 0
            || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &raw const utc, &raw mut local)
                == 0
        {
            return None;
        }
        local
    };
    Some((
        u32::from(local.wHour),
        u32::from(local.wMinute),
        u32::from(local.wSecond),
    ))
}

/// Other systems give no local time.
#[cfg(not(any(unix, windows)))]
fn local(_secs: u64) -> Option<(u32, u32, u32)> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_time_rounds_up_to_a_full_minute() {
        let at = |secs| minute_after(UNIX_EPOCH + Duration::from_secs(secs));
        let shape = |text: &str| {
            let hm = text.trim_end_matches(" UTC");
            hm.len() == 5 && hm.as_bytes()[2] == b':'
        };
        let text = at(1_800_000_000);
        assert!(shape(&text), "{text}");
        // One second later is the next minute. A full minute stays.
        assert_ne!(at(1_800_000_001), at(1_800_000_000));
        assert_eq!(at(1_800_000_001), at(1_800_000_040));
        assert_eq!(at(1_800_000_001), at(1_800_000_060));
    }

    #[test]
    fn the_time_of_day_has_seconds() {
        let at = |secs| time_of_day(UNIX_EPOCH + Duration::from_secs(secs));
        let text = at(1_800_000_007);
        let hms = text.trim_end_matches(" UTC");
        assert_eq!(hms.len(), 8, "{text}");
        assert!(hms.ends_with(":07"), "{text}");
        let secs = |secs| UNIX_EPOCH + Duration::from_secs(secs);
        assert_eq!(
            &at(1_800_000_000)[..5],
            &minute_after(secs(1_800_000_000))[..5]
        );
    }
}
