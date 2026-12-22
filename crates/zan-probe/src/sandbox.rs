//! `LAKE_SANDBOX`: the user asks that lakefile code runs only in a sandbox.
//!
//! From v4.38, Lake can run a command in a sandbox (bubblewrap on Linux,
//! `sandbox-exec` on macOS). `LAKE_SANDBOX=1` turns it on for each command,
//! and `LAKE_INADVISABLY_NO_SANDBOX=1` turns it off again. zan has no
//! sandbox. So when the user asks for one, zan does not run the code of a
//! `lakefile.lean`, and it tells the user the Lake command that does the
//! same work in the sandbox.
//!
//! zan reads the two variables as Lake does (`Lake/Config/Env.lean`): only
//! the text `1` turns a variable on. An empty value, `0` and `true` leave it
//! off. With both variables on, there is no sandbox.
//!
//! A `lakefile.toml` has no code, so zan reads it with `LAKE_SANDBOX=1` too.
//! An output from the cache is also fine: zan runs nothing for it.

use std::ffi::OsStr;
use std::path::Path;

use crate::{Error, Toolchain};

/// The variable that asks Lake to run each command in a sandbox.
pub const LAKE_SANDBOX: &str = "LAKE_SANDBOX";

/// The variable that turns the sandbox off again. It wins over
/// [`LAKE_SANDBOX`].
pub const LAKE_INADVISABLY_NO_SANDBOX: &str = "LAKE_INADVISABLY_NO_SANDBOX";

/// Whether the user asks that lakefile code runs only in a sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SandboxAsk {
    /// No sandbox is asked for. zan runs the lakefile.
    #[default]
    Off,
    /// `LAKE_SANDBOX=1`, and `LAKE_INADVISABLY_NO_SANDBOX` is not `1`. zan
    /// does not run lakefile code.
    On,
}

impl SandboxAsk {
    /// Read the two variables from the environment of this process.
    pub fn from_env() -> Self {
        Self::from_vars(
            std::env::var_os(LAKE_SANDBOX).as_deref(),
            std::env::var_os(LAKE_INADVISABLY_NO_SANDBOX).as_deref(),
        )
    }

    /// Read the values of `LAKE_SANDBOX` and
    /// `LAKE_INADVISABLY_NO_SANDBOX`, with the rules of Lake.
    ///
    /// ```
    /// use std::ffi::OsStr;
    /// use zan_probe::SandboxAsk;
    ///
    /// let one = Some(OsStr::new("1"));
    /// assert_eq!(SandboxAsk::from_vars(one, None), SandboxAsk::On);
    /// assert_eq!(SandboxAsk::from_vars(Some(OsStr::new("true")), None), SandboxAsk::Off);
    /// assert_eq!(SandboxAsk::from_vars(one, one), SandboxAsk::Off);
    /// ```
    pub fn from_vars(sandbox: Option<&OsStr>, no_sandbox: Option<&OsStr>) -> Self {
        let on = |value: Option<&OsStr>| value == Some(OsStr::new("1"));
        if on(sandbox) && !on(no_sandbox) {
            SandboxAsk::On
        } else {
            SandboxAsk::Off
        }
    }
}

/// `true` if the Lake of `toolchain` has `--sandbox`. Lake has it from
/// v4.38. An older Lake fails on `lake --sandbox` and ignores
/// `LAKE_SANDBOX`.
///
/// zan looks for the module `Lake.CLI.Sandbox` in the toolchain, so this
/// runs no program.
pub fn lake_has_sandbox(toolchain: &Toolchain) -> bool {
    toolchain
        .dir()
        .join("lib/lean/Lake/CLI/Sandbox.olean")
        .is_file()
}

/// The lakefile code that zan is about to run outside a sandbox.
#[derive(Debug, Clone, Copy)]
pub struct Unsandboxed<'a> {
    /// The package, as the error names it, for example `mathlib` or
    /// `lakefile.lean`. Empty if the caller puts the name before the
    /// message.
    pub package: &'a str,
    /// The directory where the user runs the Lake command: the workspace
    /// root.
    pub dir: &'a Path,
    /// The Lake command that does the same work, for example `update` for
    /// `zan update`. Empty if no one command does it.
    pub command: &'a str,
}

/// Stop if the user asks for a sandbox. zan has none, so it must not run
/// the code in `run`.
///
/// The error is [`Error::Sandbox`]. Its hints give the Lake command that
/// runs the code in a sandbox, or say that the Lake of `toolchain` has no
/// sandbox.
pub fn check_unsandboxed(
    ask: SandboxAsk,
    toolchain: &Toolchain,
    run: &Unsandboxed<'_>,
) -> Result<(), Error> {
    match ask {
        SandboxAsk::Off => Ok(()),
        SandboxAsk::On => Err(Error::Sandbox {
            package: run.package.to_owned(),
            dir: run.dir.to_path_buf(),
            command: run.command.to_owned(),
            lake_has_sandbox: lake_has_sandbox(toolchain),
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use zan_errors::Code;

    use super::*;

    #[test]
    fn only_the_text_one_turns_a_variable_on() {
        let v = |s: &'static str| Some(OsStr::new(s));
        let table = [
            (None, None, SandboxAsk::Off),
            (v(""), None, SandboxAsk::Off),
            (v("0"), None, SandboxAsk::Off),
            (v("true"), None, SandboxAsk::Off),
            (v("yes"), None, SandboxAsk::Off),
            (v(" 1"), None, SandboxAsk::Off),
            (v("1"), None, SandboxAsk::On),
            (v("1"), v(""), SandboxAsk::On),
            (v("1"), v("0"), SandboxAsk::On),
            (v("1"), v("true"), SandboxAsk::On),
            (v("1"), v("1"), SandboxAsk::Off),
            (None, v("1"), SandboxAsk::Off),
        ];
        for (sandbox, no_sandbox, want) in table {
            assert_eq!(
                SandboxAsk::from_vars(sandbox, no_sandbox),
                want,
                "LAKE_SANDBOX={sandbox:?} LAKE_INADVISABLY_NO_SANDBOX={no_sandbox:?}"
            );
        }
    }

    fn toolchain(sandbox: bool) -> (tempfile::TempDir, Toolchain) {
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("lib/lean/Lake/CLI");
        std::fs::create_dir_all(&cli).unwrap();
        if sandbox {
            std::fs::write(cli.join("Sandbox.olean"), b"olean").unwrap();
        }
        let toolchain = Toolchain::with_githash(dir.path(), "abc");
        (dir, toolchain)
    }

    fn mathlib_update() -> Unsandboxed<'static> {
        Unsandboxed {
            package: "mathlib",
            dir: Path::new("/work/proj"),
            command: "update",
        }
    }

    #[test]
    fn the_sandbox_module_tells_the_lake_version() {
        assert!(lake_has_sandbox(&toolchain(true).1));
        assert!(!lake_has_sandbox(&toolchain(false).1));
    }

    #[test]
    fn off_runs_the_lakefile() {
        let (_dir, toolchain) = toolchain(true);
        assert!(check_unsandboxed(SandboxAsk::Off, &toolchain, &mathlib_update()).is_ok());
    }

    #[test]
    fn the_hint_gives_the_lake_command() {
        let (_dir, toolchain) = toolchain(true);
        let e = check_unsandboxed(SandboxAsk::On, &toolchain, &mathlib_update()).unwrap_err();
        assert_eq!(e.code(), Code::LakefileSandbox);
        assert_eq!(
            e.to_string(),
            "mathlib: LAKE_SANDBOX is set, and zan has no sandbox for the code of this lakefile"
        );
        let d = e.to_diagnostic();
        assert_eq!(d.code(), Code::LakefileSandbox);
        let dir = PathBuf::from("/work/proj");
        assert_eq!(
            d.hints(),
            [
                format!(
                    "Lake can run the lakefile in a sandbox: run `lake --sandbox update` in {}",
                    dir.display()
                ),
                "If you trust this lakefile, set LAKE_INADVISABLY_NO_SANDBOX=1".to_owned(),
            ]
        );
    }

    #[test]
    fn an_old_lake_gets_no_sandbox_command() {
        let (_dir, toolchain) = toolchain(false);
        let e = check_unsandboxed(SandboxAsk::On, &toolchain, &mathlib_update()).unwrap_err();
        let d = e.to_diagnostic();
        assert_eq!(
            d.hints(),
            [
                "The Lake of this toolchain has no sandbox. Lake has one from v4.38",
                "If you trust this lakefile, set LAKE_INADVISABLY_NO_SANDBOX=1",
            ]
        );
        assert!(!d.hints().iter().any(|h| h.contains("--sandbox")));
        let run = Unsandboxed {
            package: "",
            ..mathlib_update()
        };
        assert_eq!(
            check_unsandboxed(SandboxAsk::On, &toolchain, &run)
                .unwrap_err()
                .to_string(),
            "LAKE_SANDBOX is set, and zan has no sandbox for the code of this lakefile"
        );
    }

    #[test]
    fn with_no_command_the_hint_names_the_flag() {
        let (_dir, toolchain) = toolchain(true);
        let run = Unsandboxed {
            command: "",
            ..mathlib_update()
        };
        let d = check_unsandboxed(SandboxAsk::On, &toolchain, &run)
            .unwrap_err()
            .to_diagnostic();
        assert_eq!(
            d.hints()[0],
            "Lake can run the lakefile in a sandbox: give `--sandbox` to the Lake command"
        );
    }
}
