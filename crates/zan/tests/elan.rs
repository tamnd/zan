//! Tests for zan's `elan` proxy.
//!
//! The files in `tests/elan-golden/` are the output of elan 4.5.0 for the
//! cases below, with the temporary directory changed to `$ROOT`. Each test
//! runs zan as `elan` on the same files and compares the output byte for
//! byte. One difference is expected: with `--no-net`, elan cannot read the
//! newest version of elan, and zan always gives its own version.
//!
//! The `.txt` files hold the text commands: `elan show`, `elan toolchain
//! list`, `elan default` and `elan override`. Each file has the exit code,
//! stdout, stderr, and elan's `settings.toml` after the command, so the
//! test compares the bytes that elan writes to the file too.
//!
//! To write the golden files again, build elan 4.5.0 and run:
//!
//! ```text
//! ZAN_ELAN_GOLDEN=/path/to/elan cargo test -p zan --test elan -- --ignored
//! ```
//!
//! The output is also checked against the schema that vscode-lean4 uses,
//! in `tests/elan-golden/vscode-lean4-schema.ts`. The check is written by
//! hand in [`check_state`] and [`check_gc`].

#![cfg(unix)]

use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod common;

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_zan");
const GOLDEN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/elan-golden");

const V4_9: &str = "leanprover--lean4---v4.9.0";
const V4_10: &str = "leanprover--lean4---v4.10.0";
const V4_36: &str = "leanprover--lean4---v4.36.0";
const V4_37: &str = "leanprover--lean4---v4.37.1";
const V4_38_RC2: &str = "leanprover--lean4---v4.38.0-rc2";
const NIGHTLY: &str = "leanprover--lean4-nightly---nightly-2026-12-01";
const FORK: &str = "other--fork---v4.40.0";

/// The newest version of elan in elan's output under `--no-net`.
const ELAN_NEWEST: &str =
    "\"newest\": {\n      \"Err\": \"Cannot fetch latest release tag under `--no-net`\"\n    }";
/// The newest version of elan in zan's output.
const ZAN_NEWEST: &str = "\"newest\": {\n      \"Ok\": \"4.5.0\"\n    }";

/// A temporary home for elan and zan.
struct Home {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for sub in ["home", "elan/toolchains", "cache", "config", "bin"] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        Self { _dir: dir, root }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.path(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// A directory with an executable `bin/lean`. `lean --version` writes
    /// the name of the directory.
    fn toolchain_at(&self, rel: &str) {
        let name = Path::new(rel).file_name().unwrap().to_str().unwrap();
        self.lean_script(rel, &format!("echo \"Lean (version of {name})\"\n"));
    }

    /// A directory with a `bin/lean` script with the body `body`.
    fn lean_script(&self, rel: &str, body: &str) {
        let lean = self.path(rel).join("bin/lean");
        fs::create_dir_all(lean.parent().unwrap()).unwrap();
        common::write_program(&lean, &format!("#!/bin/sh\n{body}"));
    }

    /// The toolchain `mytc`, linked into elan's toolchains as `name`.
    fn linked(&self, name: &str) {
        self.toolchain_at("mytc");
        symlink(
            self.path("mytc"),
            self.path(&format!("elan/toolchains/{name}")),
        )
        .unwrap();
    }

    fn elan_toolchains(&self, dirs: &[&str]) {
        for dir in dirs {
            self.toolchain_at(&format!("elan/toolchains/{dir}"));
        }
    }

    /// elan's `settings.toml`. `$ROOT` in a directory changes to the root.
    fn elan_settings(&self, default: Option<&str>, overrides: &[(&str, &str)]) {
        let mut text = String::from("version = \"12\"\n");
        if let Some(default) = default {
            writeln!(text, "default_toolchain = \"{default}\"").unwrap();
        }
        text.push_str("\n[overrides]\n");
        for (dir, toolchain) in overrides {
            let dir = dir.replace("$ROOT", self.root.to_str().unwrap());
            writeln!(text, "\"{dir}\" = \"{toolchain}\"").unwrap();
        }
        self.write("elan/settings.toml", &text);
    }

    /// Run `program` as `elan` in `cwd` with `args` and the variables
    /// `env`.
    fn run(&self, program: &Path, cwd: &str, args: &[&str], env: &[(&str, &str)]) -> Output {
        let elan = self.path("bin/elan");
        if !elan.exists() {
            common::place(program, &elan);
        }
        let mut command = Command::new(&elan);
        command
            .args(args)
            .current_dir(self.path(cwd))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.path("home"))
            .env("ELAN_HOME", self.path("elan"))
            .env("ZAN_HOME", self.path("data"))
            .env("ZAN_CACHE_DIR", self.path("cache"))
            .env("ZAN_CONFIG_DIR", self.path("config"))
            .env("NO_COLOR", "1");
        for (name, value) in env {
            command.env(name, value);
        }
        command.output().unwrap()
    }

    /// The text with the root changed to `$ROOT`.
    fn relative(&self, text: &str) -> String {
        text.replace(self.root.to_str().unwrap(), "$ROOT")
    }
}

/// A case: the files, the directory, the arguments and the environment.
struct Case {
    name: &'static str,
    setup: fn(&Home),
    cwd: &'static str,
    args: &'static [&'static str],
    env: &'static [(&'static str, &'static str)],
}

const DUMP: &[&str] = &["dump-state", "--no-net"];
const GC: &[&str] = &["toolchain", "gc", "--json"];

const CASES: &[Case] = &[
    Case {
        name: "dump-empty",
        setup: |_| {},
        cwd: "",
        args: DUMP,
        env: &[],
    },
    Case {
        name: "dump-default-stable",
        setup: |h| {
            h.elan_toolchains(&[V4_9, V4_10, V4_37, V4_38_RC2, NIGHTLY]);
            h.elan_settings(Some("stable"), &[]);
            h.write("proj/lean-toolchain", "leanprover/lean4:v4.37.1\n");
        },
        cwd: "proj",
        args: DUMP,
        env: &[],
    },
    Case {
        name: "dump-override",
        setup: |h| {
            h.elan_toolchains(&[V4_37, V4_38_RC2]);
            h.elan_settings(
                Some("leanprover/lean4:v4.37.1"),
                &[("$ROOT/proj", "leanprover/lean4:v4.38.0-rc2")],
            );
            h.write("proj/lean-toolchain", "leanprover/lean4:v4.37.1\n");
            fs::create_dir_all(h.path("proj/sub")).unwrap();
        },
        cwd: "proj/sub",
        args: DUMP,
        env: &[],
    },
    Case {
        name: "dump-env-beta",
        setup: |h| {
            h.elan_toolchains(&[V4_37, V4_38_RC2, NIGHTLY]);
            h.elan_settings(Some("nightly"), &[]);
        },
        cwd: "",
        args: DUMP,
        env: &[("ELAN_TOOLCHAIN", "beta")],
    },
    Case {
        name: "dump-toolchain-dir",
        setup: |h| {
            h.elan_toolchains(&[V4_37]);
        },
        cwd: "elan/toolchains/leanprover--lean4---v4.37.1/bin",
        args: DUMP,
        env: &[],
    },
    Case {
        name: "dump-leanpkg",
        setup: |h| {
            h.elan_toolchains(&[V4_9]);
            h.write(
                "proj/leanpkg.toml",
                "[package]\nname = \"p\"\nlean_version = \"leanprover/lean4:v4.9.0\"\n",
            );
        },
        cwd: "proj",
        args: DUMP,
        env: &[],
    },
    Case {
        name: "dump-path",
        setup: |h| {
            h.toolchain_at("mytc");
            h.write("proj/lean-toolchain", "../mytc\n");
        },
        cwd: "proj",
        args: DUMP,
        env: &[],
    },
    Case {
        name: "dump-linked",
        setup: |h| {
            h.toolchain_at("mytc");
            symlink(h.path("mytc"), h.path("elan/toolchains/mytc")).unwrap();
            h.elan_toolchains(&[V4_37]);
            h.elan_settings(Some("leanprover/lean4:v4.37.1"), &[]);
        },
        cwd: "",
        args: DUMP,
        env: &[],
    },
    Case {
        name: "dump-custom-beta",
        setup: |h| {
            h.elan_toolchains(&[FORK]);
            h.elan_settings(Some("other/fork:beta"), &[]);
        },
        cwd: "",
        args: DUMP,
        env: &[],
    },
    Case {
        name: "dump-short-names",
        setup: |h| {
            h.elan_toolchains(&[V4_37, NIGHTLY]);
            h.elan_settings(Some("4.37.1"), &[]);
            h.write("proj/lean-toolchain", "nightly\n");
        },
        cwd: "proj",
        args: DUMP,
        env: &[],
    },
    Case {
        name: "dump-linked-names",
        setup: |h| {
            h.linked("mylink");
            h.elan_toolchains(&[V4_37]);
            h.elan_settings(Some("mylink"), &[]);
            h.write("proj/lean-toolchain", "leanprover/lean4:mylink\n");
        },
        cwd: "proj",
        args: DUMP,
        env: &[],
    },
    Case {
        name: "dump-linked-env",
        setup: |h| {
            h.linked("mylink");
            h.elan_settings(Some("other/fork:mylink"), &[]);
        },
        cwd: "",
        args: DUMP,
        env: &[("ELAN_TOOLCHAIN", "mylink")],
    },
    Case {
        name: "gc-empty",
        setup: |_| {},
        cwd: "",
        args: GC,
        env: &[],
    },
    Case {
        name: "gc",
        setup: |h| {
            h.elan_toolchains(&[V4_36, V4_37, V4_38_RC2, NIGHTLY, FORK]);
            h.toolchain_at("mytc");
            symlink(h.path("mytc"), h.path("elan/toolchains/mytc")).unwrap();
            h.elan_settings(
                Some("stable"),
                &[("$ROOT/p4", "leanprover/lean4-nightly:nightly-2026-12-01")],
            );
            h.write("p1/lean-toolchain", "leanprover/lean4:v4.37.1\n");
            fs::create_dir_all(h.path("p2")).unwrap();
            h.write("p3/lean-toolchain", "leanprover/lean4:v4.99.0\n");
            let root = h.root.to_str().unwrap();
            h.write(
                "elan/known-projects",
                &format!("{root}/p1\n{root}/p2\n{root}/p3"),
            );
        },
        cwd: "",
        args: GC,
        env: &[("ELAN_TOOLCHAIN", "leanprover/lean4:v4.38.0-rc2")],
    },
];

/// The settings of elan with more than elan writes: a comment, an unknown
/// key, the old version and the keys in another order.
const RICH_SETTINGS: &str = "# my settings\nversion = \"2\"\nextra = 1\n\
    github_token_source = \"none\"\ntelemetry = true\n\
    default_toolchain = \"stable\"\n\n[overrides]\n\"$ROOT/proj\" = \"mylink\"\n";

/// The cases of the text commands. The golden file of a case is
/// `<name>.txt`.
const TEXT_CASES: &[Case] = &[
    Case {
        name: "list-empty",
        setup: |_| {},
        cwd: "",
        args: &["toolchain", "list"],
        env: &[],
    },
    Case {
        name: "list",
        setup: |h| {
            h.elan_toolchains(&[V4_9, V4_10, V4_37, V4_38_RC2, NIGHTLY, FORK]);
            h.linked("mylink");
        },
        cwd: "",
        args: &["toolchain", "list"],
        env: &[],
    },
    Case {
        name: "show-empty",
        setup: |h| h.elan_settings(None, &[]),
        cwd: "",
        args: &["show"],
        env: &[],
    },
    Case {
        name: "show-one",
        setup: |h| {
            h.elan_toolchains(&[V4_37]);
            h.elan_settings(Some("leanprover/lean4:v4.37.1"), &[]);
        },
        cwd: "",
        args: &["show"],
        env: &[],
    },
    Case {
        name: "show-default",
        setup: |h| {
            h.elan_toolchains(&[V4_37, V4_38_RC2, NIGHTLY]);
            h.linked("mylink");
            h.elan_settings(Some("4.37.1"), &[]);
        },
        cwd: "",
        args: &["show"],
        env: &[],
    },
    Case {
        name: "show-override",
        setup: |h| {
            h.elan_toolchains(&[V4_37, V4_38_RC2]);
            h.elan_settings(
                Some("leanprover/lean4:v4.37.1"),
                &[("$ROOT/proj", "leanprover/lean4:v4.38.0-rc2")],
            );
            fs::create_dir_all(h.path("proj/sub")).unwrap();
        },
        cwd: "proj/sub",
        args: &["show"],
        env: &[],
    },
    Case {
        name: "show-toolchain-file",
        setup: |h| {
            h.elan_toolchains(&[V4_37, V4_38_RC2]);
            h.elan_settings(Some("leanprover/lean4:v4.38.0-rc2"), &[]);
            h.write("proj/lean-toolchain", "leanprover/lean4:v4.37.1\n");
        },
        cwd: "proj",
        args: &["show"],
        env: &[],
    },
    Case {
        name: "show-env",
        setup: |h| {
            h.elan_toolchains(&[V4_37, V4_38_RC2]);
            h.elan_settings(None, &[]);
        },
        cwd: "",
        args: &["show"],
        env: &[("ELAN_TOOLCHAIN", "4.38.0-rc2")],
    },
    Case {
        name: "show-toolchain-dir",
        setup: |h| {
            h.elan_toolchains(&[V4_37, V4_38_RC2]);
            h.elan_settings(None, &[]);
        },
        cwd: "elan/toolchains/leanprover--lean4---v4.37.1/bin",
        args: &["show"],
        env: &[],
    },
    Case {
        name: "show-linked",
        setup: |h| {
            h.elan_toolchains(&[V4_37]);
            h.linked("mylink");
            h.elan_settings(Some("mylink"), &[]);
            h.write("proj/lean-toolchain", "leanprover/lean4:mylink\n");
        },
        cwd: "proj",
        args: &["show"],
        env: &[],
    },
    Case {
        name: "show-missing",
        setup: |h| {
            h.elan_toolchains(&[V4_37, V4_38_RC2]);
            h.elan_settings(Some("leanprover/lean4:v4.99.0"), &[]);
        },
        cwd: "",
        args: &["show"],
        env: &[],
    },
    Case {
        name: "show-lean-fails",
        setup: |h| {
            h.lean_script(&format!("elan/toolchains/{V4_37}"), "exit 1\n");
            h.elan_settings(Some("leanprover/lean4:v4.37.1"), &[]);
        },
        cwd: "",
        args: &["show"],
        env: &[],
    },
    Case {
        name: "default-new",
        setup: |_| {},
        cwd: "",
        args: &["default", "leanprover/lean4:v4.37.1"],
        env: &[],
    },
    Case {
        name: "default-rewrite",
        setup: |h| {
            h.linked("mylink");
            h.write("elan/settings.toml", RICH_SETTINGS);
        },
        cwd: "",
        args: &["default", "4.37.1"],
        env: &[],
    },
    Case {
        name: "default-linked",
        setup: |h| {
            h.linked("mylink");
            h.elan_settings(Some("stable"), &[("$ROOT/proj", "leanprover/lean4:v4.9.0")]);
        },
        cwd: "",
        args: &["default", "mylink"],
        env: &[],
    },
    Case {
        name: "override-set",
        setup: |h| fs::create_dir_all(h.path("proj")).unwrap(),
        cwd: "proj",
        args: &["override", "set", "v4.37.1"],
        env: &[],
    },
    Case {
        name: "override-add-linked",
        setup: |h| {
            h.linked("mylink");
            h.write("elan/settings.toml", RICH_SETTINGS);
            fs::create_dir_all(h.path("other")).unwrap();
        },
        cwd: "other",
        args: &["override", "add", "other/fork:mylink"],
        env: &[],
    },
    Case {
        name: "override-unset",
        setup: |h| {
            h.elan_settings(
                None,
                &[
                    ("$ROOT/proj", "leanprover/lean4:v4.9.0"),
                    ("$ROOT/gone", "mylink"),
                ],
            );
            fs::create_dir_all(h.path("proj")).unwrap();
        },
        cwd: "proj",
        args: &["override", "unset"],
        env: &[],
    },
    Case {
        name: "override-unset-none",
        setup: |h| fs::create_dir_all(h.path("proj")).unwrap(),
        cwd: "proj",
        args: &["override", "remove"],
        env: &[],
    },
    Case {
        name: "override-unset-path",
        setup: |h| {
            h.elan_settings(None, &[("/nope", "leanprover/lean4:v4.9.0")]);
        },
        cwd: "",
        args: &["override", "unset", "--path", "/nope"],
        env: &[],
    },
    Case {
        name: "override-unset-nonexistent",
        setup: |h| {
            h.elan_settings(
                None,
                &[
                    ("$ROOT/proj", "leanprover/lean4:v4.9.0"),
                    ("$ROOT/gone", "mylink"),
                    ("/nope", "leanprover/lean4:v4.37.1"),
                ],
            );
            fs::create_dir_all(h.path("proj")).unwrap();
        },
        cwd: "",
        args: &["override", "unset", "--nonexistent"],
        env: &[],
    },
    Case {
        name: "override-unset-nonexistent-none",
        setup: |h| h.elan_settings(None, &[]),
        cwd: "",
        args: &["override", "unset", "--nonexistent"],
        env: &[],
    },
    Case {
        name: "override-list",
        setup: |h| {
            h.elan_settings(
                None,
                &[
                    ("$ROOT/proj", "mylink"),
                    ("$ROOT/gone", "leanprover/lean4:v4.37.1"),
                ],
            );
            fs::create_dir_all(h.path("proj")).unwrap();
        },
        cwd: "",
        args: &["override", "list"],
        env: &[],
    },
    Case {
        name: "override-list-empty",
        setup: |_| {},
        cwd: "",
        args: &["override", "list"],
        env: &[],
    },
];

/// Remove the padding before each tab, after a check of its width. elan pads
/// the path to 40 characters, thus the padding depends on the length of the
/// temporary directory, which is not the same on each system.
fn without_padding(stdout: &str) -> String {
    let mut text = String::new();
    for line in stdout.split_inclusive('\n') {
        if let Some((column, rest)) = line.split_once('\t') {
            let path = column.trim_end_matches(' ');
            assert_eq!(column, format!("{path:<40}"), "the padding of {line:?}");
            text.push_str(path);
            text.push('\t');
            text.push_str(rest);
        } else {
            text.push_str(line);
        }
    }
    text
}

/// Run a text case with `program`. The record has the command, the exit
/// code, stdout, stderr and elan's `settings.toml` after the command, with
/// `$ROOT`.
fn run_text_case(case: &Case, program: &Path) -> String {
    let home = Home::new();
    (case.setup)(&home);
    let output = home.run(program, case.cwd, case.args, case.env);
    let settings = fs::read_to_string(home.path("elan/settings.toml"))
        .unwrap_or_else(|_| "(no file)\n".to_owned());
    let mut text = format!("$ elan {}\n", case.args.join(" "));
    writeln!(text, "exit: {}", output.status.code().unwrap()).unwrap();
    text.push_str("--- stdout\n");
    text.push_str(&without_padding(&String::from_utf8(output.stdout).unwrap()));
    text.push_str("--- stderr\n");
    text.push_str(&String::from_utf8(output.stderr).unwrap());
    text.push_str("--- settings.toml\n");
    text.push_str(&settings);
    home.relative(&text)
}

fn text_golden_path(case: &Case) -> PathBuf {
    Path::new(GOLDEN).join(format!("{}.txt", case.name))
}

/// Run a case with `program` and give its stdout with `$ROOT`.
fn run_case(case: &Case, program: &Path) -> String {
    let home = Home::new();
    (case.setup)(&home);
    let output = home.run(program, case.cwd, case.args, case.env);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{}: {stderr}", case.name);
    home.relative(&String::from_utf8(output.stdout).unwrap())
}

fn golden_path(case: &Case) -> PathBuf {
    Path::new(GOLDEN).join(format!("{}.json", case.name))
}

#[test]
#[ignore = "needs elan 4.5.0 in ZAN_ELAN_GOLDEN"]
fn write_goldens() {
    let elan = std::env::var_os("ZAN_ELAN_GOLDEN").expect("set ZAN_ELAN_GOLDEN to elan 4.5.0");
    for case in CASES {
        let text = run_case(case, Path::new(&elan));
        fs::write(golden_path(case), text).unwrap();
    }
    for case in TEXT_CASES {
        let text = run_text_case(case, Path::new(&elan));
        fs::write(text_golden_path(case), text).unwrap();
    }
}

#[test]
fn output_is_the_output_of_elan() {
    for case in CASES {
        let golden = fs::read_to_string(golden_path(case)).unwrap();
        let mut expected = golden.replace(ELAN_NEWEST, ZAN_NEWEST);
        if case.name == "gc" {
            // elan finds only the newest installed toolchain of the default
            // `stable`, with any origin. zan also lists the release that it
            // runs for `stable`.
            let user = |toolchain: &str| {
                format!(
                    "    {{\n      \"user\": \"default toolchain\",\n      \
                     \"toolchain\": \"{toolchain}\"\n    }},\n"
                )
            };
            let fork = user("other/fork:v4.40.0");
            assert!(expected.contains(&fork), "{expected}");
            let both = format!("{fork}{}", user("leanprover/lean4:v4.37.1"));
            expected = expected.replace(&fork, &both);
        }
        let actual = run_case(case, Path::new(BIN));
        assert_eq!(actual, expected, "case {}", case.name);
    }
}

#[test]
fn text_output_and_settings_are_the_ones_of_elan() {
    for case in TEXT_CASES {
        let expected = fs::read_to_string(text_golden_path(case)).unwrap();
        let actual = run_text_case(case, Path::new(BIN));
        assert_eq!(actual, expected, "case {}", case.name);
    }
}

#[test]
fn settings_of_zan_come_first_with_a_warning() {
    let home = Home::new();
    home.write("config/zan.toml", "[toolchain]\ndefault = \"v4.9.0\"\n");
    let output = home.run(Path::new(BIN), "", &["default", "v4.37.1"], &[]);
    assert!(output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.starts_with("info: default toolchain set to 'v4.37.1'\n"),
        "{stderr}"
    );
    assert!(
        stderr.contains("warning: the default toolchain of zan"),
        "{stderr}"
    );
    let settings = fs::read_to_string(home.path("elan/settings.toml")).unwrap();
    assert!(
        settings.starts_with("default_toolchain = \"v4.37.1\"\n"),
        "{settings}"
    );
}

#[test]
fn bad_names_and_bad_settings_change_nothing() {
    let home = Home::new();
    let output = home.run(Path::new(BIN), "", &["default", "./nope"], &[]);
    assert_eq!(output.status.code(), Some(1));
    assert!(!home.path("elan/settings.toml").exists());

    let bad = "version = \"12\"\n[overrides]\n\"/a\" = \"no/such/name\"\n";
    home.write("elan/settings.toml", bad);
    for args in [&["default", "v4.37.1"][..], &["override", "set", "v4.37.1"]] {
        let output = home.run(Path::new(BIN), "", args, &[]);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert_eq!(
            fs::read_to_string(home.path("elan/settings.toml")).unwrap(),
            bad
        );
    }
}

#[test]
fn goldens_and_output_follow_the_schema() {
    for case in CASES {
        let golden = fs::read_to_string(golden_path(case)).unwrap();
        let actual = run_case(case, Path::new(BIN));
        for text in [&golden, &actual] {
            let value: Value = serde_json::from_str(text).unwrap();
            let result = if case.args == GC {
                check_gc(&value)
            } else {
                check_state(&value)
            };
            if let Err(e) = result {
                panic!("case {}: {e}\n{text}", case.name);
            }
        }
    }
}

#[test]
fn zan_copy_wins() {
    let home = Home::new();
    home.elan_toolchains(&[V4_37, V4_38_RC2]);
    home.toolchain_at(&format!("cache/toolchains-v1/{V4_37}"));
    let output = home.run(Path::new(BIN), "", DUMP, &[]);
    assert!(output.status.success());
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    check_state(&value).unwrap();
    let installed = &value["toolchains"]["installed"];
    assert_eq!(installed.as_array().unwrap().len(), 2);
    assert_eq!(
        installed[0]["path"].as_str().unwrap(),
        home.path(&format!("cache/toolchains-v1/{V4_37}"))
            .to_str()
            .unwrap()
    );
    assert_eq!(
        installed[1]["path"].as_str().unwrap(),
        home.path(&format!("elan/toolchains/{V4_38_RC2}"))
            .to_str()
            .unwrap()
    );
}

/// The JSON of `elan toolchain gc --json`, checked against the schema.
fn gc_json(home: &Home) -> Value {
    let output = home.run(Path::new(BIN), "", GC, &[]);
    assert!(output.status.success(), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    check_gc(&value).unwrap();
    value
}

#[test]
fn a_project_that_zan_ran_uses_its_toolchain_with_no_elan() {
    // What VS Code runs in a project, as the name of the proxy and its
    // arguments. Each one alone puts the project in the record of zan.
    let cases: &[(&str, &[&str])] = &[
        ("lake", &["serve", "--"]),
        ("lean", &["--server"]),
        ("lean", &["--version"]),
        ("elan", DUMP),
        ("elan", &["show"]),
    ];
    for (program, args) in cases {
        let home = Home::new();
        fs::remove_dir_all(home.path("elan")).unwrap();
        for dir in [V4_36, V4_37] {
            home.toolchain_at(&format!("cache/toolchains-v1/{dir}"));
            let bin = home.path(&format!("cache/toolchains-v1/{dir}/bin"));
            common::write_program(&bin.join("lake"), "#!/bin/sh\nexit 0\n");
        }
        home.write("proj/lean-toolchain", "leanprover/lean4:v4.37.1\n");
        let before = gc_json(&home);
        assert_eq!(
            before["unused_toolchains"],
            serde_json::json!(["leanprover/lean4:v4.36.0", "leanprover/lean4:v4.37.1"]),
            "elan does not know a project before the first run"
        );

        fs::create_dir_all(home.path("proxies")).unwrap();
        common::place(Path::new(BIN), &home.path("proxies").join(program));
        let output = Command::new(home.path("proxies").join(program))
            .args(*args)
            .current_dir(home.path("proj"))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home.path("home"))
            .env("ZAN_HOME", home.path("data"))
            .env("ZAN_CACHE_DIR", home.path("cache"))
            .env("ZAN_CONFIG_DIR", home.path("config"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{program} {args:?}: {output:?}");

        let project = home.path("proj").display().to_string();
        assert_eq!(
            gc_json(&home),
            serde_json::json!({
                "unused_toolchains": ["leanprover/lean4:v4.36.0"],
                "used_toolchains": [
                    {"user": project, "toolchain": "leanprover/lean4:v4.37.1"}
                ],
            }),
            "{program} {args:?}"
        );
        let output = home.run(Path::new(BIN), "", &["toolchain", "gc"], &[]);
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("\n- leanprover/lean4:v4.36.0\n"), "{text}");
        let known = format!("Known projects:\n- {project}: leanprover/lean4:v4.37.1\n");
        assert!(text.ends_with(&known), "{text}");
        assert!(!home.path("elan").exists());
    }
}

#[test]
fn gc_fails_when_zan_cannot_read_a_record() {
    let home = Home::new();
    home.elan_toolchains(&[V4_37]);
    home.write("data/projects.json", "{\"projects\": [");
    for args in [GC, &["toolchain", "gc"]] {
        let output = home.run(Path::new(BIN), "", args, &[]);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("projects.json"), "{stderr}");
        assert!(stderr.contains("no toolchain is unused"), "{stderr}");
    }
    fs::remove_file(home.path("data/projects.json")).unwrap();
    fs::create_dir(home.path("elan/known-projects")).unwrap();
    let output = home.run(Path::new(BIN), "", GC, &[]);
    assert!(!output.status.success());
    assert_eq!(output.stdout, [] as [u8; 0]);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("known-projects"), "{stderr}");
}

#[test]
fn channel_resolves_from_the_catalogue_without_no_net() {
    let home = Home::new();
    home.elan_toolchains(&[V4_37]);
    home.elan_settings(Some("stable"), &[]);
    let output = home.run(Path::new(BIN), "", &["dump-state"], &[]);
    assert!(output.status.success());
    assert!(!output.stdout.ends_with(b"\n"));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    check_state(&value).unwrap();
    let resolved = &value["toolchains"]["default"]["resolved"];
    let live = resolved["live"]["Ok"].as_str().unwrap();
    assert!(live.starts_with("leanprover/lean4:v4."), "{live}");
    assert_eq!(resolved["cached"], "leanprover/lean4:v4.37.1");
}

#[test]
fn version() {
    let home = Home::new();
    for flag in ["--version", "-V"] {
        let output = home.run(Path::new(BIN), "", &[flag], &[]);
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        let version = env!("CARGO_PKG_VERSION");
        assert_eq!(text, format!("elan 4.5.0 (zan {version})\n"));
    }
}

#[test]
fn other_commands_fail_with_a_hint() {
    let home = Home::new();
    let cases: &[(&[&str], &str)] = &[
        (&["toolchain", "link", "x", "/y"], "zan --help"),
        (&["toolchain", "gc", "--delete"], "elan toolchain gc`"),
        (&["toolchain", "gc", "--json", "--delete"], "uninstall"),
        (&["run", "stable", "lean"], "zan --help"),
        (&["completions", "bash"], "zan --help"),
        (&["self", "frobnicate"], "zan --help"),
    ];
    for (args, hint) in cases {
        let output = home.run(Path::new(BIN), "", args, &[]);
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(stderr.contains("zan's elan proxy does not run"), "{stderr}");
        assert!(stderr.contains(hint), "{args:?}: {stderr}");
        assert!(output.stdout.is_empty(), "{args:?}");
    }
}

#[test]
fn bad_usage_exits_with_two() {
    let home = Home::new();
    let cases: &[&[&str]] = &[
        &[],
        &["frobnicate"],
        &["dump-state", "--bogus"],
        &["toolchain", "gc", "--bogus"],
        &["which"],
        &["show", "--bogus"],
        &["default"],
        &["toolchain", "list", "--bogus"],
        &["override"],
        &["override", "set"],
        &["override", "unset", "--bogus"],
        &["override", "unset", "--path"],
    ];
    for args in cases {
        let output = home.run(Path::new(BIN), "", args, &[]);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
    }
    let output = home.run(Path::new(BIN), "", &["--help"], &[]);
    assert!(output.status.success());
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .contains("dump-state")
    );
}

#[test]
fn which_finds_the_program_of_the_active_toolchain() {
    let home = Home::new();
    home.elan_toolchains(&[V4_37]);
    home.write("proj/lean-toolchain", "leanprover/lean4:v4.37.1\n");
    let output = home.run(Path::new(BIN), "proj", &["which", "lean"], &[]);
    assert!(output.status.success(), "{output:?}");
    let expected = home.path(&format!("elan/toolchains/{V4_37}/bin/lean"));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("{}\n", expected.display())
    );
}

/// Check `elan dump-state` output against `stateDumpSchema` of
/// vscode-lean4. zod ignores keys that the schema does not name. This check
/// rejects them, so that zan writes no more than elan.
fn check_state(value: &Value) -> Result<(), String> {
    let top = object(value, "the state", &["elan_version", "toolchains"])?;
    let version = object(&top["elan_version"], "elan_version", &["current", "newest"])?;
    semver(&version["current"], "elan_version.current")?;
    result(&version["newest"], "elan_version.newest", |v| {
        semver(v, "elan_version.newest.Ok")
    })?;
    let toolchains = object(
        &top["toolchains"],
        "toolchains",
        &["installed", "default", "active_override", "resolved_active"],
    )?;
    let installed = toolchains["installed"]
        .as_array()
        .ok_or("toolchains.installed is not an array")?;
    for item in installed {
        let item = object(item, "an installed toolchain", &["resolved_name", "path"])?;
        string(&item["resolved_name"], "resolved_name")?;
        string(&item["path"], "path")?;
    }
    nullable(&toolchains["default"], |v| {
        let default = object(v, "toolchains.default", &["unresolved", "resolved"])?;
        unresolved(&default["unresolved"])?;
        resolution(&default["resolved"])
    })?;
    nullable(&toolchains["active_override"], |v| {
        let over = object(v, "toolchains.active_override", &["unresolved", "reason"])?;
        unresolved(&over["unresolved"])?;
        let reason = &over["reason"];
        if reason == "Environment" {
            return Ok(());
        }
        let (key, inner) = variant(reason, "reason")?;
        let names = [
            "OverrideDB",
            "ToolchainFile",
            "LeanpkgFile",
            "InToolchainDirectory",
        ];
        if !names.contains(&key) {
            return Err(format!("reason `{key}` is not in the schema"));
        }
        string(inner, key)
    })?;
    nullable(&toolchains["resolved_active"], resolution)
}

/// Check `elan toolchain gc --json` output against `elanGcJsonSchema`.
fn check_gc(value: &Value) -> Result<(), String> {
    let top = object(
        value,
        "the gc output",
        &["unused_toolchains", "used_toolchains"],
    )?;
    for item in top["unused_toolchains"]
        .as_array()
        .ok_or("unused_toolchains is not an array")?
    {
        string(item, "an unused toolchain")?;
    }
    for item in top["used_toolchains"]
        .as_array()
        .ok_or("used_toolchains is not an array")?
    {
        let item = object(item, "a used toolchain", &["user", "toolchain"])?;
        string(&item["user"], "user")?;
        string(&item["toolchain"], "toolchain")?;
    }
    Ok(())
}

/// `zodElanUnresolvedToolchain`.
fn unresolved(value: &Value) -> Result<(), String> {
    let (key, inner) = variant(value, "unresolved")?;
    match key {
        "Local" => {
            let local = object(inner, "Local", &["name"])?;
            string(&local["name"], "Local.name")
        }
        "Remote" => {
            let remote = object(inner, "Remote", &["origin", "release", "from_channel"])?;
            string(&remote["origin"], "Remote.origin")?;
            string(&remote["release"], "Remote.release")?;
            nullable(&remote["from_channel"], |v| {
                string(v, "Remote.from_channel")
            })
        }
        "Path" => {
            let path = object(inner, "Path", &["path"])?;
            string(&path["path"], "Path.path")
        }
        _ => Err(format!("unresolved `{key}` is not in the schema")),
    }
}

/// `zodElanToolchainResolution`.
fn resolution(value: &Value) -> Result<(), String> {
    let resolved = object(value, "a resolution", &["live", "cached"])?;
    result(&resolved["live"], "live", |v| string(v, "live.Ok"))?;
    nullable(&resolved["cached"], |v| string(v, "cached"))
}

/// `zodElanResult`: `{"Ok": T}` or `{"Err": string}`.
fn result(
    value: &Value,
    what: &str,
    ok: impl Fn(&Value) -> Result<(), String>,
) -> Result<(), String> {
    match variant(value, what)? {
        ("Ok", inner) => ok(inner),
        ("Err", inner) => string(inner, what),
        (key, _) => Err(format!("{what} has `{key}`, not `Ok` or `Err`")),
    }
}

/// An object with exactly the keys `keys`.
fn object<'a>(
    value: &'a Value,
    what: &str,
    keys: &[&str],
) -> Result<&'a serde_json::Map<String, Value>, String> {
    let map = value
        .as_object()
        .ok_or_else(|| format!("{what} is not an object"))?;
    let mut found: Vec<&str> = map.keys().map(String::as_str).collect();
    let mut want = keys.to_vec();
    found.sort_unstable();
    want.sort_unstable();
    if found != want {
        return Err(format!("{what} has keys {found:?}, not {want:?}"));
    }
    Ok(map)
}

/// An object with one key.
fn variant<'a>(value: &'a Value, what: &str) -> Result<(&'a str, &'a Value), String> {
    let map = value
        .as_object()
        .ok_or_else(|| format!("{what} is not an object"))?;
    let mut iter = map.iter();
    match (iter.next(), iter.next()) {
        (Some((key, inner)), None) => Ok((key.as_str(), inner)),
        _ => Err(format!("{what} does not have exactly one key")),
    }
}

fn string(value: &Value, what: &str) -> Result<(), String> {
    value
        .as_str()
        .map(|_| ())
        .ok_or_else(|| format!("{what} is not a string"))
}

fn nullable(value: &Value, check: impl Fn(&Value) -> Result<(), String>) -> Result<(), String> {
    if value.is_null() {
        Ok(())
    } else {
        check(value)
    }
}

/// A version that `semver.parse` of node-semver accepts:
/// `MAJOR.MINOR.PATCH`, then an optional pre-release and build.
fn semver(value: &Value, what: &str) -> Result<(), String> {
    let text = value
        .as_str()
        .ok_or_else(|| format!("{what} is not a string"))?;
    let core = text.split(['-', '+']).next().unwrap_or_default();
    let parts: Vec<&str> = core.split('.').collect();
    let number = |p: &&str| {
        !p.is_empty()
            && p.bytes().all(|b| b.is_ascii_digit())
            && (p.len() == 1 || !p.starts_with('0'))
    };
    if parts.len() == 3 && parts.iter().all(number) {
        Ok(())
    } else {
        Err(format!("{what} `{text}` is not a semantic version"))
    }
}
