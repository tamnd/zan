//! The probe with a real toolchain: copies of the toolchain, imports of
//! imports, and a lakefile that writes to standard output.
//!
//! These tests build the probe, so they need a toolchain with a known Lean
//! commit. They run only when `ZAN_PROBE_TOOLCHAIN` is set:
//!
//! ```text
//! ZAN_PROBE_TOOLCHAIN=~/tc/lean-4.38.0-rc2-linux \
//!   cargo test -p zan-probe --test real_toolchain -- --ignored --nocapture
//! ```
//!
//! The first test makes two copies of the toolchain with hard links, next to
//! the toolchain, and removes them at the end.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use zan_probe::{Error, Limit, Limits, Probe, Request, Toolchain};

fn toolchain_dir() -> Option<PathBuf> {
    std::env::var_os("ZAN_PROBE_TOOLCHAIN").map(PathBuf::from)
}

const HELLO: &str = "import Lake\nopen Lake DSL\n\npackage hello\n";

fn workspace(root: &Path, lakefile: &str) -> PathBuf {
    let ws = root.join("ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("lakefile.lean"), lakefile).unwrap();
    ws
}

#[test]
#[ignore = "needs ZAN_PROBE_TOOLCHAIN"]
#[allow(clippy::print_stderr)]
fn a_second_copy_of_the_toolchain_uses_the_same_probe() {
    let Some(tc) = toolchain_dir() else { return };
    let tmp = tempfile::tempdir_in(tc.parent().unwrap()).unwrap();
    let first = tmp.path().join("first");
    let second = tmp.path().join("second");
    for copy in [&first, &second] {
        let status = Command::new("cp")
            .arg("-al")
            .arg(&tc)
            .arg(copy)
            .status()
            .unwrap();
        assert!(status.success());
    }
    let tools = tmp.path().join("tools");
    let cache = tmp.path().join("cache");
    let ws = workspace(tmp.path(), HELLO);

    // Two zan processes build at the same time. One builds, the other
    // waits for it and builds nothing.
    let steps = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..2 {
            s.spawn(|| {
                let toolchain = Toolchain::open(&first).unwrap();
                Probe::new(&tools, &cache)
                    .program_with_progress(&toolchain, &mut |step| {
                        steps.lock().unwrap().push(format!("{step:?}"));
                    })
                    .unwrap()
            });
        }
    });
    let steps = steps.into_inner().unwrap();
    eprintln!("steps: {steps:?}");
    assert_eq!(steps.iter().filter(|s| s.starts_with("Build")).count(), 1);

    let toolchain = Toolchain::open(&first).unwrap();
    let probe = Probe::new(&tools, &cache);
    let loaded = probe
        .load(&toolchain, &Request::new(&ws, "lakefile.lean"))
        .unwrap();
    assert_eq!(loaded.output.name(), Some("hello"));

    // The first copy is gone. The probe runs with the second copy, and zan
    // does not build it again.
    fs::remove_dir_all(&first).unwrap();
    let toolchain = Toolchain::open(&second).unwrap();
    let mut steps = Vec::new();
    let loaded = probe
        .clone()
        .reconfigure(true)
        .load_with_progress(&toolchain, &Request::new(&ws, "lakefile.lean"), &mut |s| {
            steps.push(format!("{s:?}"));
        })
        .unwrap();
    eprintln!("steps: {steps:?}");
    assert!(loaded.fresh);
    assert_eq!(loaded.output.name(), Some("hello"));
    assert_eq!(steps.len(), 1);
    assert!(steps[0].starts_with("Read"));
}

/// Five builds of the probe, each in a new tool directory, and their
/// median: the time that a `zan cache get` adds once for each toolchain.
#[test]
#[ignore = "needs ZAN_PROBE_TOOLCHAIN"]
#[allow(clippy::print_stderr)]
fn the_time_of_a_probe_build() {
    let Some(tc) = toolchain_dir() else { return };
    let toolchain = Toolchain::open(&tc).unwrap();
    let mut times = Vec::new();
    for _ in 0..5 {
        let tmp = tempfile::tempdir().unwrap();
        let probe = Probe::new(tmp.path().join("tools"), tmp.path().join("cache"));
        let start = Instant::now();
        probe.program(&toolchain).unwrap();
        times.push(start.elapsed().as_secs_f64());
    }
    let text: Vec<String> = times.iter().map(|t| format!("{t:.2}")).collect();
    eprintln!("probe builds in seconds: {}", text.join(" "));
    times.sort_by(f64::total_cmp);
    eprintln!("median of 5 probe builds: {:.2} s", times[2]);
}

/// Compile one module of `ws` with the toolchain's `lean`.
fn compile(tc: &Path, ws: &Path, module: &str) {
    let out = Command::new(tc.join("bin").join("lean"))
        .env("LEAN_PATH", ws)
        .arg("-R")
        .arg(ws)
        .arg("-o")
        .arg(ws.join(format!("{module}.olean")))
        .arg(ws.join(format!("{module}.lean")))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[ignore = "needs ZAN_PROBE_TOOLCHAIN"]
fn an_import_of_an_import_is_in_the_key() {
    let Some(tc) = toolchain_dir() else { return };
    let toolchain = Toolchain::open(&tc).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let ws = workspace(
        tmp.path(),
        // `b` comes from `B`, which only `A` imports. Lean can inline `b`
        // into `a`, so the lakefile uses `b` itself.
        "import Lake\nimport A\nopen Lake DSL\n\npackage hello where\n  description := b\n",
    );
    fs::write(ws.join("B.lean"), "def b : String := \"one\"\n").unwrap();
    fs::write(ws.join("A.lean"), "import B\ndef a : String := b\n").unwrap();
    compile(&tc, &ws, "B");
    compile(&tc, &ws, "A");

    let probe = Probe::new(tmp.path().join("tools"), tmp.path().join("cache"));
    let mut req = Request::new(&ws, "lakefile.lean");
    req.lean_path = vec![ws.clone()];
    let first = probe.load(&toolchain, &req).unwrap();
    assert_eq!(first.output.package()["description"], "one");
    let mut modules: Vec<String> = first.output.json()["inputs"]["imports"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["module"].as_str().unwrap().to_owned())
        .collect();
    modules.sort();
    assert_eq!(modules, ["A", "B"]);
    assert!(!probe.load(&toolchain, &req).unwrap().fresh);

    // A new `B`, and `A.olean` as it was.
    let a_olean = fs::read(ws.join("A.olean")).unwrap();
    fs::write(ws.join("B.lean"), "def b : String := \"two\"\n").unwrap();
    compile(&tc, &ws, "B");
    assert_eq!(fs::read(ws.join("A.olean")).unwrap(), a_olean);
    let second = probe.load(&toolchain, &req).unwrap();
    assert!(second.fresh);
    assert_eq!(second.output.package()["description"], "two");
}

#[test]
#[ignore = "needs ZAN_PROBE_TOOLCHAIN"]
#[allow(clippy::print_stderr)]
fn output_of_the_lakefile_does_not_reach_the_json() {
    let Some(tc) = toolchain_dir() else { return };
    let toolchain = Toolchain::open(&tc).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let ws = workspace(
        tmp.path(),
        r#"import Lake
open Lake DSL

#eval IO.println "from eval"
run_cmd IO.println "from run_cmd"
initialize IO.println "from initialize"
#eval show IO Unit from do
  let child ← IO.Process.spawn
    {cmd := "sh", args := #["-c", "echo from a child"], stdout := .inherit}
  discard child.wait

package hello
"#,
    );
    let probe = Probe::new(tmp.path().join("tools"), tmp.path().join("cache"));
    let loaded = probe
        .load(&toolchain, &Request::new(&ws, "lakefile.lean"))
        .unwrap();
    eprintln!("messages:\n{}", loaded.messages);
    assert_eq!(loaded.output.name(), Some("hello"));
    assert!(loaded.messages.contains("from eval"));
    assert!(loaded.messages.contains("from run_cmd"));
    assert!(loaded.messages.contains("from a child"));
    let names: Vec<_> = fs::read_dir(tmp.path().join("cache").join("run"))
        .unwrap()
        .collect();
    assert_eq!(names.len(), 0);
}

/// The settings of the object files of each library, as Lake computes them.
#[test]
#[ignore = "needs ZAN_PROBE_TOOLCHAIN"]
fn the_settings_of_the_object_files_are_in_the_output() {
    let Some(tc) = toolchain_dir() else { return };
    let toolchain = Toolchain::open(&tc).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let ws = workspace(
        tmp.path(),
        r#"import Lake
open Lake DSL

package hello where
  moreLeancArgs := #["-DPKG"]
  moreLinkArgs := #["-L."]

target extra pkg : System.FilePath := inputBinFile (pkg.dir / "extra.o")

lean_lib Plain

lean_lib Other where
  libName := "own_name"
  buildType := .debug
  backend := .c
  moreLeancArgs := #["-DLIB"]
  moreLinkObjs := #[extra]
  nativeFacets := fun shouldExport =>
    if shouldExport then #[Module.oExportFacet, Module.coExportFacet]
    else #[Module.oNoExportFacet, Module.coNoExportFacet]

lean_lib Short where
  nativeFacets := fun _ => #[Module.oFacet, Module.coFacet]

lean_exe my.tool where
  root := `Main

lean_exe other where
  root := `Other
  exeName := "own-name"
  supportInterpreter := true
  weakLinkArgs := #["-Lweak"]
  moreLinkArgs := #["-Lexe"]
  moreLeancArgs := #["-DEXE"]
  moreLinkObjs := #[extra]
"#,
    );
    let probe = Probe::new(tmp.path().join("tools"), tmp.path().join("cache"));
    let loaded = probe
        .load(&toolchain, &Request::new(&ws, "lakefile.lean"))
        .unwrap();
    let expected = serde_json::json!([
        {
            "name": "Plain",
            "lib_name": "hello_Plain",
            "backend": "default",
            "leanc_args": ["-O3", "-DNDEBUG", "-DPKG"],
            "link_objs": 0,
            "link_libs": 0,
            "facets": ["module.o"],
            "facets_export": ["module.o.export"],
        },
        {
            "name": "Other",
            "lib_name": "own_name",
            "backend": "c",
            "leanc_args": ["-O0", "-g", "-DPKG", "-DLIB"],
            "link_objs": 1,
            "link_libs": 0,
            "facets": ["module.o.noexport", "module.c.o.noexport"],
            "facets_export": ["module.o.export", "module.c.o.export"],
        },
        {
            "name": "Short",
            "lib_name": "hello_Short",
            "backend": "default",
            "leanc_args": ["-O3", "-DNDEBUG", "-DPKG"],
            "link_objs": 0,
            "link_libs": 0,
            "facets": ["module.o", "module.c.o"],
            "facets_export": ["module.o", "module.c.o"],
        },
    ]);
    assert_eq!(loaded.output.json()["lib_natives"], expected);
    let expected = serde_json::json!([
        {
            "name": "my.tool",
            "file_name": format!("my-tool{}", std::env::consts::EXE_SUFFIX),
            "backend": "default",
            "leanc_args": ["-O3", "-DNDEBUG", "-DPKG"],
            "link_objs": 0,
            "link_libs": 0,
            "facets": ["module.o"],
            "facets_export": ["module.o.export"],
            "interpreter": false,
            "link_args": ["-L."],
        },
        {
            "name": "other",
            "file_name": format!("own-name{}", std::env::consts::EXE_SUFFIX),
            "backend": "default",
            "leanc_args": ["-O3", "-DNDEBUG", "-DPKG", "-DEXE"],
            "link_objs": 1,
            "link_libs": 0,
            "facets": ["module.o"],
            "facets_export": ["module.o.export"],
            "interpreter": true,
            "link_args": ["-L.", "-Lexe"],
        },
    ]);
    assert_eq!(loaded.output.json()["exe_natives"], expected);
}

#[test]
#[ignore = "needs ZAN_PROBE_TOOLCHAIN"]
fn names_keep_their_escapes() {
    // `«Http.lean»` has one part and `Http.lean` has two. Lake writes both
    // with `Name.toString` into `lake-manifest.json`, so the probe must keep
    // them apart, and give the same text as Lake.
    let Some(tc) = toolchain_dir() else { return };
    let toolchain = Toolchain::open(&tc).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let probe = Probe::new(tmp.path().join("tools"), tmp.path().join("cache"));
    let names = ["«Http.lean»", "Http.lean", "«doc-gen4»", "«monoid.space»"];
    for (i, name) in names.iter().enumerate() {
        let ws = tmp.path().join(format!("ws{i}"));
        fs::create_dir_all(&ws).unwrap();
        let requires = names
            .iter()
            .enumerate()
            .map(|(j, dep)| format!("require {dep} from \"../dep{j}\"\n"))
            .collect::<Vec<_>>()
            .concat();
        // `require X` declares the constant `X`, so the library needs another
        // name. `«Http.lean».Lib` has an escaped part and a plain part.
        let lib = format!("{name}.Lib");
        let lakefile = format!(
            "import Lake\nopen Lake DSL\n\npackage {name}\n\n{requires}\n@[default_target]\nlean_lib {lib}\n"
        );
        fs::write(ws.join("lakefile.lean"), &lakefile).unwrap();
        let req = Request::new(&ws, "lakefile.lean");
        let loaded = probe.load(&toolchain, &req).unwrap();
        let lake = probe.ask_lake(&toolchain, &req).unwrap();
        for out in [&loaded.output, &lake.output] {
            assert_eq!(out.name(), Some(*name), "{lakefile}");
            let requires: Vec<String> = out.requires().into_iter().map(|r| r.name).collect();
            assert_eq!(requires, names);
            assert_eq!(out.default_targets(), [lib.as_str()]);
            assert_eq!(out.lean_libs()[0]["name"], lib.as_str());
        }
        let parsed = zan_lakefile::LeanName::parse(loaded.output.name().unwrap());
        assert_eq!(parsed.to_string(), *name);
        let parsed = zan_lakefile::LeanName::parse(loaded.output.default_targets()[0]);
        assert_eq!(parsed.to_string(), lib);
    }
    assert_eq!(zan_lakefile::LeanName::parse(names[0]).parts().len(), 1);
    assert_eq!(zan_lakefile::LeanName::parse(names[1]).parts().len(), 2);
}

#[test]
#[ignore = "needs ZAN_PROBE_TOOLCHAIN"]
fn the_cpu_limit_stops_a_loop_and_not_a_wait() {
    // Reading `import Lake` takes about 2 s of CPU time, so the limit is
    // well above that. The wait is longer than the limit.
    let Some(tc) = toolchain_dir() else { return };
    let toolchain = Toolchain::open(&tc).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let limits = Limits {
        cpu: Duration::from_secs(20),
        ..Limits::default()
    };
    let probe = Probe::new(tmp.path().join("tools"), tmp.path().join("cache")).limits(limits);
    let ws = workspace(
        tmp.path(),
        "import Lake\nopen Lake DSL\n\npackage spin\n\n\
         #eval show IO Unit from do\n  let mut n := 0\n  repeat\n    n := n + 1\n",
    );
    let e = probe
        .load(&toolchain, &Request::new(&ws, "lakefile.lean"))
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

    fs::write(
        ws.join("lakefile.lean"),
        "import Lake\nopen Lake DSL\n\npackage nap\n\n#eval IO.sleep 25000\n",
    )
    .unwrap();
    let loaded = probe
        .load(&toolchain, &Request::new(&ws, "lakefile.lean"))
        .unwrap();
    assert_eq!(loaded.output.name(), Some("nap"));
}
