//! Compare the probe with Lake itself, on real packages.
//!
//! For each package, the probe loads the configuration, and
//! [`Probe::ask_lake`] asks the toolchain's Lake for it with
//! `translate-config toml`, as zan does when the probe cannot run. The test
//! compares the parts that both give, and times the warm cache hit.
//!
//! It needs a toolchain and a directory with one package in each
//! subdirectory, so it runs only when both are set:
//!
//! ```text
//! ZAN_PROBE_TOOLCHAIN=~/tc/lean-4.38.0-rc2-linux ZAN_PROBE_CORPUS=~/corpus \
//!   cargo test -p zan-probe --test lake_diff -- --ignored --nocapture
//! ```
//!
//! `ZAN_PROBE_TOOLS` keeps the built probe between runs. `ZAN_PROBE_TIMEOUT`
//! sets the CPU time limit of one probe run in seconds.
//! `ZAN_PROBE_ONLY` takes a list of package directory names, separated by
//! commas, and skips the other packages.
//!
//! `translate-config toml` cannot keep every `require` as it is (see
//! `as_toml_gives_it`), so the test changes both sides in the same way and
//! prints a line for each `require` that it changed.
//!
//! Lake runs in a copy of the package, in `run/` of the cache. A lakefile can
//! put its own directory in the configuration, for example with `__dir__` in
//! a linker flag. So the test takes the path of the copy as the path of the
//! package, and prints a line for each string that it changed.
//!
//! A package that neither the probe nor Lake can load counts as the same.
//! A corpus for an old toolchain often has a few, for example a lakefile
//! that needs a newer Lake.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use zan_probe::{Limits, Probe, ProbeOutput, Request, Toolchain};

/// The fields that the probe and Lake both give.
const COMMON: [&str; 8] = [
    "package",
    "requires",
    "lean_libs",
    "lean_exes",
    "input_files",
    "input_dirs",
    "default_targets",
    "cache_services",
];

/// The common fields of one output. Lake cannot see the syntax of a
/// `require`, so `static` and `pos` are left out. Each `require` is changed
/// as the TOML round trip of Lake changes it, and the second value says
/// which `require`s changed.
fn view(out: &ProbeOutput) -> (Map<String, Value>, Vec<String>) {
    let json = out.json();
    let mut changed = Vec::new();
    let view = COMMON
        .iter()
        .map(|k| {
            let mut v = json.get(*k).cloned().unwrap_or(Value::Null);
            if *k == "requires"
                && let Value::Array(reqs) = &mut v
            {
                for r in reqs.iter_mut() {
                    if let Some(r) = r.as_object_mut() {
                        r.remove("static");
                        r.remove("pos");
                    }
                    changed.extend(as_toml_gives_it(r));
                }
            }
            ((*k).to_owned(), v)
        })
        .collect();
    (view, changed)
}

/// Change a `require` as Lake changes it when it writes the configuration
/// to TOML and reads it back, and say what changed. TOML has one `rev` key
/// for the revision of the Git source and for the version. So `require bar
/// from git "url" @ "v1"` comes back with the version `git#v1`, and
/// `require qux @ git "main" from git "url"` comes back with the source
/// revision `main`. Only these two cases change: TOML holds all others.
fn as_toml_gives_it(r: &mut Value) -> Option<String> {
    if r["src"]["type"] != "git" {
        return None;
    }
    let (rev, version) = (r["src"]["rev"].clone(), r["version"].clone());
    let name = r["name"].as_str().unwrap_or_default().to_owned();
    if rev.is_null() && version["kind"] == "git" {
        r["src"]["rev"] = version["rev"].clone();
        Some(format!("{name}: source revision set to {}", version["rev"]))
    } else if rev.is_string() && version.is_null() {
        r["version"] = serde_json::json!({"kind": "git", "rev": rev});
        Some(format!("{name}: version set to git {rev}"))
    } else {
        None
    }
}

/// Replace the path of a copy, `<run>/<id>`, with `pkg` in each string of
/// `v`, and add the old strings to `changed`.
fn copy_is_the_package(v: &mut Value, run: &str, pkg: &str, changed: &mut Vec<String>) {
    match v {
        Value::String(s) => {
            let mut new = String::new();
            let mut rest = s.as_str();
            while let Some(at) = rest.find(run) {
                let (before, tail) = rest.split_at(at);
                let tail = &tail[run.len()..];
                new.push_str(before);
                new.push_str(pkg);
                rest = tail.find('/').map_or("", |end| &tail[end..]);
            }
            new.push_str(rest);
            if new != *s {
                changed.push(std::mem::replace(s, new));
            }
        }
        Value::Array(a) => a
            .iter_mut()
            .for_each(|v| copy_is_the_package(v, run, pkg, changed)),
        Value::Object(o) => o
            .values_mut()
            .for_each(|v| copy_is_the_package(v, run, pkg, changed)),
        _ => {}
    }
}

fn config_file(pkg: &Path) -> Option<&'static str> {
    ["lakefile.lean", "lakefile.toml"]
        .into_iter()
        .find(|f| pkg.join(f).is_file())
}

fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() / 2]
}

/// Load one package with the probe and with Lake, print the result and
/// the times, and say if both give the same configuration.
#[allow(clippy::print_stderr)]
fn same_as_lake(
    probe: &Probe,
    toolchain: &Toolchain,
    req: &Request,
    (name, file): (&str, &str),
    (run, pkg): (&str, &str),
) -> bool {
    let start = Instant::now();
    let loaded = probe.load(toolchain, req);
    let cold = start.elapsed();
    let start = Instant::now();
    let lake = probe.ask_lake(toolchain, req);
    let lake_time = start.elapsed();
    let (loaded, lake) = match (loaded, lake) {
        (Ok(l), Ok(k)) => (l, k),
        (Err(p), Err(k)) => {
            eprintln!(
                "{name}: same, both fail\n  probe {}\n  lake  {}",
                p.to_diagnostic().message(),
                k.to_diagnostic().message()
            );
            return true;
        }
        (p, k) => {
            eprintln!(
                "{name}: DIFFERENT, one fails\n  probe {:?}\n  lake  {:?}",
                p.err().map(|e| e.to_string()),
                k.err().map(|e| e.to_string())
            );
            return false;
        }
    };

    // zan does not keep Lake's answer for a lakefile with a local
    // import, so that one has no warm hit.
    let warm = if loaded.output.is_partial() && probe.cached(toolchain, req).unwrap().is_none() {
        "none".to_owned()
    } else {
        let times = (0..21)
            .map(|_| {
                let start = Instant::now();
                let hit = probe.load(toolchain, req).unwrap();
                assert!(!hit.fresh, "{name}: no cache hit");
                start.elapsed()
            })
            .collect();
        format!("{:.2?}", median(times))
    };

    let ((mut probe_view, probe_changed), (mut lake_view, lake_changed)) =
        (view(&loaded.output), view(&lake.output));
    let mut paths = Vec::new();
    for v in probe_view.values_mut().chain(lake_view.values_mut()) {
        copy_is_the_package(v, run, pkg, &mut paths);
    }
    let same = probe_view == lake_view;
    eprintln!(
        "{name} ({file}): {} | {} {cold:.2?} | lake {lake_time:.2?} | warm hit {warm} | {} requires",
        if same { "same" } else { "DIFFERENT" },
        if loaded.output.is_partial() {
            "lake fallback"
        } else {
            "probe"
        },
        loaded.output.requires().len(),
    );
    for (side, changed) in [("probe", &probe_changed), ("lake", &lake_changed)] {
        for c in changed {
            eprintln!("  as TOML gives it, {side}: {c}");
        }
    }
    for path in &paths {
        eprintln!("  path of the copy taken as the path of the package: {path}");
    }
    if !same {
        for k in COMMON {
            if probe_view.get(k) != lake_view.get(k) {
                eprintln!(
                    "  {k}:\n    lake  {:?}\n    probe {:?}",
                    lake_view.get(k),
                    probe_view.get(k)
                );
            }
        }
    }
    same
}

#[test]
#[ignore = "needs ZAN_PROBE_TOOLCHAIN and ZAN_PROBE_CORPUS"]
#[allow(clippy::print_stderr)]
fn same_configuration_as_lake() {
    let (Some(tc), Some(corpus)) = (
        std::env::var_os("ZAN_PROBE_TOOLCHAIN"),
        std::env::var_os("ZAN_PROBE_CORPUS"),
    ) else {
        return;
    };
    let toolchain = Toolchain::open(PathBuf::from(tc)).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let tools =
        std::env::var_os("ZAN_PROBE_TOOLS").map_or_else(|| tmp.path().join("tools"), PathBuf::from);

    let start = Instant::now();
    match Probe::new(&tools, tmp.path()).program(&toolchain) {
        Ok(program) => eprintln!(
            "probe {} ready in {:.1?}",
            program.display(),
            start.elapsed()
        ),
        Err(e) => eprintln!("no probe, zan asks Lake: {}", e.to_diagnostic().message()),
    }

    let mut limits = Limits::default();
    if let Some(secs) = std::env::var("ZAN_PROBE_TIMEOUT")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        limits.cpu = Duration::from_secs(secs);
    }
    let only: Option<Vec<String>> = std::env::var("ZAN_PROBE_ONLY")
        .ok()
        .map(|s| s.split(',').map(str::to_owned).collect());

    let mut pkgs: Vec<PathBuf> = fs::read_dir(&corpus)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .collect();
    pkgs.sort();
    let mut failed = Vec::new();
    for pkg in &pkgs {
        let Some(file) = config_file(pkg) else {
            continue;
        };
        let name = pkg.file_name().unwrap().to_string_lossy();
        if only
            .as_ref()
            .is_some_and(|only| !only.iter().any(|o| *o == name))
        {
            continue;
        }
        let cache = tmp.path().join("cache").join(&*name);
        let probe = Probe::new(&tools, &cache).limits(limits);
        let req = Request::new(pkg, file);

        let run = format!("{}/", cache.join("run").display());
        let at = pkg.display().to_string();
        if !same_as_lake(&probe, &toolchain, &req, (&name, file), (&run, &at)) {
            failed.push(name.into_owned());
        }
    }
    assert_eq!(failed, Vec::<String>::new(), "different from Lake");
}
