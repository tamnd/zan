//! `zan-dev plan` and `zan-dev plan-check`: the plan of `zan-plan` for a
//! workspace, and the check of a plan against the output of the real
//! `lake build -v` that runs after it.
//!
//! `plan` reads the workspace as `trace-diff` does and prints the plan of
//! `lake build TARGETS`. Set `LAKE_CACHE_DIR` to the value that the build
//! uses.
//!
//! `plan-check PLAN LOG` reads the JSON of `plan --json` and the output of
//! `lake build -v`. Lake writes one line for each job, such as
//! `✔ [12/30] Built Mathlib.Order.Basic (1.2s)` (`reportJob` in
//! `src/lake/Lake/Build/Run.lean`). The job of a module has the module
//! name as its caption. The check fails if:
//!
//! - a module of "build" is not built;
//! - Lake builds a module that is not in "build", "may build" or
//!   "unknown";
//! - a module of "restore" does not have the job line that the plan says
//!   (its `job`: `Replayed`, `Reused` or `Unpacked`; with no `job`,
//!   `Unpacked` or `Reused`), or has no job line;
//! - a module of "up to date" is built, unpacked or restored;
//! - a module is in "mismatch" and `--expect-mismatch MODULE` does not
//!   name it;
//! - a module that `--expect-mismatch` names is not in "mismatch", or
//!   Lake does not build it. A test that edits a file of a custom target
//!   that zan computes expects the mismatch, and Lake must then build the
//!   module.
//!
//! A built module in "unknown" does not fail the check, but the check
//! counts it.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::path::PathBuf;

use serde_json::Value;
use zan_probe::Probe;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const PLAN_USAGE: &str = "usage: zan-dev plan WORKSPACE --toolchain DIR [--tools DIR] [--platform TARGET] [--json] [TARGET]...";

const CHECK_USAGE: &str =
    "usage: zan-dev plan-check PLAN.json LAKE.log [--expect-mismatch MODULE]...";

/// `zan-dev plan`.
pub(crate) fn plan(args: &[String]) -> Result<()> {
    let mut workspace = None;
    let mut toolchain = None;
    let mut tools = None;
    let mut platform = None;
    let mut json = false;
    let mut targets = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--toolchain" => toolchain = Some(PathBuf::from(value()?)),
            "--tools" => tools = Some(PathBuf::from(value()?)),
            "--platform" => platform = Some(value()?.clone()),
            "--json" => json = true,
            other if other.starts_with("--") => {
                return Err(format!("unknown option `{other}`\n{PLAN_USAGE}").into());
            }
            other if workspace.is_none() => workspace = Some(PathBuf::from(other)),
            other => targets.push(other.to_owned()),
        }
    }
    let workspace = workspace.ok_or(PLAN_USAGE)?;
    let toolchain = zan_probe::Toolchain::open(toolchain.ok_or(PLAN_USAGE)?)?;
    let scratch = tempfile::tempdir()?;
    let tools = tools.unwrap_or_else(|| scratch.path().join("tools"));
    let probe = Probe::new(tools, scratch.path().join("probe"));
    let mut loaded = crate::trace_diff::load(&workspace, &probe, &toolchain, platform)?;
    let plan = zan_plan::plan(&mut loaded, &targets)?;
    if json {
        println!("{}", plan.to_json());
    } else {
        print!("{}", plan.to_text());
    }
    Ok(())
}

/// `zan-dev plan-check`.
pub(crate) fn check(args: &[String]) -> Result<()> {
    let [plan, log, rest @ ..] = args else {
        return Err(CHECK_USAGE.into());
    };
    let mut expect = BTreeSet::new();
    let mut rest = rest.iter();
    while let Some(arg) = rest.next() {
        match (arg.as_str(), rest.next()) {
            ("--expect-mismatch", Some(m)) => {
                expect.insert(m.clone());
            }
            _ => return Err(CHECK_USAGE.into()),
        }
    }
    let plan: Value = serde_json::from_slice(&std::fs::read(plan)?)?;
    let log = std::fs::read_to_string(log)?;
    let jobs = jobs(&log);
    let lists = Lists {
        expect_mismatch: expect,
        ..Lists::of(&plan)?
    };
    let problems = lists.problems(&jobs);
    let built = |list: &BTreeSet<String>| list.iter().filter(|m| is_built(&jobs, m)).count();
    println!(
        "plan: {} build, {} restore, {} may build ({} built), {} mismatch ({} built), {} unknown ({} built), {} up to date",
        lists.builds.len(),
        lists.restores.len(),
        lists.may_build.len(),
        built(&lists.may_build),
        lists.mismatch.len(),
        built(&lists.mismatch),
        lists.unknown.len(),
        built(&lists.unknown),
        lists.up_to_date.len(),
    );
    let silent =
        |list: &mut dyn Iterator<Item = &String>| list.filter(|m| !jobs.contains_key(*m)).count();
    println!(
        "no job line: {} build, {} restore, {} may build, {} unknown, {} up to date",
        silent(&mut lists.builds.iter()),
        silent(&mut lists.restores.keys()),
        silent(&mut lists.may_build.iter()),
        silent(&mut lists.unknown.iter()),
        silent(&mut lists.up_to_date.iter()),
    );
    let exact = plan.get("exact").and_then(Value::as_bool).unwrap_or(false);
    println!("exact: {exact}");
    for p in &problems {
        println!("wrong: {p}");
    }
    if problems.is_empty() {
        println!("the plan matches the build");
        Ok(())
    } else {
        Err(format!("{} modules do not match the plan", problems.len()).into())
    }
}

/// The lists of a plan, by module name.
#[derive(Debug, Default)]
struct Lists {
    builds: BTreeSet<String>,
    /// Each restored module, with the verb that the plan says Lake prints.
    restores: BTreeMap<String, Option<String>>,
    may_build: BTreeSet<String>,
    mismatch: BTreeSet<String>,
    unknown: BTreeSet<String>,
    up_to_date: BTreeSet<String>,
    /// The modules that the check expects in "mismatch".
    expect_mismatch: BTreeSet<String>,
}

impl Lists {
    fn of(plan: &Value) -> Result<Lists> {
        let names = |key: &str| -> Result<BTreeSet<String>> {
            let list = plan
                .get(key)
                .and_then(Value::as_array)
                .ok_or_else(|| format!("the plan has no list `{key}`"))?;
            Ok(list
                .iter()
                .filter_map(|v| v.as_str().or_else(|| v.get("module")?.as_str()))
                .map(str::to_owned)
                .collect())
        };
        let restores = plan
            .get("restores")
            .and_then(Value::as_array)
            .ok_or("the plan has no list `restores`")?
            .iter()
            .filter_map(|v| {
                let module = v.get("module")?.as_str()?.to_owned();
                let job = v.get("job").and_then(Value::as_str).map(as_lake_prints);
                Some((module, job))
            })
            .collect();
        Ok(Lists {
            builds: names("builds")?,
            restores,
            may_build: names("may_build")?,
            mismatch: names("mismatch")?,
            unknown: names("unknown")?,
            up_to_date: names("up_to_date")?,
            expect_mismatch: BTreeSet::new(),
        })
    }

    fn problems(&self, jobs: &BTreeMap<String, String>) -> Vec<String> {
        let mut out = Vec::new();
        for m in self.mismatch.difference(&self.expect_mismatch) {
            out.push(format!(
                "{m}: the plan has a mismatch that the check does not expect"
            ));
        }
        for m in &self.expect_mismatch {
            if !self.mismatch.contains(m) {
                out.push(format!(
                    "{m}: the check expects a mismatch, the plan has none"
                ));
            } else if !is_built(jobs, m) {
                let verb = jobs.get(m).map_or("no job line", String::as_str);
                out.push(format!(
                    "{m}: the check expects that Lake builds it, Lake: {verb}"
                ));
            }
        }
        for m in &self.builds {
            if !is_built(jobs, m) {
                let verb = jobs.get(m).map_or("no job line", String::as_str);
                out.push(format!("{m}: the plan says build, Lake: {verb}"));
            }
        }
        for (m, job) in &self.restores {
            let ok = match (jobs.get(m).map(String::as_str), job.as_deref()) {
                (None, _) => false,
                (Some(verb), Some(want)) => verb == want || verb == running(want),
                (Some(verb), None) => {
                    matches!(verb, "Unpacked" | "Unpacking" | "Reused" | "Reusing")
                }
            };
            if !ok {
                let verb = jobs.get(m).map_or("no job line", String::as_str);
                let want = job.as_deref().unwrap_or("Unpacked or Reused");
                out.push(format!("{m}: the plan says restore ({want}), Lake: {verb}"));
            }
        }
        for (m, verb) in jobs {
            let built = matches!(verb.as_str(), "Built" | "Building");
            let restored = matches!(
                verb.as_str(),
                "Unpacked" | "Unpacking" | "Reused" | "Reusing"
            );
            let wrong = if self.up_to_date.contains(m) {
                (built || restored).then_some("up to date")
            } else if self.restores.contains_key(m) {
                None
            } else if built
                && !self.builds.contains(m)
                && !self.may_build.contains(m)
                && !self.mismatch.contains(m)
                && !self.unknown.contains(m)
            {
                Some("nothing (the module is not in the plan)")
            } else {
                None
            };
            if let Some(said) = wrong {
                out.push(format!("{m}: the plan says {said}, Lake: {verb}"));
            }
        }
        out
    }
}

/// The verb of a job from the plan, with a capital letter as in the output of
/// Lake.
fn as_lake_prints(job: &str) -> String {
    let (first, rest) = job.split_at(job.len().min(1));
    first.to_uppercase() + rest
}

/// The verb of a job that failed, as `reportJob` prints it.
fn running(done: &str) -> &'static str {
    match done {
        "Replayed" => "Replaying",
        "Reused" => "Reusing",
        "Unpacked" => "Unpacking",
        _ => "",
    }
}

fn is_built(jobs: &BTreeMap<String, String>, module: &str) -> bool {
    jobs.get(module)
        .is_some_and(|v| matches!(v.as_str(), "Built" | "Building"))
}

/// The verb of each job in the output of `lake build -v`, by caption. A
/// caption with `:`, such as `Mathlib.Order.Basic:setup`, is not the job
/// of a module, and is left out.
fn jobs(log: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in log.lines() {
        let Some((_, rest)) = line.split_once("] ") else {
            continue;
        };
        if line
            .trim_start()
            .chars()
            .next()
            .is_none_or(|c| c.is_ascii())
        {
            continue;
        }
        let rest = rest.strip_prefix("(Optional) ").unwrap_or(rest);
        let mut words = rest.split(' ');
        let (Some(verb), Some(caption)) = (words.next(), words.next()) else {
            continue;
        };
        if caption.contains(':') || caption.is_empty() {
            continue;
        }
        out.insert(caption.to_owned(), verb.to_owned());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG: &str = "\
✔ [1/9] Replayed A
✔ [2/9] Built B (1.2s)
⚠ [3/9] Built C
warning: C.lean:1:0: a warning
✔ [4/9] Unpacked D
✔ [5/9] Built B:c.o
✖ [6/9] Building E
Build completed successfully (9 jobs).
";

    #[test]
    fn the_job_lines_give_the_verbs() {
        let jobs = jobs(LOG);
        let get = |m: &str| jobs.get(m).map(String::as_str);
        assert_eq!(get("A"), Some("Replayed"));
        assert_eq!(get("B"), Some("Built"));
        assert_eq!(get("C"), Some("Built"));
        assert_eq!(get("D"), Some("Unpacked"));
        assert_eq!(get("E"), Some("Building"));
        assert_eq!(jobs.len(), 5);
    }

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn a_plan_matches_or_says_where_not() {
        let jobs = jobs(LOG);
        let good = Lists {
            builds: set(&["B", "E"]),
            restores: restored(&[("D", Some("Unpacked"))]),
            may_build: set(&["C"]),
            up_to_date: set(&["A"]),
            ..Lists::default()
        };
        assert_eq!(good.problems(&jobs), Vec::<String>::new());
        let bad = Lists {
            builds: set(&["A"]),
            restores: restored(&[("B", None)]),
            up_to_date: set(&["D"]),
            ..Lists::default()
        };
        let problems = bad.problems(&jobs);
        assert_eq!(problems.len(), 5, "{problems:?}");
    }

    #[test]
    fn a_mismatch_must_be_expected_and_built() {
        let jobs = jobs("✔ [1/2] Replayed A\n✔ [2/2] Built B (1.2s)\n");
        let lists = |mismatch: &[&str], expect: &[&str]| Lists {
            mismatch: set(mismatch),
            expect_mismatch: set(expect),
            ..Lists::default()
        };
        // B is built: right if the check expects its mismatch.
        assert_eq!(lists(&["B"], &["B"]).problems(&jobs), Vec::<String>::new());
        // Not expected, expected but not in the plan (and then B is built
        // and in no list), or not built.
        assert_eq!(lists(&["B"], &[]).problems(&jobs).len(), 1);
        assert_eq!(lists(&[], &["B"]).problems(&jobs).len(), 2);
        let replayed = super::jobs("✔ [1/1] Replayed A\n");
        assert_eq!(lists(&["A"], &["A"]).problems(&replayed).len(), 1);
    }

    #[test]
    fn the_plan_gives_the_verb_in_lowercase() {
        assert_eq!(super::as_lake_prints("reused"), "Reused");
        assert_eq!(super::as_lake_prints(""), "");
    }

    fn restored(list: &[(&str, Option<&str>)]) -> BTreeMap<String, Option<String>> {
        list.iter()
            .map(|(m, job)| ((*m).to_owned(), job.map(str::to_owned)))
            .collect()
    }

    #[test]
    fn a_restore_needs_the_job_line_of_the_plan() {
        let jobs = jobs("✔ [1/2] Replayed A\n✔ [2/2] Unpacked D\n");
        let lists = |restores| Lists {
            restores,
            ..Lists::default()
        };
        // A is replayed: right if the plan says so.
        assert_eq!(
            lists(restored(&[("A", Some("Replayed"))])).problems(&jobs),
            Vec::<String>::new()
        );
        // Wrong with no verb in the plan, with another verb, or with no
        // job line.
        assert_eq!(lists(restored(&[("A", None)])).problems(&jobs).len(), 1);
        assert_eq!(
            lists(restored(&[("D", Some("Reused"))]))
                .problems(&jobs)
                .len(),
            1
        );
        assert_eq!(
            lists(restored(&[("Z", Some("Reused"))]))
                .problems(&jobs)
                .len(),
            1
        );
    }
}
