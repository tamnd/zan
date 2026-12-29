//! `zan doctor`: check the install, the toolchains, the store, the project
//! and the system, and print a fix for each problem.
//!
//! The command does not change anything. The link probe writes two small
//! files in the `tmp/` directory of the store and deletes them again. Only
//! `--network` makes network requests.
//!
//! Each check gives one line with a status: `✓` (ok), `!` (a warning) or
//! `✗` (a problem). The command exits with 1 if one check has a problem.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde_json::{Value, json};
use zan_cli::args::{DoctorArgs, GlobalArgs};
use zan_errors::{Code, Exit};
use zan_output::path::display_path;
use zan_output::{Event, Mode, format};
use zan_store::Store;
use zan_toolchain::Settings;

use crate::Output;
use crate::toolchain::Context;

mod hosts;
mod install;
mod paths;
mod report;
mod store;
mod system;

/// The status of one check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    /// Nothing to do.
    Ok,
    /// zan works, but something is slow, old or not set up.
    Warn,
    /// Something does not work.
    Fail,
}

impl Status {
    /// The symbol at the start of the line. Without UTF-8 the symbols are
    /// words.
    fn symbol(self, utf8: bool) -> &'static str {
        match (self, utf8) {
            (Self::Ok, true) => "✓",
            (Self::Warn, true) => "!",
            (Self::Fail, true) => "✗",
            (Self::Ok, false) => "ok  ",
            (Self::Warn, false) => "warn",
            (Self::Fail, false) => "FAIL",
        }
    }

    /// The name in JSON.
    fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }
}

/// The result of one check.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Check {
    /// The area, for example `PATH` or `store`.
    area: &'static str,
    /// The name of the check in the area, for example `proxies`.
    name: &'static str,
    status: Status,
    /// What zan found, in one line.
    detail: String,
    /// The command or the change that fixes the problem.
    fix: Option<String>,
    /// The error code of the problem, if it has one.
    code: Option<Code>,
    /// A field that is only in the JSON.
    extra: Option<(&'static str, Value)>,
}

impl Check {
    fn new(status: Status, area: &'static str, name: &'static str, detail: String) -> Self {
        Self {
            area,
            name,
            status,
            detail,
            fix: None,
            code: None,
            extra: None,
        }
    }

    fn ok(area: &'static str, check: &'static str, detail: impl Into<String>) -> Self {
        Self::new(Status::Ok, area, check, detail.into())
    }

    fn warn(area: &'static str, check: &'static str, detail: impl Into<String>) -> Self {
        Self::new(Status::Warn, area, check, detail.into())
    }

    fn fail(area: &'static str, check: &'static str, detail: impl Into<String>) -> Self {
        Self::new(Status::Fail, area, check, detail.into())
    }

    fn fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = Some(fix.into());
        self
    }

    fn code(mut self, code: Code) -> Self {
        self.code = Some(code);
        self
    }

    fn extra(mut self, name: &'static str, value: Value) -> Self {
        self.extra = Some((name, value));
        self
    }

    fn to_json(&self) -> Value {
        let mut data = json!({
            "area": self.area.to_lowercase().replace(' ', "-"),
            "check": self.name,
            "status": self.status.as_str(),
            "detail": self.detail,
            "fix": self.fix,
            "code": self.code.map(Code::as_str),
        });
        if let Some((name, value)) = &self.extra {
            data[*name] = value.clone();
        }
        data
    }
}

/// What the checks share: the paths of zan, the store and the settings.
struct Doctor<'a> {
    args: &'a DoctorArgs,
    global: &'a GlobalArgs,
    /// The home directory of the user.
    home: Option<PathBuf>,
    /// The running zan.
    exe: Option<PathBuf>,
    /// The install receipt.
    receipt: Option<zan_self::Receipt>,
    /// The directory of zan and its proxies: the one in the receipt, else
    /// the directory of the running zan.
    bin: Option<PathBuf>,
    /// The directories in `PATH`, in order.
    path: Vec<PathBuf>,
    cx: Option<Context>,
    settings: Option<Settings>,
    /// The store, if it exists and zan can read it.
    store: Option<Store>,
    checks: Vec<Check>,
}

impl<'a> Doctor<'a> {
    fn new(args: &'a DoctorArgs, global: &'a GlobalArgs) -> Self {
        let exe = std::env::current_exe().ok();
        let zan_home = zan_self::zan_home(env).ok();
        let mut checks = Vec::new();
        let receipt = match zan_home.as_ref().map(|h| h.join(zan_self::RECEIPT)) {
            Some(file) => zan_self::Receipt::load(&file).unwrap_or_else(|e| {
                checks.push(
                    Check::fail("install", "receipt", e.to_string()).fix(format!(
                        "install zan again with the installer to write a new {}",
                        file.display()
                    )),
                );
                None
            }),
            None => None,
        };
        let bin = receipt
            .as_ref()
            .map(|r| r.install_dir.clone())
            .or_else(|| exe.as_deref().and_then(Path::parent).map(Path::to_path_buf));
        let path = env("PATH").map_or_else(Vec::new, |p| std::env::split_paths(&p).collect());
        let cx = Context::new(global)
            .map_err(|e| checks.push(Check::fail("install", "directories", e.message())))
            .ok();
        let settings = cx.as_ref().and_then(|cx| {
            Settings::load(&cx.dirs)
                .map_err(|e| {
                    let message = e.to_diagnostic().message().to_owned();
                    checks.push(Check::fail("toolchains", "settings", message));
                })
                .ok()
        });
        let store = cx.as_ref().and_then(|cx| {
            Store::open_existing(&cx.dirs.cache)
                .map_err(|e| {
                    let diagnostic = e.to_diagnostic();
                    let fix = if matches!(e, zan_store::Error::TooNew { .. }) {
                        "`zan self update`, or set ZAN_CACHE_DIR to a new directory".to_owned()
                    } else {
                        format!(
                            "move {} away, or set ZAN_CACHE_DIR to a new directory",
                            cx.dirs.cache.display()
                        )
                    };
                    checks.push(
                        Check::fail("store", "open", diagnostic.message())
                            .fix(fix)
                            .code(diagnostic.code()),
                    );
                })
                .ok()
                .flatten()
        });
        Self {
            args,
            global,
            home: home(),
            exe,
            receipt,
            bin,
            path,
            cx,
            settings,
            store,
            checks,
        }
    }

    fn push(&mut self, check: Check) {
        self.checks.push(check);
    }

    /// Show a path with `~` for the home directory.
    fn show(&self, path: &Path) -> String {
        display_path(path, None, self.home.as_deref())
    }

    /// The first file named `name` in `PATH`, with `.exe` on Windows.
    fn which(&self, name: &str) -> Option<PathBuf> {
        let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
        self.path
            .iter()
            .map(|dir| dir.join(&file))
            .find(|path| path.is_file())
    }

    /// The position of the directory of zan in `PATH`.
    fn bin_on_path(&self) -> Option<usize> {
        let bin = self.bin.as_deref()?;
        self.path.iter().position(|dir| same_dir(dir, bin))
    }

    /// Tell if `path` is the running zan or one of its proxies.
    fn is_zan(&self, path: &Path) -> bool {
        self.exe
            .as_deref()
            .is_some_and(|exe| zan_self::same_file(path, exe))
            || self
                .bin
                .as_deref()
                .zip(path.parent())
                .is_some_and(|(bin, dir)| same_dir(bin, dir))
    }

    /// The header line, for example `zan 0.4.0 (installer, ~/.local/bin/zan)`.
    fn header(&self) -> String {
        let method = match (&self.receipt, self.exe.as_deref()) {
            (Some(_), _) => "installer".to_owned(),
            (None, Some(exe)) => zan_self::Manager::detect(exe)
                .map_or("no receipt", zan_self::Manager::name)
                .replace('`', ""),
            (None, None) => "no receipt".to_owned(),
        };
        let exe = self
            .exe
            .as_deref()
            .map_or_else(|| "unknown path".to_owned(), |exe| self.show(exe));
        format!("zan {} ({method}, {exe})", crate::VERSION)
    }

    fn problems(&self) -> (u64, u64) {
        let count = |status| {
            let n = self.checks.iter().filter(|c| c.status == status).count();
            u64::try_from(n).unwrap_or(u64::MAX)
        };
        (count(Status::Fail), count(Status::Warn))
    }

    /// The last line, for example `1 problem, 2 warnings.`
    fn footer(&self) -> String {
        let (problems, warnings) = self.problems();
        let mut line = format!(
            "{}, {}.",
            format::count(problems, "problem", "problems"),
            format::count(warnings, "warning", "warnings")
        );
        if !self.args.network {
            line.push_str(" Network checks skipped; run `zan doctor --network` to include them.");
        }
        line
    }

    /// The lines of the checks, with the fixes.
    fn lines(&self, utf8: bool) -> String {
        let mut text = String::new();
        for check in &self.checks {
            let symbol = check.status.symbol(utf8);
            let _ = writeln!(text, "  {symbol} {}: {}", check.area, check.detail);
            if let Some(fix) = &check.fix {
                let _ = writeln!(text, "      fix: {fix}");
            }
        }
        text
    }
}

/// `zan doctor`: run the checks and write the result.
pub(crate) fn run(args: &DoctorArgs, global: &GlobalArgs, out: &Output) -> ExitCode {
    let mut doctor = Doctor::new(args, global);
    install::install(&mut doctor);
    install::path(&mut doctor);
    install::elan(&mut doctor);
    let changed = store::toolchains(&mut doctor);
    store::store(&mut doctor, &changed);
    store::link_mode(&mut doctor);
    store::project(&mut doctor);
    build_gate(&mut doctor);
    system::system(&mut doctor);
    system::lock_timeout(&mut doctor);
    system::network(&mut doctor);
    hosts::reach(&mut doctor);
    system::windows(&mut doctor);
    system::editor(&mut doctor);
    install::completions(&mut doctor);
    doctor.checks.sort_by_key(|check| area_rank(check.area));

    let (problems, warnings) = doctor.problems();
    let exit = if problems == 0 {
        Exit::Success
    } else {
        Exit::Failure
    };
    let utf8 = is_utf8(env);
    if out.mode() == Mode::Json {
        let data: Vec<Value> = doctor.checks.iter().map(Check::to_json).collect();
        let mut event = Event::new("result", out.elapsed_ms())
            .field("ok", problems == 0)
            .field("exit_code", exit.code())
            .field("elapsed_ms", out.elapsed_ms())
            .field(
                "summary",
                json!({"problems": problems, "warnings": warnings, "network": args.network}),
            )
            .field("data", data);
        if args.report {
            event = event.field("report", report::markdown(&doctor, utf8));
        }
        out.event(&event);
    } else {
        let text = if args.report {
            report::markdown(&doctor, utf8)
        } else {
            format!(
                "{}\n{}{}\n",
                doctor.header(),
                doctor.lines(utf8),
                doctor.footer()
            )
        };
        let _ = io::stdout().lock().write_all(text.as_bytes());
    }
    exit.into()
}

/// A warning when `ZAN_BUILD_GATE=0` turns the build gate off. Then
/// `zan build` and `lake build` can compile Mathlib for hours.
fn build_gate(d: &mut Doctor<'_>) {
    if crate::gate::is_off() {
        d.push(
            Check::warn(
                "project",
                "build gate",
                "the build gate is off: the environment has ZAN_BUILD_GATE=0, so Lake can compile modules that should come from the cache",
            )
            .fix("Unset ZAN_BUILD_GATE to turn the build gate on again"),
        );
    }
}

/// The areas in the order of the output.
const AREAS: [&str; 12] = [
    "install",
    "PATH",
    "elan",
    "toolchains",
    "store",
    "link mode",
    "project",
    "system",
    "network",
    "Windows",
    "editor",
    "completions",
];

fn area_rank(area: &str) -> usize {
    AREAS.iter().position(|a| *a == area).unwrap_or(AREAS.len())
}

fn env(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

/// The home directory of the user.
fn home() -> Option<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    env(var).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// Tell if two paths name the same directory.
fn same_dir(a: &Path, b: &Path) -> bool {
    a == b
        || match (a.canonicalize(), b.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
}

/// Tell if the terminal takes UTF-8. Windows consoles do. On other systems
/// the first set variable of `LC_ALL`, `LC_CTYPE` and `LANG` must name
/// UTF-8.
pub(crate) fn is_utf8(lookup: impl Fn(&str) -> Option<OsString>) -> bool {
    if cfg!(windows) {
        return true;
    }
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .into_iter()
        .filter_map(lookup)
        .find(|value| !value.is_empty())
        .is_some_and(|value| {
            let value = value.to_string_lossy().to_ascii_lowercase();
            value.contains("utf-8") || value.contains("utf8")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            vars.iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    #[cfg(not(windows))]
    fn the_locale_selects_the_symbols() {
        assert!(is_utf8(lookup(&[("LANG", "en_US.UTF-8")])));
        assert!(is_utf8(lookup(&[("LC_ALL", "C.utf8"), ("LANG", "C")])));
        assert!(!is_utf8(lookup(&[
            ("LC_ALL", "C"),
            ("LANG", "en_US.UTF-8")
        ])));
        assert!(is_utf8(lookup(&[("LC_ALL", ""), ("LANG", "en_US.UTF-8")])));
        assert!(!is_utf8(lookup(&[])));
    }

    #[test]
    #[cfg(windows)]
    fn windows_ignores_the_locale() {
        assert!(is_utf8(lookup(&[("LANG", "C")])));
        assert!(is_utf8(lookup(&[])));
    }

    #[test]
    fn symbols_and_words() {
        assert_eq!(Status::Ok.symbol(true), "✓");
        assert_eq!(Status::Warn.symbol(true), "!");
        assert_eq!(Status::Fail.symbol(true), "✗");
        assert_eq!(Status::Ok.symbol(false).trim(), "ok");
        assert_eq!(Status::Warn.symbol(false), "warn");
        assert_eq!(Status::Fail.symbol(false), "FAIL");
    }

    #[test]
    fn a_check_in_json() {
        let check = Check::fail("PATH", "proxies", "lake comes first")
            .fix("move it")
            .code(Code::PathShadowed);
        assert_eq!(
            check.to_json(),
            json!({
                "area": "path",
                "check": "proxies",
                "status": "fail",
                "detail": "lake comes first",
                "fix": "move it",
                "code": "Z0511",
            })
        );
        assert_eq!(
            Check::ok("store", "tag", "ok").to_json()["fix"],
            Value::Null
        );
    }
}
