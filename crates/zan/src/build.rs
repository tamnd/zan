//! `zan build TARGETS`: plan the build, check it with the build gate, then
//! run `lake build`.
//!
//! zan loads the workspace as `zan plan` does and plans the targets. If
//! the plan says that Lake compiles a module that should come from the
//! Mathlib cache, the gate stops with Z0201 and Lake does not start (see
//! the `gate` module). Otherwise zan runs `lake build TARGETS` in the root
//! of the workspace and exits with the exit code of Lake. If zan cannot
//! plan the build, it says so and runs Lake with no gate. When a clone is
//! not at the commit of the manifest and zan cannot tell what Lake does,
//! zan first runs `lake build --no-build TARGETS` and plans again.
//!
//! If the plan says that all is up to date and Lake has nothing to show,
//! zan says so and Lake does not run (see the `noop` module). With
//! `--verbose`, Lake always runs.
//!
//! A module that fails does not stop the other modules: this is what Lake
//! does, and `--keep-going` says it. With `--fail-fast`, zan gives the same
//! option to Lake.
//!
//! With `--timings`, zan writes a report of the time of each module (see
//! the `timings` module). Lake then prints one line for each module.
//!
//! With `--engine auto` or `ZAN_BUILD_ENGINE=auto`, zan builds the modules
//! of the plan itself when it can, and Lake does not run (see the `engine`
//! module). `native` does the same, but it never uses the `noop` module.
//!
//! With a manifest, `lake build` writes neither `lake-manifest.json` nor
//! `lean-toolchain` (Lake v4.30.0 to v4.38.0-rc2: a package that the
//! manifest does not have is an error). With no manifest, Lake writes one
//! and can change `lean-toolchain`, so `--locked` and `--frozen` stop zan
//! before Lake starts. With `--offline` or `--frozen`, the git of Lake can
//! use only a remote on the disk.

use std::path::{Path, PathBuf};
use std::process::{ExitCode, ExitStatus};

use zan_cli::args::{BuildArgs, EngineArg, GlobalArgs};
use zan_errors::{Code, Diagnostic, Exit};
use zan_version::LeanRelease;

use crate::Output;
use crate::engine::Ran;
use crate::gate::{Again, Allow, Command, Moved, Planned, Verdict};
use crate::objects::Objects;
use crate::pinned::Hold;
use crate::plan::{Lakefiles, Project};
use crate::timings::Recorder;

/// `zan build TARGETS`.
pub(crate) fn run(args: &BuildArgs, global: &GlobalArgs, out: &Output) -> ExitCode {
    build(args, &Command::Zan(&args.targets), None, global, out)
        .unwrap_or_else(|diagnostic| out.finish(Err(diagnostic)))
}

/// Do the build `args` for `command`, a command of zan. `project` is the
/// project if the caller has loaded it. If the build fails, the exit code
/// is not the one of success.
pub(crate) fn build(
    args: &BuildArgs,
    command: &Command,
    project: Option<Project>,
    global: &GlobalArgs,
    out: &Output,
) -> Result<ExitCode, Diagnostic> {
    let engine = crate::engine::chosen(args)?;
    let recorder = args.timings.then(Recorder::new);
    let cx = (global, out);
    let (mut root, mut allow, mut planned) = gated(args, command, project, cx)?;
    if let Some(planned) = &planned {
        let ws = &planned.project.ws;
        if let (Some(locked), Some(built)) = (&ws.manifest, &ws.overridden) {
            crate::vendor::warn_old(&ws.dir, locked, built, out);
        }
    }
    // `zan run` only shows the output of the program.
    let summary = !matches!(command, Command::Run(_));
    // `--verify-with-lake` always asks Lake.
    if engine != EngineArg::Native
        && !args.engine.verify_with_lake
        && global.verbose == 0
        && planned
            .as_deref()
            .is_some_and(|planned| crate::noop::answer(planned, summary, out))
    {
        report(recorder, &root, planned.as_deref(), out);
        return Ok(ExitCode::SUCCESS);
    }
    // With the engine on, Lake holds the build lock shared until it stops.
    let mut lock = None;
    let mut held = None;
    if engine != EngineArg::Lake {
        loop {
            let what = (args, engine, held.take());
            let plan = planned.as_deref_mut();
            match crate::engine::build(&root, plan, what, recorder.as_ref(), global, out)? {
                Ran::Done(true) if args.engine.verify_with_lake => {
                    report(recorder, &root, planned.as_deref(), out);
                    crate::engine::verify(&root, args, global, out)?;
                    return Ok(ExitCode::SUCCESS);
                }
                Ran::Done(success) => {
                    report(recorder, &root, planned.as_deref(), out);
                    let exit = if success {
                        Exit::Success
                    } else {
                        Exit::Failure
                    };
                    return Ok(exit.into());
                }
                Ran::Lake(kept) => {
                    lock = kept;
                    break;
                }
                // Another build ran while zan waited. Plan again with the lock.
                Ran::Again(kept) => {
                    held = Some(kept);
                    (root, allow, planned) = gated(args, command, None, cx)?;
                }
            }
        }
    }
    let planned = planned.as_deref();
    let gated = (allow.as_ref(), planned);
    let objects = planned.and_then(|planned| Objects::restore(planned, global, out));
    let ran = lake(args, command, &root, gated, recorder.as_ref(), cx);
    drop(lock);
    let status = ran?;
    out.data(data(None));
    // Also after an error: the next build does not compile these files again.
    if let Some(objects) = objects {
        objects.save(global, out);
    }
    report(recorder, &root, planned, out);
    if status.success() {
        // `zan run` still has to run the program.
        return Ok(ExitCode::SUCCESS);
    }
    Ok(crate::proxy::exit(status))
}

/// The `data` of the `result` event of a build. `modules` has the numbers of
/// the modules that zan built, that were up to date, and that zan did not
/// build because of an error. If Lake did the build, zan does not know them.
pub(crate) fn data(modules: Option<(usize, usize, usize)>) -> serde_json::Value {
    let builder = if modules.is_some() { "zan" } else { "lake" };
    let (built, up_to_date, failed) = modules.map_or_default(|(built, up_to_date, failed)| {
        (Some(built), Some(up_to_date), Some(failed))
    });
    serde_json::json!({
        "builder": builder,
        "built": built,
        "up_to_date": up_to_date,
        "failed": failed,
    })
}

/// Write the report of `--timings`, see [`Recorder::finish`].
fn report(recorder: Option<Recorder>, root: &Path, planned: Option<&Planned>, out: &Output) {
    if let Some(recorder) = recorder {
        recorder.finish(root, planned, out);
    }
}

/// Run `lake build` in `root` for `command`. `allow` and `planned` come
/// from [`gated`].
fn lake(
    args: &BuildArgs,
    command: &Command,
    root: &Path,
    (allow, planned): (Option<&Allow>, Option<&Planned>),
    recorder: Option<&Recorder>,
    (global, out): (&GlobalArgs, &Output),
) -> Result<ExitStatus, Diagnostic> {
    if global.mem.is_some() {
        out.note(
            "Lake does the build, and it has no limit for the memory. Use `--jobs` to run fewer \
             Lean processes",
        );
    }
    let mut words = vec!["build"];
    if args.fail_fast {
        let tag = planned.map(|planned| planned.project.loaded.workspace.tag.as_str());
        if let Some(diagnostic) = tag.and_then(no_fail_fast) {
            return Err(diagnostic);
        }
        words.push("--fail-fast");
    }
    words.extend(args.targets.iter().map(String::as_str));
    let vars = build_vars(global);
    let vars = vars_of(&vars);
    let toolchain = global.toolchain.as_deref();
    // Lake can change `lean-toolchain` and stop with exit code 4. Then zan
    // loads and plans all again with the new toolchain and manifest, and
    // checks that plan before the second run.
    let mut again = || match allow {
        Some(allow) => check(&args.targets, command, None, (global, out), allow).map(|_| ()),
        None => Ok(()),
    };
    match recorder {
        Some(recorder) => crate::proxy::lake_lines_in(
            root,
            toolchain,
            &words,
            (&vars, global),
            &mut |line| recorder.line(line),
            &mut again,
        ),
        None => crate::proxy::lake_checked_in(root, toolchain, &words, &vars, global, &mut again),
    }
}

/// The first Lean release whose Lake has `--fail-fast`.
const FAIL_FAST: &str = "v4.35.0-rc1";

/// The error if the Lake of the Lean release `tag` has no `--fail-fast`.
/// For a tag that is not a version, Lake itself says it.
fn no_fail_fast(tag: &str) -> Option<Diagnostic> {
    let packed = |tag| LeanRelease::parse(tag).packed();
    if packed(tag)? >= packed(FAIL_FAST)? {
        return None;
    }
    Some(
        Diagnostic::new(
            Code::LeanTooOld,
            format!("the Lake of Lean {tag} cannot stop at the first failure"),
        )
        .detail("Lake has `--fail-fast` from Lean v4.35.0")
        .hint("Run `zan build` with no `--fail-fast`")
        .exit(Exit::Usage),
    )
}

/// What [`gated`] gives: the directory where Lake runs, the packages that
/// Lake can compile, and the plan that the gate checked.
type Gated = (PathBuf, Option<Allow>, Option<Box<Planned>>);

/// The directory where Lake runs, after the checks before the build, the
/// packages that Lake can compile, and the plan that the gate checked.
/// With `ZAN_BUILD_GATE=0`, zan does not check the plan, and there are no
/// packages and no plan. `command` and `project` are those of [`build`].
fn gated(
    args: &BuildArgs,
    command: &Command,
    project: Option<Project>,
    (global, out): (&GlobalArgs, &Output),
) -> Result<Gated, Diagnostic> {
    let root = root(global)?;
    hold(&root, global, &format!("`{}`", command.name()))?;
    if crate::gate::is_off() {
        return Ok((root, None, None));
    }
    let allow = Allow::load(args.allow_build.as_deref(), &root)?;
    // `zan run` got them before it loaded `project`.
    if project.is_none() {
        crate::fetch::before_build(&root, &allow, global, out)?;
    }
    let (root, planned) = check(&args.targets, command, project, (global, out), &allow)?;
    Ok((root, Some(allow), planned))
}

/// Load what may build and check the build of `targets` in the workspace
/// at `root`. Give the directory where Lake runs, and the packages that
/// Lake can compile. With `ZAN_BUILD_GATE=0`, zan does not check the
/// plan, and there are no packages.
pub(crate) fn checked(
    root: &Path,
    targets: &[String],
    allow_build: Option<&[String]>,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(PathBuf, Option<Allow>), Diagnostic> {
    if crate::gate::is_off() {
        return Ok((root.to_path_buf(), None));
    }
    let allow = Allow::load(allow_build, root)?;
    let (root, _) = check(targets, &Command::Zan(targets), None, (global, out), &allow)?;
    Ok((root, Some(allow)))
}

/// The environment of Lake: `--frozen` uses the packages as they are, so
/// Lake must not clone one.
pub(crate) fn frozen_vars(global: &GlobalArgs) -> &'static [(&'static str, &'static str)] {
    if global.frozen && !global.offline {
        &[("GIT_ALLOW_PROTOCOL", "file")]
    } else {
        &[]
    }
}

/// The environment of the Lake of `zan build`: [`frozen_vars`], and
/// `LEAN_NUM_THREADS` with `--jobs`.
///
/// Lake has no option for the number of jobs. It runs its jobs as tasks of
/// the Lean runtime, and the runtime has `LEAN_NUM_THREADS` workers, so
/// Lake runs about that many `lean` processes at the same time. `lean`
/// itself does not read the variable. Each program that Lake starts gets
/// it too, for example a build tool or a custom target written in Lean.
/// Without `--jobs`, zan does not touch the variable.
pub(crate) fn build_vars(global: &GlobalArgs) -> Vec<(&'static str, String)> {
    let mut vars: Vec<(&'static str, String)> = frozen_vars(global)
        .iter()
        .map(|&(k, v)| (k, v.to_owned()))
        .collect();
    if let Some(n) = global.jobs {
        vars.push(("LEAN_NUM_THREADS", n.to_string()));
    }
    vars
}

/// `vars` as the pairs that [`crate::proxy`] takes.
pub(crate) fn vars_of<'a>(vars: &'a [(&'static str, String)]) -> Vec<(&'static str, &'a str)> {
    vars.iter().map(|(k, v)| (*k, v.as_str())).collect()
}

/// With `--locked` or `--frozen`, the error if `root` has no
/// `lake-manifest.json`: Lake would write one. `command` is the command
/// of zan for the hint, for example "`zan build`".
pub(crate) fn hold(root: &Path, global: &GlobalArgs, command: &str) -> Result<(), Diagnostic> {
    let Some(hold) = Hold::of(global) else {
        return Ok(());
    };
    if root.join("lake-manifest.json").is_file() {
        return Ok(());
    }
    Err(hold
        .diagnostic("Lake writes lake-manifest.json when there is none")
        .hint("Run `zan lock` to write lake-manifest.json")
        .hint(hold.run_without(command)))
}

/// Plan the build of `targets` and check it. Load the project if there is
/// no `project`. Give the directory where Lake runs and the plan, or the
/// error of the gate.
fn check(
    targets: &[String],
    command: &Command,
    project: Option<Project>,
    (global, out): (&GlobalArgs, &Output),
    allow: &Allow,
) -> Result<(PathBuf, Option<Box<Planned>>), Diagnostic> {
    match project.map_or_else(|| crate::plan::load(global, "the build"), Ok) {
        Ok(project) => check_project(project, targets, command, (global, out), allow),
        Err(d) => {
            cannot_plan(out, d.message());
            Ok((root(global)?, None))
        }
    }
}

/// Plan the build of `targets` in `project` and check it. With no
/// targets, this is the build of the default targets. `command` is the
/// command of zan for the hints. Give the directory where Lake runs and
/// the plan that the gate checked, or the error of the gate. There is no
/// plan when zan cannot make one, or when a checkout is not at the commit
/// of the manifest.
pub(crate) fn check_project(
    mut project: Project,
    targets: &[String],
    command: &Command,
    (global, out): (&GlobalArgs, &Output),
    allow: &Allow,
) -> Result<(PathBuf, Option<Box<Planned>>), Diagnostic> {
    for warning in allow.unknown(&project.ws, &project.root) {
        out.warn(&warning);
    }
    let mut movers = match project.ws.built_manifest() {
        Some(manifest) if crate::gate::has_mathlib(manifest) => {
            crate::gate::movers(&project.root, manifest)
        }
        _ => Vec::new(),
    };
    let mut exact = true;
    let (mut plan, mut reports) = match project.plan(targets, global) {
        Ok(planned) => planned,
        Err(e) => {
            cannot_plan(out, &e.to_string());
            return Ok((project.root, None));
        }
    };
    if !movers.is_empty() && matches!(command, Command::Check(_)) {
        // The next step can run the Lake of the project with no sandbox.
        cannot_plan(
            out,
            "a dependency is not at the commit of lake-manifest.json",
        );
        return Ok((project.root, None));
    }
    if !movers.is_empty() {
        match crate::gate::moved((&project, &reports), &movers, allow, command, global, out) {
            Moved::Stop(diagnostic) => return Err(diagnostic),
            Moved::Skip(why) => {
                cannot_plan(out, &why);
                return Ok((project.root, None));
            }
            Moved::Unsure(why) => {
                let root = project.root.clone();
                match crate::gate::again(
                    (&root, &movers),
                    targets,
                    frozen_vars(global),
                    (global, Lakefiles::Probe),
                    (why, global.quiet == 0),
                ) {
                    Again::Plan(again) => {
                        Planned {
                            project,
                            plan,
                            reports,
                        } = *again;
                        // Lake checked out the commits of the manifest.
                        movers.clear();
                    }
                    Again::Run(warning) => {
                        if let Some(warning) = warning {
                            out.warn(&warning);
                        }
                        return Ok((root, None));
                    }
                }
            }
            Moved::Usual(notes, ignore) => {
                if global.verbose > 0 {
                    for note in &notes {
                        out.note(note);
                    }
                }
                ignore.apply(&mut plan);
                // The plan leaves out what Lake does with these checkouts.
                exact = false;
            }
        }
    }
    match crate::gate::check(
        &project,
        (&plan, &reports),
        allow,
        command,
        (&movers, global),
    ) {
        Verdict::Stop(diagnostic) => Err(diagnostic),
        Verdict::Go { allowed, unsure } => {
            for diagnostic in &allowed {
                out.warn_diagnostic(diagnostic);
            }
            if let Some(unsure) = unsure {
                out.warn(&unsure.text);
                if global.verbose > 0
                    && let Some(why) = &unsure.why
                {
                    out.note(why);
                }
            }
            let root = project.root.clone();
            let planned = exact.then(|| {
                Box::new(Planned {
                    project,
                    plan,
                    reports,
                })
            });
            Ok((root, planned))
        }
    }
}

/// The root of the workspace, found with no lakefile read.
pub(crate) fn root(global: &GlobalArgs) -> Result<PathBuf, Diagnostic> {
    let cx = crate::toolchain::Context::new(global)?;
    zan_workspace::find_root(&cx.cwd, global.project.as_deref())
        .map(|found| found.dir)
        .map_err(|e| e.to_diagnostic())
}

/// The warning when zan cannot plan the build.
pub(crate) fn cannot_plan(out: &Output, why: &str) {
    out.warn(&format!(
        "zan cannot plan the build, so it does not check it: {why}"
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_old_lake_has_no_fail_fast() {
        for tag in ["v4.30.0", "v4.34.1"] {
            let diagnostic = no_fail_fast(tag).unwrap();
            assert_eq!(diagnostic.code(), Code::LeanTooOld);
            assert!(diagnostic.message().contains(tag));
        }
        for tag in [
            "v4.35.0-rc1",
            "v4.35.0",
            "v4.38.0-rc2",
            "nightly-2026-12-01",
        ] {
            assert!(no_fail_fast(tag).is_none(), "{tag}");
        }
    }
}
