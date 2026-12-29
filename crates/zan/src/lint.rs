//! `zan lint [ARGS]...` and `zan check [ARGS]...`: check the build with the
//! build gate, then run `lake lint` or `lake check` with the same arguments.
//! The output and the exit code are those of Lake.
//!
//! `lake lint` builds the lint driver if it is an executable. From v4.31.0
//! on, Lake also has linters of its own, for `builtinLint = true` in the
//! lakefile or for a flag such as `--builtin-lint`. They build the modules
//! that they check: the ones on the command line, or the roots of the
//! default targets.
//!
//! `lake check` builds the default targets in a sandbox, because the
//! project can be bad on purpose. A `lakefile.lean` is a program, so zan
//! must not run it outside that sandbox. zan thus plans this build only
//! with the outputs of the probe that an earlier command saved.

use std::path::Path;
use std::process::ExitCode;

use serde_json::json;
use zan_cli::args::{GlobalArgs, LakeArgs};
use zan_errors::Diagnostic;

use crate::Output;
use crate::drivers::LintTargets;
use crate::gate::{Allow, Command, KNOWN_FLAGS, KNOWN_WITH_VALUE};
use crate::plan::Lakefiles;

/// The command of Lake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tool {
    Lint,
    Check,
}

impl Tool {
    fn name(self) -> &'static str {
        match self {
            Tool::Lint => "lint",
            Tool::Check => "check",
        }
    }
}

/// What Lake builds for the arguments of the command.
#[derive(Debug, PartialEq, Eq)]
enum Build {
    /// Nothing, for example with `--help`.
    Nothing,
    /// zan cannot tell, because of this flag.
    Unknown(String),
    /// `lake lint` with these settings.
    Lint(Lint),
    /// The default targets.
    Defaults,
}

/// The arguments of `lake lint` that change what it builds.
#[derive(Debug, Default, PartialEq, Eq)]
struct Lint {
    /// A flag turns the linters of Lake on.
    builtin: bool,
    /// The flags leave the lint driver out.
    no_driver: bool,
    /// The modules for the linters of Lake.
    modules: Vec<String>,
    /// The modules of `--checks`.
    checks: Vec<String>,
}

/// Read `words`, the arguments of `tool` for Lake, as `lakeOption` in
/// `src/lake/Lake/CLI/Main.lean` does.
fn build_of(tool: Tool, words: &[String]) -> Build {
    let mut lint = Lint::default();
    let mut words = words.iter();
    while let Some(word) = words.next() {
        let (flag, value) = match word.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value)),
            _ => (word.as_str(), None),
        };
        match (tool, flag) {
            // The rest is for the lint driver.
            (_, "--") => break,
            // With an export, Lake reads that and builds nothing.
            (_, "-h" | "--help") | (Tool::Check, "--from-export") => return Build::Nothing,
            (_, "--json" | "--text" | "-J")
            | (Tool::Check, "--paranoid" | "--inadvisably-no-sandbox") => {}
            (_, f) if KNOWN_FLAGS.contains(&f) => {}
            (_, f) if KNOWN_WITH_VALUE.contains(&f) => {
                if value.is_none() {
                    words.next();
                }
            }
            (Tool::Lint, "--builtin-lint" | "--record-exceptions") => lint.builtin = true,
            (Tool::Lint, "--builtin-only" | "--code-quality") => {
                lint.builtin = true;
                lint.no_driver = true;
            }
            (Tool::Lint, "--linters" | "--lint-only") => {
                lint.builtin = true;
                if value.is_none() {
                    words.next();
                }
            }
            (Tool::Lint, "--checks") => {
                lint.builtin = true;
                lint.no_driver = true;
                let given = value.or_else(|| words.next().map(String::as_str));
                let names = given.unwrap_or_default().split(',').map(str::trim);
                let names = names.filter(|name| !name.is_empty());
                lint.checks.extend(names.map(str::to_owned));
            }
            (_, f) if f.len() > 1 && f.starts_with('-') => return Build::Unknown(f.to_owned()),
            (Tool::Lint, _) => lint.modules.push(word.clone()),
            // `lake check` takes no names, and says so.
            (Tool::Check, _) => return Build::Nothing,
        }
    }
    match tool {
        Tool::Lint => Build::Lint(lint),
        Tool::Check => Build::Defaults,
    }
}

/// The arguments of `lake`. zan has some options of Lake too, and takes
/// them if they come first. Lake gets them back.
fn lake_words<'a>(tool: Tool, args: &'a [String], global: &GlobalArgs) -> Vec<&'a str> {
    let mut words = vec![tool.name()];
    if global.verbose > 0 {
        words.push("-v");
    }
    if global.quiet > 0 {
        words.push("-q");
    }
    if tool == Tool::Check && global.json {
        words.push("--json");
    }
    words.extend(args.iter().map(String::as_str));
    words
}

/// `zan lint` or `zan check`.
pub(crate) fn run(tool: Tool, args: &LakeArgs, global: &GlobalArgs, out: &Output) -> ExitCode {
    // The report of `lake check --json` is one JSON value. It must be all
    // of stdout, so the messages of zan are text on stderr.
    let text = (tool == Tool::Check && global.json).then(|| {
        let mut global = global.clone();
        global.json = false;
        Output::new(&global)
    });
    let out = text.as_ref().unwrap_or(out);
    run_checked(tool, args, global, out).unwrap_or_else(|diagnostic| out.finish(Err(diagnostic)))
}

fn run_checked(
    tool: Tool,
    args: &LakeArgs,
    global: &GlobalArgs,
    out: &Output,
) -> Result<ExitCode, Diagnostic> {
    let root = crate::build::root(global)?;
    crate::build::hold(&root, global, &format!("`zan {}`", tool.name()))?;
    let allow = if crate::gate::is_off() {
        None
    } else {
        Some(Allow::load(args.allow_build.as_deref(), &root)?)
    };
    let mut check = || match &allow {
        Some(allow) => check(tool, &args.args, &root, (global, out), allow),
        None => Ok(()),
    };
    check()?;
    let words = lake_words(tool, &args.args, global);
    out.data(json!({ "lake": words }));
    // With `--json`, stdout has only JSON. `lake lint` writes text.
    let lake = if tool == Tool::Lint && global.json {
        crate::proxy::lake_checked_in
    } else {
        crate::proxy::lake_through_in
    };
    let status = lake(
        &root,
        global.toolchain.as_deref(),
        &words,
        crate::build::frozen_vars(global),
        global,
        &mut check,
    )?;
    Ok(crate::proxy::exit(status))
}

/// Plan what `tool` builds for `words` in the project in `root`, and check
/// it with the gate. If zan cannot plan it, zan warns and Lake runs.
fn check(
    tool: Tool,
    words: &[String],
    root: &Path,
    (global, out): (&GlobalArgs, &Output),
    allow: &Allow,
) -> Result<(), Diagnostic> {
    let (lint, lakefiles, command) = match build_of(tool, words) {
        Build::Nothing => return Ok(()),
        Build::Unknown(flag) => {
            crate::build::cannot_plan(out, &format!("`lake {}` has `{flag}`", tool.name()));
            return Ok(());
        }
        Build::Lint(lint) => {
            crate::fetch::before_build(root, allow, global, out)?;
            (Some(lint), Lakefiles::Probe, Command::Lint(words))
        }
        Build::Defaults => {
            crate::fetch::before_check(root, allow, global, out)?;
            (None, Lakefiles::Saved, Command::Check(words))
        }
    };
    let project = match crate::plan::load_with(global, "the command", lakefiles) {
        Ok(project) => project,
        Err(d) if tool == Tool::Check => {
            crate::build::cannot_plan(
                out,
                &format!(
                    "{}. `zan check` does not run a lakefile, because only the sandbox of Lake can do that safely",
                    d.message()
                ),
            );
            return Ok(());
        }
        Err(d) => {
            crate::build::cannot_plan(out, d.message());
            return Ok(());
        }
    };
    let targets = match lint {
        None => Vec::new(),
        Some(lint) => {
            let LintTargets { targets, script } = crate::drivers::lint_targets(
                &project.drivers,
                lint.builtin,
                !lint.no_driver,
                (&lint.modules, &lint.checks),
            );
            if let Some(script) = script
                && global.verbose > 0
            {
                out.note(&crate::drivers::script_note(&script));
            }
            // For the plan, no targets are the default targets.
            if targets.is_empty() {
                return Ok(());
            }
            targets
        }
    };
    crate::build::check_project(project, &targets, &command, (global, out), allow).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    fn lint(builtin: bool, no_driver: bool, modules: &str, checks: &str) -> Build {
        Build::Lint(Lint {
            builtin,
            no_driver,
            modules: words(modules),
            checks: words(checks),
        })
    }

    #[test]
    fn what_lake_lint_builds() {
        for (line, build) in [
            ("", lint(false, false, "", "")),
            (
                "-v --log-level info -- --help A",
                lint(false, false, "", ""),
            ),
            ("--builtin-lint A B.C", lint(true, false, "A B.C", "")),
            ("A --linters .x,-y --wfail", lint(true, false, "A", "")),
            ("--lint-only=.x -- -K", lint(true, false, "", "")),
            ("--record-exceptions", lint(true, false, "", "")),
            ("--builtin-only A", lint(true, true, "A", "")),
            ("--code-quality", lint(true, true, "", "")),
            ("--checks=A,B M", lint(true, true, "M", "A B")),
            ("--checks A", lint(true, true, "", "A")),
            ("--checks", lint(true, true, "", "")),
            ("--help", Build::Nothing),
            ("-K x=1", Build::Unknown("-K".to_owned())),
            ("--dir=sub", Build::Unknown("--dir".to_owned())),
            ("--paranoid", Build::Unknown("--paranoid".to_owned())),
        ] {
            assert_eq!(build_of(Tool::Lint, &words(line)), build, "{line}");
        }
    }

    #[test]
    fn what_lake_check_builds() {
        for (line, build) in [
            ("", Build::Defaults),
            ("--paranoid --json", Build::Defaults),
            ("--inadvisably-no-sandbox", Build::Defaults),
            ("--from-export x.ndjson", Build::Nothing),
            ("--from-export=x.ndjson", Build::Nothing),
            ("A", Build::Nothing),
            ("-h", Build::Nothing),
            ("-d sub", Build::Unknown("-d".to_owned())),
            (
                "--builtin-lint",
                Build::Unknown("--builtin-lint".to_owned()),
            ),
        ] {
            assert_eq!(build_of(Tool::Check, &words(line)), build, "{line}");
        }
    }

    #[test]
    fn lake_gets_the_options_that_zan_has_too() {
        let args = words("--paranoid");
        let mut global = GlobalArgs::default();
        assert_eq!(
            lake_words(Tool::Check, &args, &global),
            ["check", "--paranoid"]
        );
        global.verbose = 2;
        global.json = true;
        assert_eq!(
            lake_words(Tool::Check, &args, &global),
            ["check", "-v", "--json", "--paranoid"]
        );
        assert_eq!(lake_words(Tool::Lint, &[], &global), ["lint", "-v"]);
    }
}
