//! `zan-dev bench`: time the commands of zan 0.1 against elan and Lake.
//!
//! Each scenario runs one command with zan and the same command with elan
//! and Lake, in the same project, with the same toolchain. The tools run in
//! turn: first some warm-up runs, then the measured runs, with the order of
//! the tools reversed on each second run (spec 13.9). zan-dev records the
//! load before and after each scenario, the machine and the versions, and
//! writes all numbers as JSON and as a table.

use std::collections::BTreeSet;
use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::measure::{self, Samples};
use crate::replay::parse_header;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// The directory of the records of zan in a project. A first run starts
/// without it, as in a project that zan has never seen.
const ZAN_DIR: &str = ".lake/zan";

/// The records of the `setup-file` memo of the `lake` proxy: the
/// directories of zan 0.0.5 and older, of zan 0.0.6 to 0.0.8, and of the
/// newer zan.
const SETUP_RECORDS: [&str; 3] = [
    ".lake/zan/setup-file-v1",
    ".lake/zan/setup-file-v2",
    ".lake/zan/setup-file-v3",
];

/// The record of `lake env` of the `lake` proxy.
const ENV_RECORD: &str = ".lake/zan/env-v1.json";

/// The record of the last `cache get` of the Mathlib cache that left
/// nothing to do.
const MATHLIB_CACHE_RECORD: &str = ".lake/zan/mathlib-cache-v1";

const USAGE: &str = "usage: zan-dev bench --project DIR --zan DIR [--elan DIR] [--file FILE] [--runs N] [--warmup N] [--only ID]... [--out FILE]";

#[derive(Debug)]
struct Options {
    project: PathBuf,
    /// The directory with `zan` and its proxies `lean`, `lake` and `elan`.
    zan: PathBuf,
    /// The directory of the proxies of elan.
    elan: Option<PathBuf>,
    /// The file for `lake setup-file`, relative to the project.
    file: Option<PathBuf>,
    runs: usize,
    warmup: usize,
    only: Vec<String>,
    out: PathBuf,
}

fn parse_options(args: &[String]) -> Result<Options> {
    let mut project = None;
    let mut zan = None;
    let mut options = Options {
        project: PathBuf::new(),
        zan: PathBuf::new(),
        elan: std::env::var_os("HOME")
            .map(|home| Path::new(&home).join(".elan/bin"))
            .filter(|dir| dir.is_dir()),
        file: None,
        runs: 10,
        warmup: 3,
        only: Vec::new(),
        out: PathBuf::from("bench.json"),
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("`{arg}` needs a value"));
        match arg.as_str() {
            "--project" => project = Some(PathBuf::from(value()?)),
            "--zan" => zan = Some(PathBuf::from(value()?)),
            "--elan" => options.elan = Some(fs::canonicalize(value()?)?),
            "--file" => options.file = Some(PathBuf::from(value()?)),
            "--runs" => options.runs = value()?.parse::<usize>()?.max(1),
            "--warmup" => options.warmup = value()?.parse()?,
            "--only" => options.only.push(value()?.clone()),
            "--out" => options.out = PathBuf::from(value()?),
            other => return Err(format!("unknown option `{other}`\n{USAGE}").into()),
        }
    }
    options.project = fs::canonicalize(project.ok_or(USAGE)?)?;
    options.zan = fs::canonicalize(zan.ok_or(USAGE)?)?;
    Ok(options)
}

/// One tool in a scenario.
#[derive(Debug)]
struct Side {
    /// `zan`, `elan` or `direct`.
    tool: &'static str,
    program: PathBuf,
    args: Vec<String>,
    stdin: Option<Vec<u8>>,
    /// The paths to remove before each run, so that each run is a first
    /// run: [`ZAN_DIR`] for zan, nothing for Lake.
    reset: Vec<PathBuf>,
    /// The records of the scenario. Each run after a reset must write one
    /// of them again, else it was not a first run, and the scenario fails.
    records: Vec<PathBuf>,
    /// `PATH` for the run.
    path: OsString,
}

impl Side {
    fn command(&self, cwd: &Path) -> Command {
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .current_dir(cwd)
            .env("PATH", &self.path);
        command
    }

    fn text(&self) -> String {
        let mut words = vec![self.program.display().to_string()];
        words.extend(self.args.iter().cloned());
        words.join(" ")
    }
}

#[derive(Debug)]
struct Scenario {
    id: &'static str,
    what: String,
    sides: Vec<Side>,
}

/// The measured runs of one tool.
#[derive(Debug, Default)]
struct Measured {
    wall: Vec<Duration>,
    cpu: Vec<Duration>,
    max_rss: Option<u64>,
    codes: BTreeSet<Option<i32>>,
    /// The error output of the first run that failed.
    failure: Option<String>,
}

/// The tools of the project: the proxies of zan and elan, and the programs
/// of the toolchain.
#[derive(Debug)]
struct Tools {
    zan: PathBuf,
    elan: Option<PathBuf>,
    toolchain_bin: Option<PathBuf>,
}

impl Tools {
    fn find(options: &Options) -> Tools {
        let mut which = Command::new(options.zan.join(exe("zan")));
        which
            .args(["toolchain", "which", "lean"])
            .current_dir(&options.project);
        let toolchain_bin = measure::output(which)
            .and_then(|text| Path::new(text.trim()).parent().map(Path::to_path_buf));
        Tools {
            zan: options.zan.clone(),
            elan: options.elan.clone(),
            toolchain_bin,
        }
    }

    /// `PATH` with `dir` first and without the directories of zan and elan.
    fn path(&self, dir: Option<&Path>) -> OsString {
        let mut remove = vec![self.zan.as_path()];
        remove.extend(self.elan.as_deref());
        measure::path_with(dir, &remove)
    }

    /// The same command with the proxy `program` of zan and of elan.
    fn both(&self, program: &str, args: &[&str]) -> Vec<Side> {
        let args: Vec<String> = args.iter().map(|&arg| arg.to_owned()).collect();
        let mut sides = vec![Side {
            tool: "zan",
            program: self.zan.join(exe(program)),
            args: args.clone(),
            stdin: None,
            reset: Vec::new(),
            records: Vec::new(),
            path: self.path(Some(&self.zan)),
        }];
        if let Some(elan) = &self.elan {
            sides.push(Side {
                tool: "elan",
                program: elan.join(exe(program)),
                args,
                stdin: None,
                reset: Vec::new(),
                records: Vec::new(),
                path: self.path(Some(elan)),
            });
        }
        sides
    }
}

fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// The file for `lake setup-file`: the one of `--file`, else the first Lean
/// file in the root of the project.
fn setup_file(options: &Options) -> Option<PathBuf> {
    if let Some(file) = &options.file {
        return Some(file.clone());
    }
    let mut files: Vec<PathBuf> = fs::read_dir(&options.project)
        .ok()?
        .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
        .map(PathBuf::from)
        .filter(|name| {
            name.extension().is_some_and(|e| e == "lean") && name != Path::new("lakefile.lean")
        })
        .collect();
    files.sort();
    files.into_iter().next()
}

fn uses_mathlib(project: &Path) -> bool {
    fs::read(project.join("lake-manifest.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|manifest| {
            manifest["packages"]
                .as_array()
                .map(|packages| packages.iter().any(|p| p["name"] == "mathlib"))
        })
        .unwrap_or(false)
}

fn scenarios(options: &Options, tools: &Tools) -> Result<Vec<Scenario>> {
    let mut list = Vec::new();
    let mut lean = tools.both("lean", &["--version"]);
    if let Some(bin) = &tools.toolchain_bin {
        lean.push(Side {
            tool: "direct",
            program: bin.join(exe("lean")),
            args: vec!["--version".to_owned()],
            stdin: None,
            reset: Vec::new(),
            records: Vec::new(),
            path: tools.path(None),
        });
    }
    list.push(Scenario {
        id: "lean-version",
        what: "`lean --version` through the proxy (S1)".to_owned(),
        sides: lean,
    });
    let mut sides = tools.both("lake", &["env", "true"]);
    first_run(&mut sides, &options.project, &[ENV_RECORD]);
    list.push(Scenario {
        id: "lake-env-first",
        what: "`lake env true` in a project that zan has never seen".to_owned(),
        sides,
    });
    list.push(Scenario {
        id: "lake-env",
        what: "`lake env true` in the project (S2)".to_owned(),
        sides: tools.both("lake", &["env", "true"]),
    });
    if let Some(file) = setup_file(options) {
        let text = fs::read_to_string(options.project.join(&file))?;
        let header = parse_header(&text).to_json_line();
        let name = file.to_string_lossy().into_owned();
        for (id, what, reset) in [
            (
                "setup-file-first",
                "`lake setup-file` in a project that zan has never seen",
                true,
            ),
            (
                "setup-file-repeat",
                "`lake setup-file` again with no change (S3)",
                false,
            ),
        ] {
            let mut sides = tools.both("lake", &["setup-file", &name, "-"]);
            for side in &mut sides {
                side.stdin = Some(header.clone());
            }
            if reset {
                first_run(&mut sides, &options.project, &SETUP_RECORDS);
            }
            list.push(Scenario {
                id,
                what: what.to_owned(),
                sides,
            });
        }
    }
    list.push(Scenario {
        id: "elan-show",
        what: "`elan show` in the project".to_owned(),
        sides: tools.both("elan", &["show"]),
    });
    if uses_mathlib(&options.project) {
        let mut sides = tools.both("lake", &["exe", "cache", "get"]);
        first_run(&mut sides, &options.project, &[MATHLIB_CACHE_RECORD]);
        list.push(Scenario {
            id: "cache-get-first",
            what: cache_get_first_text(&options.project),
            sides,
        });
        list.push(Scenario {
            id: "cache-get",
            what: "`lake exe cache get` with all files there (S6)".to_owned(),
            sides: tools.both("lake", &["exe", "cache", "get"]),
        });
    }
    if !options.only.is_empty() {
        list.retain(|scenario| options.only.iter().any(|id| id == scenario.id));
    }
    Ok(list)
}

/// The text of `cache-get-first`. In a project that zan has never seen,
/// zan runs Lake before the full check if the lakefile is newer than the
/// manifest, as it often is in a git clone. If the times of the project
/// are not so, the scenario has no run of Lake, and the text says so.
fn cache_get_first_text(project: &Path) -> String {
    let text = "`lake exe cache get` with all files there, in a project that zan has never seen (the full check)";
    if lakefile_is_newer(project) {
        format!("{text}; the lakefile is newer than the manifest, so zan runs Lake first")
    } else {
        format!(
            "{text}; the lakefile is not newer than the manifest, so zan does not run Lake first, as it would in a git clone where the lakefile is newer"
        )
    }
}

/// The lakefile of `project` is newer than its manifest.
fn lakefile_is_newer(project: &Path) -> bool {
    let modified = |name: &str| {
        fs::metadata(project.join(name))
            .and_then(|meta| meta.modified())
            .ok()
    };
    let lakefile = modified("lakefile.lean").or_else(|| modified("lakefile.toml"));
    match (lakefile, modified("lake-manifest.json")) {
        (Some(lakefile), Some(manifest)) => lakefile > manifest,
        _ => false,
    }
}

/// Make each run of zan in `sides` a first run: remove [`ZAN_DIR`] of
/// `project` before each run, and check that the run writes one of the
/// `records` again. Lake keeps all its files.
fn first_run(sides: &mut [Side], project: &Path, records: &[&str]) {
    for side in sides.iter_mut().filter(|side| side.tool == "zan") {
        side.reset = vec![project.join(ZAN_DIR)];
        side.records = records.iter().map(|record| project.join(record)).collect();
    }
}

/// Remove the reset paths of `side`, and check that they and the records
/// are gone.
fn reset(side: &Side) -> Result<()> {
    for path in &side.reset {
        let removed = match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
            Ok(_) => fs::remove_file(path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        };
        if let Err(e) = removed {
            return Err(format!("cannot remove {}: {e}", path.display()).into());
        }
    }
    for path in side.reset.iter().chain(&side.records) {
        if fs::symlink_metadata(path).is_ok() {
            return Err(format!("{} is still there after the reset", path.display()).into());
        }
    }
    Ok(())
}

/// `path` is a record: a file, or a directory with at least one entry.
fn is_record(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::read_dir(path).is_ok_and(|mut dir| dir.next().is_some()),
        Ok(_) => true,
        Err(_) => false,
    }
}

/// After a run of `side` that started with no record, check that the run
/// wrote one. A run that wrote none did not do the work of a first run,
/// so its time must not count as one.
fn check_first_run(scenario: &Scenario, side: &Side) -> Result<()> {
    if side.records.is_empty() || side.records.iter().any(|path| is_record(path)) {
        return Ok(());
    }
    let paths: Vec<String> = side
        .records
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    Err(format!(
        "{} {}: the run wrote no record ({}), so it was not a first run",
        scenario.id,
        side.tool,
        paths.join(", ")
    )
    .into())
}

/// Run the scenario: the warm-up runs, then the measured runs, with the
/// order of the tools reversed on each second run.
fn measure_scenario(scenario: &Scenario, options: &Options) -> Result<Vec<Measured>> {
    let mut measured: Vec<Measured> = scenario.sides.iter().map(|_| Measured::default()).collect();
    for _ in 0..options.warmup {
        for (side, result) in scenario.sides.iter().zip(&mut measured) {
            reset(side)?;
            let run = measure::run(
                &mut side.command(&options.project),
                side.stdin.as_deref(),
                true,
            )?;
            check_first_run(scenario, side)?;
            if run.code != Some(0) && result.failure.is_none() {
                let text = String::from_utf8_lossy(&run.stderr);
                let tail: Vec<&str> = text.lines().rev().take(5).collect();
                let tail: Vec<&str> = tail.into_iter().rev().collect();
                result.failure = Some(tail.join("\n"));
            }
        }
    }
    let mut order: Vec<usize> = (0..scenario.sides.len()).collect();
    for _ in 0..options.runs {
        for &i in &order {
            let side = &scenario.sides[i];
            reset(side)?;
            let run = measure::run(
                &mut side.command(&options.project),
                side.stdin.as_deref(),
                false,
            )?;
            check_first_run(scenario, side)?;
            let result = &mut measured[i];
            result.wall.push(run.wall);
            result.cpu.extend(run.cpu);
            result.max_rss = result.max_rss.max(run.max_rss);
            result.codes.insert(run.code);
        }
        order.reverse();
    }
    Ok(measured)
}

pub(crate) fn run(args: &[String]) -> Result<()> {
    let options = parse_options(args)?;
    let tools = Tools::find(&options);
    let list = scenarios(&options, &tools)?;
    let load = measure::load();
    println!(
        "{}: {} scenarios, {} warm-up and {} measured runs each, load {} on {} cores{}",
        options.project.display(),
        list.len(),
        options.warmup,
        options.runs,
        measure::load_text(load),
        measure::cores(),
        if measure::is_loaded(load) {
            " (loaded)"
        } else {
            ""
        },
    );
    println!(
        "{:<18} {:<7} {:>9} {:>21} {:>9} {:>9} {:>6}  load",
        "scenario", "tool", "median", "95% interval", "cpu", "peak RSS", "x zan"
    );
    let mut results = Vec::new();
    let mut failed = Vec::new();
    for scenario in &list {
        let before = measure::load();
        let measured = match measure_scenario(scenario, &options) {
            Ok(measured) => measured,
            Err(e) => {
                println!("{:<18} failed: {e}", scenario.id);
                results.push(json!({
                    "id": scenario.id,
                    "what": scenario.what,
                    "error": e.to_string(),
                    "results": [],
                }));
                failed.push(scenario.id);
                continue;
            }
        };
        let after = measure::load();
        results.push(scenario_json(scenario, &measured, before, after));
        print_rows(scenario, &measured, before, after);
    }
    let report = json!({
        "date": SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
        "machine": measure::machine(),
        "versions": versions(&options, &tools),
        "project": project_json(&options.project),
        "method": {
            "warmup": options.warmup,
            "runs": options.runs,
            "order": "alternating",
            "loaded_above": "a 1-minute load of 0.5 for each core",
        },
        "scenarios": results,
        // A child that execve runs from zan-dev keeps the peak resident set of
        // zan-dev as its start value on Linux, so no max_rss_bytes is below it.
        "zan_dev_peak_rss_bytes": measure::own_peak(),
    });
    fs::write(&options.out, serde_json::to_string_pretty(&report)? + "\n")?;
    println!("wrote {}", options.out.display());
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!("these scenarios failed: {}", failed.join(", ")).into())
    }
}

fn versions(options: &Options, tools: &Tools) -> Value {
    let cwd = &options.project;
    let version = |program: Option<PathBuf>| program.and_then(|p| measure::version(&p, cwd));
    json!({
        "zan": version(Some(tools.zan.join(exe("zan")))),
        "elan": version(tools.elan.as_ref().map(|dir| dir.join(exe("elan")))),
        "lean": version(tools.toolchain_bin.as_ref().map(|dir| dir.join(exe("lean")))),
        "lake": version(tools.toolchain_bin.as_ref().map(|dir| dir.join(exe("lake")))),
    })
}

fn project_json(project: &Path) -> Value {
    let mut git = Command::new("git");
    git.arg("-C").arg(project).args(["rev-parse", "HEAD"]);
    json!({
        "path": project,
        "toolchain": fs::read_to_string(project.join("lean-toolchain")).ok().map(|t| t.trim().to_owned()),
        "revision": measure::output(git).map(|text| text.trim().to_owned()),
        "mathlib": uses_mathlib(project),
    })
}

fn scenario_json(
    scenario: &Scenario,
    measured: &[Measured],
    before: Option<[f64; 3]>,
    after: Option<[f64; 3]>,
) -> Value {
    let results: Vec<Value> = scenario
        .sides
        .iter()
        .zip(measured)
        .map(|(side, result)| {
            json!({
                "tool": side.tool,
                "command": side.text(),
                "first_run": !side.reset.is_empty(),
                "exit_codes": result.codes.iter().collect::<Vec<_>>(),
                "failure": result.failure,
                "wall_ms": Samples::new(result.wall.iter().copied()).to_json(),
                "cpu_ms": if result.cpu.is_empty() {
                    Value::Null
                } else {
                    Samples::new(result.cpu.iter().copied()).to_json()
                },
                "max_rss_bytes": result.max_rss,
            })
        })
        .collect();
    json!({
        "id": scenario.id,
        "what": scenario.what,
        "load_before": measure::load_json(before),
        "load_after": measure::load_json(after),
        "loaded": measure::is_loaded(before) || measure::is_loaded(after),
        "results": results,
    })
}

#[allow(clippy::cast_precision_loss, reason = "sizes are far below 2^52")]
fn print_rows(
    scenario: &Scenario,
    measured: &[Measured],
    before: Option<[f64; 3]>,
    after: Option<[f64; 3]>,
) {
    let zan = scenario
        .sides
        .iter()
        .zip(measured)
        .find(|(side, _)| side.tool == "zan")
        .and_then(|(_, result)| Samples::new(result.wall.iter().copied()).median());
    for (side, result) in scenario.sides.iter().zip(measured) {
        let wall = Samples::new(result.wall.iter().copied());
        let cpu = Samples::new(result.cpu.iter().copied());
        let interval = format!(
            "{} to {}",
            measure::ms_text(wall.quantile(0.025)),
            measure::ms_text(wall.quantile(0.975))
        );
        let rss = result
            .max_rss
            .map_or_else(|| "-".to_owned(), |b| format!("{:.0} MB", b as f64 / 1e6));
        let ratio = match (wall.median(), zan) {
            (Some(m), Some(z)) if side.tool != "zan" && z > 0.0 => format!("{:.1}", m / z),
            _ => String::new(),
        };
        let failed = if result.codes.iter().any(|code| *code != Some(0)) {
            format!(
                "  exit {:?}",
                result.codes.iter().flatten().collect::<Vec<_>>()
            )
        } else {
            String::new()
        };
        println!(
            "{:<18} {:<7} {:>9} {:>21} {:>9} {:>9} {:>6}  {} -> {}{failed}",
            scenario.id,
            side.tool,
            measure::ms_text(wall.median()),
            interval,
            measure::ms_text(cpu.median()),
            rss,
            ratio,
            measure::load_text(before)
                .split(',')
                .next()
                .unwrap_or_default(),
            measure::load_text(after)
                .split(',')
                .next()
                .unwrap_or_default(),
        );
        if let Some(failure) = &result.failure {
            for line in failure.lines() {
                println!("    {line}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_setup_file_is_the_first_lean_file() {
        let dir = std::env::temp_dir().join(format!("zan-dev-bench-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        for name in ["lakefile.lean", "Main.lean", "B.lean", "notes.txt"] {
            fs::write(dir.join(name), "").unwrap();
        }
        let options = Options {
            project: dir.clone(),
            zan: dir.clone(),
            elan: None,
            file: None,
            runs: 1,
            warmup: 0,
            only: Vec::new(),
            out: dir.join("bench.json"),
        };
        assert_eq!(setup_file(&options), Some(PathBuf::from("B.lean")));
        assert!(!uses_mathlib(&dir));
        fs::write(
            dir.join("lake-manifest.json"),
            r#"{"packages":[{"name":"mathlib"}]}"#,
        )
        .unwrap();
        assert!(uses_mathlib(&dir));
        fs::remove_dir_all(&dir).unwrap();
    }

    fn options(project: &Path) -> Options {
        Options {
            project: project.to_path_buf(),
            zan: project.join("zan-bin"),
            elan: Some(project.join("elan-bin")),
            file: None,
            runs: 2,
            warmup: 1,
            only: Vec::new(),
            out: project.join("bench.json"),
        }
    }

    #[test]
    fn first_runs_remove_only_the_records_of_zan() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path();
        fs::write(project.join("Main.lean"), "import Mathlib\n").unwrap();
        fs::write(
            project.join("lake-manifest.json"),
            r#"{"packages":[{"name":"mathlib"}]}"#,
        )
        .unwrap();
        let options = options(project);
        let tools = Tools {
            zan: options.zan.clone(),
            elan: options.elan.clone(),
            toolchain_bin: None,
        };
        let list = scenarios(&options, &tools).unwrap();
        let ids: Vec<&str> = list.iter().map(|scenario| scenario.id).collect();
        assert_eq!(
            ids,
            [
                "lean-version",
                "lake-env-first",
                "lake-env",
                "setup-file-first",
                "setup-file-repeat",
                "elan-show",
                "cache-get-first",
                "cache-get",
            ]
        );
        let sides = |id: &str, tool: &str| -> (Vec<PathBuf>, Vec<PathBuf>) {
            let scenario = list.iter().find(|scenario| scenario.id == id).unwrap();
            let side = scenario
                .sides
                .iter()
                .find(|side| side.tool == tool)
                .unwrap();
            (side.reset.clone(), side.records.clone())
        };
        let zan = vec![project.join(".lake/zan")];
        assert_eq!(
            sides("lake-env-first", "zan"),
            (zan.clone(), vec![project.join(".lake/zan/env-v1.json")])
        );
        assert_eq!(
            sides("cache-get-first", "zan"),
            (
                zan.clone(),
                vec![project.join(".lake/zan/mathlib-cache-v1")]
            )
        );
        assert_eq!(
            sides("setup-file-first", "zan"),
            (
                zan,
                vec![
                    project.join(".lake/zan/setup-file-v1"),
                    project.join(".lake/zan/setup-file-v2"),
                    project.join(".lake/zan/setup-file-v3")
                ]
            )
        );
        let nothing = (Vec::new(), Vec::new());
        for scenario in &list {
            assert_eq!(sides(scenario.id, "elan"), nothing, "{}", scenario.id);
            if !scenario.id.ends_with("-first") {
                assert_eq!(sides(scenario.id, "zan"), nothing, "{}", scenario.id);
            }
        }
    }

    #[test]
    fn the_text_says_if_the_times_hide_the_run_of_lake() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path();
        let set = |name: &str, seconds: u64| {
            let path = project.join(name);
            fs::write(&path, "").unwrap();
            let time = UNIX_EPOCH + Duration::from_secs(seconds);
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(time)
                .unwrap();
        };
        set("lake-manifest.json", 1_000_000);
        set("lakefile.lean", 2_000_000);
        assert!(lakefile_is_newer(project));
        assert!(cache_get_first_text(project).contains("so zan runs Lake first"));
        set("lakefile.lean", 1_000_000);
        assert!(!lakefile_is_newer(project));
        assert!(cache_get_first_text(project).contains("does not run Lake first"));
    }

    #[test]
    fn a_reset_removes_files_and_directories() {
        let dir = tempfile::tempdir().unwrap();
        let zan = dir.path().join(".lake/zan");
        let file = zan.join("env-v1.json");
        let records = zan.join("setup-file-v1");
        fs::create_dir_all(&records).unwrap();
        fs::write(&file, "{}").unwrap();
        fs::write(records.join("a"), "").unwrap();
        let side = Side {
            tool: "zan",
            program: PathBuf::from("true"),
            args: Vec::new(),
            stdin: None,
            reset: vec![zan.clone(), dir.path().join("missing")],
            records: vec![file.clone(), records.clone()],
            path: OsString::new(),
        };
        let scenario = Scenario {
            id: "x-first",
            what: String::new(),
            sides: Vec::new(),
        };
        check_first_run(&scenario, &side).unwrap();
        reset(&side).unwrap();
        assert!(!zan.exists());
        let error = check_first_run(&scenario, &side).unwrap_err().to_string();
        assert!(error.contains("not a first run"), "{error}");
        // An empty directory is no record.
        fs::create_dir_all(&records).unwrap();
        assert!(check_first_run(&scenario, &side).is_err());
        reset(&side).unwrap();
        assert!(!zan.exists());
    }

    /// A first run that writes no record fails the scenario, and gives no
    /// number.
    #[cfg(unix)]
    #[test]
    fn a_run_that_writes_no_record_is_not_a_first_run() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path();
        let record = project.join(".lake/zan/env-v1.json");
        let side = |script: &str| Side {
            tool: "zan",
            program: PathBuf::from("/bin/sh"),
            args: vec!["-c".to_owned(), script.to_owned()],
            stdin: None,
            reset: vec![project.join(".lake/zan")],
            records: vec![record.clone()],
            path: std::env::var_os("PATH").unwrap_or_default(),
        };
        let options = options(project);
        let writes = Scenario {
            id: "lake-env-first",
            what: String::new(),
            sides: vec![side(
                "mkdir -p .lake/zan && echo {} > .lake/zan/env-v1.json",
            )],
        };
        let measured = measure_scenario(&writes, &options).unwrap();
        assert_eq!(measured[0].wall.len(), 2);
        assert!(record.exists());
        // The record of the last run is there, but the reset removes it, so
        // a program that writes nothing fails.
        let reads = Scenario {
            id: "lake-env-first",
            what: String::new(),
            sides: vec![side("cat .lake/zan/env-v1.json || true")],
        };
        let error = measure_scenario(&reads, &options).unwrap_err().to_string();
        assert!(error.contains("not a first run"), "{error}");
        assert!(!record.exists());
    }
}
