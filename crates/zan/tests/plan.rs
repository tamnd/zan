//! `zan plan` with no real Lean. The toolchain has a `bin/lake` that
//! answers `lake translate-config` with a TOML file, as in the tests of
//! `zan new` (see [`common::mathlib_toolchain`]). Its `Init.olean` says
//! Lean 4.36.0, and its `bin/lean` fails. The answer of Lake is a partial
//! probe output, so the first plan is not exact. The test then makes the
//! output in the cache of the probe complete, as the probe writes it, and
//! the next plan is exact. The tests of `zan why-rebuild` use the same
//! project.

#![cfg(unix)]

use std::fs;
use std::path::PathBuf;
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
        let home = self.root.join("home");
        Command::new(BIN)
            .args(args)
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
            .output()
            .unwrap()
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
        let dir = self.project().join(".lake/zan/probe");
        let mut changed = 0;
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let mut output: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            let map = output.as_object_mut().unwrap();
            map.remove("partial");
            for field in ["custom_targets", "facets", "scripts", "post_update_hooks"] {
                map.insert(field.to_owned(), Value::Array(Vec::new()));
            }
            fs::write(&path, serde_json::to_vec(&output).unwrap()).unwrap();
            changed += 1;
        }
        assert_eq!(changed, 1, "the outputs in {}", dir.display());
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
fn a_plan_is_exact_only_with_a_complete_probe_output() {
    let ws = Ws::new();
    let text = ws.plan(false);
    assert!(
        text.contains("The plan is not exact: ") && text.contains("partial probe output"),
        "{text}"
    );
    assert!(text.contains("unknown: Demo: "), "{text}");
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
    // The probe output is partial, so zan does not know the trace.
    let data = ws.why_rebuild("Demo");
    assert_eq!(data["verdict"], "unknown", "{data}");
    assert_eq!(data["cause"]["kind"], "unknown", "{data}");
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
        text.starts_with("Demo rebuilds because its toolchain differs\n")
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

    for flag in ["--keep-going", "--fail-fast", "--timings"] {
        let out = ws.zan(&["build", flag]);
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(2), "{flag}: {stderr}");
        assert!(stderr.contains("is not available"), "{flag}: {stderr}");
    }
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
