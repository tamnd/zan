//! The probe cache, the limits and the errors, with a fake toolchain.
//!
//! The fake toolchain has an `Init.olean` header only. The fake probe is a
//! shell script in the tool directory, with the stamp of the real source, so
//! zan uses it and builds nothing. It counts its runs in a file next to it.
//! A word in the lakefile tells it what to do, for example `FAIL`.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use zan_errors::Code;
use zan_probe::{EPOCHS, Error, Limit, Limits, Probe, Request, Step, Toolchain};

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
if grep -q GARBAGE "$cfg"; then echo "not json" > "$out"; exit 0; fi
imports=$(sed -n 's/^-- olean \(.*\)$/{"module":"Local","olean":"\1"}/p' "$cfg" | paste -sd, -)
lines=$(wc -l < "$cfg" | tr -d ' ')
echo "$cfg:2:4: warning: unused variable 'x'" >&2
printf '{"schema":"zan-probe/1","probe":{"epoch":1,"lean_githash":"GITHASH","platform":"test"},"package":{"name":"fake","lines":%s},"requires":[],"lean_libs":[{"name":"Fake"}],"lean_exes":[],"input_files":[],"input_dirs":[],"custom_targets":[],"facets":[],"scripts":[],"cache_services":[],"post_update_hooks":0,"default_targets":["Fake"],"inputs":{"lakefile":"%s","imports":[%s],"options":{%s}},"lake_constants":{}}\n' "$lines" "$file" "$imports" "${opts#,}" > "$out"
"#;

struct Fixture {
    root: tempfile::TempDir,
    toolchain: Toolchain,
    tools: PathBuf,
    cache: PathBuf,
    ws: PathBuf,
    program_dir: PathBuf,
}

/// A toolchain directory with only the header of `Init.olean`.
fn fake_toolchain(dir: &Path) -> Toolchain {
    let lib = dir.join("lib").join("lean");
    fs::create_dir_all(&lib).unwrap();
    let mut header = [0u8; 88];
    header[..5].copy_from_slice(b"olean");
    header[40..80].copy_from_slice(GITHASH.as_bytes());
    fs::write(lib.join("Init.olean"), header).unwrap();
    Toolchain::open(dir).unwrap()
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let toolchain = fake_toolchain(&root.path().join("toolchain"));

        let tools = root.path().join("tools");
        let program_dir = tools.join("probe").join("1").join(GITHASH);
        fs::create_dir_all(&program_dir).unwrap();
        let program = program_dir.join("zan-probe");
        fs::write(&program, FAKE_PROBE.replace("GITHASH", GITHASH)).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            program_dir.join("source.b3"),
            EPOCHS[0].source_hash().to_hex().as_bytes(),
        )
        .unwrap();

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

    fn probe(&self) -> Probe {
        Probe::new(&self.tools, &self.cache)
    }

    fn request(&self) -> Request {
        Request::new(&self.ws, "lakefile.lean")
    }

    fn runs(&self) -> usize {
        fs::read_to_string(self.program_dir.join("runs")).map_or(0, |s| s.lines().count())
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
fn a_slow_probe_stops_at_the_time_limit() {
    let f = Fixture::new();
    f.write_lakefile("import Lake\nSLEEP\n");
    let limits = Limits {
        timeout: Duration::from_millis(300),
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
                limit: Limit::Time(_),
                ..
            }
        ),
        "{e:?}"
    );
    assert_eq!(e.code(), Code::LakefileEval);
    assert_eq!(e.to_diagnostic().hints().len(), 1);
}

#[test]
fn bad_output_is_an_error() {
    let f = Fixture::new();
    f.write_lakefile("import Lake\nGARBAGE\n");
    let e = f.probe().load(&f.toolchain, &f.request()).unwrap_err();
    assert!(matches!(e, Error::Output { .. }), "{e:?}");
}

#[test]
fn an_unknown_toolchain_needs_a_fallback() {
    let f = Fixture::new();
    let other = Toolchain::with_githash(f.toolchain.dir(), "0".repeat(40));
    let e = f.probe().load(&other, &f.request()).unwrap_err();
    assert!(matches!(e, Error::UnknownToolchain { .. }), "{e:?}");
    assert_eq!(e.code(), Code::LakefileEval);
}

#[test]
fn a_probe_from_another_source_is_built_again() {
    let f = Fixture::new();
    fs::write(f.program_dir.join("source.b3"), b"old").unwrap();
    // The fake toolchain has no Lake libraries, so the build fails. It must
    // not use the old program.
    let e = f.probe().program(&f.toolchain).unwrap_err();
    assert!(matches!(e, Error::Toolchain { .. }), "{e:?}");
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
fn a_probe_that_does_not_start_is_not_a_lakefile_error() {
    let f = Fixture::new();
    f.write_lakefile("import Lake\nNOSTART\n");
    let e = f.probe().load(&f.toolchain, &f.request()).unwrap_err();
    assert!(
        matches!(
            e,
            Error::Start {
                status: Some(127),
                ..
            }
        ),
        "{e:?}"
    );
    assert_eq!(e.code(), Code::Internal);
    let d = e.to_diagnostic();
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
    let other = fake_toolchain(&f.root.path().join("other"));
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
