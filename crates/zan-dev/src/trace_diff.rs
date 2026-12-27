//! `zan-dev trace-diff`: compute the trace of each module of a workspace
//! with `zan-trace` and compare it with the `.trace` file that Lake wrote.
//!
//! The command reads each lakefile of the workspace with the probe of
//! `zan-probe`, which loads it with the Lake of the toolchain, for a
//! `lakefile.toml` too. The probe keeps its programs and its outputs in a
//! temporary directory, or its programs in `--tools DIR`, so the command
//! writes nothing in the workspace.
//!
//! It prints the number of modules in each class and one line for each
//! module that differs from its trace, with the first input that differs:
//!
//! ```text
//! Mathlib.Logic.Basic: lean > Mathlib/Logic/Basic.lean: zan 1a2b..., disk 3c4d...
//! ```
//!
//! `--json` prints the same as one JSON object. The command fails if a
//! module differs from its trace. An unknown module is not a failure: zan
//! does not compute its trace, and says why.
//!
//! A module has a mismatch if zan computes a custom target whose hash
//! does not give the saved trace (`Action::Mismatch`). A mismatch is a
//! failure, except for a module that `--expect-mismatch MODULE` names: a
//! test that edits a file of the target expects it. A named module with
//! no mismatch is a failure too.
//!
//! `--bytes` also writes each `.trace` and `.hash` file again and compares
//! the bytes with the file on the disk. See the `bytes` module.
//!
//! Lake writes the commit of the toolchain in each trace, or the value of
//! `LEAN_GITHASH` if it is set and not empty. The command does the same,
//! so run it with the environment of the build.

mod bytes;

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::path::PathBuf;

use serde_json::{Value, json};
use zan_imports::Name;
use zan_probe::Probe;
use zan_trace::{Action, Class, Report, trace_workspace};

use self::bytes::Bytes;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const USAGE: &str = "usage: zan-dev trace-diff WORKSPACE --toolchain DIR [--tools DIR] [--platform TARGET] [--expect-mismatch MODULE]... [--bytes] [--json]";

#[derive(Debug)]
struct Options {
    workspace: PathBuf,
    toolchain: PathBuf,
    tools: Option<PathBuf>,
    platform: Option<String>,
    expect_mismatch: BTreeSet<Name>,
    bytes: bool,
    json: bool,
}

fn parse_options(args: &[String]) -> Result<Options> {
    let mut workspace = None;
    let mut toolchain = None;
    let mut tools = None;
    let mut platform = None;
    let mut expect_mismatch = BTreeSet::new();
    let mut bytes = false;
    let mut json = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--toolchain" => toolchain = Some(PathBuf::from(value()?)),
            "--tools" => tools = Some(PathBuf::from(value()?)),
            "--platform" => platform = Some(value()?.clone()),
            "--expect-mismatch" => {
                expect_mismatch.insert(Name::parse(value()?));
            }
            "--bytes" => bytes = true,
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
        expect_mismatch,
        bytes,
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
    let probe = Probe::new(tools, scratch.path().join("probe"));
    let loaded = load(&opts.workspace, &probe, &toolchain, opts.platform.clone())?;
    let (tag, githash) = (&loaded.workspace.tag, &loaded.workspace.toolchain.githash);
    let reports = trace_workspace(&loaded.workspace);
    let summary = Summary::of(&reports, &opts.expect_mismatch);
    let bytes = opts.bytes.then(|| Bytes::of(&loaded.workspace, &reports));
    if opts.json {
        let mut report = report_json(tag, githash, &summary, &reports);
        if let Some(bytes) = &bytes {
            report["bytes"] = bytes.to_json();
        }
        println!("{report}");
    } else {
        print_text(tag, githash, &summary, &reports);
        if let Some(bytes) = &bytes {
            bytes.print();
        }
    }
    for name in &summary.missing {
        eprintln!("expected a mismatch: {name}: zan has none");
    }
    if summary.failures > 0 {
        return Err(format!(
            "{} modules differ from their traces or have a mismatch that the test does not expect",
            summary.failures
        )
        .into());
    }
    match bytes.map_or(0, |b| b.faults.len()) {
        0 => Ok(()),
        n => Err(format!("{n} files are not the bytes that zan writes").into()),
    }
}

/// Read the workspace at `dir` for `zan-plan`, with the environment of
/// this process as the environment of Lake. `LAKE_CACHE_DIR` must be set:
/// zan cannot know the cache of a Lake that runs without zan.
pub(crate) fn load(
    dir: &std::path::Path,
    probe: &Probe,
    toolchain: &zan_probe::Toolchain,
    platform: Option<String>,
) -> Result<zan_plan::Loaded> {
    load_with(dir, probe, toolchain, platform, false)
}

/// [`load`]. If `lake` is true, Lake's `translate-config` reads each
/// lakefile in place of the probe, as on Windows.
pub(crate) fn load_with(
    dir: &std::path::Path,
    probe: &Probe,
    toolchain: &zan_probe::Toolchain,
    platform: Option<String>,
    lake: bool,
) -> Result<zan_plan::Loaded> {
    let tag = toolchain
        .release()
        .map(ToString::to_string)
        .ok_or("the toolchain has no release version")?;
    let githash = match std::env::var("LEAN_GITHASH") {
        Ok(v) if !v.is_empty() => v,
        _ => toolchain.githash().to_owned(),
    };
    let env = zan_plan::LakeEnv::new(|k| std::env::var_os(k), std::env::current_dir()?)
        .ok_or("set LAKE_CACHE_DIR to the value that the build used")?;
    let mut reader = if lake {
        zan_plan::Reader::with_lake(probe, toolchain)
    } else {
        zan_plan::Reader::new(probe, toolchain)
    };
    let found = zan_workspace::find_root(dir, None)?;
    let ws = zan_workspace::Workspace::load(&found, &mut reader)?;
    let setup = zan_plan::Setup {
        tag,
        githash,
        platform,
        env,
    };
    Ok(zan_plan::load(&ws, reader.outputs(), &setup)?)
}

/// The number of modules in each class.
#[derive(Debug, Default)]
struct Summary {
    same_tree: usize,
    same_dep_hash: usize,
    differs: usize,
    unknown: BTreeMap<&'static str, usize>,
    recorded: usize,
    recorded_differs: usize,
    no_trace: usize,
    /// The modules with a mismatch that the test does not expect.
    mismatch: usize,
    /// The modules with a mismatch that the test expects.
    mismatch_expected: usize,
    /// The modules that the test expects a mismatch for, and that have
    /// none.
    missing: Vec<Name>,
    /// The modules that differ, the recorded modules that differ, and
    /// each mismatch that is not as the test expects.
    failures: usize,
}

impl Summary {
    fn of(reports: &[Report], expect_mismatch: &BTreeSet<Name>) -> Summary {
        let mut s = Summary::default();
        let mut found = BTreeSet::new();
        for r in reports {
            if matches!(r.action, Action::Mismatch(_)) {
                if expect_mismatch.contains(&r.module) {
                    s.mismatch_expected += 1;
                    found.insert(&r.module);
                } else {
                    s.mismatch += 1;
                }
                continue;
            }
            match &r.class {
                Class::SameTree => s.same_tree += 1,
                Class::SameDepHash => s.same_dep_hash += 1,
                Class::Differs(_) => s.differs += 1,
                Class::Unknown(u) => *s.unknown.entry(u.kind()).or_default() += 1,
                Class::Recorded(None) => s.recorded += 1,
                Class::Recorded(Some(_)) => s.recorded_differs += 1,
                Class::NoTrace => s.no_trace += 1,
            }
        }
        s.missing = expect_mismatch
            .iter()
            .filter(|n| !found.contains(n))
            .cloned()
            .collect();
        s.failures = s.differs + s.recorded_differs + s.mismatch + s.missing.len();
        s
    }

    fn unknown_total(&self) -> usize {
        self.unknown.values().sum()
    }
}

fn print_text(tag: &str, githash: &str, s: &Summary, reports: &[Report]) {
    println!("toolchain {tag} ({githash}), {} modules", reports.len());
    println!("{:>8}  same tree", s.same_tree);
    println!("{:>8}  same depHash, no tree on the disk", s.same_dep_hash);
    println!("{:>8}  differs", s.differs);
    println!("{:>8}  mismatch", s.mismatch);
    println!("{:>8}  mismatch, expected", s.mismatch_expected);
    println!("{:>8}  unknown", s.unknown_total());
    for (kind, n) in &s.unknown {
        println!("{n:>8}    {kind}");
    }
    println!("{:>8}  recorded, the same", s.recorded);
    println!("{:>8}  recorded, differs", s.recorded_differs);
    println!("{:>8}  no trace", s.no_trace);
    for r in reports {
        if let Action::Mismatch(why) = &r.action {
            println!("mismatch: {}: {why}", r.module);
            continue;
        }
        match &r.class {
            Class::Differs(d) => println!("differs: {}: {d}", r.module),
            Class::Recorded(Some(d)) => println!("recorded, differs: {}: {d}", r.module),
            // An unknown import only repeats the reason of the import.
            Class::Unknown(u) if u.kind() != "import" => {
                println!("unknown: {}: {u}", r.module);
            }
            _ => {}
        }
    }
}

fn report_json(tag: &str, githash: &str, s: &Summary, reports: &[Report]) -> Value {
    let modules: Vec<Value> = reports.iter().map(module_json).collect();
    json!({
        "tag": tag,
        "githash": githash,
        "counts": {
            "same_tree": s.same_tree,
            "same_dep_hash": s.same_dep_hash,
            "differs": s.differs,
            "mismatch": s.mismatch,
            "mismatch_expected": s.mismatch_expected,
            "unknown": s.unknown_total(),
            "unknown_by_kind": s.unknown,
            "recorded": s.recorded,
            "recorded_differs": s.recorded_differs,
            "no_trace": s.no_trace,
        },
        "missing_mismatch": s.missing.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "modules": modules,
    })
}

fn module_json(r: &Report) -> Value {
    let (class, reason, difference) = match &r.class {
        Class::SameTree => ("same_tree", None, None),
        Class::SameDepHash => ("same_dep_hash", None, None),
        Class::Differs(d) => ("differs", None, Some(d)),
        Class::Unknown(u) => ("unknown", Some(u), None),
        Class::Recorded(d) => ("recorded", None, d.as_ref()),
        Class::NoTrace => ("no_trace", None, None),
    };
    let mismatch = match &r.action {
        Action::Mismatch(why) => Some(why),
        _ => None,
    };
    json!({
        "module": r.module.to_string(),
        "package": r.package.as_ref().map(ToString::to_string),
        "library": r.library.as_ref().map(ToString::to_string),
        "trace": r.trace.as_ref().map(|p| p.display().to_string()),
        "class": class,
        "reason_kind": reason.map(zan_trace::Unknown::kind),
        "reason": reason.map(ToString::to_string),
        "difference": difference.map(|d| json!({"path": d.path, "zan": d.ours, "disk": d.disk})),
        "mismatch": mismatch,
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn the_options_need_a_workspace_and_a_toolchain() {
        let args = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert!(parse_options(&args(&["ws"])).is_err());
        let opts = parse_options(&args(&["ws", "--toolchain", "t", "--json"]))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(opts.workspace, Path::new("ws"));
        assert!(opts.json);
        assert!(parse_options(&args(&["ws", "--toolchain", "t", "--nope"])).is_err());
        let opts = parse_options(&args(&[
            "ws",
            "--toolchain",
            "t",
            "--expect-mismatch",
            "A.B",
            "--expect-mismatch",
            "C",
        ]))
        .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(opts.expect_mismatch.len(), 2);
        assert!(opts.expect_mismatch.contains(&Name::parse("A.B")));
    }

    #[test]
    fn a_mismatch_fails_unless_the_test_expects_it() {
        let report = |module: &str, action: Action| Report {
            module: Name::parse(module),
            package: None,
            library: None,
            trace: None,
            class: Class::SameTree,
            action,
            shows_log: false,
            warnings: Vec::new(),
        };
        let reports = [
            report("A", Action::Mismatch("x".to_owned())),
            report("B", Action::UpToDate),
        ];
        let none = BTreeSet::new();
        let s = Summary::of(&reports, &none);
        assert_eq!((s.mismatch, s.same_tree, s.failures), (1, 1, 1));
        let a: BTreeSet<Name> = [Name::parse("A")].into_iter().collect();
        let s = Summary::of(&reports, &a);
        assert_eq!((s.mismatch, s.mismatch_expected, s.failures), (0, 1, 0));
        let b: BTreeSet<Name> = [Name::parse("B")].into_iter().collect();
        let s = Summary::of(&reports, &b);
        assert_eq!((s.mismatch, s.missing.len(), s.failures), (1, 1, 2));
    }
}
