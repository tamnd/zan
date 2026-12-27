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
//! the toolchain, and removes them at the end. It needs `cp`, and one test
//! needs `sh`: on Windows, those of Git.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};
#[cfg(windows)]
use zan_probe::Step;
use zan_probe::{Error, Limit, Limits, Probe, ProbeOutput, Request, Toolchain, for_githash};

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
    // A computer with much other work can be slow.
    steps.retain(|s| !s.starts_with("Slow"));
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

/// Libraries and executables with settings for the C compiler and the linker.
const NATIVE_LAKEFILE: &str = r#"import Lake
open Lake DSL

package hello where
  moreLeancArgs := #["-DPKG"]
  weakLeancArgs := #["-w"]
  moreLinkArgs := #["-L."]

target extra pkg : System.FilePath := inputBinFile (pkg.dir / "extra.o")

lean_lib Plain

lean_lib Other where
  libName := "own_name"
  buildType := .debug
  backend := .c
  moreLeancArgs := #["-DLIB"]
  weakLeancArgs := #["-DWEAK"]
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
"#;

/// The settings of the object files of each library, as Lake computes them.
#[test]
#[ignore = "needs ZAN_PROBE_TOOLCHAIN"]
fn the_settings_of_the_object_files_are_in_the_output() {
    let Some(tc) = toolchain_dir() else { return };
    let toolchain = Toolchain::open(&tc).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let ws = workspace(tmp.path(), NATIVE_LAKEFILE);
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
            "weak_leanc_args": ["-w"],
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
            "weak_leanc_args": ["-w", "-DWEAK"],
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
            "weak_leanc_args": ["-w"],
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
            "weak_leanc_args": ["-w"],
            "link_objs": 0,
            "link_libs": 0,
            "facets": ["module.o"],
            "facets_export": ["module.o.export"],
            "interpreter": false,
            "link_args": ["-L."],
            "weak_link_args": [],
        },
        {
            "name": "other",
            "file_name": format!("own-name{}", std::env::consts::EXE_SUFFIX),
            "backend": "default",
            "leanc_args": ["-O3", "-DNDEBUG", "-DPKG", "-DEXE"],
            "weak_leanc_args": ["-w"],
            "link_objs": 1,
            "link_libs": 0,
            "facets": ["module.o"],
            "facets_export": ["module.o.export"],
            "interpreter": true,
            "link_args": ["-L.", "-Lexe"],
            "weak_link_args": ["-Lweak"],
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

/// The probe made this output, and not Lake's `translate-config`.
fn assert_from_probe(output: &ProbeOutput, toolchain: &Toolchain) {
    let epoch = for_githash(toolchain.githash()).expect("a known toolchain");
    assert!(!output.is_partial());
    assert_eq!(output.epoch(), epoch.number);
}

/// A probe that Windows cannot start: Lake answers, and the next load does not
/// try the probe again.
#[cfg(windows)]
#[test]
#[ignore = "needs ZAN_PROBE_TOOLCHAIN"]
fn a_probe_that_does_not_start_is_not_tried_again_at_once() {
    let Some(tc) = toolchain_dir() else { return };
    let toolchain = Toolchain::open(&tc).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let ws = workspace(tmp.path(), HELLO);
    let probe = Probe::new(tmp.path().join("tools"), tmp.path().join("cache"));
    let request = Request::new(&ws, "lakefile.lean");
    let program = probe.program(&toolchain).unwrap();
    fs::write(&program, "not a program").unwrap();
    assert!(probe.is_built(&toolchain));

    let steps = || {
        let mut steps = Vec::new();
        let loaded = probe
            .load_with_progress(&toolchain, &request, &mut |s| match s {
                Step::Build { .. } => steps.push("build"),
                Step::Read { .. } => steps.push("read"),
                Step::Lake { .. } => steps.push("lake"),
                _ => {}
            })
            .unwrap();
        assert!(loaded.fresh && loaded.output.is_partial());
        steps
    };
    assert_eq!(steps(), ["read", "lake"]);
    assert!(!probe.is_built(&toolchain));
    // Another lakefile, so that the answer is not in the cache.
    fs::write(ws.join("lakefile.lean"), format!("{HELLO}\nlean_lib A\n")).unwrap();
    assert_eq!(steps(), ["lake"]);
}

/// The project and the probe are in directories with a space and letters
/// that are not ASCII. A second load runs the probe that the first one built.
#[test]
#[ignore = "needs ZAN_PROBE_TOOLCHAIN"]
#[allow(clippy::print_stderr)]
fn a_path_with_a_space_and_letters_that_are_not_ascii() {
    let Some(tc) = toolchain_dir() else { return };
    let toolchain = Toolchain::open(&tc).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("Übung für Lean λ");
    let ws = root.join("mein Projekt ä");
    fs::create_dir_all(ws.join("sub dir")).unwrap();
    fs::write(
        ws.join("lakefile.lean"),
        r#"import Lake
open Lake DSL

package "hello-world" where
  description := "größer"
  srcDir := "src/lean"
  buildDir := ".lake" / "out"
  moreLinkArgs := #["-L" ++ (__dir__).toString]

require dep from "sub dir" / "dep"

@[default_target]
lean_lib Hello

lean_exe tool where
  root := `Main

script hi do
  IO.println "hi"
  return 0
"#,
    )
    .unwrap();
    fs::write(
        ws.join("sub dir").join("lakefile.toml"),
        "name = \"part\"\ndefaultTargets = [\"Part\"]\n\n[[lean_lib]]\nname = \"Part\"\n\n\
         [[require]]\nname = \"other\"\npath = \"../other dir\"\n",
    )
    .unwrap();

    let new_probe = || Probe::new(root.join("the tools é"), ws.join(".lake").join("the cache"));
    let mut sub = Request::new(&ws, "lakefile.toml");
    sub.rel_dir = PathBuf::from("sub dir");
    sub.idx = 1;
    sub.name = "part".to_owned();
    for (round, builds) in [(0, 1), (1, 0)] {
        let mut steps = Vec::new();
        for req in [&Request::new(&ws, "lakefile.lean"), &sub] {
            let loaded = new_probe()
                .reconfigure(true)
                .load_with_progress(&toolchain, req, &mut |s| steps.push(format!("{s:?}")))
                .unwrap();
            assert!(loaded.fresh);
            assert_from_probe(&loaded.output, &toolchain);
        }
        eprintln!("round {round}: {steps:?}");
        let count = |name: &str| steps.iter().filter(|s| s.starts_with(name)).count();
        assert_eq!(count("Build"), builds);
        assert_eq!(count("Read"), 2);
        assert_eq!(count("Lake"), 0);
    }

    let probe = new_probe();
    for req in [Request::new(&ws, "lakefile.lean"), sub] {
        let loaded = probe.load(&toolchain, &req).unwrap();
        assert!(!loaded.fresh, "the output is in the cache");
        assert_from_probe(&loaded.output, &toolchain);
        let lake = probe.ask_lake(&toolchain, &req).unwrap();
        assert!(lake.output.is_partial());
        for field in ["lean_libs", "lean_exes", "default_targets"] {
            assert_eq!(
                loaded.output.json()[field],
                lake.output.json()[field],
                "{field}"
            );
        }
        // Lake reads a copy of the lakefile, so `__dir__` is another
        // directory there.
        let package = |out: &ProbeOutput| {
            let mut package = out.package().clone();
            let args = package.remove("moreLinkArgs");
            (package, args)
        };
        let (of_probe, args) = package(&loaded.output);
        assert_eq!(of_probe, package(&lake.output).0);
        if req.idx == 0 {
            let args = args.unwrap();
            let dir = args[0].as_str().unwrap().strip_prefix("-L").unwrap();
            assert!(!dir.starts_with(r"\\?\"), "{dir}");
            assert_eq!(
                fs::canonicalize(dir).unwrap(),
                fs::canonicalize(&ws).unwrap()
            );
            assert_eq!(loaded.output.package()["description"], "größer");
            assert_eq!(loaded.output.scripts().len(), 1);
            assert_eq!(
                loaded.output.json()["inputs"]["imports"],
                serde_json::json!([])
            );
        }
        let requires = |out: &ProbeOutput| {
            let list = out.requires().into_iter();
            list.map(|r| (r.name, r.version, r.source, r.options))
                .collect::<Vec<_>>()
        };
        assert_eq!(requires(&loaded.output), requires(&lake.output));
    }
}

/// The words of the verbose log of Lake: Lake writes a command with one
/// space between its arguments. The paths of the test have no spaces.
fn command<'a>(log: &'a str, output: &str) -> Vec<&'a str> {
    let found: Vec<Vec<&str>> = log
        .lines()
        .map(|line| line.split(' ').collect::<Vec<_>>())
        .filter(|words| {
            let at = words.iter().position(|w| *w == "-o");
            at.and_then(|at| words.get(at + 1))
                .and_then(|w| w.rsplit(['/', '\\']).next())
                == Some(output)
        })
        .collect();
    assert_eq!(found.len(), 1, "commands for {output} in\n{log}");
    found[0].clone()
}

/// The strings of an array of the output.
fn strings(v: &Value) -> Vec<&str> {
    let list = v.as_array().unwrap().iter();
    list.map(|v| v.as_str().unwrap()).collect()
}

/// A project with two executables that call C code of an `extern_lib`.
fn project_with_c_code(dir: &Path) -> PathBuf {
    let ws = workspace(
        dir,
        r#"import Lake
open Lake DSL

package hello where
  moreLeancArgs := #["-DPKG=1"]
  moreLinkArgs := #["-L."]

target ffi.o pkg : System.FilePath := do
  let src ← inputTextFile <| pkg.dir / "c" / "ffi.c"
  let weak := #["-I", (← getLeanIncludeDir).toString]
  buildO (pkg.buildDir / "c" / "ffi.o") src weak #["-DTIMES=2"] (← getLeanc)

extern_lib libffi pkg := do
  let o ← ffi.o.fetch
  buildStaticLib (pkg.staticLibDir / nameToStaticLib "helloffi") #[o]

lean_lib Hello where
  moreLeancArgs := #["-DLIB=1"]

@[default_target]
lean_exe app where
  root := `Main

@[default_target]
lean_exe shared where
  root := `Shared
  buildType := .debug
  supportInterpreter := true
  moreLeancArgs := #["-DEXE=1"]
  moreLinkArgs := #["-Lexe"]
"#,
    );
    fs::create_dir_all(ws.join("c")).unwrap();
    fs::write(
        ws.join("c").join("ffi.c"),
        "#include <lean/lean.h>\n\
         LEAN_EXPORT uint32_t hello_twice(uint32_t n) { return TIMES * n; }\n",
    )
    .unwrap();
    fs::write(
        ws.join("Hello.lean"),
        "@[extern \"hello_twice\"]\nopaque twice (n : UInt32) : UInt32\n",
    )
    .unwrap();
    for name in ["Main", "Shared"] {
        fs::write(
            ws.join(format!("{name}.lean")),
            "import Hello\n\ndef main : IO Unit :=\n  IO.println s!\"{twice 21}\"\n",
        )
        .unwrap();
    }
    ws
}

/// The `PATH` with the programs of the toolchain first. On Windows, that is
/// where a program finds the DLLs of Lean.
fn path_with(tc: &Path) -> OsString {
    let path = std::env::var_os("PATH").unwrap();
    let dirs = std::iter::once(tc.join("bin")).chain(std::env::split_paths(&path));
    std::env::join_paths(dirs).unwrap()
}

/// Compare the settings of the object files with the commands in the log.
#[allow(clippy::print_stderr)]
fn assert_objects(json: &Map<String, Value>, log: &str) {
    // On Windows, `module.o` does not export the symbols of Lean.
    let suffix = if cfg!(windows) { "noexport" } else { "export" };
    let mut defaults: Vec<Vec<&str>> = Vec::new();
    for (natives, name, root) in [
        ("lib_natives", "Hello", "Hello"),
        ("exe_natives", "app", "Main"),
        ("exe_natives", "shared", "Shared"),
    ] {
        let natives = json[natives].as_array().unwrap();
        let native = natives.iter().find(|n| n["name"] == name).unwrap();
        let mut args = strings(&native["leanc_args"]);
        if !cfg!(windows) || name == "shared" {
            args.push("-DLEAN_EXPORTING");
        }
        // An executable with the interpreter links the objects that export.
        let suffix = if name == "shared" { "export" } else { suffix };
        let line = command(log, &format!("{root}.c.o.{suffix}"));
        eprintln!("{name}: {args:?}\n  {line:?}");
        let (of_toolchain, of_config) = line.split_at(line.len() - args.len());
        assert_eq!(of_config, args, "{name}");
        // Two arguments before the flags of the toolchain are the files.
        let at = of_toolchain.iter().position(|w| *w == "-I").unwrap();
        defaults.push(of_toolchain[at..].to_vec());
    }
    // So Lake adds nothing to the settings of one target that zan does not
    // know.
    assert_eq!(defaults[0], defaults[1]);
    assert_eq!(defaults[0], defaults[2]);
    let line = command(log, "ffi.o");
    assert_eq!(line.last(), Some(&"-DTIMES=2"));
}

/// Run the executables, and compare their link arguments with the files
/// that Lake gave to the linker.
fn assert_programs(json: &Map<String, Value>, tc: &Path, ws: &Path) {
    let bin_dir = ws.join(".lake").join("build").join("bin");
    for exe in json["exe_natives"].as_array().unwrap() {
        let program = bin_dir.join(exe["file_name"].as_str().unwrap());
        let out = Command::new(&program)
            .env("PATH", path_with(tc))
            .env("LD_LIBRARY_PATH", tc.join("lib").join("lean"))
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "42");
        let mut rsp = program.into_os_string();
        rsp.push(".rsp");
        let rsp = fs::read_to_string(&rsp).unwrap();
        let words: Vec<&str> = rsp.lines().map(|l| l.trim_matches('"')).collect();
        for arg in strings(&exe["link_args"]) {
            assert!(words.contains(&arg), "{arg} in {words:?}");
        }
        assert_eq!(exe["interpreter"], exe["name"] == "shared");
        // Only Windows has the interpreter in the DLLs of Lean.
        assert_eq!(
            words.contains(&"-lLake_shared"),
            cfg!(windows) && exe["name"] == "shared"
        );
    }
}

/// The settings of the object files in the output of the probe are those of
/// the commands that Lake ran.
#[test]
#[ignore = "needs ZAN_PROBE_TOOLCHAIN"]
#[allow(clippy::print_stderr)]
fn the_settings_are_those_of_the_commands_of_lake() {
    let Some(tc) = toolchain_dir() else { return };
    let toolchain = Toolchain::open(&tc).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let ws = project_with_c_code(tmp.path());

    let probe = Probe::new(tmp.path().join("tools"), tmp.path().join("cache"));
    let loaded = probe
        .load(&toolchain, &Request::new(&ws, "lakefile.lean"))
        .unwrap();
    assert_from_probe(&loaded.output, &toolchain);
    let json = loaded.output.json();
    let targets: Vec<&str> = json["custom_targets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(targets, ["ffi.o", "libffi.static", "libffi"]);

    let out = Command::new(tc.join("bin").join("lake"))
        .current_dir(&ws)
        .env("PATH", path_with(&tc))
        // Keep all files in the project, and not in the cache of the user.
        .env("LAKE_ARTIFACT_CACHE", "false")
        .args(["build", "-v"])
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&out.stdout).replace('\r', "");
    eprintln!("{log}\n{}", String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success());

    assert_objects(json, &log);
    assert_programs(json, &tc, &ws);
}
