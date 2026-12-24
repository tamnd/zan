//! `zan test` with no real Lean. The `bin/lake` of the toolchain answers
//! `lake translate-config` with the lakefile itself, so each lakefile here
//! is TOML text, also a `lakefile.lean`. It writes each other command to a
//! log. `.github/zan-test/run.py` runs the same with a real Lake.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

mod common;

const BIN: &str = env!("CARGO_BIN_EXE_zan");

/// `FAIL_3` and `FAIL_5` are patterns of the commands that fail, and the
/// file `scripts` is the output of `lake script list`. With no such file,
/// that command fails.
const LAKE: &str = r#"#!/bin/sh
if [ "$1" = -f ]; then
  for out; do :; done
  exec cp "$2" "$out"
fi
echo "$*" >> 'ROOT/log'
case "$*" in
  "script list") exec cat 'ROOT/scripts' ;;
  check-test) exec test -f 'ROOT/hidden' ;;
esac
[ -z "$GIT_ALLOW_PROTOCOL" ] || echo "git: $GIT_ALLOW_PROTOCOL"
echo "out: $*"
echo "err: $*" >&2
case "$*" in
  ${FAIL_3-none}) exit 3 ;;
  ${FAIL_5-none}) exit 5 ;;
esac
"#;

/// Lake writes each name that needs them with its escapes, so the text of
/// `translate-config` has `«smoke-two»`.
const TARGETS: &str = r#"
[[lean_lib]]
name = "Tests"

[[lean_lib]]
name = "More"

[[lean_exe]]
name = "smoke"
root = "Smoke"

[[lean_exe]]
name = "«smoke-two»"
root = "SmokeTwo"
"#;

struct Ws {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Ws {
    /// The project `demo` with the lakefile `file`. `head` has its first
    /// lines after the name.
    fn new(file: &str, head: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let ws = Self { _tmp: tmp, root };
        ws.write(
            &format!("demo/{file}"),
            &format!("name = \"demo\"\n{head}{TARGETS}"),
        );
        ws.write("demo/lean-toolchain", "leanprover/lean4:v4.36.0\n");
        for module in ["Tests", "More", "Smoke", "SmokeTwo"] {
            ws.write(&format!("demo/{module}.lean"), "def one := 1\n");
        }
        let toolchain = ws
            .root
            .join("home/cache/toolchains-v1/leanprover--lean4---v4.36.0");
        fs::create_dir_all(toolchain.join("bin")).unwrap();
        common::mathlib_toolchain(
            &toolchain,
            &ws.root.join("none"),
            "#!/bin/sh\ncat > /dev/null\n",
        );
        // As in `tests/plan.rs`: zan computes the traces, and the probe
        // does not build.
        common::write_program(&toolchain.join("bin/lean"), "#!/bin/sh\nexit 1\n");
        common::write_program(
            &toolchain.join("bin/lake"),
            &LAKE.replace("ROOT", &ws.root.display().to_string()),
        );
        for lib in ["libLake_shared.so", "libInit_shared.so", "libleanshared.so"] {
            fs::write(toolchain.join("lib/lean").join(lib), "").unwrap();
        }
        let mut header = [0u8; 88];
        header[..5].copy_from_slice(b"olean");
        header[5] = 2;
        header[7..13].copy_from_slice(b"4.36.0");
        header[40..80].copy_from_slice("1".repeat(40).as_bytes());
        fs::write(toolchain.join("lib/lean/Init.olean"), header).unwrap();
        ws
    }

    /// The same with these drivers in `zan.toml`.
    fn with_drivers(file: &str, head: &str, drivers: &str) -> Self {
        let ws = Self::new(file, head);
        ws.write("demo/zan.toml", &format!("[test]\ndrivers = {drivers}\n"));
        ws
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// Add the package `dep` by path, with the executable `probe`.
    fn add_dep(&self) {
        self.write(
            "demo/dep/lakefile.toml",
            "name = \"dep\"\n\n[[lean_exe]]\nname = \"probe\"\nroot = \"Probe\"\n",
        );
        self.write("demo/dep/Probe.lean", "def one := 1\n");
        let lakefile = self.root.join("demo/lakefile.toml");
        let text = fs::read_to_string(&lakefile).unwrap();
        fs::write(
            &lakefile,
            format!("{text}\n[[require]]\nname = \"dep\"\npath = \"dep\"\n"),
        )
        .unwrap();
        self.write(
            "demo/lake-manifest.json",
            r#"{"version": "1.1.0", "packagesDir": ".lake/packages", "name": "demo", "lakeDir": ".lake", "packages": [{"type": "path", "name": "dep", "dir": "dep", "scope": "", "inherited": false, "manifestFile": "lake-manifest.json", "configFile": "lakefile.toml"}]}"#,
        );
    }

    fn zan(&self, args: &[&str]) -> Run {
        self.zan_with(args, &[])
    }

    fn zan_with(&self, args: &[&str], env: &[(&str, &str)]) -> Run {
        let run = self.zan_unplanned(args, env);
        // Else the gate checks nothing.
        assert!(!run.stderr.contains("cannot plan the build"), "{run:?}");
        run
    }

    /// The same when zan perhaps cannot plan the build.
    fn zan_unplanned(&self, args: &[&str], env: &[(&str, &str)]) -> Run {
        let home = self.root.join("home");
        let log = self.root.join("log");
        let _ = fs::remove_file(&log);
        let out = Command::new(BIN)
            .args(args)
            .current_dir(self.root.join("demo"))
            .env_remove("ZAN_JSON")
            .env_remove("ZAN_COLOR")
            .env_remove("ZAN_OFFLINE")
            .env_remove("ZAN_TOOLCHAIN")
            .env_remove("ZAN_ALLOW_BUILD")
            .env_remove("ZAN_BUILD_GATE")
            .env_remove("ELAN_TOOLCHAIN")
            .env_remove("LAKE_CACHE_DIR")
            .env_remove("LAKE_ARTIFACT_CACHE")
            .env_remove("LEAN_GITHASH")
            .env_remove("GIT_ALLOW_PROTOCOL")
            .env("NO_COLOR", "1")
            .env("LC_ALL", "C.UTF-8")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("ZAN_HOME", home.join("data"))
            .env("ZAN_CACHE_DIR", home.join("cache"))
            .env("ZAN_CONFIG_DIR", home.join("config"))
            .env("ELAN_HOME", home.join("elan"))
            .envs(env.iter().copied())
            .output()
            .unwrap();
        Run::new(&out, &log)
    }

    /// Make the output of the probe for the project complete, with these
    /// scripts. The project must have been read before.
    fn complete(&self, scripts: &[&str]) {
        let dir = self.root.join("demo/.lake/zan/probe");
        let scripts: Vec<Value> = scripts
            .iter()
            .map(|name| serde_json::json!({"name": name, "doc": null}))
            .collect();
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let mut output: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            let map = output.as_object_mut().unwrap();
            map.remove("partial");
            for field in ["custom_targets", "facets", "post_update_hooks"] {
                map.insert(field.to_owned(), Value::Array(Vec::new()));
            }
            map.insert("scripts".to_owned(), Value::Array(scripts.clone()));
            fs::write(&path, serde_json::to_vec(&output).unwrap()).unwrap();
        }
    }
}

/// What a `zan` did.
#[derive(Debug)]
struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    /// The commands of Lake.
    lake: Vec<String>,
}

impl Run {
    fn new(out: &Output, log: &Path) -> Self {
        Self {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            lake: fs::read_to_string(log)
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect(),
        }
    }

    /// zan stopped before Lake ran something.
    fn stopped(&self, code: i32, texts: &[&str]) {
        assert_eq!(self.code, Some(code), "{self:?}");
        assert_eq!(self.lake, [""; 0], "{self:?}");
        for text in texts {
            assert!(self.stderr.contains(text), "{text}: {}", self.stderr);
        }
    }
}

// With no setting, `zan test` is `lake test`: the same exit code, stdout
// and stderr, for each kind of driver and for none.
#[test]
fn with_no_setting_it_is_lake_test() {
    for (file, head) in [
        ("lakefile.toml", ""),
        ("lakefile.toml", "testDriver = \"Tests\"\n"),
        ("lakefile.toml", "testDriver = \"smoke\"\n"),
        ("lakefile.toml", "testDriver = \"smoke-two\"\n"),
        ("lakefile.toml", "testDriver = \"«smoke-two»\"\n"),
        ("lakefile.toml", "testDriver = \"demo/«smoke-two»\"\n"),
        ("lakefile.toml", "testDriver = \"demo/smoke\"\n"),
        ("lakefile.toml", "testDriver = \"Typo\"\n"),
        ("lakefile.toml", "testDriver = \"a/b/c\"\n"),
        ("lakefile.lean", "testDriver = \"hello\"\n"),
    ] {
        let ws = Ws::new(file, head);
        for complete in [false, true] {
            if complete {
                ws.complete(&["hello"]);
            }
            let run = ws.zan(&["test"]);
            assert_eq!(run.code, Some(0), "{head}: {run:?}");
            assert_eq!(run.lake, ["test"], "{head}");
            assert_eq!(run.stdout, "out: test\n", "{head}");
            assert_eq!(run.stderr, "err: test\n", "{head}");

            let args = ["test", "--", "-x", "--", "a b"];
            let run = ws.zan_with(&args, &[("FAIL_3", "test*")]);
            assert_eq!(run.code, Some(3), "{head}: {run:?}");
            assert_eq!(run.lake, ["test -- -x -- a b"], "{head}");
            assert_eq!(run.stderr, "err: test -- -x -- a b\n", "{head}");
        }
    }
    // An empty list is no setting.
    let ws = Ws::with_drivers("lakefile.toml", "", "[]");
    let run = ws.zan(&["test"]);
    assert_eq!(run.lake, ["test"]);
    assert_eq!(run.stderr, "err: test\n");
}

// zan says that it does not know what a script builds. With no setting,
// only `-v` says it, because the output must be the one of `lake test`.
#[test]
fn a_script_driver_is_not_checked() {
    let ws = Ws::new("lakefile.lean", "testDriver = \"hello\"\n");
    let note = "note: zan does not know what the script `hello` builds";
    let run = ws.zan(&["test", "-v"]);
    assert!(run.stderr.contains(note), "{run:?}");
    ws.complete(&["hello", "bye"]);
    let run = ws.zan(&["test", "-v"]);
    assert!(run.stderr.contains(note), "{run:?}");

    ws.write("demo/zan.toml", "[test]\ndrivers = [\"bye\"]\n");
    let run = ws.zan(&["test"]);
    assert_eq!(run.lake, ["test", "script run demo/bye"], "{run:?}");
    assert!(run.stderr.contains(note), "{run:?}");
    assert!(
        run.stderr
            .contains("note: zan does not know what the script `bye` builds"),
        "{run:?}"
    );
}

// Lake's own driver runs first, then the drivers of `zan.toml`, each one
// time. All run, and the exit code is the first bad one.
#[test]
fn several_drivers() {
    let ws = Ws::with_drivers(
        "lakefile.toml",
        "testDriver = \"Tests\"\n",
        r#"["smoke", "demo/Tests", "More", "demo/smoke", "dep/probe", "smoke-two"]"#,
    );
    ws.add_dep();
    let all = [
        "test",
        "exe @demo/smoke",
        "build @demo/More",
        "exe @dep/probe",
        "exe @demo/smoke-two",
    ];
    let run = ws.zan(&["test"]);
    assert_eq!(run.code, Some(0), "{run:?}");
    assert_eq!(run.lake, all);
    assert!(run.stderr.contains("Running the test driver `Tests`\n"));
    assert!(run.stderr.contains("Running the test driver `dep/probe`\n"));
    assert!(run.stderr.contains("Running the test driver `smoke-two`\n"));
    assert!(run.stderr.contains("All 5 test drivers passed\n"));

    let fail = [("FAIL_5", "*smoke"), ("FAIL_3", "*probe")];
    let run = ws.zan_with(&["test"], &fail);
    assert_eq!(run.code, Some(5), "{run:?}");
    assert_eq!(run.lake, all);
    assert!(
        run.stderr
            .contains("2 of 5 test drivers failed: `smoke`, `dep/probe`\n"),
        "{run:?}"
    );

    // Names on the command line choose from these. A name two times is one
    // run, and the arguments go to each driver.
    let args = [
        "test",
        "dep/probe",
        "demo/smoke",
        "smoke",
        "--",
        "--fast",
        "x",
    ];
    let run = ws.zan(&args);
    assert_eq!(run.code, Some(0), "{run:?}");
    assert_eq!(
        run.lake,
        ["exe @dep/probe --fast x", "exe @demo/smoke --fast x"]
    );
    let run = ws.zan(&["test", "Tests", "demo/Tests"]);
    assert_eq!(run.lake, ["test"], "{run:?}");

    // A library takes no arguments, so nothing runs.
    ws.zan(&["test", "--", "x"]).stopped(
        2,
        &["`Tests` is a library, and a library takes no arguments"],
    );
    ws.zan(&["test", "smoke", "More", "--", "x"])
        .stopped(2, &["`More` is a library"]);

    // With `--json`, stdout has only events.
    let run = ws.zan(&["test", "--json"]);
    assert_eq!(run.lake, all);
    assert!(run.stderr.contains("out: test\n"), "{run:?}");
    for line in run.stdout.lines() {
        assert!(serde_json::from_str::<Value>(line).is_ok(), "{line}");
    }
}

// The escapes of a name are not a part of it. `zan build` finds the target
// too, with and without them.
#[test]
fn a_name_with_escapes() {
    let ws = Ws::with_drivers(
        "lakefile.toml",
        "testDriver = \"«smoke-two»\"\n",
        "[\"smoke-two\", \"«demo»/«smoke-two»\", \"«smoke»\"]",
    );
    let run = ws.zan(&["test"]);
    assert_eq!(run.lake, ["test", "exe @demo/smoke"], "{run:?}");
    let run = ws.zan(&["test", "smoke-two", "«smoke-two»"]);
    assert_eq!(run.lake, ["test"], "{run:?}");
    for name in ["smoke-two", "«smoke-two»", "@demo/«smoke-two»"] {
        let run = ws.zan(&["build", name]);
        assert_eq!(run.code, Some(0), "{run:?}");
        assert_eq!(run.lake, [format!("build {name}")]);
    }
}

// With `--offline`, the installed Lake runs the drivers, and its git can
// use only a remote on the disk. `tests/offline.rs` has a toolchain that is
// not installed.
#[test]
fn offline_the_git_of_lake_stays_on_the_disk() {
    let ws = Ws::with_drivers("lakefile.toml", "testDriver = \"Tests\"\n", "[\"smoke\"]");
    let run = ws.zan(&["test"]);
    assert_eq!(run.stdout, "out: test\nout: exe @demo/smoke\n", "{run:?}");
    let run = ws.zan(&["--offline", "test"]);
    assert_eq!(run.code, Some(0), "{run:?}");
    assert_eq!(
        run.stdout,
        "git: file\nout: test\ngit: file\nout: exe @demo/smoke\n"
    );
}

// A name that zan cannot find stops the command before a driver runs. The
// error has the name and the reason.
#[test]
fn an_unknown_driver_stops_before_all() {
    let ws = Ws::new("lakefile.toml", "testDriver = \"Tests\"\n");
    ws.add_dep();
    let file = ws.root.join("demo/zan.toml");
    for (name, texts) in [
        (
            "Mora",
            &[
                "names the test driver `Mora`, but the package `demo` has no script, executable or library with this name",
                "Did you mean `More`?",
            ][..],
        ),
        ("", &["the name is empty"]),
        ("a/b/c", &["`a/b/c`, but the name has more than one `/`"]),
        ("dep/", &["a name must be before and after the `/`"]),
        (
            "dap/probe",
            &[
                "`dap/probe`, but the workspace has no package `dap`",
                "Did you mean `dep/probe`?",
            ],
        ),
        (
            "dep/probes",
            &[
                "the package `dep` has no script, executable or library",
                "Did you mean `dep/probe`?",
            ],
        ),
        // The name of a package or a module is not a driver.
        ("dep", &["the package `demo` has no script"]),
        ("Smoke", &["Did you mean `smoke`?"]),
    ] {
        ws.write(
            "demo/zan.toml",
            &format!("[test]\ndrivers = [\"smoke\", \"{name}\"]\n"),
        );
        let from = format!("error[Z0209]: `test.drivers` in {}", file.display());
        for args in [&["test"][..], &["test", "smoke"]] {
            let run = ws.zan(args);
            run.stopped(1, &[&from]);
            run.stopped(1, texts);
        }
    }

    // A name on the command line must be a driver of the project.
    ws.write("demo/zan.toml", "[test]\ndrivers = [\"smoke\"]\n");
    for name in ["More", "Typo", "x/y/z"] {
        ws.zan(&["test", "smoke", name]).stopped(
            1,
            &[
                &format!("error[Z0209]: `{name}` is not a test driver of this project"),
                "the test drivers are `Tests`, `smoke`",
            ],
        );
    }

    // The settings must be right too.
    ws.write("demo/zan.toml", "[test]\ndriver = [\"smoke\"]\n");
    ws.zan(&["test"])
        .stopped(1, &["error[Z0309]", "`[test]` has the key `driver`"]);
}

// The driver of Lake is also one of the drivers, so it must be right too.
#[test]
fn an_unknown_driver_of_lake_stops_before_all() {
    let ws = Ws::with_drivers("lakefile.toml", "testDriver = \"Typo\"\n", "[\"smoke\"]");
    ws.zan(&["test"])
        .stopped(1, &["the lakefile names the test driver `Typo`, but"]);
}

// Lake's `translate-config` leaves the scripts out. zan then asks Lake for
// them and does not guess.
#[test]
fn lake_tells_the_scripts() {
    let ws = Ws::with_drivers(
        "lakefile.lean",
        "testDriver = \"hello\"\n",
        "[\"smoke\", \"bye\"]",
    );
    let run = ws.zan(&["test"]);
    assert_eq!(run.code, Some(1), "{run:?}");
    assert_eq!(run.lake, ["script list"]);
    assert!(
        run.stderr.contains(
            "`hello`, but zan cannot tell if it is a script, because `lake script list` failed"
        ),
        "{run:?}"
    );

    ws.write("scripts", "demo/hello\ndemo/other\n");
    let run = ws.zan(&["test"]);
    assert_eq!(run.code, Some(1), "{run:?}");
    assert_eq!(run.lake, ["script list"]);
    assert!(
        run.stderr
            .contains("`bye`, but the package `demo` has no script"),
        "{run:?}"
    );

    ws.write("scripts", "demo/hello\ndemo/bye\n");
    let run = ws.zan(&["test", "--", "x"]);
    assert_eq!(run.code, Some(0), "{run:?}");
    assert_eq!(
        run.lake,
        [
            "script list",
            "test -- x",
            "exe @demo/smoke x",
            "script run demo/bye x"
        ]
    );
}

// `@[test_runner]` of Lean v4.8.0 is not in the output of Lake's
// `translate-config`. zan does not leave that driver out silently.
#[test]
fn a_driver_that_zan_does_not_see() {
    let ws = Ws::with_drivers("lakefile.lean", "", "[\"smoke\"]");
    let run = ws.zan(&["test"]);
    assert_eq!(run.code, Some(0), "{run:?}");
    assert_eq!(run.lake, ["check-test", "exe @demo/smoke"]);
    ws.write("hidden", "");
    let run = ws.zan(&["test"]);
    assert_eq!(run.code, Some(1), "{run:?}");
    assert_eq!(run.lake, ["check-test"]);
    assert!(
        run.stderr
            .contains("Lake has a test driver for this project, but zan cannot tell its name"),
        "{run:?}"
    );
}

/// Run git in `dir` and give its output.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

const MATHLIB: &str = "demo/.lake/packages/mathlib";

/// Add the package `mathlib`, which the gate wants from the cache. It is a
/// clone at the commit of the manifest.
fn add_mathlib(ws: &Ws) {
    let lakefile = ws.root.join("demo/lakefile.toml");
    let text = fs::read_to_string(&lakefile).unwrap();
    fs::write(
        &lakefile,
        format!("{text}\n[[require]]\nname = \"mathlib\"\ngit = \"https://example.invalid/m\"\n"),
    )
    .unwrap();
    ws.write(
        &format!("{MATHLIB}/lakefile.toml"),
        "name = \"mathlib\"\n\n[[lean_lib]]\nname = \"Mathlib\"\n",
    );
    ws.write(&format!("{MATHLIB}/Mathlib.lean"), "def one := 1\n");
    ws.write(&format!("{MATHLIB}/.gitignore"), ".lake\n");
    let clone = ws.root.join(MATHLIB);
    git(&clone, &["init", "-q"]);
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "-q", "-m", "one"]);
    let rev = git(&clone, &["rev-parse", "HEAD"]);
    ws.write(
        "demo/lake-manifest.json",
        &format!(
            r#"{{"version": "1.1.0", "packagesDir": ".lake/packages", "name": "demo", "lakeDir": ".lake", "packages": [{{"type": "git", "name": "mathlib", "url": "https://example.invalid/m", "rev": "{rev}", "inputRev": null, "scope": "", "subDir": null, "inherited": false, "manifestFile": "lake-manifest.json", "configFile": "lakefile.toml"}}]}}"#
        ),
    );
}

// If the gate stops one driver, no driver runs. The hint has the command
// again.
#[test]
fn the_gate_stops_all_drivers() {
    let ws = Ws::with_drivers(
        "lakefile.toml",
        "testDriver = \"Tests\"\n",
        "[\"smoke\", \"More\"]",
    );
    ws.write("demo/More.lean", "import Mathlib\ndef one := 1\n");
    add_mathlib(&ws);
    // The first run reads the lakefiles. The gate needs complete outputs.
    let run = ws.zan(&["plan", "Tests"]);
    assert_eq!(run.code, Some(0), "{run:?}");
    ws.complete(&[]);

    ws.zan(&["test"])
        .stopped(1, &["error[Z0201]", "`zan test --allow-build=mathlib`"]);
    ws.zan(&["test", "smoke", "More"]).stopped(
        1,
        &[
            "error[Z0201]",
            "`zan test --allow-build=mathlib smoke More`",
        ],
    );
    let run = ws.zan(&["test", "smoke"]);
    assert_eq!(run.lake, ["exe @demo/smoke"], "{run:?}");
    let run = ws.zan(&["test", "--allow-build=mathlib"]);
    assert_eq!(
        run.lake,
        ["test", "exe @demo/smoke", "build @demo/More"],
        "{run:?}"
    );
    assert!(run.stderr.contains("Z0211"), "{run:?}");
    let run = ws.zan_with(&["test"], &[("ZAN_BUILD_GATE", "0")]);
    assert_eq!(run.lake.len(), 3, "{run:?}");

    // The same for the one driver of Lake.
    fs::remove_file(ws.root.join("demo/zan.toml")).unwrap();
    let run = ws.zan(&["test"]);
    assert_eq!(run.lake, ["test"], "{run:?}");
    ws.write("demo/Tests.lean", "import Mathlib\ndef one := 1\n");
    ws.zan(&["test", "--", "x"]).stopped(
        1,
        &["error[Z0201]", "`zan test --allow-build=mathlib -- x`"],
    );
}

// `zan lint` and `zan check` are the commands of Lake: the same arguments,
// exit code, stdout and stderr.
#[test]
fn lint_and_check_are_those_of_lake() {
    for head in [
        "",
        "defaultTargets = [\"Tests\"]\nlintDriver = \"smoke\"\n",
        "defaultTargets = [\"smoke\"]\nlintDriver = \"hello\"\nbuiltinLint = true\n",
        "lintDriver = \"Typo\"\n",
    ] {
        let ws = Ws::new("lakefile.toml", head);
        ws.zan(&["plan", "Tests"]);
        ws.complete(&["hello"]);
        for args in [
            &["lint"][..],
            &["lint", "--", "-x", "--", "a b"],
            &["lint", "--builtin-lint", "Tests", "--wfail"],
            &["lint", "--linters=.x", "Tests", "--", "-v"],
            &["check"],
            &["check", "--paranoid", "--json"],
            &["check", "--from-export", "x"],
        ] {
            let line = args.join(" ");
            let run = ws.zan(args);
            assert_eq!(run.code, Some(0), "{head}: {run:?}");
            assert_eq!(run.lake, [&*line], "{head}");
            assert_eq!(run.stdout, format!("out: {line}\n"), "{head}");
            assert_eq!(run.stderr, format!("err: {line}\n"), "{head}");
            let run = ws.zan_with(args, &[("FAIL_3", "*")]);
            assert_eq!(run.code, Some(3), "{head}: {run:?}");
        }
    }
}

// zan takes its own options first. Lake gets the ones that it has too.
#[test]
fn lint_and_check_give_options_to_lake() {
    let ws = Ws::new("lakefile.lean", "lintDriver = \"hello\"\n");
    let run = ws.zan(&["-v", "lint", "--", "x"]);
    assert_eq!(run.lake, ["lint -v -- x"], "{run:?}");
    assert!(
        run.stderr
            .contains("note: zan does not know what the script `hello` builds"),
        "{run:?}"
    );
    let run = ws.zan(&["lint", "-q"]);
    assert_eq!(run.lake, ["lint -q"], "{run:?}");

    // `lake lint` writes text and `lake check --json` one JSON value.
    let run = ws.zan(&["lint", "--json"]);
    assert_eq!(run.lake, ["lint"], "{run:?}");
    assert_eq!(run.stdout, "", "{run:?}");
    assert!(run.stderr.contains("out: lint\n"), "{run:?}");
    let run = ws.zan_unplanned(&["check", "--json", "-d", "."], &[]);
    assert_eq!(run.lake, ["check --json -d ."], "{run:?}");
    assert_eq!(run.stdout, "out: check --json -d .\n", "{run:?}");

    // zan does not know what these do.
    assert!(
        run.stderr.contains(
            "warning: zan cannot plan the build, so it does not check it: `lake check` has `-d`"
        ),
        "{run:?}"
    );
    let run = ws.zan_unplanned(&["lint", "-K", "x=1"], &[]);
    assert_eq!(run.code, Some(0), "{run:?}");
    assert_eq!(run.lake, ["lint -K x=1"]);
    assert!(run.stderr.contains("`lake lint` has `-K`"), "{run:?}");
}

// A lakefile can be a bad program. `lake check` runs it in a sandbox, so
// `zan check` uses only what an earlier command saved.
#[test]
fn check_runs_no_lakefile() {
    let ws = Ws::new("lakefile.toml", "defaultTargets = [\"Tests\"]\n");
    let run = ws.zan_unplanned(&["check"], &[]);
    assert_eq!(run.code, Some(0), "{run:?}");
    assert_eq!(run.lake, ["check"]);
    assert_eq!(run.stdout, "out: check\n");
    assert!(
        run.stderr.contains("`zan check` does not run a lakefile"),
        "{run:?}"
    );
    assert!(!ws.root.join("demo/.lake/zan/probe").exists());
}

// The gate stops the linters and the build of `lake check`.
#[test]
fn the_gate_stops_lint_and_check() {
    let ws = Ws::new(
        "lakefile.toml",
        "defaultTargets = [\"Tests\"]\nlintDriver = \"smoke\"\n",
    );
    for module in ["Tests", "Smoke"] {
        ws.write(
            &format!("demo/{module}.lean"),
            "import Mathlib\ndef one := 1\n",
        );
    }
    add_mathlib(&ws);
    let run = ws.zan(&["plan", "More"]);
    assert_eq!(run.code, Some(0), "{run:?}");
    ws.complete(&[]);

    for (args, hint) in [
        (&["lint"][..], "`zan lint --allow-build=mathlib`"),
        (
            &["lint", "--", "x"],
            "`zan lint --allow-build=mathlib -- x`",
        ),
        (
            &["lint", "--builtin-only"],
            "`zan lint --allow-build=mathlib --builtin-only`",
        ),
        (&["check"], "`zan check --allow-build=mathlib`"),
        (
            &["check", "--paranoid"],
            "`zan check --allow-build=mathlib --paranoid`",
        ),
    ] {
        ws.zan(args).stopped(1, &["error[Z0201]", hint]);
        let run = ws.zan_with(args, &[("ZAN_BUILD_GATE", "0")]);
        assert_eq!(run.lake, [args.join(" ")], "{run:?}");
    }
    let run = ws.zan(&["check", "--allow-build=mathlib", "--paranoid"]);
    assert_eq!(run.lake, ["check --paranoid"], "{run:?}");
    assert!(run.stderr.contains("Z0211"), "{run:?}");
    // The module `More` does not use Mathlib, and an export has no build.
    for args in [
        &["lint", "--builtin-only", "More"][..],
        &["check", "--from-export", "x"],
    ] {
        let run = ws.zan(args);
        assert_eq!(run.lake, [args.join(" ")], "{run:?}");
    }

    // The clone is at a different commit. zan runs no Lake of the project
    // for the plan, because that has no sandbox.
    let clone = ws.root.join(MATHLIB);
    ws.write(&format!("{MATHLIB}/Mathlib.lean"), "def two := 2\n");
    git(&clone, &["commit", "-q", "-a", "-m", "two"]);
    let run = ws.zan_unplanned(&["check"], &[]);
    assert_eq!(run.code, Some(0), "{run:?}");
    assert_eq!(run.lake, ["check"], "{run:?}");
    assert!(
        run.stderr
            .contains("a dependency is not at the commit of lake-manifest.json"),
        "{run:?}"
    );
}
