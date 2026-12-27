//! `zan-dev partial-diff`: compare the plan from the probe with the plan
//! from Lake's `translate-config`, which zan uses when it cannot run the
//! probe (on Windows, for example).
//!
//! The command reads the workspace two times: once with the probe, and
//! once with `translate-config` for each package. For each module it
//! compares what `lake build` does in the two reads, in the traces of all
//! the libraries and in the plan of the default targets:
//!
//! - equal: the same answer (builds, restores, may build, mismatch,
//!   unknown or up to date);
//! - cannot tell: the read of `translate-config` says unknown, and the
//!   probe gives an answer;
//! - different: any other pair. This is an error of the rule that keeps
//!   a library of a partial package unknown only for a reason that
//!   `translate-config` hides.
//!
//! A module that the workspace never built has no files on disk, and both
//! reads say "builds" for it. That says little about the rule, so the
//! command also counts the modules with files: a `.trace` file, or an
//! archive that Lake restores. Only an equal answer for such a module is
//! evidence.
//!
//! It prints one line with the counts, then the modules that cannot tell
//! by reason, then each module that is different. `--json` prints the
//! same as one JSON object. The command fails if a module is different.
//!
//! Each read has its own cache of the probe in a temporary directory, so
//! that one read cannot take an output of the other.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::path::PathBuf;

use serde_json::{Value, json};
use zan_imports::Name;
use zan_plan::{Loaded, Plan};
use zan_probe::Probe;
use zan_trace::{Action, Report};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const USAGE: &str = "usage: zan-dev partial-diff WORKSPACE --toolchain DIR [--tools DIR] [--platform TARGET] [--json]";

/// The most different modules that the output names.
const SHOWN: usize = 50;

#[derive(Debug)]
struct Options {
    workspace: PathBuf,
    toolchain: PathBuf,
    tools: Option<PathBuf>,
    platform: Option<String>,
    json: bool,
}

fn parse_options(args: &[String]) -> Result<Options> {
    let mut workspace = None;
    let mut toolchain = None;
    let mut tools = None;
    let mut platform = None;
    let mut json = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--toolchain" => toolchain = Some(PathBuf::from(value()?)),
            "--tools" => tools = Some(PathBuf::from(value()?)),
            "--platform" => platform = Some(value()?.clone()),
            "--json" => json = true,
            other if other.starts_with('-') => {
                return Err(format!("unknown option `{other}`\n{USAGE}").into());
            }
            other if workspace.is_none() => workspace = Some(PathBuf::from(other)),
            other => return Err(format!("unexpected argument `{other}`\n{USAGE}").into()),
        }
    }
    Ok(Options {
        workspace: workspace.ok_or(USAGE)?,
        toolchain: toolchain.ok_or(USAGE)?,
        tools,
        platform,
        json,
    })
}

pub(crate) fn run(args: &[String]) -> Result<()> {
    let opts = parse_options(args)?;
    let toolchain = zan_probe::Toolchain::open(&opts.toolchain)?;
    let scratch = tempfile::tempdir()?;
    let tools = opts
        .tools
        .clone()
        .unwrap_or_else(|| scratch.path().join("tools"));
    let read = |lake: bool, cache: &str| -> Result<(Loaded, Plan, Vec<Report>)> {
        let probe = Probe::new(tools.clone(), scratch.path().join(cache));
        let mut loaded = crate::trace_diff::load_with(
            &opts.workspace,
            &probe,
            &toolchain,
            opts.platform.clone(),
            lake,
        )?;
        let (plan, reports) = zan_plan::plan_with_reports(&mut loaded, &[], None)?;
        Ok((loaded, plan, reports))
    };
    let (_, probe_plan, probe_reports) = read(false, "probe")?;
    let (lake, lake_plan, lake_reports) = read(true, "lake")?;
    let files = with_files(&probe_reports);
    let mut diff = Diff {
        files: files.clone(),
        ..Diff::default()
    };
    diff.compare(
        &answers_of_reports(&probe_reports),
        &answers_of_reports(&lake_reports),
        &reasons(&lake, &lake_reports),
    );
    let modules = diff.equal + diff.cannot_tell + diff.different.len();
    let mut plan_diff = Diff {
        files,
        ..Diff::default()
    };
    plan_diff.compare(
        &answers_of_plan(&probe_plan),
        &answers_of_plan(&lake_plan),
        &reasons(&lake, &lake_reports),
    );
    let out = json!({
        "workspace": opts.workspace.display().to_string(),
        "tag": probe_plan.tag,
        "modules": modules,
        "equal": diff.equal,
        "cannot_tell": diff.cannot_tell,
        "different": diff.different.len(),
        "with_files": diff.files.len(),
        "equal_with_files": diff.equal_files,
        "planned": probe_plan.len(),
        "planned_equal": plan_diff.equal,
        "planned_equal_with_files": plan_diff.equal_files,
        "planned_cannot_tell": plan_diff.cannot_tell,
        "planned_different": plan_diff.different.len(),
        "hidden_facets": lake.hidden_facets(),
        "cannot_tell_by_reason": diff.by_reason,
        "differences": diff.shown(),
        "planned_differences": plan_diff.shown(),
    });
    if opts.json {
        println!("{out}");
    } else {
        println!(
            "{} modules: {} equal, {} cannot tell, {} different; {} with files, {} of them equal. Plan of the default targets: {} modules: {} equal, {} cannot tell, {} different.",
            modules,
            diff.equal,
            diff.cannot_tell,
            diff.different.len(),
            diff.files.len(),
            diff.equal_files,
            probe_plan.len(),
            plan_diff.equal,
            plan_diff.cannot_tell,
            plan_diff.different.len()
        );
        if let Some(why) = lake.hidden_facets() {
            println!("no module is known: {why}");
        }
        for (why, n) in &diff.by_reason {
            println!("cannot tell: {n}: {why}");
        }
        for d in diff.different.iter().chain(&plan_diff.different) {
            println!("different: {d}");
        }
    }
    let different = diff.different.len() + plan_diff.different.len();
    if different > 0 {
        return Err(format!(
            "{different} modules have another answer when Lake's translate-config reads the lakefiles"
        )
        .into());
    }
    Ok(())
}

/// The answer for each module: the kind of the action.
type Answers = BTreeMap<Name, &'static str>;

fn kind(action: &Action) -> &'static str {
    match action {
        Action::UpToDate => "up to date",
        Action::Restores(_) => "restores",
        Action::Builds(_) => "builds",
        Action::MayBuild(_) => "may build",
        Action::Mismatch(_) => "mismatch",
        Action::Unknown(_) => UNKNOWN,
    }
}

const UNKNOWN: &str = "unknown";

fn answers_of_reports(reports: &[Report]) -> Answers {
    reports
        .iter()
        .map(|r| (r.module.clone(), kind(&r.action)))
        .collect()
}

fn answers_of_plan(plan: &Plan) -> Answers {
    let mut answers = Answers::new();
    for (list, kind) in [
        (&plan.builds, "builds"),
        (&plan.restores, "restores"),
        (&plan.may_build, "may build"),
        (&plan.mismatch, "mismatch"),
        (&plan.unknown, UNKNOWN),
    ] {
        for e in list {
            answers.insert(e.module.clone(), kind);
        }
    }
    for m in &plan.up_to_date {
        answers.insert(m.clone(), "up to date");
    }
    answers
}

/// The modules with files on disk in the read of the probe: a `.trace`
/// file, or an archive that Lake restores.
fn with_files(reports: &[Report]) -> BTreeSet<Name> {
    reports
        .iter()
        .filter(|r| {
            matches!(r.action, Action::Restores(_)) || r.trace.as_ref().is_some_and(|t| t.is_file())
        })
        .map(|r| r.module.clone())
        .collect()
}

/// Why each module that the read of `translate-config` does not know is
/// unknown: the hidden text of its library, then its unknown text, or else
/// the kind of the reason in the trace.
fn reasons(loaded: &Loaded, reports: &[Report]) -> BTreeMap<Name, String> {
    let mut out = BTreeMap::new();
    for r in reports {
        let Action::Unknown(u) = &r.action else {
            continue;
        };
        let text = r
            .package
            .as_ref()
            .zip(r.library.as_ref())
            .and_then(|(p, l)| {
                let pkg = loaded.workspace.packages.iter().find(|x| &x.name == p)?;
                let every = pkg.libs.iter().chain(pkg.exes.iter().map(|e| &e.lib));
                every
                    .filter(|x| &x.name == l)
                    .find_map(|x| x.hidden.clone().or_else(|| x.unknown.clone()))
            })
            .unwrap_or_else(|| format!("the trace: {}", u.kind()));
        out.insert(r.module.clone(), text);
    }
    out
}

#[derive(Debug, Default)]
struct Diff {
    /// The modules with files on disk (see [`with_files`]).
    files: BTreeSet<Name>,
    equal: usize,
    /// The modules with files on disk that have the same answer.
    equal_files: usize,
    cannot_tell: usize,
    /// The number of modules that cannot tell, by reason.
    by_reason: BTreeMap<String, usize>,
    /// One line for each module that is different.
    different: Vec<String>,
}

impl Diff {
    fn compare(&mut self, probe: &Answers, lake: &Answers, reasons: &BTreeMap<Name, String>) {
        for (module, p) in probe {
            match lake.get(module) {
                Some(l) if l == p => {
                    self.equal += 1;
                    self.equal_files += usize::from(self.files.contains(module));
                }
                Some(&UNKNOWN) => {
                    self.cannot_tell += 1;
                    let why = reasons
                        .get(module)
                        .cloned()
                        .unwrap_or_else(|| "no reason".to_owned());
                    *self.by_reason.entry(why).or_default() += 1;
                }
                Some(l) => self.different.push(format!(
                    "{module}: the probe says {p}, Lake's read says {l}"
                )),
                None => self
                    .different
                    .push(format!("{module}: only the probe has it ({p})")),
            }
        }
        for (module, l) in lake {
            if !probe.contains_key(module) {
                self.different
                    .push(format!("{module}: only Lake's read has it ({l})"));
            }
        }
    }

    fn shown(&self) -> Value {
        Value::from(
            self.different
                .iter()
                .take(SHOWN)
                .cloned()
                .collect::<Vec<_>>(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_in_the_read_of_lake_is_cannot_tell_and_another_answer_is_different() {
        let answers = |pairs: &[(&str, &'static str)]| -> Answers {
            pairs.iter().map(|(m, k)| (Name::parse(m), *k)).collect()
        };
        let probe = answers(&[
            ("A", "builds"),
            ("B", "up to date"),
            ("C", UNKNOWN),
            ("D", "restores"),
            ("E", "builds"),
        ]);
        let lake = answers(&[
            ("A", "builds"),
            ("B", UNKNOWN),
            ("C", UNKNOWN),
            ("D", "builds"),
            ("F", "builds"),
        ]);
        let reasons = BTreeMap::from([(Name::parse("B"), "why".to_owned())]);
        let mut diff = Diff {
            files: BTreeSet::from([Name::parse("B"), Name::parse("C"), Name::parse("A")]),
            ..Diff::default()
        };
        diff.compare(&probe, &lake, &reasons);
        assert_eq!(diff.equal, 2);
        // A and C are equal, and both have files.
        assert_eq!(diff.equal_files, 2);
        assert_eq!(diff.cannot_tell, 1);
        assert_eq!(diff.by_reason, BTreeMap::from([("why".to_owned(), 1)]));
        assert_eq!(
            diff.different,
            [
                "D: the probe says restores, Lake's read says builds",
                "E: only the probe has it (builds)",
                "F: only Lake's read has it (builds)",
            ]
        );
    }
}
