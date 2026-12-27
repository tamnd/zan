//! `zan run` with no real Lean. The `bin/lake` of the toolchain answers
//! `lake translate-config` with the lakefile itself, `lake env` with a
//! changed environment, and `lake build` with a program that shows its
//! arguments, directory and environment. `.github/zan-test/run.py` runs the
//! same with a real Lake.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

mod common;

const BIN: &str = env!("CARGO_BIN_EXE_zan");

const LAKE: &str = r#"#!/bin/sh
if [ "$1" = -f ]; then
  for out; do :; done
  exec cp "$2" "$out"
fi
echo "$PWD: $*" >> 'ROOT/log'
case "$1" in
  env)
    shift
    LEAN_PATH=/from/lake exec "$@" ;;
  build)
    echo "building $2"
    [ -z "$FAIL" ] || exit 3
    mkdir -p .lake/build/bin
    for name in serve smoke-two; do
      cp 'ROOT/program' .lake/build/bin/$name
    done ;;
  --dir) echo "lake $*" ;;
esac
"#;

const PROGRAM: &str = r#"#!/bin/sh
echo "$(basename "$0") in $(pwd -P)"
for arg; do echo "arg: $arg"; done
echo "LEAN_PATH: $LEAN_PATH"
echo "git: ${GIT_ALLOW_PROTOCOL-none}"
echo "threads: ${LEAN_NUM_THREADS-none}"
exit 7
"#;

const SERVE: &str = "\n[[lean_exe]]\nname = \"serve\"\nroot = \"Serve\"\n";
const SMOKE: &str = "\n[[lean_exe]]\nname = \"«smoke-two»\"\nroot = \"Smoke\"\n";

struct Ws {
    _tmp: tempfile::TempDir,
    root: PathBuf,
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

impl Ws {
    /// The project `demo` with these targets in its lakefile.
    fn new(targets: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let ws = Self { _tmp: tmp, root };
        ws.write("demo/lakefile.toml", &format!("name = \"demo\"\n{targets}"));
        ws.write("demo/lean-toolchain", "leanprover/lean4:v4.36.0\n");
        for module in ["Serve", "Smoke"] {
            ws.write(&format!("demo/{module}.lean"), "def one := 1\n");
        }
        ws.write("demo/sub/file", "");
        common::write_program(&ws.root.join("program"), PROGRAM);
        let toolchain = ws
            .root
            .join("home/cache/toolchains-v1/leanprover--lean4---v4.36.0");
        fs::create_dir_all(toolchain.join("bin")).unwrap();
        common::mathlib_toolchain(
            &toolchain,
            &ws.root.join("none"),
            "#!/bin/sh\ncat > /dev/null\n",
        );
        // zan computes the traces, and the probe does not build.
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

    fn write(&self, rel: &str, text: &str) {
        let path = self.root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn demo(&self) -> String {
        self.root.join("demo").display().to_string()
    }

    fn zan(&self, args: &[&str]) -> Run {
        self.zan_in("demo", args, &[])
    }

    fn zan_in(&self, dir: &str, args: &[&str], env: &[(&str, &str)]) -> Run {
        let home = self.root.join("home");
        let log = self.root.join("log");
        let _ = fs::remove_file(&log);
        let out = Command::new(BIN)
            .args(args)
            .current_dir(self.root.join(dir))
            .env_remove("ZAN_JSON")
            .env_remove("ZAN_COLOR")
            .env_remove("ZAN_OFFLINE")
            .env_remove("ZAN_TOOLCHAIN")
            .env_remove("ZAN_ALLOW_BUILD")
            .env_remove("ZAN_BUILD_GATE")
            .env_remove("ZAN_BUILD_ENGINE")
            .env_remove("ELAN_TOOLCHAIN")
            .env_remove("LAKE_CACHE_DIR")
            .env_remove("LAKE_ARTIFACT_CACHE")
            .env_remove("LEAN_GITHASH")
            .env_remove("LEAN_PATH")
            .env_remove("LEAN_NUM_THREADS")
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
        Run {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            lake: fs::read_to_string(&log)
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect(),
        }
    }
}

/// The stdout of the program `name` that ran in `dir` with `args`.
fn output(name: &str, dir: &Path, args: &[&str]) -> String {
    let args: Vec<String> = args.iter().map(|arg| format!("arg: {arg}\n")).collect();
    let args = args.concat();
    format!(
        "{name} in {}\n{args}LEAN_PATH: /from/lake\ngit: none\nthreads: none\n",
        dir.display()
    )
}

#[test]
fn the_program_gets_the_arguments_and_the_environment_of_lake() {
    let ws = Ws::new(&format!("{SERVE}{SMOKE}"));
    let demo = ws.demo();
    let run = ws.zan(&[
        "run",
        "-j",
        "2",
        "--offline",
        "serve",
        "--json",
        "--",
        "a b",
    ]);
    assert_eq!(run.code, Some(7), "{run:?}");
    assert_eq!(
        run.stdout,
        output("serve", Path::new(&demo), &["--json", "--", "a b"])
    );
    // Lake builds first. Its output is not in the one of the program.
    assert!(run.stderr.contains("building @demo/serve\n"), "{run:?}");
    assert_eq!(run.lake.len(), 2, "{run:?}");
    assert_eq!(run.lake[0], format!("{demo}: build @demo/serve"));
    assert!(run.lake[1].starts_with(&format!("{demo}: env ")), "{run:?}");

    // zan has the environment now, also when it runs in a subdirectory.
    let run = ws.zan_in("demo/sub", &["exe", "smoke-two", "--", "--"], &[]);
    assert_eq!(run.code, Some(7), "{run:?}");
    let sub = ws.root.join("demo/sub");
    assert_eq!(run.stdout, output("smoke-two", &sub, &["--"]));
    assert_eq!(run.lake, [format!("{demo}: build @demo/smoke-two")]);
}

#[test]
fn json_leaves_stdout_to_zan() {
    let ws = Ws::new(SERVE);
    let run = ws.zan(&["run", "--json", "serve"]);
    assert_eq!(run.code, Some(7), "{run:?}");
    assert!(run.stderr.contains("serve in "), "{run:?}");
    assert!(!run.stdout.contains("serve in "), "{run:?}");
}

#[test]
fn a_build_that_fails_runs_no_program() {
    let ws = Ws::new(SERVE);
    let run = ws.zan_in("demo", &["run", "serve"], &[("FAIL", "1")]);
    assert_eq!(run.code, Some(3), "{run:?}");
    assert_eq!(run.stdout, "", "{run:?}");
    assert_eq!(run.lake.len(), 1, "{run:?}");
}

#[test]
fn with_no_name_it_is_the_only_executable() {
    let ws = Ws::new(SERVE);
    let run = ws.zan(&["run", "--", "-x"]);
    assert_eq!(run.code, Some(7), "{run:?}");
    let demo = ws.root.join("demo");
    assert_eq!(run.stdout, output("serve", &demo, &["-x"]));

    for (targets, texts) in [
        ("", ["no executable", "lakefile"]),
        (
            &*format!("{SERVE}{SMOKE}"),
            ["`serve`, `smoke-two`", "zan run serve"],
        ),
    ] {
        let run = Ws::new(targets).zan(&["run"]);
        assert_eq!(run.code, Some(1), "{run:?}");
        assert_eq!(run.lake, [""; 0], "{run:?}");
        assert!(
            texts.iter().all(|text| run.stderr.contains(text)),
            "{run:?}"
        );
    }
}

#[test]
fn an_unknown_name_stops_before_lake() {
    let run = Ws::new(SERVE).zan(&["run", "serv"]);
    assert_eq!(run.code, Some(1), "{run:?}");
    assert_eq!(run.lake, [""; 0], "{run:?}");
    assert!(run.stderr.contains("Did you mean `serve`?"), "{run:?}");
}

#[test]
fn lake_does_it_all_when_zan_cannot_load_the_project() {
    let ws = Ws::new(&format!(
        "{SERVE}\n[[require]]\nname = \"dep\"\npath = \"dep\"\n"
    ));
    let run = ws.zan_in("demo/sub", &["run", "serve", "-x"], &[]);
    assert_eq!(run.code, Some(0), "{run:?}");
    assert!(run.stderr.contains("cannot plan the build"), "{run:?}");
    let demo = ws.demo();
    assert_eq!(run.stdout, format!("lake --dir {demo} exe serve -x\n"));
    assert_eq!(run.lake, [format!("{demo}/sub: --dir {demo} exe serve -x")]);
    // Lake needs a name.
    let run = ws.zan(&["run"]);
    assert_eq!(run.code, Some(1), "{run:?}");
    assert_eq!(run.lake, [""; 0], "{run:?}");
}
