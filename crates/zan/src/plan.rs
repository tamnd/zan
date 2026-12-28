//! `zan plan`: what `lake build` would do, and Lake does not run.
//!
//! The command reads the lakefiles with the probe and the Lake of the
//! active toolchain, computes the trace of each module of the targets and
//! of their imports, and shows what Lake does with each module (see the
//! `zan-plan` crate). It uses no network, installs no toolchain and writes
//! nothing in the build directories. The probe keeps its outputs in
//! `.lake/zan/probe`, as for `zan lock`.
//!
//! If Lake changes the files of a package before it builds, such as a
//! clone at another commit than the one in the manifest, zan cannot tell
//! for its modules and their importers. The command then shows the plan
//! and exits with code 1 (see the `checkout` module).
//!
//! The plan uses the environment of the `lake` that zan starts: zan sets
//! `LAKE_CACHE_DIR` and `ELAN_TOOLCHAIN` for it (see the `proxy` module).

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use zan_cli::args::{GlobalArgs, TargetsArgs};
use zan_errors::{Code, Diagnostic, Exit};
use zan_imports::Name;
use zan_output::{Event, Mode};

use crate::Output;
use crate::checkout;
use crate::toolchain::Context;
use crate::update::Prober;

/// `zan plan TARGETS`.
pub(crate) fn run(args: &TargetsArgs, global: &GlobalArgs, out: &Output) -> ExitCode {
    out.finish(plan(args, global, out))
}

fn plan(args: &TargetsArgs, global: &GlobalArgs, out: &Output) -> Result<(), Diagnostic> {
    let project = load(global, "the plan")?;
    let changes = checkout::changes(&project.ws, global);
    let mut loaded = project.loaded;
    checkout::mark(&mut loaded, &changes);
    let config = if args.no_index {
        None
    } else {
        index(&project.root, project.salt, global)
    };
    let unknown = |e: zan_plan::Error| Diagnostic::new(Code::UnknownTarget, e.to_string());
    let (plan, later) = match &config {
        Some(config) => {
            let (plan, later) =
                zan_plan::plan_later(&mut loaded, &args.targets, config).map_err(unknown)?;
            (plan, Some(later))
        }
        None if global.verbose > 0 => {
            let (plan, took) = zan_plan::plan_timed(&mut loaded, &args.targets).map_err(unknown)?;
            out.note(&format!(
                "trace: computed modules: evaluate {took:.1?}, with no trace index"
            ));
            (plan, None)
        }
        None => (
            zan_plan::plan(&mut loaded, &args.targets).map_err(unknown)?,
            None,
        ),
    };
    // The plan is not the answer if Lake changes the files of a package
    // first, so the exit code is not the one of a plan.
    let away: Vec<&Name> = plan
        .unknown
        .iter()
        .filter(|e| e.kind == Some("checkout"))
        .filter_map(|e| e.package.as_ref())
        .collect();
    let error = (!away.is_empty()).then(|| checkout::error(&project.ws, &changes, &away, global));
    let exit = error
        .as_ref()
        .map_or(Exit::Success, Diagnostic::exit_status);
    if out.mode() == Mode::Json {
        let event = Event::new("result", out.elapsed_ms())
            .field("ok", error.is_none())
            .field("exit_code", exit.code())
            .field("elapsed_ms", out.elapsed_ms())
            .field("data", plan.to_json());
        out.event(&event);
    } else {
        let mut stdout = io::stdout().lock();
        let _ = stdout.write_all(plan.to_text().as_bytes());
        let _ = stdout.flush();
    }
    // The plan is out first; then zan writes the index and keeps the
    // answer. A failed write is only a note: it changes neither the plan
    // nor the exit code.
    if let Some(later) = later {
        let stats = later.finish();
        if global.verbose > 0 {
            index_notes(&stats, out);
        }
    }
    error.map_or(Ok(()), Err)
}

/// The trace index of the project in `root`, but with `ZAN_TRACE_INDEX=0`.
/// `salt` is [`Project::salt`].
fn index(root: &Path, salt: String, global: &GlobalArgs) -> Option<zan_plan::IndexConfig> {
    if std::env::var_os("ZAN_TRACE_INDEX").is_some_and(|v| v == "0") {
        return None;
    }
    let path = root.join(".lake").join("zan-trace-index");
    let mut config = zan_plan::IndexConfig::new(path, salt);
    config.write = !global.frozen;
    Some(config)
}

/// With `--verbose`: what the index did, and why it was not read or not
/// written.
fn index_notes(stats: &zan_plan::IndexStats, out: &Output) {
    out.note(&format!(
        "trace index: {} modules reused, {} computed, {} stored{}",
        stats.reused,
        stats.computed,
        stats.stored,
        if stats.written { ", written" } else { "" }
    ));
    for note in &stats.notes {
        out.note(&format!("trace index: {note}"));
    }
}

/// The workspace of the project, ready for a plan. `zan why-rebuild`,
/// `zan build` and `zan test` use it too.
pub(crate) struct Project {
    pub(crate) loaded: zan_plan::Loaded,
    /// The root directory of the workspace.
    pub(crate) root: PathBuf,
    /// The workspace as `zan-workspace` reads it, with the manifest.
    pub(crate) ws: zan_workspace::Workspace,
    /// The name of the active toolchain.
    pub(crate) toolchain: String,
    /// The directory of the active toolchain.
    pub(crate) lean: PathBuf,
    /// All that the plan reads outside the workspace: the tag, the githash
    /// and the environment of Lake. The trace index keys on it.
    pub(crate) salt: String,
    /// What can be a test driver in each package. The root is the first.
    pub(crate) drivers: Vec<crate::drivers::Package>,
}

impl Project {
    /// The plan of `lake build TARGETS` with the reports of its trace, for a
    /// command that checks the plan before Lake runs. It uses the trace
    /// index, as `zan plan` does.
    pub(crate) fn plan(
        &mut self,
        targets: &[String],
        global: &GlobalArgs,
    ) -> Result<(zan_plan::Plan, Vec<zan_trace::Report>), zan_plan::Error> {
        let index = index(&self.root, self.salt.clone(), global);
        zan_plan::plan_with_reports(&mut self.loaded, targets, index.as_ref())
    }
}

/// How [`load_with`] reads a `lakefile.lean`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lakefiles {
    /// Take the saved output of the probe, or run the probe.
    Probe,
    /// Take only the saved output of the probe. A lakefile with no saved
    /// output is an error, and no Lean runs.
    Saved,
    /// As `Probe` if the probe program of the toolchain is built, else as
    /// `Saved`. zan does not compile the probe and does not ask Lake.
    Built,
}

/// Read the lakefiles with the probe and the Lake of the active toolchain.
/// `what` names the command in a hint, such as "the plan".
pub(crate) fn load(global: &GlobalArgs, what: &str) -> Result<Project, Diagnostic> {
    load_with(global, what, Lakefiles::Probe)
}

/// [`load`], with the lakefiles read as `lakefiles` says.
pub(crate) fn load_with(
    global: &GlobalArgs,
    what: &str,
    lakefiles: Lakefiles,
) -> Result<Project, Diagnostic> {
    let cx = Context::new(global)?;
    let found = zan_workspace::find_root(&cx.cwd, global.project.as_deref())
        .map_err(|e| e.to_diagnostic())?;
    crate::shared::refresh(&found.dir, &Output::new(global))?;
    let settings = zan_toolchain::Settings::load(&cx.dirs).map_err(|e| e.to_diagnostic())?;
    let active = crate::active::find(&cx, global.toolchain.as_deref(), &settings)?;
    zan_workspace::lake_version(Some(&active.name.to_string()))?;
    let local = matches!(active.name, zan_version::ToolchainName::Local(_));
    if active.location.is_none() && !local {
        return Err(Diagnostic::new(
            Code::LakefileEval,
            format!(
                "zan needs the toolchain {} to read the lakefiles, and it is not installed",
                active.name
            ),
        )
        .hint(format!(
            "Run `zan toolchain install`, then run {what} again"
        )));
    }
    let store = zan_store::Store::open(&cx.dirs.cache).map_err(|e| e.to_diagnostic())?;
    // The toolchain is there, so this finds its directory and installs
    // nothing.
    let mut prober = Prober::new(&store, &found.dir, || {
        crate::proxy::toolchain_dir(&cx, global, &active)
    });
    let (probe, lean) = prober
        .project()
        .map_err(|e| Diagnostic::new(e.code, e.message.clone()))?;
    let mut reader = zan_plan::Reader::new(probe, lean);
    let mut saved = Saved {
        probe,
        lean,
        outputs: HashMap::new(),
    };
    let lakefiles = match lakefiles {
        Lakefiles::Built if probe.is_built(lean) => Lakefiles::Probe,
        Lakefiles::Built => Lakefiles::Saved,
        other => other,
    };
    let (ws, outputs) = match lakefiles {
        Lakefiles::Probe => {
            let ws = zan_workspace::Workspace::load(&found, &mut reader);
            (ws, reader.outputs())
        }
        Lakefiles::Saved | Lakefiles::Built => {
            let ws = zan_workspace::Workspace::load(&found, &mut saved);
            (ws, &saved.outputs)
        }
    };
    let ws = ws.map_err(|e| e.to_diagnostic())?;
    checkout::needs_manifest(&ws)?;
    let name = active.name.to_string();
    let cache_dir = crate::proxy::lake_cache_dir(&cx.dirs.cache);
    let env = zan_plan::LakeEnv::new(
        |key| match key {
            "LAKE_CACHE_DIR" => Some(cache_dir.clone()),
            "ELAN_TOOLCHAIN" => Some(name.clone().into()),
            _ => std::env::var_os(key),
        },
        cx.cwd.clone(),
    )
    .ok_or_else(|| Diagnostic::new(Code::Internal, "zan did not set LAKE_CACHE_DIR"))?;
    let githash = match std::env::var("LEAN_GITHASH") {
        Ok(v) if !v.is_empty() => v,
        _ => lean.githash().to_owned(),
    };
    let setup = zan_plan::Setup {
        tag: lean
            .release()
            .map_or_else(|| name.clone(), ToString::to_string),
        githash,
        platform: None,
        env,
    };
    let loaded = zan_plan::load(&ws, outputs, &setup)
        .map_err(|e| Diagnostic::new(Code::LakefileEval, e.to_string()).hint("Run `zan sync`"))?;
    let drivers = crate::drivers::packages(&ws, outputs);
    Ok(Project {
        loaded,
        drivers,
        root: found.dir.clone(),
        ws,
        toolchain: name,
        lean: lean.dir().to_path_buf(),
        salt: format!("{setup:?}"),
    })
}

/// A reader of the lakefiles that takes only the saved outputs of the
/// probe, as [`zan_plan::Reader`] keeps them.
struct Saved<'a> {
    probe: &'a zan_probe::Probe,
    lean: &'a zan_probe::Toolchain,
    outputs: HashMap<String, zan_probe::ProbeOutput>,
}

impl zan_workspace::ConfigReader for Saved<'_> {
    fn read(
        &mut self,
        at: &zan_workspace::ConfigAt<'_>,
    ) -> Result<zan_workspace::PackageConfig, zan_workspace::ReadError> {
        let mut request = zan_probe::Request::new(at.ws_dir, at.file);
        request.rel_dir = PathBuf::from(at.rel_dir);
        request.idx = at.idx;
        request.name = at.name.map_or_else(String::new, ToString::to_string);
        let loaded = self
            .probe
            .cached(self.lean, &request)
            .map_err(zan_workspace::ReadError::Probe)?
            .ok_or_else(|| zan_workspace::ReadError::Invalid {
                message: format!(
                    "zan has no saved output of the probe for {}",
                    request.config_file().display()
                ),
            })?;
        let config = zan_workspace::config_of(&loaded.output)?;
        self.outputs.insert(at.rel_dir.to_owned(), loaded.output);
        Ok(config)
    }
}
