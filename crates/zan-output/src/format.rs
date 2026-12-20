//! Numbers, sizes and durations in the zan output style.

use std::time::Duration;

/// Write an integer with a `,` between each group of three digits.
///
/// `thousands(8912)` is `8,912`. Numbers less than 1,000 have no separator.
pub fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Write a count and a noun. The noun is singular when the count is 1.
///
/// `count(1, "package", "packages")` is `1 package`.
/// `count(8912, "artifact", "artifacts")` is `8,912 artifacts`.
pub fn count(n: u64, singular: &str, plural: &str) -> String {
    let noun = if n == 1 { singular } else { plural };
    format!("{} {noun}", thousands(n))
}

/// Write a size in IEC units with one decimal. A trailing `.0` is removed.
///
/// `bytes(536_870_912)` is `512 MiB`. `bytes(718_000_000)` is `684.7 MiB`.
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let n = u128::from(n);
    let mut unit = 0;
    let mut scale: u128 = 1024;
    while unit + 1 < UNITS.len() && n >= scale * 1024 {
        scale *= 1024;
        unit += 1;
    }
    // Round to one decimal with integer math, so that the output is exact.
    let mut tenths = (n * 10 + scale / 2) / scale;
    if tenths >= 10240 && unit + 1 < UNITS.len() {
        unit += 1;
        scale *= 1024;
        tenths = (n * 10 + scale / 2) / scale;
    }
    let (whole, frac) = (tenths / 10, tenths % 10);
    if frac == 0 {
        format!("{whole} {}", UNITS[unit])
    } else {
        format!("{whole}.{frac} {}", UNITS[unit])
    }
}

/// Write a rate in IEC units for each second, for example `48.2 MiB/s`.
pub fn rate(bytes_per_second: u64) -> String {
    format!("{}/s", bytes(bytes_per_second))
}

/// Write a duration in the zan style.
///
/// Less than 1 s: integer milliseconds (`9ms`). From 1 s to 60 s: one decimal
/// second (`4.1s`). More than 60 s: `1m 52s`. More than 60 min: `1h 4m`.
pub fn duration(d: Duration) -> String {
    let ms = d.as_millis();
    if ms < 1000 {
        return format!("{ms}ms");
    }
    let tenths = (ms + 50) / 100;
    if tenths < 600 {
        let (s, t) = (tenths / 10, tenths % 10);
        return format!("{s}.{t}s");
    }
    let secs = (ms + 500) / 1000;
    if secs < 3600 {
        return format!("{}m {}s", secs / 60, secs % 60);
    }
    let mins = (secs + 30) / 60;
    format!("{}h {}m", mins / 60, mins % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thousands_groups_digits() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1000), "1,000");
        assert_eq!(thousands(8912), "8,912");
        assert_eq!(thousands(123_456_789), "123,456,789");
        assert_eq!(thousands(u64::MAX), "18,446,744,073,709,551,615");
    }

    #[test]
    fn count_uses_singular_for_one() {
        assert_eq!(count(0, "package", "packages"), "0 packages");
        assert_eq!(count(1, "package", "packages"), "1 package");
        assert_eq!(count(2, "package", "packages"), "2 packages");
        assert_eq!(count(8912, "artifact", "artifacts"), "8,912 artifacts");
    }

    #[test]
    fn bytes_use_iec_units() {
        assert_eq!(bytes(0), "0 B");
        assert_eq!(bytes(1023), "1023 B");
        assert_eq!(bytes(1024), "1 KiB");
        assert_eq!(bytes(1536), "1.5 KiB");
        assert_eq!(bytes(512 * 1024 * 1024), "512 MiB");
        assert_eq!(bytes(718_000_000), "684.7 MiB");
        assert_eq!(bytes(7_408_000_000), "6.9 GiB");
        // A value that rounds up to 1024 moves to the next unit.
        assert_eq!(bytes(1024 * 1024 - 1), "1 MiB");
        assert_eq!(bytes(u64::MAX), "16384 PiB");
    }

    #[test]
    fn rate_is_bytes_per_second() {
        assert_eq!(rate(50_541_363), "48.2 MiB/s");
    }

    #[test]
    fn durations_follow_the_style_guide() {
        let ms = Duration::from_millis;
        assert_eq!(duration(ms(0)), "0ms");
        assert_eq!(duration(ms(9)), "9ms");
        assert_eq!(duration(ms(212)), "212ms");
        assert_eq!(duration(ms(999)), "999ms");
        assert_eq!(duration(ms(1000)), "1.0s");
        assert_eq!(duration(ms(4123)), "4.1s");
        assert_eq!(duration(ms(14_250)), "14.3s");
        assert_eq!(duration(ms(59_940)), "59.9s");
        assert_eq!(duration(ms(59_960)), "1m 0s");
        assert_eq!(duration(ms(112_000)), "1m 52s");
        assert_eq!(duration(ms(3_840_000)), "1h 4m");
    }
}
