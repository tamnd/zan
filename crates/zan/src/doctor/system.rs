//! The checks of the system, the network settings, Windows and the editor.

use std::fs;
use std::path::{Path, PathBuf};

use zan_output::format;

use super::{Check, Doctor, env, paths};

/// Mathlib maps about 56,000 memory areas when it loads (B §15).
const MATHLIB_MAPS: u64 = 56_000;

/// A `vm.max_map_count` less than this is a warning: Mathlib uses more than
/// 80% of it.
const LOW_MAPS: u64 = 70_000;

/// Less inotify watches than this is a warning: the editor and `--watch`
/// cannot watch a large project.
const LOW_WATCHES: u64 = 65_536;

/// A file limit less than this is a warning. macOS gives 256 by default and
/// works with it.
const LOW_FILES: u64 = if cfg!(target_os = "macos") { 256 } else { 1024 };

/// A value of `ZAN_LOCK_TIMEOUT` that zan cannot read. zan then waits for
/// the default time.
pub(super) fn lock_timeout(d: &mut Doctor<'_>) {
    let Some(value) = env(zan_fs::TIMEOUT_VAR).filter(|v| !v.is_empty()) else {
        return;
    };
    if zan_fs::parse_timeout(&value).is_none() {
        d.push(
            Check::warn(
                "system",
                "lock timeout",
                format!(
                    "{}={} is not a time, so zan waits 10 minutes for a lock",
                    zan_fs::TIMEOUT_VAR,
                    value.to_string_lossy()
                ),
            )
            .fix("give seconds, or a number with s, m or h, for example `ZAN_LOCK_TIMEOUT=30m`"),
        );
    }
}

/// The CPUs, the memory, the file limit and the Linux kernel settings.
pub(super) fn system(d: &mut Doctor<'_>) {
    let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let mut parts = vec![format::count(
        u64::try_from(cpus).unwrap_or(u64::MAX),
        "CPU",
        "CPUs",
    )];
    let meminfo = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    if let Some(memory) = meminfo_bytes(&meminfo, "MemTotal") {
        parts.push(format!("{} memory", format::bytes(memory)));
    }
    if let Some(swap) = meminfo_bytes(&meminfo, "SwapTotal") {
        parts.push(format!("{} swap", format::bytes(swap)));
    }
    if let Some(files) = file_limit() {
        if files < LOW_FILES {
            d.push(
                Check::warn(
                    "system",
                    "files",
                    format!("the file limit is {files}; zan and Lake open many files at once"),
                )
                .fix("add `ulimit -n 4096` to your shell profile"),
            );
        } else {
            parts.push(format!("file limit {}", format::thousands(files)));
        }
    }
    d.push(Check::ok("system", "resources", parts.join(", ")));
    if let Some(check) = sysctl("/proc/sys/vm/max_map_count").map(max_map_count) {
        d.push(check);
    }
    if let Some(watches) = sysctl("/proc/sys/fs/inotify/max_user_watches")
        && watches < LOW_WATCHES
    {
        d.push(
            Check::warn(
                "system",
                "inotify",
                format!("fs.inotify.max_user_watches is {watches}; editors cannot watch a large project"),
            )
            .fix("`sudo sysctl -w fs.inotify.max_user_watches=524288` (and add it to /etc/sysctl.d/)"),
        );
    }
}

/// The check of `vm.max_map_count`.
fn max_map_count(count: u64) -> Check {
    let detail = format!(
        "vm.max_map_count is {}; Mathlib uses about {}",
        format::thousands(count),
        format::thousands(MATHLIB_MAPS)
    );
    let fix = "`sudo sysctl -w vm.max_map_count=262144` (and add it to /etc/sysctl.d/)";
    if count < MATHLIB_MAPS {
        Check::fail("system", "max_map_count", detail).fix(fix)
    } else if count < LOW_MAPS {
        Check::warn("system", "max_map_count", detail).fix(fix)
    } else {
        Check::ok(
            "system",
            "max_map_count",
            format!("vm.max_map_count is {}", format::thousands(count)),
        )
    }
}

/// A number in a file of `/proc/sys`.
fn sysctl(path: &str) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// A size in bytes from `/proc/meminfo`, where the line is `MemTotal: 16 kB`.
fn meminfo_bytes(text: &str, key: &str) -> Option<u64> {
    let line = text.lines().find(|l| {
        l.strip_prefix(key)
            .is_some_and(|rest| rest.starts_with(':'))
    })?;
    let kib: u64 = line[key.len() + 1..]
        .trim()
        .trim_end_matches("kB")
        .trim()
        .parse()
        .ok()?;
    kib.checked_mul(1024)
}

/// The soft limit of open files.
#[cfg(unix)]
#[allow(
    clippy::useless_conversion,
    reason = "rlim_t is not u64 on all systems"
)]
fn file_limit() -> Option<u64> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    #[allow(unsafe_code, reason = "libc has no safe wrapper for getrlimit")]
    // SAFETY: `limit` is a valid `rlimit` that the call writes.
    let status = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) };
    if status != 0 {
        return None;
    }
    Some(u64::from(limit.rlim_cur))
}

/// Windows has no limit of open files that users change.
#[cfg(not(unix))]
fn file_limit() -> Option<u64> {
    None
}

/// The free bytes for the user on the disk of `path`.
#[cfg(unix)]
#[allow(
    clippy::useless_conversion,
    reason = "the types of the fields are not the same on all systems"
)]
pub(super) fn free_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    #[allow(unsafe_code, reason = "libc has no safe wrapper for statvfs")]
    // SAFETY: `path` ends with a NUL, and `stat` has room for the result,
    // which the call writes before `assume_init` reads it.
    let stat = unsafe {
        if libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) != 0 {
            return None;
        }
        stat.assume_init()
    };
    u64::from(stat.f_bavail).checked_mul(u64::from(stat.f_frsize))
}

/// zan does not read the free disk space on Windows yet.
#[cfg(not(unix))]
pub(super) fn free_bytes(_path: &Path) -> Option<u64> {
    None
}

/// The proxy variables and the CA bundle.
pub(super) fn network(d: &mut Doctor<'_>) {
    let proxies: Vec<&str> = [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
    ]
    .into_iter()
    .filter(|name| env(name).is_some_and(|v| !v.is_empty()))
    .collect();
    let mut parts = vec![if proxies.is_empty() {
        "no proxy variables".to_owned()
    } else {
        format!("proxy variables {}", proxies.join(", "))
    }];
    match crate::net::config(d.global) {
        Ok(config) => {
            for (upstream, url) in config.mirrors.iter() {
                parts.push(format!("{upstream} from the mirror {url}"));
            }
            match &config.cert_file {
                Some(file) if !file.is_file() => d.push(
                    Check::fail(
                        "network",
                        "ca",
                        format!("the CA bundle {} does not exist", d.show(file)),
                    )
                    .fix("set --cert, ZAN_CA_BUNDLE or SSL_CERT_FILE to a PEM file"),
                ),
                Some(file) => parts.push(format!("CA bundle {}", d.show(file))),
                None if config.native_tls => parts.push("the CA roots of the system".to_owned()),
                None => parts.push("the CA roots in zan".to_owned()),
            }
        }
        Err(e) => d.push(Check::fail("network", "settings", e.message())),
    }
    d.push(Check::ok("network", "settings", parts.join(", ")));
}

/// The path length, Developer Mode and Defender. zan only reads the settings.
pub(super) fn windows(d: &mut Doctor<'_>) {
    if !cfg!(windows) {
        return;
    }
    let long = reg_dword(
        r"HKLM\SYSTEM\CurrentControlSet\Control\FileSystem",
        "LongPathsEnabled",
    );
    if let Some(cx) = &d.cx {
        let check = path_length(&cx.cwd, long);
        d.push(check);
    }
    let developer = reg_dword(
        r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\AppModelUnlock",
        "AllowDevelopmentWithoutDevLicense",
    );
    d.push(if developer == Some(1) {
        Check::ok(
            "Windows",
            "developer mode",
            "Developer Mode is on, so zan can make symbolic links",
        )
    } else {
        Check::warn(
            "Windows",
            "developer mode",
            "Developer Mode is off, so zan needs admin rights for symbolic links",
        )
        .fix("turn on Developer Mode in Settings > System > For developers")
    });
    if let Some(cx) = &d.cx {
        // Defender writes this value. A policy value can be there without an
        // effect, so zan does not read the policy.
        let disabled = reg_dword(
            r"HKLM\SOFTWARE\Microsoft\Windows Defender\Real-Time Protection",
            "DisableRealtimeMonitoring",
        );
        let check = defender(&cx.dirs.cache, disabled);
        d.push(check);
    }
}

/// What the user can do about the scans of Defender. This is never a warning,
/// because zan does not measure the time of the scans. zan also never runs
/// the command and never changes a setting.
fn defender(store: &Path, disabled: Option<u32>) -> Check {
    let detail = if disabled == Some(1) {
        "the real-time protection of Defender is off, so it does not make installs slow".to_owned()
    } else {
        format!(
            "if Defender scans the store, installs can be slow; an admin can exclude the store with \
             `Add-MpPreference -ExclusionPath {}`, but Defender then does not check the toolchains \
             and packages in it; the `.lake` directory of a project is not in the store; \
             `zan cache get --needed` writes only the Mathlib files that the project imports, \
             so there is less to scan; a Dev Drive keeps the scans: if the store (`ZAN_CACHE_DIR`) \
             and the project are on a trusted Dev Drive and Defender is in performance mode, \
             Defender scans each file after zan writes it, not while zan writes it",
            powershell_quote(&store.display().to_string())
        )
    };
    Check::ok("Windows", "defender", detail)
}

/// `text` as a PowerShell string that has no variables in it. PowerShell also
/// ends such a string at a typographic single quote.
fn powershell_quote(text: &str) -> String {
    let mut quoted = String::from("'");
    for c in text.chars() {
        if matches!(c, '\'' | '\u{2018}'..='\u{201b}') {
            quoted.push(c);
        }
        quoted.push(c);
    }
    quoted.push('\'');
    quoted
}

/// The check of the path length for the project at the current directory.
fn path_length(cwd: &Path, setting: Option<u32>) -> Check {
    let Ok(root) = zan_toolchain::project_root(cwd) else {
        return paths::check(cwd, None, setting);
    };
    // `store::project` reports a manifest that zan cannot read.
    let manifest = fs::read(root.join(zan_manifest::DEFAULT_MANIFEST_FILE))
        .ok()
        .and_then(|bytes| zan_manifest::parse(&bytes).ok());
    let packages = root.join(
        manifest
            .as_ref()
            .and_then(|m| m.packages_dir.clone())
            .unwrap_or_else(|| format!("{}/packages", zan_manifest::DEFAULT_LAKE_DIR)),
    );
    let project = paths::Project {
        root: &root,
        packages: &packages,
        mathlib: manifest.is_none_or(|m| {
            m.packages
                .iter()
                .any(|p| p.name.to_string_unescaped() == "mathlib")
        }),
    };
    paths::check(cwd, Some(&project), setting)
}

/// A `REG_DWORD` value from `reg query`.
fn reg_dword(key: &str, value: &str) -> Option<u32> {
    let out = std::process::Command::new("reg")
        .args(["query", key, "/v", value])
        .output()
        .ok()?;
    parse_reg_dword(&String::from_utf8_lossy(&out.stdout), value)
}

/// Read `    LongPathsEnabled    REG_DWORD    0x1` in the output of
/// `reg query`.
fn parse_reg_dword(output: &str, value: &str) -> Option<u32> {
    output.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        if words.next()? != value || words.next()? != "REG_DWORD" {
            return None;
        }
        u32::from_str_radix(words.next()?.trim_start_matches("0x"), 16).ok()
    })
}

/// The extension for VS Code and the settings that bypass zan.
pub(super) fn editor(d: &mut Doctor<'_>) {
    let Some(home) = d.home.clone() else {
        return;
    };
    let Some(version) = extension_version(&home.join(".vscode").join("extensions")) else {
        return;
    };
    let file = vscode_settings(&home);
    let text = fs::read_to_string(&file).unwrap_or_default();
    let mut checks = Vec::new();
    if let Some(path) = setting(&text, "lean4.toolchainPath").filter(|p| !p.is_empty()) {
        checks.push(
            Check::warn(
                "editor",
                "toolchainPath",
                format!("lean4.toolchainPath is {path}, so VS Code does not use the toolchain of the project"),
            )
            .fix(format!("remove lean4.toolchainPath from {}", d.show(&file))),
        );
    }
    if let Some(path) = setting(&text, "lean4.lakePath").filter(|p| !p.is_empty())
        && !d.is_zan(Path::new(&path))
    {
        checks.push(
            Check::warn(
                "editor",
                "lakePath",
                format!("lean4.lakePath is {path}, which is not the lake of zan"),
            )
            .fix(format!("remove lean4.lakePath from {}", d.show(&file))),
        );
    }
    d.push(Check::ok(
        "editor",
        "vscode-lean4",
        format!("vscode-lean4 {version} is installed"),
    ));
    d.checks.extend(checks);
}

/// The newest version of `leanprover.lean4` in the extension directory.
fn extension_version(dir: &Path) -> Option<String> {
    fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.strip_prefix("leanprover.lean4-").map(str::to_owned)
        })
        .max_by_key(|v| {
            v.split(['.', '-'])
                .map(|n| n.parse::<u64>().unwrap_or(0))
                .collect::<Vec<_>>()
        })
}

/// The user settings of VS Code.
fn vscode_settings(home: &Path) -> PathBuf {
    let base = if cfg!(windows) {
        env("APPDATA").map_or_else(|| home.join("AppData").join("Roaming"), PathBuf::from)
    } else if cfg!(target_os = "macos") {
        home.join("Library").join("Application Support")
    } else {
        env("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home.join(".config"))
    };
    base.join("Code").join("User").join("settings.json")
}

/// The string value of `key` in a VS Code settings file. The file can have
/// comments, so zan does not parse all of it.
fn setting(text: &str, key: &str) -> Option<String> {
    let quoted = format!("\"{key}\"");
    let start = text.find(&quoted)? + quoted.len();
    let rest = text[start..].trim_start().strip_prefix(':')?.trim_start();
    serde_json::Deserializer::from_str(rest)
        .into_iter::<String>()
        .next()?
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor::Status;

    #[test]
    fn meminfo_sizes() {
        let text = "MemTotal:       16303960 kB\nMemFree: 1 kB\nSwapTotal:             0 kB\n";
        assert_eq!(meminfo_bytes(text, "MemTotal"), Some(16_303_960 * 1024));
        assert_eq!(meminfo_bytes(text, "SwapTotal"), Some(0));
        assert_eq!(meminfo_bytes(text, "Mem"), None);
        assert_eq!(meminfo_bytes("", "MemTotal"), None);
    }

    #[test]
    fn map_count_limits() {
        assert_eq!(max_map_count(65_530).status, Status::Warn);
        assert_eq!(max_map_count(50_000).status, Status::Fail);
        assert_eq!(max_map_count(262_144).status, Status::Ok);
        assert!(max_map_count(65_530).detail.contains("65,530"));
    }

    #[test]
    fn reg_query_output() {
        let out = "\r\nHKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Control\\FileSystem\r\n    LongPathsEnabled    REG_DWORD    0x1\r\n\r\n";
        assert_eq!(parse_reg_dword(out, "LongPathsEnabled"), Some(1));
        assert_eq!(parse_reg_dword(out, "Other"), None);
        assert_eq!(parse_reg_dword("", "LongPathsEnabled"), None);
    }

    #[test]
    fn defender_is_never_a_warning() {
        let store = Path::new("C:/Users/O'Neil/zan");
        let off = defender(store, Some(1));
        assert_eq!(off.status, Status::Ok);
        assert!(!off.detail.contains("Add-MpPreference"), "{}", off.detail);
        for disabled in [Some(0), None] {
            let check = defender(store, disabled);
            assert_eq!(check.status, Status::Ok);
            assert!(
                check.detail.contains(
                    "with `Add-MpPreference -ExclusionPath 'C:/Users/O''Neil/zan'`, \
                     but Defender then does not check the toolchains and packages in it"
                ),
                "{}",
                check.detail
            );
            assert!(
                check
                    .detail
                    .contains("`zan cache get --needed` writes only"),
                "{}",
                check.detail
            );
            assert!(
                check.detail.contains("on a trusted Dev Drive"),
                "{}",
                check.detail
            );
        }
    }

    #[test]
    fn a_powershell_string_doubles_each_quote() {
        assert_eq!(powershell_quote(r"C:\zan $HOME"), r"'C:\zan $HOME'");
        assert_eq!(powershell_quote("a'b\u{2019}c"), "'a''b\u{2019}\u{2019}c'");
    }

    #[test]
    fn settings_of_vs_code() {
        let text = r#"{
            // a comment
            "lean4.toolchainPath": "/opt/lean",
            "lean4.lakePath" : "C:\\zan\\lake.exe"
        }"#;
        assert_eq!(
            setting(text, "lean4.toolchainPath").as_deref(),
            Some("/opt/lean")
        );
        assert_eq!(
            setting(text, "lean4.lakePath").as_deref(),
            Some(r"C:\zan\lake.exe")
        );
        assert_eq!(setting(text, "lean4.serverEnv"), None);
    }

    #[test]
    fn the_newest_extension() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "leanprover.lean4-0.0.9",
            "leanprover.lean4-0.0.10",
            "other.ext-1.0.0",
        ] {
            fs::create_dir(dir.path().join(name)).unwrap();
        }
        assert_eq!(extension_version(dir.path()).as_deref(), Some("0.0.10"));
        assert_eq!(extension_version(&dir.path().join("none")), None);
    }
}
