//! `zan plan` with no real Lean. The toolchain has a `bin/lake` that
//! answers `lake translate-config` with a TOML file, as in the tests of
//! `zan new` (see [`common::mathlib_toolchain`]). Its `Init.olean` says
//! Lean 4.36.0, and its `bin/lean` fails. The answer of Lake is a partial
//! probe output. For a `lakefile.toml` it shows all that the file can
//! declare, so the plan is exact. For a `lakefile.lean` that can declare a
//! facet, the plan is not exact. Some tests make the output in the cache
//! of the probe complete, as the probe writes it. The tests of
//! `zan why-rebuild` use the same project.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

mod common;

const BIN: &str = env!("CARGO_BIN_EXE_zan");

/// The trace of the module `Demo`.
const TRACE: &str = "demo/.lake/build/lib/lean/Demo.trace";
/// The archive of the module `Demo`.
const LTAR: &str = "demo/.lake/build/ir/Demo.ltar";

const LAKEFILE: &str = "name = \"demo\"\n\n[[lean_lib]]\nname = \"Demo\"\n";

struct Ws {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Ws {
    /// The project `demo` with one module, and an installed v4.36.0
    /// whose Lake gives `LAKEFILE` back.
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let ws = Self { _tmp: tmp, root };
        ws.write("demo/lakefile.toml", LAKEFILE);
        ws.write("demo/lean-toolchain", "leanprover/lean4:v4.36.0\n");
        ws.write("demo/Demo.lean", "def hello := 1\n");
        // A trace and an archive: Lake builds the module only if the input
        // hash is not the `depHash`, so zan must know the hash.
        ws.write(TRACE, "{\"depHash\": \"1\"}");
        ws.write(LTAR, "LTR3");
        ws.write("config.toml", LAKEFILE);
        let toolchain = ws
            .root
            .join("home/cache/toolchains-v1/leanprover--lean4---v4.36.0");
        fs::create_dir_all(toolchain.join("bin")).unwrap();
        common::mathlib_toolchain(
            &toolchain,
            &ws.root.join("config.toml"),
            "#!/bin/sh\ncat > /dev/null\n",
        );
        // The header of `Init.olean` gives Lean 4.36.0, so that zan
        // computes the traces. The commit is not one that the probe knows,
        // and `bin/lean` fails, so the probe does not build and zan asks
        // Lake.
        common::write_program(&toolchain.join("bin/lean"), "#!/bin/sh\nexit 1\n");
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

    fn project(&self) -> PathBuf {
        self.root.join("demo")
    }

    fn zan(&self, args: &[&str]) -> Output {
        self.zan_with(args, &[])
    }

    fn zan_with(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        self.command(args, env).output().unwrap()
    }

    /// The command of `zan_with`, to run with another stdout.
    fn command(&self, args: &[&str], env: &[(&str, &str)]) -> Command {
        let mut command = Command::new(BIN);
        command.args(args);
        self.setup(&mut command, env);
        command
    }

    /// The command of `zan_with` in a shell in which no file can grow, as
    /// on a full disk: each write to a file fails with EFBIG. Pipes, such
    /// as stdout, still work.
    fn command_on_a_full_disk(&self, args: &[&str], env: &[(&str, &str)]) -> Command {
        let mut command = Command::new("sh");
        command
            .args(["-c", "trap '' XFSZ; ulimit -f 0; exec \"$0\" \"$@\"", BIN])
            .args(args);
        self.setup(&mut command, env);
        command
    }

    /// The folder and the environment of each run of zan. The trace
    /// index is on by default; the tests turn it off, and on where they
    /// test it.
    fn setup(&self, command: &mut Command, env: &[(&str, &str)]) {
        let home = self.root.join("home");
        command
            .current_dir(self.project())
            .env_remove("ZAN_JSON")
            .env_remove("ZAN_COLOR")
            .env_remove("ZAN_OFFLINE")
            .env_remove("ZAN_TOOLCHAIN")
            .env_remove("ELAN_TOOLCHAIN")
            .env_remove("LAKE_CACHE_DIR")
            .env_remove("LAKE_ARTIFACT_CACHE")
            .env_remove("LEAN_GITHASH")
            .env("NO_COLOR", "1")
            .env("LC_ALL", "C.UTF-8")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("ZAN_HOME", home.join("data"))
            .env("ZAN_CACHE_DIR", home.join("cache"))
            .env("ZAN_CONFIG_DIR", home.join("config"))
            .env("ELAN_HOME", home.join("elan"))
            .env("ZAN_TRACE_INDEX", "0")
            .envs(env.iter().copied());
    }

    /// Run `zan plan Demo`: it must exit with 0. The result is stdout.
    fn plan(&self, json: bool) -> String {
        let args: &[&str] = if json {
            &["--json", "plan", "Demo"]
        } else {
            &["plan", "Demo"]
        };
        let out = self.zan(args);
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert_eq!(
            out.status.code(),
            Some(0),
            "stdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        stdout
    }

    /// Make each output in the cache of the probe complete: the fields
    /// that `lake translate-config` cannot give are empty, not unknown.
    fn complete_probe_outputs(&self) {
        self.complete_outputs(1);
    }

    /// The same for the outputs of `n` packages.
    fn complete_outputs(&self, n: usize) {
        self.edit_outputs(n, |map| {
            map.remove("partial");
            for field in ["custom_targets", "facets", "scripts", "post_update_hooks"] {
                map.insert(field.to_owned(), Value::Array(Vec::new()));
            }
        });
    }

    /// Change each of the `n` outputs in the cache of the probe.
    fn edit_outputs(&self, n: usize, edit: impl Fn(&mut serde_json::Map<String, Value>)) {
        let dir = self.project().join(".lake/zan/probe");
        let mut changed = 0;
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let mut output: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            edit(output.as_object_mut().unwrap());
            fs::write(&path, serde_json::to_vec(&output).unwrap()).unwrap();
            changed += 1;
        }
        assert_eq!(changed, n, "the outputs in {}", dir.display());
    }
}

/// The modules of a list of the plan.
fn modules(data: &Value, list: &str) -> Vec<String> {
    data[list]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["module"].as_str().unwrap().to_owned())
        .collect()
}

/// The plan wrote nothing in the build directory.
fn same_build_dir(ws: &Ws) {
    let mut files = Vec::new();
    let mut dirs = vec![ws.project().join(".lake/build")];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files.sort();
    assert_eq!(files, [ws.root.join(LTAR), ws.root.join(TRACE)]);
}

#[test]
fn a_plan_is_exact_with_the_answer_of_lake_for_a_lakefile_toml() {
    let ws = Ws::new();
    let text = ws.plan(false);
    assert!(text.contains("The plan is exact.\n"), "{text}");
    assert!(text.contains("build: Demo: "), "{text}");
    same_build_dir(&ws);

    ws.complete_probe_outputs();
    let text = ws.plan(false);
    assert!(text.contains("The plan is exact.\n"), "{text}");
    assert!(text.contains("build: Demo: "), "{text}");

    let stdout = ws.plan(true);
    let results: Vec<Value> = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["type"] == "result")
        .collect();
    assert_eq!(results.len(), 1, "{stdout}");
    let result = &results[0];
    assert_eq!(result["ok"], true, "{stdout}");
    assert_eq!(result["exit_code"], 0, "{stdout}");
    let data = &result["data"];
    assert_eq!(data["exact"], true, "{stdout}");
    assert_eq!(data["why_not_exact"], Value::Null, "{stdout}");
    assert_eq!(modules(data, "builds"), ["Demo"], "{stdout}");
    assert_eq!(data["counts"]["builds"], 1, "{stdout}");
    same_build_dir(&ws);
}

/// Run `zan` with a stdout whose reader is closed: each write to it
/// fails.
fn closed_stdout(ws: &Ws, args: &[&str], env: &[(&str, &str)]) -> Output {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    ws.command(args, env).stdout(writer).output().unwrap()
}

/// Remove the kept answers of the trace index, so that the next run must
/// use the index itself.
fn drop_answers(ws: &Ws) {
    for entry in fs::read_dir(ws.project().join(".lake")).unwrap() {
        let entry = entry.unwrap();
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("zan-trace-index-answer-")
        {
            zan_fs::remove_file(entry.path()).unwrap();
        }
    }
}

/// zan prints the plan first and writes the trace index after it. A
/// reader that closes stdout early, or an index that zan cannot write,
/// changes neither the plan nor the exit code.
#[test]
fn the_trace_index_is_written_after_the_plan() {
    let ws = Ws::new();
    // A trace with no schema version makes Lake decide by the times of
    // the files, and the index keeps no such module.
    ws.write_tree(&serde_json::json!([toolchain_input()]));
    ws.plan(false);
    ws.complete_probe_outputs();
    let want = ws.plan(false);
    // Only a file older than the settle time of 4 s goes to the index.
    std::thread::sleep(std::time::Duration::from_millis(4500));
    let index = [("ZAN_TRACE_INDEX", "1")];
    let verbose = ["-v", "plan", "Demo"];
    let stderr = |out: &Output| String::from_utf8_lossy(&out.stderr).into_owned();

    // A directory in the place of the index: the write fails.
    let path = ws.project().join(".lake/zan-trace-index");
    fs::create_dir(&path).unwrap();
    let out = ws.zan_with(&verbose, &index);
    let text = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "{text}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), want, "{text}");
    assert!(text.contains("1 stored"), "{text}");
    assert!(text.contains("the trace index is not written"), "{text}");
    // The answer is a file of its own, so zan keeps it. With it, the
    // next run computes nothing and writes no index.
    assert!(text.contains("kept the answer"), "{text}");
    fs::remove_dir(&path).unwrap();
    drop_answers(&ws);

    // A closed stdout: zan writes the index all the same.
    for args in [&verbose[..], &["--json", "-v", "plan", "Demo"]] {
        let out = closed_stdout(&ws, args, &[]);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {}", stderr(&out));
        let out = closed_stdout(&ws, args, &index);
        let text = stderr(&out);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {text}");
        assert!(
            path.is_file(),
            "{args:?}: no index after a closed stdout: {text}"
        );
        zan_fs::remove_file(&path).unwrap();
        drop_answers(&ws);
    }

    // The index gives the same plan.
    ws.zan_with(&verbose, &index);
    drop_answers(&ws);
    let out = ws.zan_with(&verbose, &index);
    let text = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "{text}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), want, "{text}");
    assert!(text.contains("1 modules reused"), "{text}");
}

/// The project of [`Ws::new`] with complete probe outputs, after the
/// settle time of 4 s, so that the trace index keeps its files. The second
/// value is its plan with no index.
fn settled_ws() -> (Ws, String) {
    let ws = Ws::new();
    ws.write_tree(&serde_json::json!([toolchain_input()]));
    ws.plan(false);
    ws.complete_probe_outputs();
    let want = ws.plan(false);
    std::thread::sleep(std::time::Duration::from_millis(4500));
    (ws, want)
}

/// The check of `zan build` before Lake runs uses the trace index, as
/// `zan plan` does. `ZAN_TRACE_INDEX=0` turns it off.
#[test]
fn the_check_of_a_build_uses_the_trace_index() {
    let (ws, _) = settled_ws();
    let index = ws.project().join(".lake/zan-trace-index");
    ws.zan_with(&["build", "Demo"], &[("ZAN_TRACE_INDEX", "0")]);
    assert!(!index.exists());
    let out = ws.zan_with(&["build", "Demo"], &[("ZAN_TRACE_INDEX", "1")]);
    assert!(index.is_file(), "{}", String::from_utf8_lossy(&out.stderr));
}

/// The stdout and the stderr of a run, as text.
fn texts(out: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The trace index is on with no setting. `ZAN_TRACE_INDEX=0` and
/// `--no-index` turn it off: zan then reads and writes no index.
#[test]
fn the_trace_index_is_on_by_default() {
    let (ws, want) = settled_ws();
    let path = ws.project().join(".lake/zan-trace-index");
    let off = |args: &[&str], env: &[(&str, &str)]| {
        let (stdout, text) = texts(&ws.zan_with(args, env));
        assert_eq!(stdout, want, "{args:?} {env:?}: {text}");
        assert!(text.contains("with no trace index"), "{args:?}: {text}");
        assert!(!text.contains("trace index: "), "{args:?}: {text}");
        assert!(!path.exists(), "{args:?} {env:?}: {text}");
    };
    off(&["-v", "plan", "Demo"], &[("ZAN_TRACE_INDEX", "0")]);
    off(
        &["-v", "plan", "--no-index", "Demo"],
        &[("ZAN_TRACE_INDEX", "1")],
    );
    let mut command = ws.command(&["-v", "plan", "Demo"], &[]);
    let out = command.env_remove("ZAN_TRACE_INDEX").output().unwrap();
    let (stdout, text) = texts(&out);
    assert_eq!(out.status.code(), Some(0), "{text}");
    assert_eq!(stdout, want, "{text}");
    assert!(text.contains("1 stored, written"), "{text}");
    assert!(path.is_file(), "{text}");
}

/// `lake clean` deletes `.lake/build` of each package (`Package.clean` in
/// Lake) and keeps the trace index. The plan after it is the plan with no
/// index.
#[test]
fn a_plan_after_lake_clean_is_right() {
    let (ws, want) = settled_ws();
    let on = [("ZAN_TRACE_INDEX", "1")];
    let (_, text) = texts(&ws.zan_with(&["-v", "plan", "Demo"], &on));
    assert!(text.contains("1 stored, written"), "{text}");
    zan_fs::remove_dir_all(ws.project().join(".lake/build")).unwrap();
    assert!(ws.project().join(".lake/zan-trace-index").is_file());
    let none = ws.zan_with(&["plan", "Demo"], &[]);
    assert_ne!(texts(&none).0, want, "lake clean changes the plan");
    for run in ["first", "again"] {
        let with = ws.zan_with(&["-v", "plan", "Demo"], &on);
        let (stdout, text) = texts(&with);
        assert_eq!(with.status.code(), none.status.code(), "{run}: {text}");
        assert_eq!(stdout, texts(&none).0, "{run}: {text}");
    }
}

/// A damaged, cut, foreign or empty index, and a folder in which zan
/// cannot replace it, change neither the plan nor the exit code. zan
/// writes a good index in place of a bad one.
#[test]
fn a_bad_index_changes_neither_the_plan_nor_the_exit_code() {
    use std::os::unix::fs::PermissionsExt as _;
    let (ws, want) = settled_ws();
    let lake = ws.project().join(".lake");
    let path = lake.join("zan-trace-index");
    let check = |what: &str| {
        let out = ws.zan_with(&["-v", "plan", "Demo"], &[("ZAN_TRACE_INDEX", "1")]);
        let (stdout, text) = texts(&out);
        assert_eq!(out.status.code(), Some(0), "{what}: {text}");
        assert_eq!(stdout, want, "{what}: {text}");
        text
    };
    check("first run");
    let good = fs::read(&path).unwrap();
    let answer = fs::read_dir(&lake)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.to_string_lossy().contains("zan-trace-index-answer-"))
        .unwrap();
    let mut damaged = good.clone();
    damaged[good.len() / 2] ^= 0xff;
    let cases = [
        ("damaged", damaged),
        ("cut", good[..good.len() / 2].to_vec()),
        ("foreign", fs::read(answer).unwrap()),
        ("empty", Vec::new()),
    ];
    for (what, bytes) in cases {
        drop_answers(&ws);
        fs::write(&path, bytes).unwrap();
        let text = check(what);
        assert!(text.contains("1 stored, written"), "{what}: {text}");
        drop_answers(&ws);
        let text = check(&format!("{what}, again"));
        assert!(text.contains("1 modules reused"), "{what}, again: {text}");
    }
    drop_answers(&ws);
    let mode = fs::metadata(&lake).unwrap().permissions();
    fs::set_permissions(&lake, fs::Permissions::from_mode(0o555)).unwrap();
    check("a folder that zan cannot write");
    fs::set_permissions(&lake, mode).unwrap();
    check("after the read-only folder");
}

/// A full disk: the writes of the index and the answer fail. The plan and
/// the exit code stay, and no index is left.
#[test]
fn a_full_disk_changes_neither_the_plan_nor_the_exit_code() {
    let (ws, want) = settled_ws();
    let mut command =
        ws.command_on_a_full_disk(&["-v", "plan", "Demo"], &[("ZAN_TRACE_INDEX", "1")]);
    let out = command.output().unwrap();
    let (stdout, text) = texts(&out);
    assert_eq!(out.status.code(), Some(0), "{text}");
    assert_eq!(stdout, want, "{text}");
    assert!(text.contains("the trace index is not written"), "{text}");
    assert!(
        !ws.project().join(".lake/zan-trace-index").exists(),
        "{text}"
    );
}

/// Two plans at the same time each give the plan and exit with 0, and the
/// index after them is whole.
#[test]
fn two_plans_at_once_give_the_plan() {
    let (ws, want) = settled_ws();
    let on = [("ZAN_TRACE_INDEX", "1")];
    let path = ws.project().join(".lake/zan-trace-index");
    for round in 0..3 {
        if path.exists() {
            zan_fs::remove_file(&path).unwrap();
        }
        drop_answers(&ws);
        let runs: Vec<_> = (0..2)
            .map(|_| {
                ws.command(&["plan", "Demo"], &on)
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        for run in runs {
            let out = run.wait_with_output().unwrap();
            let (stdout, text) = texts(&out);
            assert_eq!(out.status.code(), Some(0), "round {round}: {text}");
            assert_eq!(stdout, want, "round {round}: {text}");
        }
    }
    drop_answers(&ws);
    let (stdout, text) = texts(&ws.zan_with(&["-v", "plan", "Demo"], &on));
    assert_eq!(stdout, want, "{text}");
    assert!(text.contains("1 modules reused"), "{text}");
}

/// Two runs with the same binary and the same settings use the same
/// trace index. A hard link to the binary between them changes the time
/// of its inode, but not its bytes, so the index stays. Other tests make
/// such links while this one runs.
#[test]
fn a_link_to_the_binary_keeps_the_trace_index() {
    let ws = Ws::new();
    ws.write_tree(&serde_json::json!([toolchain_input()]));
    ws.plan(false);
    ws.complete_probe_outputs();
    let want = ws.plan(false);
    // Only a file older than the settle time of 4 s goes to the index.
    std::thread::sleep(std::time::Duration::from_millis(4500));
    let index = [("ZAN_TRACE_INDEX", "1")];
    let verbose = ["-v", "plan", "Demo"];
    let out = ws.zan_with(&verbose, &index);
    let text = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(0), "{text}");
    assert!(text.contains("1 stored, written"), "{text}");
    drop_answers(&ws);
    // Where no link can be made (the temporary folder is on another
    // device), a `chmod` with the same mode also changes the time of the
    // inode.
    let link = ws.root.join("zan");
    if fs::hard_link(BIN, &link).is_ok() {
        zan_fs::remove_file(&link).unwrap();
    } else {
        fs::set_permissions(BIN, fs::metadata(BIN).unwrap().permissions()).unwrap();
    }
    let out = ws.zan_with(&verbose, &index);
    let text = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(0), "{text}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), want, "{text}");
    assert!(text.contains("1 modules reused"), "{text}");
}

/// A static library, its object file, and what the text says of them.
#[test]
fn the_plan_of_a_static_library_has_its_object_files() {
    let ws = Ws::new();
    let run = |json: bool| {
        let args = ["plan", "Demo:static", "--json"];
        let out = ws.zan(&args[..if json { 3 } else { 2 }]);
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{stdout}\n{stderr}");
        stdout
    };
    run(false);
    ws.complete_probe_outputs();
    // An output of an older zan has no settings of the object files.
    let text = run(false);
    assert!(text.contains("The plan is not exact: "), "{text}");
    assert!(
        text.contains(
            "the static library Demo:static of demo: \
             the probe output has no settings of the object files"
        ),
        "{text}"
    );
    assert!(text.contains("build: Demo: "), "{text}");

    ws.edit_outputs(1, |map| {
        let natives = serde_json::json!([{
            "name": "Demo",
            "lib_name": "demo_Demo",
            "backend": "default",
            "leanc_args": ["-O3", "-DNDEBUG"],
            "link_objs": 0,
            "facets": ["module.o"],
            "facets_export": ["module.o.export"]
        }]);
        map.insert("lib_natives".to_owned(), natives);
        map["probe"]["platform"] = "x86_64-unknown-linux-gnu".into();
    });
    let text = run(false);
    assert!(text.contains("The plan is exact.\n"), "{text}");
    assert!(text.contains("objects: 1 (1 compile)\n"), "{text}");
    assert!(text.contains("links: 1 (1 link)\n"), "{text}");
    assert!(text.contains("link: Demo:static: "), "{text}");
    let stdout = run(true);
    let data = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|event| event["type"] == "result")
        .unwrap_or_else(|| panic!("{stdout}"));
    let data = &data["data"];
    assert_eq!(data["counts"]["objects"], 1, "{stdout}");
    assert_eq!(data["counts"]["links"], 1, "{stdout}");
    let object = &data["objects"][0];
    assert_eq!(object["target"], "Demo:c.o.export", "{stdout}");
    assert_eq!(object["action"], "builds", "{stdout}");
    let link = &data["links"][0];
    assert_eq!(link["target"], "Demo:static", "{stdout}");
    assert_eq!(link["package"], "demo", "{stdout}");
    assert_eq!(link["action"], "builds", "{stdout}");
    let file = link["file"].as_str().unwrap();
    assert!(file.ends_with(".lake/build/lib/libdemo_Demo.a"), "{stdout}");
    same_build_dir(&ws);
}

/// An executable with a module of a library: `lake build tool`, and
/// `tool:exe`, link it from two object files.
#[test]
fn the_plan_of_an_executable_has_its_link() {
    let ws = Ws::new();
    let run = |spec: &str| {
        let out = ws.zan(&["plan", spec]);
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{stdout}\n{stderr}");
        stdout
    };
    run("Demo");
    ws.complete_probe_outputs();
    let main = "import Demo\n\ndef main : IO Unit := pure ()\n";
    fs::write(ws.project().join("Main.lean"), main).unwrap();
    let set = |link_libs: u8| {
        ws.edit_outputs(1, |map| {
            let native = |name: &str, more: &str| -> Value {
                let text = format!(
                    r#"[{{"name": "{name}", "backend": "default", "leanc_args": ["-O3"],
                    "link_objs": 0, "link_libs": {link_libs}, "facets": ["module.o"],
                    "facets_export": ["module.o.export"], {more}}}]"#
                );
                serde_json::from_str(&text).unwrap()
            };
            let exes = serde_json::json!([{"name": "tool", "root": "Main"}]);
            map.insert("lean_exes".to_owned(), exes);
            let lib = native("Demo", r#""lib_name": "demo_Demo""#);
            map.insert("lib_natives".to_owned(), lib);
            let exe = r#""file_name": "tool", "interpreter": false, "link_args": []"#;
            map.insert("exe_natives".to_owned(), native("tool", exe));
            map["probe"]["platform"] = "x86_64-unknown-linux-gnu".into();
        });
    };
    set(0);
    for spec in ["tool", "tool:exe"] {
        let text = run(spec);
        assert!(text.contains("The plan is exact.\n"), "{text}");
        assert!(text.contains("objects: 2 (2 compile)\n"), "{text}");
        assert!(text.contains("links: 1 (1 link)\n"), "{text}");
        assert!(text.contains("link: tool:exe: "), "{text}");
    }
    set(1);
    let text = run("tool");
    let line = "not planned: the executable tool:exe of demo: tool: it has `moreLinkLibs`\n";
    assert!(text.contains(line), "{text}");
    same_build_dir(&ws);
}

#[test]
fn a_plan_is_not_exact_if_a_lakefile_lean_can_declare_a_facet() {
    let ws = Ws::new();
    fs::remove_file(ws.project().join("lakefile.toml")).unwrap();
    let lakefile =
        "import Lake\nopen Lake DSL\n\npackage demo\n\n@[default_target]\nlean_lib Demo\n";
    // A word in a comment does not count.
    ws.write(
        "demo/lakefile.lean",
        &format!("{lakefile}-- a macro could declare a facet\n"),
    );
    let text = ws.plan(false);
    assert!(text.contains("The plan is exact.\n"), "{text}");
    assert!(text.contains("build: Demo: "), "{text}");

    ws.write(
        "demo/lakefile.lean",
        &format!("{lakefile}macro \"x\" : command => `(def x := 1)\n"),
    );
    let text = ws.plan(false);
    assert!(text.contains("The plan is not exact: "), "{text}");
    assert!(text.contains("unknown: Demo: "), "{text}");
    assert!(
        text.contains("the lakefile of `demo` has `macro`, so it may declare facets that Lake's `translate-config` does not show"),
        "{text}"
    );
    same_build_dir(&ws);
}

impl Ws {
    /// Put the facet declarations `facets` in each output in the cache of
    /// the probe, as the probe writes them.
    fn set_facets(&self, facets: &Value) {
        let dir = self.project().join(".lake/zan/probe");
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let mut output: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            output["facets"] = facets.clone();
            fs::write(&path, serde_json::to_vec(&output).unwrap()).unwrap();
        }
    }
}

#[test]
fn a_facet_that_replaces_a_facet_of_lake_makes_the_plan_unknown() {
    let ws = Ws::new();
    ws.plan(false);
    ws.complete_probe_outputs();
    // A facet of its own: zan knows what Lake builds.
    ws.set_facets(&serde_json::json!([{"name": "module.mine", "on": "module"}]));
    let text = ws.plan(false);
    assert!(text.contains("The plan is exact.\n"), "{text}");
    // Lake declares `package.artifactCache` from v4.37.0 on. The project
    // uses v4.36.0, so this facet replaces nothing.
    ws.set_facets(&serde_json::json!([
        {"name": "module.mine", "on": "module"},
        {"name": "package.artifactCache", "on": "package"}
    ]));
    let text = ws.plan(false);
    assert!(text.contains("The plan is exact.\n"), "{text}");
    // A handwritten declaration of the facet `module.olean` replaces the
    // facet of Lake for each module (see facets.rs of zan-plan).
    ws.set_facets(&serde_json::json!([
        {"name": "module.mine", "on": "module"},
        {"name": "module.olean", "on": "module"}
    ]));
    let text = ws.plan(false);
    assert!(text.contains("The plan is not exact: "), "{text}");
    assert!(text.contains("unknown: Demo: "), "{text}");
    assert!(
        text.contains(
            "the lakefile of `demo` declares the facet `module.olean`, which replaces the facet of Lake with this name in all packages"
        ),
        "{text}"
    );
    same_build_dir(&ws);
}

impl Ws {
    /// Run `zan --json why-rebuild MODULE`: it must exit with 0. The result
    /// is the data of the `result` event.
    fn why_rebuild(&self, module: &str) -> Value {
        let out = self.zan(&["--json", "why-rebuild", module]);
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert_eq!(
            out.status.code(),
            Some(0),
            "stdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let results: Vec<Value> = stdout
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|event| event["type"] == "result")
            .collect();
        assert_eq!(results.len(), 1, "{stdout}");
        results[0]["data"].clone()
    }

    /// Write the trace of `Demo` with the inputs that Lake v4.36.0 writes
    /// before the toolchain, then these inputs.
    fn write_tree(&self, rest: &Value) {
        let nil = "00000000000006bb";
        let mut inputs = vec![
            serde_json::json!([
                "deps",
                [
                    ["demo/Demo:extraDep", [["@demo:extraDep", nil]]],
                    ["imports", nil]
                ]
            ]),
            serde_json::json!([
                "libs",
                [
                    ["import dynlibs", nil],
                    ["package external libraries", nil],
                    ["module dynlibs", nil],
                    ["module plugins", nil]
                ]
            ]),
        ];
        inputs.extend(rest.as_array().unwrap().iter().cloned());
        let trace = serde_json::json!({
            "schemaVersion": "2025-09-10",
            "depHash": "0000000000000001",
            "inputs": inputs,
            "outputs": null,
            "log": [],
            "synthetic": false
        });
        self.write(TRACE, &trace.to_string());
    }
}

/// The commit of the toolchain of [`Ws`], and its input in a trace.
fn toolchain_input() -> Value {
    let githash = "1".repeat(40);
    let hash = zan_hash::Hash::of_str(&githash).to_string();
    serde_json::json!([format!("Lean 4.36.0, commit {githash}"), hash])
}

#[test]
fn why_rebuild_names_one_input() {
    let ws = Ws::new();
    // The probe output is partial, but it shows all of a lakefile.toml.
    let data = ws.why_rebuild("Demo");
    assert_eq!(data["verdict"], "rebuilds", "{data}");
    ws.complete_probe_outputs();

    // A trace with only the depHash, as in the Mathlib cache.
    let data = ws.why_rebuild("Demo");
    assert_eq!(data["verdict"], "rebuilds", "{data}");
    assert_eq!(data["module"], "Demo", "{data}");
    assert_eq!(data["cause"]["kind"], "dep-hash", "{data}");
    let text = data["cause"]["text"].as_str().unwrap();
    assert!(text.contains("the recorded trace has no inputs"), "{data}");

    // Another toolchain.
    let other = format!("Lean 4.35.0, commit {}", "2".repeat(40));
    ws.write_tree(&serde_json::json!([[other, "0000000000000003"]]));
    let data = ws.why_rebuild("Demo");
    assert_eq!(data["cause"]["kind"], "toolchain", "{data}");
    assert_eq!(data["cause"]["recorded"], other.as_str(), "{data}");
    assert_eq!(data["cause"]["current"], toolchain_input()[0], "{data}");
    let out = ws.zan(&["why-rebuild", "Demo"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.starts_with("Demo rebuilds because the Lean version changed from 4.35.0 to ")
            && text.contains(&format!("  recorded: {other}\n")),
        "{text}"
    );

    // An edited source file.
    let source = ws.project().join("Demo.lean");
    let source = source.to_str().unwrap();
    ws.write_tree(&serde_json::json!([
        toolchain_input(),
        [source, "0000000000000002"]
    ]));
    let data = ws.why_rebuild("Demo");
    assert_eq!(data["cause"]["kind"], "source", "{data}");
    assert_eq!(data["cause"]["input"], "Demo.lean", "{data}");

    // An option that the lakefile does not set now.
    let hash = zan_hash::Hash::of_text(b"def hello := 1\n").to_string();
    ws.write_tree(&serde_json::json!([
        toolchain_input(),
        [source, hash],
        ["options", [["-Dfoo=1", "0000000000000004"]]]
    ]));
    let data = ws.why_rebuild("Demo");
    assert_eq!(data["cause"]["kind"], "option", "{data}");
    assert_eq!(data["cause"]["input"], "foo", "{data}");
    assert_eq!(data["cause"]["recorded"], "1", "{data}");
    assert_eq!(data["cause"]["current"], Value::Null, "{data}");
    same_build_dir(&ws);

    // A name that no library has.
    let out = ws.zan(&["why-rebuild", "Dmeo"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(
        err.contains("`Dmeo`") && err.contains("Did you mean Demo?"),
        "{err}"
    );
    // A name under the root of the library, with no source file.
    let out = ws.zan(&["why-rebuild", "Demo.Nope"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && err.contains("`Demo.Nope`"),
        "{err}"
    );

    // No trace.
    fs::remove_file(ws.root.join(TRACE)).unwrap();
    let data = ws.why_rebuild("Demo");
    assert_eq!(data["cause"]["kind"], "no-trace", "{data}");
}

// `zan build` runs `lake build TARGETS` in the root, and exits with the
// exit code of Lake. A project with no Mathlib has nothing to check.
#[test]
fn build_runs_lake_build_in_the_root() {
    let ws = Ws::new();
    let toolchain = ws
        .root
        .join("home/cache/toolchains-v1/leanprover--lean4---v4.36.0");
    let log = ws.root.join("build.log");
    let lake = format!(
        "#!/bin/sh\nif [ \"$1\" = build ]; then echo \"$*\" > '{log}'; pwd >> '{log}'; exit 3; fi\nfor out; do :; done\ncp '{config}' \"$out\"\n",
        log = log.display(),
        config = ws.root.join("config.toml").display()
    );
    common::write_program(&toolchain.join("bin/lake"), &lake);
    let out = ws.zan(&["build", "Demo"]);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(!stderr.contains("warning"), "{stderr}");
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        format!("build Demo\n{}\n", ws.project().display())
    );

    // Lake goes on after a failure with no option.
    for (flag, words) in [
        ("--keep-going", "build Demo"),
        ("--fail-fast", "build --fail-fast Demo"),
    ] {
        let out = ws.zan(&["build", flag, "Demo"]);
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(3), "{flag}: {stderr}");
        let lake = fs::read_to_string(&log).unwrap();
        assert_eq!(lake.lines().next(), Some(words), "{flag}");
    }
}

// `zan build --timings` reads the lines of Lake and shows them. The report
// has the times of the modules and the reasons of the plan.
#[test]
fn build_writes_a_report_of_the_times() {
    let ws = Ws::new();
    let lines = ws.root.join("lines");
    let lake = format!(
        "#!/bin/sh\nif [ \"$1\" = build ]; then cat '{lines}'; exit 1; fi\nfor out; do :; done\ncp '{config}' \"$out\"\n",
        lines = lines.display(),
        config = ws.root.join("config.toml").display()
    );
    let toolchain = ws
        .root
        .join("home/cache/toolchains-v1/leanprover--lean4---v4.36.0");
    common::write_program(&toolchain.join("bin/lake"), &lake);
    let text = "✔ [1/3] Built Demo (1.2s)\n✖ [2/3] Building demo:exe (31ms)\nerror: no\n";
    fs::write(&lines, text).unwrap();
    let out = ws.zan(&["build", "--timings", "Demo"]);
    let (stdout, stderr) = texts(&out);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert_eq!(stdout, "");
    assert!(stderr.contains(text), "{stderr}");
    assert!(
        stderr.contains("The slowest jobs:\n    1.2s  Demo\n    31ms  demo:exe (failed)\n"),
        "{stderr}"
    );
    let dir = ws.project().join(".lake/zan");
    let html = dir.join("timings.html");
    assert!(stderr.contains(html.to_str().unwrap()), "{stderr}");
    assert!(fs::read_to_string(&html).unwrap().contains("Demo"));
    let json = dir.join("timings.json");
    let data: Value = serde_json::from_slice(&fs::read(&json).unwrap()).unwrap();
    assert_eq!(data["project"], "demo", "{data}");
    assert_eq!(data["lean"], "v4.36.0", "{data}");
    assert_eq!(data["longest_chain_ms"], 1200, "{data}");
    let demo = data["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|job| job["name"] == "Demo")
        .unwrap();
    assert_eq!(demo["elapsed_ms"], 1200, "{data}");
    assert_eq!(demo["by"], "lake", "{data}");
    assert_eq!(demo["on_longest_chain"], true, "{data}");
    assert!(demo["reason"].is_string(), "{data}");

    // With nothing built, the last report stays.
    fs::write(&lines, "Build completed successfully (3 jobs).\n").unwrap();
    let before = fs::read(&json).unwrap();
    let out = ws.zan(&["build", "--timings", "Demo"]);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(stderr.contains("nothing was built"), "{stderr}");
    assert_eq!(fs::read(&json).unwrap(), before);
}

// When Lake changes the toolchain and stops with exit code 4, `zan build`
// loads and plans again with the new toolchain before it runs Lake again.
// Here zan cannot read the lakefile with the new toolchain, so the second
// check says that it cannot plan, and Lake runs.
#[test]
fn build_checks_again_with_the_new_toolchain() {
    let ws = Ws::new();
    let toolchains = ws.root.join("home/cache/toolchains-v1");
    let log = ws.root.join("build.log");
    let old = format!(
        "#!/bin/sh\nif [ \"$1\" = build ]; then echo old >> '{log}'; echo leanprover/lean4:v4.37.1 > lean-toolchain; exit 4; fi\nfor out; do :; done\ncp '{config}' \"$out\"\n",
        log = log.display(),
        config = ws.root.join("config.toml").display()
    );
    common::write_program(
        &toolchains.join("leanprover--lean4---v4.36.0/bin/lake"),
        &old,
    );
    let new = toolchains.join("leanprover--lean4---v4.37.1");
    fs::create_dir_all(new.join("bin")).unwrap();
    common::write_program(&new.join("bin/lean"), "#!/bin/sh\nexit 1\n");
    common::write_program(
        &new.join("bin/lake"),
        &format!(
            "#!/bin/sh\nif [ \"$1\" = build ]; then echo new >> '{}'; exit 0; fi\nexit 1\n",
            log.display()
        ),
    );
    let out = ws.zan(&["build", "Demo"]);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(fs::read_to_string(&log).unwrap(), "old\nnew\n");
    let note = stderr
        .find("note: Lake changed the toolchain from leanprover/lean4:v4.36.0 to leanprover/lean4:v4.37.1")
        .unwrap_or_else(|| panic!("{stderr}"));
    let warning = stderr
        .find("warning: zan cannot plan the build, so it does not check it")
        .unwrap_or_else(|| panic!("{stderr}"));
    assert!(note < warning, "{stderr}");
}

// With `--locked` or `--frozen` and no manifest, `zan build` stops before
// Lake starts, because Lake would write one. With a manifest, Lake runs
// and the two files stay. With `--frozen` or `--offline`, the git of Lake
// can use only a remote on the disk.
#[test]
fn build_holds_the_manifest() {
    let ws = Ws::new();
    let toolchain = ws
        .root
        .join("home/cache/toolchains-v1/leanprover--lean4---v4.36.0");
    let log = ws.root.join("build.log");
    let lake = format!(
        "#!/bin/sh\nif [ \"$1\" = build ]; then echo \"$* ${{GIT_ALLOW_PROTOCOL-any}}\" >> '{log}'; exit 0; fi\nfor out; do :; done\ncp '{config}' \"$out\"\n",
        log = log.display(),
        config = ws.root.join("config.toml").display()
    );
    common::write_program(&toolchain.join("bin/lake"), &lake);
    for option in ["--locked", "--frozen"] {
        let out = ws.zan(&["build", option, "Demo"]);
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(1), "{option}: {stderr}");
        assert!(stderr.contains("error[Z0308]: "), "{option}: {stderr}");
        assert!(stderr.contains(option), "{option}: {stderr}");
        assert!(stderr.contains("`zan lock`"), "{option}: {stderr}");
    }
    assert!(!log.exists(), "Lake ran");
    assert!(!ws.project().join("lake-manifest.json").exists());

    let manifest = r#"{"version": "1.1.0", "packagesDir": ".lake/packages", "packages": [], "name": "demo", "lakeDir": ".lake"}"#;
    ws.write("demo/lake-manifest.json", manifest);
    let held = || {
        ["lake-manifest.json", "lean-toolchain"].map(|f| fs::read(ws.project().join(f)).unwrap())
    };
    let before = held();
    for option in ["--locked", "--frozen", "--offline"] {
        let out = ws.zan(&["build", option, "Demo"]);
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(0), "{option}: {stderr}");
    }
    assert_eq!(held(), before);
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "build Demo any\nbuild Demo file\nbuild Demo file\n"
    );
}

/// Run git in `dir` and give its output.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=zan",
            "-c",
            "user.email=zan@example.invalid",
        ])
        .args([
            "-c",
            "init.defaultBranch=main",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

const DEP: &str = "demo/.lake/packages/dep";
const OVERRIDES: &str = "demo/.lake/package-overrides.json";

impl Ws {
    /// The project `demo`, whose module imports `Dep` of the Git package
    /// `dep`. The clone has two commits, and the first is at `HEAD`. The
    /// result has both.
    fn with_dep() -> (Self, String, String) {
        let ws = Self::new();
        // Lake runs in a copy of the package with `-f FILE`.
        common::write_program(
            &ws.root
                .join("home/cache/toolchains-v1/leanprover--lean4---v4.36.0/bin/lake"),
            "#!/bin/sh\nfor out; do :; done\ncp \"$2\" \"$out\"\n",
        );
        let require = "\n[[require]]\nname = \"dep\"\ngit = \"https://example.invalid/dep\"\n";
        ws.write("demo/lakefile.toml", &format!("{LAKEFILE}{require}"));
        ws.write("demo/Demo.lean", "import Dep\ndef hello := 1\n");
        ws.write(
            &format!("{DEP}/lakefile.toml"),
            "name = \"dep\"\n\n[[lean_lib]]\nname = \"Dep\"\n",
        );
        ws.write(&format!("{DEP}/Dep.lean"), "def one := 1\n");
        ws.write(&format!("{DEP}/.gitignore"), ".lake\n");
        let dep = ws.root.join(DEP);
        git(&dep, &["init", "-q"]);
        git(&dep, &["add", "-A"]);
        git(&dep, &["commit", "-q", "-m", "one"]);
        let one = git(&dep, &["rev-parse", "HEAD"]);
        ws.write(&format!("{DEP}/Dep.lean"), "def two := 2\n");
        git(&dep, &["commit", "-q", "-a", "-m", "two"]);
        let two = git(&dep, &["rev-parse", "HEAD"]);
        git(&dep, &["checkout", "-q", "--detach", &one]);
        ws.write("demo/lake-manifest.json", &manifest(&git_entry(&one)));
        ws.dep_plan(false, 0);
        ws.complete_outputs(2);
        (ws, one, two)
    }

    /// Run `zan --json plan Demo`, which must exit with `code`. The result
    /// is the data of the `result` event, and stdout.
    fn dep_plan(&self, index: bool, code: i32) -> (Value, String) {
        let index: &[(&str, &str)] = if index {
            &[("ZAN_TRACE_INDEX", "1")]
        } else {
            &[]
        };
        let out = self.zan_with(&["--json", "plan", "Demo"], index);
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert_eq!(
            out.status.code(),
            Some(code),
            "stdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let result = stdout
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|event| event["type"] == "result");
        let Some(result) = result else {
            return (Value::Null, stdout);
        };
        assert_eq!(result["ok"], code == 0, "{stdout}");
        assert_eq!(result["exit_code"], code, "{stdout}");
        (result["data"].clone(), stdout)
    }

    /// zan plans the build of both modules, with and without the index.
    fn dep_known(&self, at: &str) {
        for index in [false, true] {
            let (data, stdout) = self.dep_plan(index, 0);
            assert_eq!(data["unknown"], serde_json::json!([]), "{at}: {stdout}");
            assert_eq!(data["exact"], true, "{at}: {stdout}");
        }
    }

    /// zan cannot tell for both modules, with and without the index, for
    /// a reason with `why`. The error has the reason too, and the hint has
    /// `hint`.
    fn dep_unknown(&self, at: &str, why: &str, hint: &str) {
        for index in [false, true] {
            let (data, stdout) = self.dep_plan(index, 1);
            assert_eq!(modules(&data, "unknown"), ["Demo", "Dep"], "{at}: {stdout}");
            assert_eq!(data["up_to_date"], serde_json::json!([]), "{at}: {stdout}");
            let dep = &data["unknown"][1];
            assert_eq!(dep["kind"], "checkout", "{at}: {stdout}");
            assert_eq!(dep["package"], "dep", "{at}: {stdout}");
            let reason = dep["reason"].as_str().unwrap();
            assert!(reason.contains(why), "{at}: {reason}");
            assert!(stdout.contains("Z0320"), "{at}: {stdout}");
        }
        let out = self.zan(&["plan", "Demo"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("error[Z0320]"), "{at}: {stderr}");
        assert!(stderr.contains(why), "{at}: {stderr}");
        assert!(stderr.contains(hint), "{at}: {stderr}");
    }
}

fn manifest(packages: &str) -> String {
    format!(
        r#"{{"version": "1.1.0", "packagesDir": ".lake/packages", "name": "demo", "lakeDir": ".lake", "packages": [{packages}]}}"#
    )
}

fn git_entry(rev: &str) -> String {
    format!(
        r#"{{"type": "git", "name": "dep", "url": "https://example.invalid/dep", "rev": "{rev}", "inputRev": null, "scope": "", "subDir": null, "inherited": false, "manifestFile": "lake-manifest.json", "configFile": "lakefile.toml"}}"#
    )
}

fn path_entry(dir: &str) -> String {
    format!(
        r#"{{"type": "path", "name": "dep", "dir": "{dir}", "scope": "", "inherited": false, "manifestFile": "lake-manifest.json", "configFile": "lakefile.toml"}}"#
    )
}

#[test]
fn a_clone_at_another_commit_is_unknown() {
    let (ws, one, two) = Ws::with_dep();
    let file = "demo/lake-manifest.json";
    ws.dep_known("the commit of the manifest");
    // Lake keeps a changed file at the right commit.
    ws.write(&format!("{DEP}/Dep.lean"), "def mine := 1\n");
    ws.dep_known("a changed file");
    git(&ws.root.join(DEP), &["checkout", "-q", "-f", &one]);

    ws.write(file, &manifest(&git_entry(&two)));
    let why = format!(
        "the clone of `dep` is at {}, and Lake checks out {} of lake-manifest.json",
        &one[..7],
        &two[..7]
    );
    // No remote branch has the commits, so `zan sync` keeps the clone.
    let hint = format!("git -C .lake/packages/dep checkout --detach {two}");
    ws.dep_unknown("another commit", &why, &hint);
    let out = ws.zan(&["why-rebuild", "Demo"]);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(text.contains(&why) && text.contains("Z0320"), "{text}");

    // The command of the hint makes the plan exact.
    git(&ws.root.join(DEP), &["checkout", "-q", "--detach", &two]);
    ws.dep_known("after the checkout");

    // A tag and a short hash: Lake asks the remote, also when the clone has
    // the commit.
    git(&ws.root.join(DEP), &["tag", "v2"]);
    for rev in ["v2", &two[..7]] {
        ws.write(file, &manifest(&git_entry(rev)));
        ws.dep_unknown(rev, "Lake asks the remote", "Run `lake build`");
    }

    // The directory of a path dependency stays as it is.
    ws.write(file, &manifest(&path_entry(".lake/packages/dep")));
    ws.dep_known("a path dependency");
}

#[test]
fn a_worktree_and_a_directory_with_no_git() {
    let (ws, one, two) = Ws::with_dep();
    let dep = ws.root.join(DEP);
    let main = ws.root.join("main");
    fs::rename(&dep, &main).unwrap();
    git(&main, &["checkout", "-q", "main"]);
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            dep.to_str().unwrap(),
            &one,
        ],
    );
    ws.dep_known("a worktree");
    ws.write("demo/lake-manifest.json", &manifest(&git_entry(&two)));
    ws.dep_unknown(
        "a worktree at another commit",
        "the clone of `dep` is at",
        "Run ",
    );
    fs::remove_file(dep.join(".git")).unwrap();
    ws.dep_unknown("no clone", "`dep` has no Git clone", "Run `lake build`");
}

#[test]
fn the_package_overrides_of_lake() {
    let (ws, one, two) = Ws::with_dep();
    ws.write(OVERRIDES, &manifest(&git_entry(&two)));
    let why = format!(
        "Lake checks out {} of .lake/package-overrides.json",
        &two[..7]
    );
    let hint = format!("git -C .lake/packages/dep checkout --detach {two}");
    ws.dep_unknown("another commit", &why, &hint);
    // The clone has the commit of the overrides and not of the manifest.
    git(&ws.root.join(DEP), &["checkout", "-q", "--detach", &two]);
    ws.dep_known("the commit of the overrides");
    git(&ws.root.join(DEP), &["checkout", "-q", "--detach", &one]);

    // Lake builds another directory, which has no build files yet.
    ws.write(
        "other/lakefile.toml",
        "name = \"dep\"\n\n[[lean_lib]]\nname = \"Dep\"\n",
    );
    ws.write("other/Dep.lean", "def one := 1\n");
    ws.write(OVERRIDES, &manifest(&path_entry("../other")));
    ws.dep_known("another directory");
    let (data, stdout) = ws.dep_plan(false, 0);
    assert_eq!(data["up_to_date"], serde_json::json!([]), "{stdout}");
    ws.write(OVERRIDES, &manifest(&path_entry(".lake/packages/dep")));
    ws.dep_known("the same directory");
    // An entry that the manifest does not have.
    let other = git_entry(&two).replace("\"dep\"", "\"other\"");
    ws.write(OVERRIDES, &manifest(&other));
    ws.dep_known("another package");

    // Lake stops when it cannot read the file.
    ws.write(OVERRIDES, "{");
    let (data, stdout) = ws.dep_plan(false, 1);
    assert_eq!(data, Value::Null, "{stdout}");
    assert!(stdout.contains("package-overrides.json"), "{stdout}");
}

#[test]
fn dependencies_with_no_manifest_give_no_plan() {
    let (ws, _, _) = Ws::with_dep();
    let file = ws.project().join("lake-manifest.json");
    fs::remove_file(&file).unwrap();
    let why = "lakefile.toml has dependencies, but there is no lake-manifest.json";
    for args in [["plan", "Demo"], ["why-rebuild", "Demo"]] {
        let out = ws.zan(&args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{stderr}");
        assert!(out.stdout.is_empty(), "{args:?}");
        assert!(
            stderr.contains("error[Z0320]") && stderr.contains(why),
            "{stderr}"
        );
        assert!(stderr.contains("Run `zan sync`"), "{stderr}");
    }
    let (data, stdout) = ws.dep_plan(false, 1);
    assert_eq!(data, Value::Null, "{stdout}");
    ws.write("demo/lake-manifest.json", &manifest(""));
    let (_, stdout) = ws.dep_plan(true, 1);
    assert!(
        stdout.contains("lake-manifest.json has no package"),
        "{stdout}"
    );
}

/// The lakefile of `demo`, with a macro that can declare a facet.
const MACRO_LAKEFILE: &str = "import Lake\nopen Lake DSL\n\npackage demo\n\n@[default_target]\nlean_lib Demo\nmacro \"x\" : command => `(def x := 1)\n";

/// With a partial probe output of a `lakefile.lean` that can declare a
/// facet, zan does not know how Lake builds a module: the facet can
/// replace a facet of Lake. So a module with no trace or with a changed
/// source is unknown, and the plan is not exact. A `lakefile.toml` cannot
/// declare a facet or a custom target, so with its partial output zan
/// knows that Lake builds the module.
#[test]
fn a_lakefile_that_can_hide_a_facet_never_makes_a_plan_exact() {
    let ws = Ws::new();
    fs::remove_file(ws.project().join("lakefile.toml")).unwrap();
    ws.write("demo/lakefile.lean", MACRO_LAKEFILE);
    let source = ws.project().join("Demo.lean");
    let source = source.to_str().unwrap().to_owned();
    let no_trace = |ws: &Ws| fs::remove_file(ws.root.join(TRACE)).unwrap();
    let changed = |ws: &Ws| {
        ws.write_tree(&serde_json::json!([
            toolchain_input(),
            [source, "0000000000000002"]
        ]));
    };
    for (what, edit) in [
        ("no trace", &no_trace as &dyn Fn(&Ws)),
        ("a changed source", &changed),
    ] {
        edit(&ws);
        let text = ws.plan(false);
        assert!(!text.contains("The plan is exact."), "{what}: {text}");
        assert!(text.contains("The plan is not exact: "), "{what}: {text}");
        assert!(text.contains("unknown: Demo: "), "{what}: {text}");
        let (data, stdout) = ws.dep_plan(false, 0);
        assert_eq!(data["exact"], false, "{what}: {stdout}");
        assert_eq!(data["builds"], serde_json::json!([]), "{what}: {stdout}");
        assert_eq!(modules(&data, "unknown"), ["Demo"], "{what}: {stdout}");
        assert_eq!(data["unknown"][0]["kind"], "hidden", "{what}: {stdout}");
    }
    // The partial output of a `lakefile.toml` shows all of it.
    fs::remove_file(ws.project().join("lakefile.lean")).unwrap();
    ws.write("demo/lakefile.toml", LAKEFILE);
    for (what, edit) in [
        ("no trace", &no_trace as &dyn Fn(&Ws)),
        ("a changed source", &changed),
    ] {
        edit(&ws);
        let (data, stdout) = ws.dep_plan(false, 0);
        assert_eq!(data["exact"], true, "{what}: {stdout}");
        assert_eq!(modules(&data, "builds"), ["Demo"], "{what}: {stdout}");
    }
}

const MATHLIB: &str = "demo/.lake/packages/mathlib";

impl Ws {
    /// The project `demo`, whose module imports `Mathlib` of the Git
    /// package `mathlib`. The module `Mathlib` has no trace. The
    /// `lakefile.lean` of `mathlib` has a macro, so it can declare a facet.
    /// Lake writes the arguments of `lake build` to the result, and exits
    /// with 0.
    fn with_mathlib() -> (Self, PathBuf) {
        let ws = Self::new();
        let log = ws.root.join("build.log");
        // Lake runs in a copy of the package with `-f FILE`. For a
        // `lakefile.lean`, its answer is the file `answer.toml` next to it.
        let lake = format!(
            "#!/bin/sh\nif [ \"$1\" = build ]; then echo \"$*\" >> '{}'; exit 0; fi\nfor out; do :; done\ncase \"$2\" in *.lean) cp answer.toml \"$out\" ;; *) cp \"$2\" \"$out\" ;; esac\n",
            log.display()
        );
        common::write_program(
            &ws.root
                .join("home/cache/toolchains-v1/leanprover--lean4---v4.36.0/bin/lake"),
            &lake,
        );
        // zan keeps the answer of Lake for a `lakefile.lean` only if the
        // toolchain has each module that it imports.
        ws.write(
            "home/cache/toolchains-v1/leanprover--lean4---v4.36.0/lib/lean/Lake.olean",
            "",
        );
        let require =
            "\n[[require]]\nname = \"mathlib\"\ngit = \"https://example.invalid/mathlib\"\n";
        ws.write("demo/lakefile.toml", &format!("{LAKEFILE}{require}"));
        ws.write("demo/Demo.lean", "import Mathlib\ndef hello := 1\n");
        ws.write(
            &format!("{MATHLIB}/lakefile.lean"),
            "import Lake\nopen Lake DSL\n\npackage mathlib\n\nlean_lib Mathlib\nmacro \"x\" : command => `(def x := 1)\n",
        );
        ws.write(
            &format!("{MATHLIB}/answer.toml"),
            "name = \"mathlib\"\n\n[[lean_lib]]\nname = \"Mathlib\"\n",
        );
        ws.write(&format!("{MATHLIB}/Mathlib.lean"), "def one := 1\n");
        ws.write(&format!("{MATHLIB}/.gitignore"), ".lake\n");
        let dir = ws.root.join(MATHLIB);
        git(&dir, &["init", "-q"]);
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "one"]);
        let rev = git(&dir, &["rev-parse", "HEAD"]);
        let entry = git_entry(&rev)
            .replace("\"dep\"", "\"mathlib\"")
            .replace("/dep\"", "/mathlib\"")
            .replace("lakefile.toml", "lakefile.lean");
        ws.write("demo/lake-manifest.json", &manifest(&entry));
        (ws, log)
    }

    /// Run `lake build Demo` through the proxy with the build gate.
    fn gated_lake(&self) -> Output {
        let bin = self.root.join("proxy");
        fs::create_dir_all(&bin).unwrap();
        let lake = bin.join("lake");
        if !lake.exists() {
            common::place(Path::new(BIN), &lake);
        }
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![bin];
        paths.extend(std::env::split_paths(&path));
        let path = std::env::join_paths(paths).unwrap();
        let home = self.root.join("home");
        Command::new(&lake)
            .args(["build", "Demo"])
            .current_dir(self.project())
            .env_remove("ZAN_JSON")
            .env_remove("ZAN_TOOLCHAIN")
            .env_remove("ELAN_TOOLCHAIN")
            .env_remove("ZAN_ALLOW_BUILD")
            .env_remove("ZAN_OFFLINE")
            .env_remove("LAKE")
            .env_remove("ELAN")
            .env_remove("LAKE_CACHE_DIR")
            .env_remove("LEAN_RECURSION_COUNT")
            .env_remove("LEAN_GITHASH")
            .env_remove("ZAN_TRACE_INDEX")
            .env("PATH", path)
            .env("NO_COLOR", "1")
            .env("LC_ALL", "C.UTF-8")
            .env("HOME", &home)
            .env("ZAN_HOME", home.join("data"))
            .env("ZAN_CACHE_DIR", home.join("cache"))
            .env("ZAN_CONFIG_DIR", home.join("config"))
            .env("ELAN_HOME", home.join("elan"))
            .env_remove("ZAN_BUILD_GATE")
            .output()
            .unwrap()
    }
}

/// A module of Mathlib with no trace in a package with a partial probe
/// output of a lakefile that can declare a facet: zan cannot tell if Lake
/// builds it, so the build gate does not stop. The warning names `zan cache get`. With a complete output, zan
/// knows that Lake compiles it, and the gate stops, in `zan build` and in
/// the proxy.
#[test]
fn the_gate_does_not_stop_for_a_module_that_zan_cannot_know() {
    let (ws, log) = Ws::with_mathlib();
    let warning = "zan cannot check this build: it cannot tell if Lake compiles 1 module that should come from the cache. No build files are on the disk for 1 of these modules. Run `zan cache get` to get the build files of mathlib";
    let out = ws.zan(&["build", "Demo"]);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("Z0201"), "{stderr}");
    assert!(stderr.contains(warning), "{stderr}");
    assert_eq!(fs::read_to_string(&log).unwrap(), "build Demo\n");
    // The proxy reads the saved outputs, which are partial too.
    let out = ws.gated_lake();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("Z0201"), "{stderr}");
    assert!(stderr.contains(warning), "{stderr}");
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "build Demo\nbuild Demo\n"
    );

    ws.complete_outputs(2);
    for (what, out) in [
        ("zan build", ws.zan(&["build", "Demo"])),
        ("proxy", ws.gated_lake()),
    ] {
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(1), "{what}: {stderr}");
        assert!(
            stderr.contains("Refusing to compile 1 module of `mathlib`"),
            "{what}: {stderr}"
        );
        assert!(stderr.contains("Run `zan cache get`"), "{what}: {stderr}");
    }
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "build Demo\nbuild Demo\n"
    );
}

impl Ws {
    /// Make `Demo` up to date for Lake, with `log` as the log of its last
    /// build: its files are there, and its trace has the hash that zan
    /// computes for it. The project gets a manifest with no packages.
    fn up_to_date(&self, log: &Value) {
        self.up_to_date_with(log, &[]);
    }

    /// [`Ws::up_to_date`] with these entries of packages in the manifest.
    fn up_to_date_with(&self, log: &Value, packages: &[&str]) {
        let trace = |hash: &str| {
            let trace = serde_json::json!({
                "schemaVersion": "2025-09-10",
                "depHash": hash,
                "inputs": [],
                "outputs": null,
                "log": log,
                "synthetic": false
            });
            self.write(TRACE, &trace.to_string());
        };
        self.write("demo/lake-manifest.json", &manifest(&packages.join(", ")));
        for file in ["lib/lean/Demo.olean", "lib/lean/Demo.ilean", "ir/Demo.c"] {
            self.write(&format!("demo/.lake/build/{file}"), file);
        }
        let _ = fs::remove_file(self.root.join(LTAR));
        trace("0000000000000001");
        self.plan(false);
        self.complete_outputs(1 + packages.len());
        let data = self.why_rebuild("Demo");
        let hash = data["cause"]["current"]
            .as_str()
            .unwrap_or_else(|| panic!("{data}"));
        trace(hash);
        let text = self.plan(false);
        assert!(text.contains("1  up to date"), "{text}");
    }
}

/// A package that no module imports has no build directory, such as `Cli`
/// in a Mathlib project. Lake would download a build of it only if it
/// needed one of its modules, so there is still nothing to do.
#[test]
fn a_package_that_nothing_imports_does_not_make_lake_run() {
    let ws = Ws::new();
    let log = ws.root.join("build.log");
    let lake = format!(
        "#!/bin/sh\nif [ \"$1\" = build ]; then echo ran > '{}'; exit 0; fi\nfor out; do :; done\ncp \"$2\" \"$out\"\n",
        log.display()
    );
    let toolchain = "home/cache/toolchains-v1/leanprover--lean4---v4.36.0";
    common::write_program(&ws.root.join(toolchain).join("bin/lake"), &lake);
    let require = "\n[[require]]\nname = \"dep\"\npath = \"dep\"\n";
    ws.write("demo/lakefile.toml", &format!("{LAKEFILE}{require}"));
    let dep = "name = \"dep\"\n\n[[lean_lib]]\nname = \"Dep\"\n";
    ws.write("demo/dep/lakefile.toml", dep);
    ws.write("demo/dep/Dep.lean", "def one := 1\n");
    let entry = path_entry("dep").replace("\"scope\": \"\"", "\"scope\": \"leanprover\"");
    ws.up_to_date_with(&serde_json::json!([]), &[&entry]);

    let (_, text) = texts(&ws.zan(&["build", "Demo"]));
    assert!(text.starts_with("Up to date (1 module) in "), "{text}");
    assert!(!log.exists(), "{text}");
    // With a module of the package, Lake has work.
    let _ = ws.zan(&["build", "Demo", "dep/Dep"]);
    assert!(log.exists());
}

/// Lake warns in each build about a file with no `module` that imports a
/// package with `requiresModuleSystem`. No trace has the warning, so
/// `zan build` shows it when it runs no Lake.
#[test]
fn a_build_with_no_lake_shows_the_warnings_about_the_module_system() {
    let ws = Ws::new();
    let log = ws.root.join("build.log");
    let lake = format!(
        "#!/bin/sh\nif [ \"$1\" = build ]; then echo ran > '{}'; exit 0; fi\nfor out; do :; done\ncp \"$2\" \"$out\"\n",
        log.display()
    );
    let toolchain = "home/cache/toolchains-v1/leanprover--lean4---v4.36.0";
    common::write_program(&ws.root.join(toolchain).join("bin/lake"), &lake);
    let require = "\n[[require]]\nname = \"dep\"\npath = \"dep\"\n";
    let lakefile = format!("{LAKEFILE}{require}");
    ws.write("demo/lakefile.toml", &lakefile);
    ws.write("demo/Demo.lean", "import Dep\ndef hello := 1\n");
    let dep = "name = \"dep\"\n\n[[lean_lib]]\nname = \"Dep\"\nrequiresModuleSystem = true\n";
    ws.write("demo/dep/lakefile.toml", dep);
    ws.write("demo/dep/Dep.lean", "def one := 1\n");
    ws.write("demo/lake-manifest.json", &manifest(&path_entry("dep")));
    let _ = fs::remove_file(ws.root.join(LTAR));
    let modules = [("Dep", "demo/dep"), ("Demo", "demo")];
    let trace = |(module, dir): (&str, &str), hash: &str, log: &[&str]| {
        let build = format!("{dir}/.lake/build");
        let entry = |text| serde_json::json!({"level": "warning", "message": text});
        for file in ["lib/lean/@.olean", "lib/lean/@.ilean", "ir/@.c"] {
            ws.write(&format!("{build}/{}", file.replace('@', module)), file);
        }
        let trace = serde_json::json!({
            "schemaVersion": "2025-09-10",
            "depHash": hash,
            "inputs": [],
            "outputs": null,
            "log": log.iter().map(entry).collect::<Vec<_>>(),
            "synthetic": false
        });
        let file = format!("{build}/lib/lean/{module}.trace");
        ws.write(&file, &trace.to_string());
    };
    let settle = |log: &[&str]| {
        for module in modules {
            trace(module, "0000000000000001", &[]);
            let data = ws.why_rebuild(module.0);
            let hash = data["cause"]["current"].as_str().unwrap();
            trace(module, hash, log);
        }
    };
    for module in modules {
        trace(module, "0000000000000001", &[]);
    }
    ws.plan(false);
    ws.complete_outputs(2);
    settle(&[]);

    let warning = "Demo.lean: imports `Dep` from package `dep`, which is designed for use with the module system; consider adding `module` to the start of this file";
    // The second build has the answer of the trace index.
    for _ in 0..2 {
        let (_, text) = texts(&ws.zan(&["build", "Demo"]));
        let rest = text.strip_prefix(&format!("warning: {warning}\n"));
        let rest = rest.unwrap_or_else(|| panic!("{text}"));
        assert!(rest.starts_with("Up to date (2 modules) in "), "{text}");
    }
    let (_, text) = texts(&ws.zan(&["-q", "build", "Demo"]));
    assert_eq!(text, format!("warning: {warning}\n"));
    let (stdout, _) = texts(&ws.zan(&["--json", "build", "Demo"]));
    assert!(
        stdout.contains("\"warning\"") && stdout.contains(warning),
        "{stdout}"
    );
    let result: serde_json::Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(result["type"], "result");
    assert_eq!(
        result["data"],
        serde_json::json!({"builder": "zan", "built": 0, "up_to_date": 2, "failed": 0})
    );
    // Lake v4.37 also saves such a warning in the trace of an importer.
    settle(&[warning, warning]);
    let (_, text) = texts(&ws.zan(&["build", "Demo"]));
    let rest = text.strip_prefix(&format!("warning: {warning}\n"));
    assert!(rest.is_some_and(|r| r.starts_with("Up to date")), "{text}");
    assert!(!log.exists());
    // Only Lake can show a warning that no file has now.
    settle(&[&warning.replace("Demo.lean", "Old.lean")]);
    ws.zan(&["build", "Demo"]);
    assert!(log.exists());
}

/// With nothing to do for Lake, `zan build` says so and starts no Lake.
/// A saved warning, a missing manifest, a manifest that does not agree with
/// the lakefile, `--verbose` and `ZAN_BUILD_GATE=0` make Lake run.
#[test]
fn a_build_with_nothing_to_do_does_not_run_lake() {
    let ws = Ws::new();
    let entry = |level: &str| serde_json::json!([{"level": level, "message": "m"}]);
    ws.up_to_date(&entry("trace"));
    let log = ws.root.join("build.log");
    let lake = format!(
        "#!/bin/sh\nif [ \"$1\" = build ]; then echo ran > '{}'; exit 0; fi\nfor out; do :; done\ncp '{}' \"$out\"\n",
        log.display(),
        ws.root.join("config.toml").display()
    );
    let toolchain = "home/cache/toolchains-v1/leanprover--lean4---v4.36.0";
    common::write_program(&ws.root.join(toolchain).join("bin/lake"), &lake);
    let run = |args: &[&str], env: &[(&str, &str)]| {
        let _ = fs::remove_file(&log);
        let out = ws.zan_with(args, env);
        let (stdout, text) = texts(&out);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {text}");
        assert_eq!(stdout, "", "{args:?}: {text}");
        (log.exists(), text)
    };

    for args in [&["build", "Demo"][..], &["build", "+Demo"]] {
        let (ran, text) = run(args, &[]);
        assert!(!ran, "{args:?}: {text}");
        assert!(text.starts_with("Up to date (1 module) in "), "{text}");
    }
    let (ran, text) = run(&["-q", "build", "Demo"], &[]);
    assert!(!ran && text.is_empty(), "{text}");
    assert!(run(&["-v", "build", "Demo"], &[]).0);
    let (stdout, _) = texts(&ws.zan(&["--json", "-v", "build", "Demo"]));
    let result: serde_json::Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(
        result["data"],
        serde_json::json!({"builder": "lake", "built": null, "up_to_date": null, "failed": null})
    );
    // zan does not plan one facet of a module.
    assert!(run(&["build", "+Demo:olean"], &[]).0);
    assert!(run(&["build", "Demo"], &[("ZAN_BUILD_GATE", "0")]).0);

    let manifest = ws.project().join("lake-manifest.json");
    let text = fs::read(&manifest).unwrap();
    fs::remove_file(&manifest).unwrap();
    assert!(run(&["build", "Demo"], &[]).0, "with no manifest");
    fs::write(&manifest, text).unwrap();
    assert!(!run(&["build", "Demo"], &[]).0, "with the manifest again");

    let source = ws.project().join("Demo.lean");
    fs::write(&source, "def hello := 2\n").unwrap();
    assert!(run(&["build", "Demo"], &[]).0, "after an edit");
    fs::write(&source, "def hello := 1\n").unwrap();
    assert!(!run(&["build", "Demo"], &[]).0, "with the old text again");

    for level in ["info", "warning", "error"] {
        ws.up_to_date(&entry(level));
        assert!(
            run(&["build", "Demo"], &[]).0,
            "with a saved message: {level}"
        );
    }
}
