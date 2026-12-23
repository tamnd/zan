//! The probe cache, the limits and the errors, with a fake toolchain.
//!
//! The fake toolchain has an `Init.olean` header, a fake `lake` and a fake
//! `lean`. The fake probe is a shell script in the tool directory, with the
//! stamp of the real source, so zan uses it and builds nothing. Each fake
//! program counts its runs in a file. A word in the lakefile tells it what
//! to do, for example `FAIL`.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use zan_errors::Code;
use zan_probe::{
    Epoch, Error, Limit, Limits, Probe, Request, SandboxAsk, Step, Toolchain, for_githash,
};

const GITHASH: &str = "f0762daa887268d43a6198ba4c4eed7f8e3ad59b";

const FAKE_PROBE: &str = r#"#!/bin/sh
here=$(dirname "$0")
echo run >> "$here/runs"
out="" ws=. rel=. file=lakefile.lean opts=""
while [ $# -gt 0 ]; do
  case "$1" in
    --out) out=$2 ;;
    --ws) ws=$2 ;;
    --rel-dir) rel=$2 ;;
    --file) file=$2 ;;
    -K) opts="$opts,\"${2%%=*}\":\"${2#*=}\"" ;;
  esac
  shift 2
done
cfg="$ws/$rel/$file"
if grep -q NOSTART "$cfg"; then
  echo "zan-probe: error while loading shared libraries: libLake_shared.so" >&2
  exit 127
fi
: > "$out"
if grep -q NOISE "$cfg"; then echo "noise from the lakefile"; fi
if grep -q FAIL "$cfg"; then
  echo "$cfg:1:0: error: unknown identifier 'boom'" >&2
  exit 1
fi
if grep -q SLEEP "$cfg"; then exec sleep 30; fi
if grep -q SPIN "$cfg"; then while :; do :; done; fi
if grep -q NAP "$cfg"; then sleep 3; fi
if grep -q GARBAGE "$cfg"; then echo "not json" > "$out"; exit 0; fi
imports=$(sed -n 's/^-- olean \(.*\)$/{"module":"Local","olean":"\1"}/p' "$cfg" | paste -sd, -)
lines=$(wc -l < "$cfg" | tr -d ' ')
echo "$cfg:2:4: warning: unused variable 'x'" >&2
printf '{"schema":"zan-probe/1","probe":{"epoch":EPOCH,"lean_githash":"GITHASH","platform":"test"},"package":{"name":"fake","lines":%s},"requires":[],"lean_libs":[{"name":"Fake"}],"lean_exes":[],"input_files":[],"input_dirs":[],"custom_targets":[],"facets":[],"scripts":[],"cache_services":[],"post_update_hooks":0,"default_targets":["Fake"],"inputs":{"lakefile":"%s","imports":[%s],"options":{%s}},"lake_constants":{}}\n' "$lines" "$file" "$imports" "${opts#,}" > "$out"
"#;

/// A `lake` that writes a fixed configuration for `translate-config toml`.
/// It runs in the directory that zan made for it, so it fails if it sees
/// `.lake` there.
const FAKE_LAKE: &str = r#"#!/bin/sh
here=$(dirname "$0")
echo "$PWD" >> "$here/../lake-runs"
file=lakefile.lean out=""
while [ $# -gt 0 ]; do
  case "$1" in
    -f) file=$2; shift 2 ;;
    -K) shift 2 ;;
    translate-config) out=$3; break ;;
    *) shift ;;
  esac
done
if [ -e .lake ]; then echo "error: .lake is in $PWD" >&2; exit 2; fi
# Lake in its sandbox resolves the dependencies first and can write the
# manifest.
if [ -f lake-manifest.json ]; then echo resolved > lake-manifest.json; fi
if grep -q LAKEFAIL "$file"; then
  echo "error: $file:1:0: unknown identifier 'boom'" >&2
  exit 1
fi
cat > "$out" <<'TOML'
name = "fromlake"
defaultTargets = ["Fake"]

[[require]]
name = "batteries"
git = "https://github.com/leanprover-community/batteries"
rev = "main"

[[lean_lib]]
name = "Fake"
TOML
"#;

/// A `lean` that cannot compile the probe source.
const FAILING_LEAN: &str = r#"#!/bin/sh
here=$(dirname "$0")
echo run >> "$here/../lean-runs"
echo "Main.lean:12:4: error: unknown constant 'Lake.Package.cacheServices'" >&2
exit 1
"#;

/// A `lean` that the OOM killer stops.
const KILLED_LEAN: &str = r#"#!/bin/sh
here=$(dirname "$0")
echo run >> "$here/../lean-runs"
kill -9 $$
"#;

struct Fixture {
    root: tempfile::TempDir,
    toolchain: Toolchain,
    tools: PathBuf,
    cache: PathBuf,
    ws: PathBuf,
    program_dir: PathBuf,
}

fn write_script(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A toolchain directory with the header of `Init.olean`, empty shared
/// libraries, and a fake `lake`. `version` is the Lean version in the
/// header, for example `4.38.0-rc2`.
fn fake_toolchain(dir: &Path, githash: &str, version: &str) -> Toolchain {
    let lib = dir.join("lib").join("lean");
    fs::create_dir_all(&lib).unwrap();
    let mut header = [0u8; 88];
    header[..5].copy_from_slice(b"olean");
    header[5] = 2;
    header[7..7 + version.len()].copy_from_slice(version.as_bytes());
    header[40..80].copy_from_slice(githash.as_bytes());
    fs::write(lib.join("Init.olean"), header).unwrap();
    fs::write(lib.join("Lake.olean"), b"").unwrap();
    for name in ["Lake_shared", "Init_shared", "leanshared"] {
        fs::write(lib.join(format!("lib{name}.so")), b"").unwrap();
    }
    write_script(&dir.join("bin").join("lake"), FAKE_LAKE);
    Toolchain::open(dir).unwrap()
}

/// Put the fake probe for `toolchain` with the stamp of `epoch` in `tools`,
/// and give its directory.
fn install_probe(tools: &Path, epoch: &Epoch, toolchain: &Toolchain) -> PathBuf {
    let dir = tools
        .join("probe")
        .join(epoch.number.to_string())
        .join(toolchain.githash());
    let text = FAKE_PROBE
        .replace("GITHASH", toolchain.githash())
        .replace("EPOCH", &epoch.number.to_string());
    write_script(&dir.join("zan-probe"), &text);
    fs::write(
        dir.join("source.b3"),
        epoch.source_hash().to_hex().as_bytes(),
    )
    .unwrap();
    dir
}

/// The lines of a run count file.
fn count(path: &Path) -> usize {
    fs::read_to_string(path).map_or(0, |s| s.lines().count())
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let toolchain = fake_toolchain(&root.path().join("toolchain"), GITHASH, "4.38.0-rc2");
        let tools = root.path().join("tools");
        let program_dir = install_probe(&tools, for_githash(GITHASH).unwrap(), &toolchain);

        let ws = root.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("lakefile.lean"), "import Lake\nopen Lake DSL\n").unwrap();
        Self {
            cache: root.path().join("cache"),
            root,
            toolchain,
            tools,
            ws,
            program_dir,
        }
    }

    /// The probe, with no sandbox asked for, whatever the environment of
    /// the test says.
    fn probe(&self) -> Probe {
        Probe::new(&self.tools, &self.cache).sandbox(SandboxAsk::Off)
    }

    fn request(&self) -> Request {
        Request::new(&self.ws, "lakefile.lean")
    }

    fn runs(&self) -> usize {
        count(&self.program_dir.join("runs"))
    }

    /// A toolchain that zan does not know, with Lean `version`.
    fn unknown_toolchain(&self, version: &str) -> Toolchain {
        fake_toolchain(
            &self.root.path().join(format!("toolchain-{version}")),
            &"1".repeat(40),
            version,
        )
    }

    fn write_lakefile(&self, text: &str) {
        fs::write(self.ws.join("lakefile.lean"), text).unwrap();
    }

    /// The output files that runs left in the cache.
    fn run_files(&self) -> Vec<std::ffi::OsString> {
        fs::read_dir(self.cache.join("run"))
            .map_or_default(|d| d.map(|e| e.unwrap().file_name()).collect())
    }
}

fn lines(loaded: &zan_probe::Loaded) -> u64 {
    loaded.output.package()["lines"].as_u64().unwrap()
}

#[test]
fn the_second_load_is_a_cache_hit() {
    let f = Fixture::new();
    let first = f.probe().load(&f.toolchain, &f.request()).unwrap();
    assert!(first.fresh);
    assert_eq!(f.runs(), 1);
    assert!(first.messages.contains("warning: unused variable"));
    assert_eq!(first.output.default_targets(), ["Fake"]);

    let start = Instant::now();
    let second = f.probe().load(&f.toolchain, &f.request()).unwrap();
    let elapsed = start.elapsed();
    assert!(!second.fresh);
    assert_eq!(f.runs(), 1);
    assert_eq!(second.key, first.key);
    assert_eq!(second.output, first.output);
    assert_eq!(second.messages, "");
    // The goal is 5 ms (criterion 2.4). A test machine under load gets
    // more room.
    assert!(elapsed < Duration::from_millis(250), "{elapsed:?}");

    let cached = f.probe().cached(&f.toolchain, &f.request()).unwrap();
    assert_eq!(cached.map(|c| c.key), Some(first.key));
}

// The gate of the `lake` proxy runs the probe only if it is built: a
// compile before Lake costs seconds.
#[test]
fn is_built_compiles_nothing() {
    let f = Fixture::new();
    assert!(f.probe().is_built(&f.toolchain));
    // A toolchain that zan does not know has no probe: zan asks Lake.
    assert!(!f.probe().is_built(&f.unknown_toolchain("4.1.0")));
    // With no program, zan would compile it. `is_built` runs no `lean`.
    fs::remove_file(f.program_dir.join("zan-probe")).unwrap();
    write_script(&f.toolchain.dir().join("bin").join("lean"), FAILING_LEAN);
    assert!(!f.probe().is_built(&f.toolchain));
    assert_eq!(count(&f.toolchain.dir().join("lean-runs")), 0);
    assert_eq!(f.runs(), 0);
}

#[test]
fn an_edit_to_the_lakefile_runs_the_probe_again() {
    let f = Fixture::new();
    let first = f.probe().load(&f.toolchain, &f.request()).unwrap();
    f.write_lakefile("import Lake\nopen Lake DSL\n-- a comment\n");
    assert!(
        f.probe()
            .cached(&f.toolchain, &f.request())
            .unwrap()
            .is_none()
    );
    let second = f.probe().load(&f.toolchain, &f.request()).unwrap();
    assert!(second.fresh);
    assert_ne!(second.key, first.key);
    assert_eq!(lines(&second), 3);
    assert_eq!(f.runs(), 2);
}

#[test]
fn each_option_set_has_its_own_entry() {
    let f = Fixture::new();
    let mut req = f.request();
    let plain = f.probe().load(&f.toolchain, &req).unwrap();
    req.options.insert("doc".to_owned(), "on".to_owned());
    let with_doc = f.probe().load(&f.toolchain, &req).unwrap();
    assert!(with_doc.fresh);
    assert_ne!(with_doc.key, plain.key);
    assert_eq!(with_doc.output.json()["inputs"]["options"]["doc"], "on");

    req.options.clear();
    let again = f.probe().load(&f.toolchain, &req).unwrap();
    assert!(!again.fresh);
    assert_eq!(again.key, plain.key);
    assert_eq!(f.runs(), 2);
}

#[test]
fn a_changed_import_runs_the_probe_again() {
    let f = Fixture::new();
    let olean = f.ws.join("Local.olean");
    fs::write(&olean, b"first").unwrap();
    f.write_lakefile(&format!(
        "import Lake\nimport Local\n-- olean {}\n",
        olean.display()
    ));

    let first = f.probe().load(&f.toolchain, &f.request()).unwrap();
    assert!(first.fresh);
    assert_eq!(first.output.imports(), [olean.to_str().unwrap()]);
    assert!(!f.probe().load(&f.toolchain, &f.request()).unwrap().fresh);

    fs::write(&olean, b"second").unwrap();
    let second = f.probe().load(&f.toolchain, &f.request()).unwrap();
    assert!(second.fresh);
    assert_ne!(second.key, first.key);

    fs::remove_file(&olean).unwrap();
    assert!(
        f.probe()
            .cached(&f.toolchain, &f.request())
            .unwrap()
            .is_none()
    );
    assert_eq!(f.runs(), 2);
}

#[test]
fn reconfigure_skips_the_cache() {
    let f = Fixture::new();
    f.probe().load(&f.toolchain, &f.request()).unwrap();
    let again = f
        .probe()
        .reconfigure(true)
        .load(&f.toolchain, &f.request())
        .unwrap();
    assert!(again.fresh);
    assert_eq!(f.runs(), 2);
}

#[test]
fn a_broken_cache_entry_is_a_miss() {
    let f = Fixture::new();
    let first = f.probe().load(&f.toolchain, &f.request()).unwrap();
    fs::write(f.cache.join(format!("{}.json", first.key)), b"{\"schema\":").unwrap();
    let second = f.probe().load(&f.toolchain, &f.request()).unwrap();
    assert!(second.fresh);
    assert_eq!(second.key, first.key);
    assert!(!f.probe().load(&f.toolchain, &f.request()).unwrap().fresh);
}

#[test]
fn a_package_in_another_directory_has_its_own_key() {
    let f = Fixture::new();
    let sub = f.ws.join(".lake").join("packages").join("dep");
    fs::create_dir_all(&sub).unwrap();
    fs::copy(f.ws.join("lakefile.lean"), sub.join("lakefile.lean")).unwrap();
    let root = f.probe().load(&f.toolchain, &f.request()).unwrap();
    let mut req = f.request();
    req.rel_dir = PathBuf::from(".lake/packages/dep");
    req.idx = 1;
    req.name = "dep".to_owned();
    let dep = f.probe().load(&f.toolchain, &req).unwrap();
    assert!(dep.fresh);
    assert_ne!(dep.key, root.key);
}

#[test]
fn a_failed_evaluation_is_z0306_with_lean_messages() {
    let f = Fixture::new();
    f.write_lakefile("import Lake\nFAIL\n");
    let e = f.probe().load(&f.toolchain, &f.request()).unwrap_err();
    assert!(
        matches!(
            e,
            Error::Eval {
                status: Some(1),
                ..
            }
        ),
        "{e:?}"
    );
    let d = e.to_diagnostic();
    assert_eq!(d.code(), Code::LakefileEval);
    assert_eq!(d.details().len(), 1);
    assert!(d.details()[0].ends_with("error: unknown identifier 'boom'"));
    // A failure is not cached.
    assert!(f.probe().load(&f.toolchain, &f.request()).is_err());
    assert_eq!(f.runs(), 2);
}

#[test]
fn a_probe_that_waits_forever_stops_at_the_wall_limit() {
    let f = Fixture::new();
    f.write_lakefile("import Lake\nSLEEP\n");
    let limits = Limits {
        wall: Duration::from_millis(300),
        ..Limits::default()
    };
    let start = Instant::now();
    let e = f
        .probe()
        .limits(limits)
        .load(&f.toolchain, &f.request())
        .unwrap_err();
    assert!(start.elapsed() < Duration::from_secs(20));
    assert!(
        matches!(
            e,
            Error::Limit {
                limit: Limit::Wall(_),
                ..
            }
        ),
        "{e:?}"
    );
    assert_eq!(e.code(), Code::LakefileEval);
    assert_eq!(e.to_diagnostic().hints().len(), 1);
}

#[test]
fn a_lakefile_that_loops_stops_at_the_cpu_limit() {
    let f = Fixture::new();
    f.write_lakefile("import Lake\nSPIN\n");
    let limits = Limits {
        cpu: Duration::from_secs(1),
        ..Limits::default()
    };
    let e = f
        .probe()
        .limits(limits)
        .load(&f.toolchain, &f.request())
        .unwrap_err();
    assert!(
        matches!(
            e,
            Error::Limit {
                limit: Limit::Cpu(_),
                ..
            }
        ),
        "{e:?}"
    );
    assert_eq!(e.code(), Code::LakefileEval);
    assert!(e.to_string().contains("CPU time"), "{e}");
}

#[test]
fn a_lakefile_that_waits_longer_than_the_cpu_limit_is_not_stopped() {
    let f = Fixture::new();
    f.write_lakefile("import Lake\nNAP\n");
    let limits = Limits {
        cpu: Duration::from_secs(1),
        slow: Duration::from_secs(1),
        ..Limits::default()
    };
    let mut steps = Vec::new();
    let loaded = f
        .probe()
        .limits(limits)
        .load_with_progress(&f.toolchain, &f.request(), &mut |s| {
            steps.push(format!("{s:?}"));
        })
        .unwrap();
    assert_eq!(loaded.output.name(), Some("fake"));
    // zan tells once that the run is slow, after the probe starts to read.
    assert_eq!(steps.iter().filter(|s| s.starts_with("Slow")).count(), 1);
    let read = steps.iter().position(|s| s.starts_with("Read")).unwrap();
    let slow = steps.iter().position(|s| s.starts_with("Slow")).unwrap();
    assert!(read < slow, "{steps:?}");

    // A quick run gives no notice.
    f.write_lakefile("import Lake\n");
    let mut steps = Vec::new();
    f.probe()
        .load_with_progress(&f.toolchain, &f.request(), &mut |s| {
            steps.push(format!("{s:?}"));
        })
        .unwrap();
    assert!(!steps.iter().any(|s| s.starts_with("Slow")), "{steps:?}");
}

#[test]
fn bad_output_is_an_error() {
    let f = Fixture::new();
    f.write_lakefile("import Lake\nGARBAGE\n");
    let e = f.probe().load(&f.toolchain, &f.request()).unwrap_err();
    assert!(matches!(e, Error::Output { .. }), "{e:?}");
}

#[test]
fn a_toolchain_older_than_each_known_one_asks_lake() {
    let f = Fixture::new();
    let old = f.unknown_toolchain("4.31.0");
    let e = f.probe().program(&old).unwrap_err();
    assert!(
        matches!(&e, Error::UnknownToolchain { release: Some(r), .. } if r == "v4.31.0"),
        "{e:?}"
    );

    let mut why = None;
    let loaded = f
        .probe()
        .load_with_progress(&old, &f.request(), &mut |s| {
            if let Step::Lake { why: w, .. } = s {
                why = Some(w.code());
            }
        })
        .unwrap();
    assert_eq!(why, Some(Code::LakefileEval));
    assert!(loaded.fresh);
    assert!(loaded.output.is_partial());
    assert_eq!(loaded.output.epoch(), 0);
    assert_eq!(loaded.output.name(), Some("fromlake"));
    assert_eq!(loaded.output.requires()[0].name, "batteries");
    assert!(!loaded.output.requires()[0].is_static);
    assert_eq!(f.runs(), 0);
    let lake_runs = old.dir().join("lake-runs");
    assert_eq!(count(&lake_runs), 1);

    // The lakefile imports Lake only, so zan keeps Lake's answer.
    let second = f.probe().load(&old, &f.request()).unwrap();
    assert!(!second.fresh);
    assert_eq!(second.key, loaded.key);
    assert_eq!(count(&lake_runs), 1);
    assert_eq!(f.run_files(), Vec::<std::ffi::OsString>::new());

    // zan cannot see a change to a local import, so it asks Lake each time.
    f.write_lakefile("import Lake\nimport Local\n");
    for _ in 0..2 {
        assert!(f.probe().load(&old, &f.request()).unwrap().fresh);
    }
    assert_eq!(count(&lake_runs), 3);
}

#[test]
fn with_lake_sandbox_zan_runs_no_lakefile_code() {
    let f = Fixture::new();
    let first = f.probe().load(&f.toolchain, &f.request()).unwrap();
    let on = f.probe().sandbox(SandboxAsk::On).command("update", &f.ws);

    // An output from the cache runs nothing.
    let hit = on.load(&f.toolchain, &f.request()).unwrap();
    assert!(!hit.fresh);
    assert_eq!(hit.key, first.key);

    // The fake toolchain has no `Lake.CLI.Sandbox`, as before v4.38.
    let e = on
        .clone()
        .reconfigure(true)
        .load(&f.toolchain, &f.request())
        .unwrap_err();
    assert!(matches!(e, Error::Sandbox { .. }), "{e:?}");
    assert_eq!(e.code(), Code::LakefileSandbox);
    assert_eq!(
        e.to_string(),
        "lakefile.lean: LAKE_SANDBOX is set, and zan has no sandbox for the code of this lakefile"
    );
    let hints = e.to_diagnostic().hints().to_vec();
    assert_eq!(
        hints,
        [
            "The Lake of this toolchain has no sandbox. Lake has one from v4.38",
            "If you trust this lakefile, set LAKE_INADVISABLY_NO_SANDBOX=1",
        ]
    );

    let sandbox = f.toolchain.dir().join("lib/lean/Lake/CLI/Sandbox.olean");
    fs::create_dir_all(sandbox.parent().unwrap()).unwrap();
    fs::write(&sandbox, b"").unwrap();
    f.write_lakefile("import Lake\nopen Lake DSL\n-- an edit\n");
    let e = on.load(&f.toolchain, &f.request()).unwrap_err();
    assert_eq!(
        e.to_diagnostic().hints()[0],
        format!(
            "Lake can run the lakefile in a sandbox: run `lake --sandbox update` in {}",
            f.ws.display()
        )
    );
    assert_eq!(f.runs(), 1);

    // The Lake fallback runs the lakefile too.
    let old = f.unknown_toolchain("4.31.0");
    let e = on.load(&old, &f.request()).unwrap_err();
    assert_eq!(e.code(), Code::LakefileSandbox);
    let e = on.ask_lake(&old, &f.request()).unwrap_err();
    assert_eq!(e.code(), Code::LakefileSandbox);
    assert_eq!(count(&old.dir().join("lake-runs")), 0);

    // A `lakefile.toml` has no code.
    fs::write(f.ws.join("lakefile.toml"), "name = \"fake\"\n").unwrap();
    let toml = on
        .load(&f.toolchain, &Request::new(&f.ws, "lakefile.toml"))
        .unwrap();
    assert!(toml.fresh);
    assert_eq!(f.runs(), 2);
}

#[test]
fn a_toolchain_without_a_release_asks_lake() {
    let f = Fixture::new();
    let other = Toolchain::with_githash(f.toolchain.dir(), "0".repeat(40));
    let e = f.probe().program(&other).unwrap_err();
    assert!(
        matches!(e, Error::UnknownToolchain { release: None, .. }),
        "{e:?}"
    );
    assert_eq!(e.code(), Code::LakefileEval);
    let loaded = f.probe().load(&other, &f.request()).unwrap();
    assert!(loaded.output.is_partial());
}

#[test]
fn a_newer_toolchain_uses_the_nearest_older_epoch() {
    let f = Fixture::new();
    let nightly = f.unknown_toolchain("4.39.0-nightly-2026-12-20");
    let epoch = for_githash(GITHASH).unwrap();
    let dir = install_probe(&f.tools, epoch, &nightly);
    let loaded = f.probe().load(&nightly, &f.request()).unwrap();
    assert!(!loaded.output.is_partial());
    assert_eq!(loaded.output.epoch(), epoch.number);
    assert_eq!(count(&dir.join("runs")), 1);
    assert_eq!(count(&nightly.dir().join("lake-runs")), 0);
    assert!(!f.probe().load(&nightly, &f.request()).unwrap().fresh);
}

#[test]
fn a_nearest_epoch_that_does_not_compile_is_tried_once() {
    let f = Fixture::new();
    let nightly = f.unknown_toolchain("4.40.0-nightly-2027-02-01");
    write_script(&nightly.dir().join("bin").join("lean"), FAILING_LEAN);
    let lean_runs = nightly.dir().join("lean-runs");
    let lake_runs = nightly.dir().join("lake-runs");

    let mut steps = Vec::new();
    let first = f
        .probe()
        .load_with_progress(&nightly, &f.request(), &mut |s| match s {
            Step::Build { .. } => steps.push("build"),
            Step::Lake { why, .. } => {
                assert!(
                    matches!(
                        why,
                        Error::Compile {
                            step: "lean -c",
                            ..
                        }
                    ),
                    "{why:?}"
                );
                steps.push("lake");
            }
            _ => {}
        })
        .unwrap();
    assert_eq!(steps, ["build", "lake"]);
    assert!(first.output.is_partial());
    assert_eq!((count(&lean_runs), count(&lake_runs)), (1, 1));

    // zan recorded the failure, so it goes to Lake's cached answer.
    let second = f.probe().load(&nightly, &f.request()).unwrap();
    assert!(!second.fresh);
    assert_eq!((count(&lean_runs), count(&lake_runs)), (1, 1));
    let e = f.probe().program(&nightly).unwrap_err();
    assert!(matches!(e, Error::Compile { .. }), "{e:?}");
    assert!(e.to_string().contains("lean -c"), "{e}");
    assert!(e.to_diagnostic().details()[0].contains("cacheServices"));
    assert_eq!(count(&lean_runs), 1);
}

#[test]
fn a_lean_that_a_signal_stopped_is_not_recorded() {
    let f = Fixture::new();
    let nightly = f.unknown_toolchain("4.40.0-nightly-2027-02-01");
    write_script(&nightly.dir().join("bin").join("lean"), KILLED_LEAN);
    let lean_runs = nightly.dir().join("lean-runs");
    let first = f.probe().load(&nightly, &f.request()).unwrap();
    assert!(first.output.is_partial());
    assert_eq!(count(&lean_runs), 1);

    // The source can still compile, so zan builds it again next time.
    let e = f.probe().program(&nightly).unwrap_err();
    assert!(
        matches!(
            e,
            Error::Compile {
                step: "lean -c",
                status: None,
                ..
            }
        ),
        "{e:?}"
    );
    assert_eq!(count(&lean_runs), 2);
}

#[test]
fn a_lake_error_is_a_lakefile_error() {
    let f = Fixture::new();
    let old = f.unknown_toolchain("4.31.0");
    f.write_lakefile("import Lake\nLAKEFAIL\n");
    let e = f.probe().load(&old, &f.request()).unwrap_err();
    assert!(
        matches!(
            e,
            Error::Lake {
                status: Some(1),
                ..
            }
        ),
        "{e:?}"
    );
    assert_eq!(e.code(), Code::LakefileEval);
    assert!(e.to_diagnostic().details()[0].contains("unknown identifier 'boom'"));
    assert_eq!(f.run_files(), Vec::<std::ffi::OsString>::new());
}

#[test]
fn lake_does_not_write_into_the_workspace() {
    let f = Fixture::new();
    fs::create_dir(f.ws.join(".lake")).unwrap();
    fs::write(f.ws.join("README.md"), "hi").unwrap();
    fs::write(f.ws.join("lake-manifest.json"), "{}").unwrap();
    let old = f.unknown_toolchain("4.31.0");
    f.probe().ask_lake(&old, &f.request()).unwrap();
    // The fake Lake writes the manifest, as Lake in its sandbox can. The
    // write goes to a copy.
    assert_eq!(
        fs::read_to_string(f.ws.join("lake-manifest.json")).unwrap(),
        "{}"
    );
    let mut names: Vec<_> = fs::read_dir(&f.ws)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [".lake", "README.md", "lake-manifest.json", "lakefile.lean"]
    );
    assert_eq!(fs::read_dir(f.ws.join(".lake")).unwrap().count(), 0);
    let ran_in = fs::read_to_string(old.dir().join("lake-runs")).unwrap();
    let run = fs::canonicalize(f.cache.join("run")).unwrap();
    assert!(ran_in.starts_with(run.to_str().unwrap()), "{ran_in}");
}

#[test]
fn a_probe_from_another_source_is_built_again() {
    let f = Fixture::new();
    fs::write(f.program_dir.join("source.b3"), b"old").unwrap();
    write_script(&f.toolchain.dir().join("bin").join("lean"), FAILING_LEAN);
    // The fake `lean` fails, so the build fails. zan must not use the old
    // program. It knows this toolchain, so it records no failure and tries
    // the build again next time.
    for _ in 0..2 {
        let e = f.probe().program(&f.toolchain).unwrap_err();
        assert!(matches!(e, Error::Compile { .. }), "{e:?}");
    }
    assert_eq!(count(&f.toolchain.dir().join("lean-runs")), 2);
    assert_eq!(f.runs(), 0);
    let leftovers: Vec<_> = fs::read_dir(f.program_dir.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .filter(|n| n.to_string_lossy().starts_with(".staging"))
        .collect();
    assert_eq!(leftovers, Vec::<std::ffi::OsString>::new());
}

#[test]
fn the_probe_never_writes_into_the_workspace() {
    let f = Fixture::new();
    f.probe().load(&f.toolchain, &f.request()).unwrap();
    let names: Vec<_> = fs::read_dir(&f.ws)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["lakefile.lean"]);
    assert!(!Path::new(&f.ws).join(".lake").exists());
}

#[test]
fn a_probe_that_does_not_start_asks_lake() {
    let f = Fixture::new();
    f.write_lakefile("import Lake\nNOSTART\n");
    let mut why = None;
    let loaded = f
        .probe()
        .load_with_progress(&f.toolchain, &f.request(), &mut |s| {
            if let Step::Lake { why: e, .. } = s {
                why = Some(e.to_diagnostic());
            }
        })
        .unwrap();
    assert!(loaded.output.is_partial());
    let d = why.unwrap();
    assert_eq!(d.code(), Code::Internal);
    assert!(d.details()[0].contains("error while loading shared libraries"));
    assert_eq!(d.hints().len(), 1);
    assert_eq!(f.run_files(), Vec::<std::ffi::OsString>::new());
}

#[test]
fn output_of_the_lakefile_does_not_mix_with_the_json() {
    let f = Fixture::new();
    f.write_lakefile("import Lake\nNOISE\n");
    let loaded = f.probe().load(&f.toolchain, &f.request()).unwrap();
    assert_eq!(loaded.output.default_targets(), ["Fake"]);
    assert!(loaded.messages.contains("warning: unused variable"));
    assert!(loaded.messages.ends_with("noise from the lakefile\n"));
    assert_eq!(f.run_files(), Vec::<std::ffi::OsString>::new());
    assert!(!f.probe().load(&f.toolchain, &f.request()).unwrap().fresh);
}

#[test]
fn an_import_of_an_import_runs_the_probe_again() {
    // The lakefile imports `A`, and `A` imports `B`. The probe lists both.
    let f = Fixture::new();
    let a = f.ws.join("A.olean");
    let b = f.ws.join("B.olean");
    fs::write(&a, b"a").unwrap();
    fs::write(&b, b"b").unwrap();
    f.write_lakefile(&format!(
        "import Lake\nimport A\n-- olean {}\n-- olean {}\n",
        a.display(),
        b.display()
    ));
    let first = f.probe().load(&f.toolchain, &f.request()).unwrap();
    assert_eq!(first.output.imports().len(), 2);
    assert!(!f.probe().load(&f.toolchain, &f.request()).unwrap().fresh);

    // A new `B` can leave `A.olean` as it was.
    fs::write(&b, b"b2").unwrap();
    let second = f.probe().load(&f.toolchain, &f.request()).unwrap();
    assert!(second.fresh);
    assert_ne!(second.key, first.key);

    // The other files of a module count too.
    fs::write(f.ws.join("B.ir"), b"ir").unwrap();
    let third = f.probe().load(&f.toolchain, &f.request()).unwrap();
    assert!(third.fresh);
    fs::write(f.ws.join("B.olean.server"), b"server").unwrap();
    assert!(f.probe().load(&f.toolchain, &f.request()).unwrap().fresh);
    assert!(!f.probe().load(&f.toolchain, &f.request()).unwrap().fresh);
    assert_eq!(f.runs(), 4);
}

#[test]
fn the_probe_links_to_the_toolchain_in_use() {
    let f = Fixture::new();
    f.probe().load(&f.toolchain, &f.request()).unwrap();
    let link = f.program_dir.join("lib");
    assert_eq!(
        fs::read_link(&link).unwrap(),
        f.toolchain.dir().join("lib/lean")
    );

    // A second copy of the toolchain, with the same Lean commit. The first
    // copy is gone. zan uses the same probe and builds nothing.
    let other = fake_toolchain(&f.root.path().join("other"), GITHASH, "4.38.0-rc2");
    fs::remove_dir_all(f.toolchain.dir()).unwrap();
    let mut steps = Vec::new();
    let loaded = f
        .probe()
        .reconfigure(true)
        .load_with_progress(&other, &f.request(), &mut |s| {
            steps.push(format!("{s:?}"));
        })
        .unwrap();
    assert!(loaded.fresh);
    assert_eq!(fs::read_link(&link).unwrap(), other.dir().join("lib/lean"));
    assert_eq!(steps.len(), 1);
    assert!(steps[0].starts_with("Read"), "{steps:?}");
    assert_eq!(f.runs(), 2);
}

#[test]
fn progress_names_each_step() {
    let f = Fixture::new();
    let mut files = Vec::new();
    f.probe()
        .load_with_progress(&f.toolchain, &f.request(), &mut |s| {
            if let Step::Read { file } = s {
                files.push(file.to_owned());
            }
        })
        .unwrap();
    let ws = fs::canonicalize(&f.ws).unwrap();
    assert_eq!(files, [ws.join("lakefile.lean")]);

    // A cache hit does no steps.
    let mut steps = 0;
    f.probe()
        .load_with_progress(&f.toolchain, &f.request(), &mut |_| steps += 1)
        .unwrap();
    assert_eq!(steps, 0);
}

#[test]
fn zan_waits_for_the_lock_of_another_build() {
    let f = Fixture::new();
    let lock_path = f
        .program_dir
        .parent()
        .unwrap()
        .join(format!("{GITHASH}.lock"));
    let lock = zan_fs::LockOptions::exclusive()
        .lock(&lock_path, |_| {})
        .unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        drop(lock);
    });
    let mut waited = None;
    f.probe()
        .program_with_progress(&f.toolchain, &mut |s| {
            if let Step::Wait { holder } = s {
                waited = Some(holder);
            }
        })
        .unwrap();
    release.join().unwrap();
    assert_eq!(waited, Some(Some(std::process::id())));
}

#[test]
fn a_linked_workspace_has_the_key_of_its_target() {
    let f = Fixture::new();
    let link = f.root.path().join("ws-link");
    std::os::unix::fs::symlink(&f.ws, &link).unwrap();
    let first = f
        .probe()
        .load(&f.toolchain, &Request::new(&link, "lakefile.lean"))
        .unwrap();
    let second = f.probe().load(&f.toolchain, &f.request()).unwrap();
    assert!(!second.fresh);
    assert_eq!(second.key, first.key);
}
