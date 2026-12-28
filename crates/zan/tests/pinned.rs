//! `--locked` and `--frozen` with each command that can change
//! `lake-manifest.json` or `lean-toolchain`. No test uses the network: the
//! packages are directories, the toolchains are directories with an empty
//! `bin/lean`, and the proxy settings name a port on which nothing listens.
//!
//! A new command must be in [`ROWS`] or in [`KEEPS`], see
//! [`each_command_has_a_decision`].

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_zan");

const V38: &str = "leanprover/lean4:v4.38.0";
const V37: &str = "leanprover/lean4:v4.37.1";

/// The files that the options hold.
const HELD: [&str; 2] = ["lake-manifest.json", "lean-toolchain"];

/// The commands that never write one of the two files of a project.
const KEEPS: &[&str] = &[
    "toolchain install",
    "toolchain list",
    "toolchain uninstall",
    "toolchain default",
    "toolchain which",
    "toolchain show",
    "cache clean",
    "cache prune",
    "cache verify",
    "cache dir",
    "cache size",
    "cache put",
    "cache put-staged",
    "cache stage",
    "cache unstage",
    "gc",
    "tree",
    "why",
    "why-rebuild",
    "outdated",
    "pack",
    "pack import",
    "vendor",
    "export nix",
    "plan",
    "self update",
    "self install",
    "self uninstall",
    "elan restore",
    "publish",
    "doctor",
    "generate-shell-completion",
    "help",
];

/// The directory in which a command of the table runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Start {
    /// A project whose manifest does not match its lakefile, and is not in
    /// the format of Lake.
    Drift,
    /// A project with a write that a kill stopped.
    HalfWritten,
    /// A project with a `zan upgrade` that a kill stopped.
    HalfUpgraded,
    /// The two files, with no lakefile.
    NoLakefile,
    /// A lakefile and `lean-toolchain`, with no manifest.
    NoManifest,
}

/// A command that can change one of the two files.
struct Row {
    /// The command, as in the list of the commands.
    command: &'static str,
    args: &'static [&'static str],
    start: Start,
    /// The command works with `--frozen`, and uses the files as they are.
    frozen_works: bool,
    /// The command changes a file here when it has neither option. `false`
    /// if it needs the network for that.
    changes: bool,
}

const fn row(command: &'static str, args: &'static [&'static str], start: Start) -> Row {
    Row {
        command,
        args,
        start,
        frozen_works: false,
        changes: true,
    }
}

const ROWS: &[Row] = &[
    row("update", &["update"], Start::Drift),
    row("add", &["add", "more", "--path", "../more"], Start::Drift),
    row("remove", &["remove", "tools"], Start::Drift),
    Row {
        changes: false,
        ..row("upgrade", &["upgrade", "tools"], Start::Drift)
    },
    row("lock", &["lock"], Start::Drift),
    row("lock", &["lock", "--normalize"], Start::Drift),
    row("lock", &["lock", "--normalize"], Start::HalfWritten),
    Row {
        frozen_works: true,
        ..row("sync", &["sync", "--no-toolchain"], Start::Drift)
    },
    row("sync", &["sync", "--no-toolchain"], Start::HalfWritten),
    row("sync", &["sync", "--no-toolchain"], Start::HalfUpgraded),
    row(
        "cache get",
        &["cache", "get", "--mathlib"],
        Start::HalfWritten,
    ),
    row(
        "toolchain pin",
        &["toolchain", "pin", "v4.37.1"],
        Start::Drift,
    ),
    // zan must refuse it before it installs the toolchain.
    Row {
        changes: false,
        ..row(
            "toolchain pin",
            &["toolchain", "pin", "v4.36.0"],
            Start::Drift,
        )
    },
    row("init", &["+v4.37.1", "init"], Start::NoLakefile),
    row(
        "new",
        &["+v4.37.1", "new", "../no-lakefile"],
        Start::NoLakefile,
    ),
    // Lake writes a manifest when there is none. The test needs a real
    // Lake for that, so `tests/plan.rs` checks the rest.
    Row {
        changes: false,
        ..row("build", &["build"], Start::NoManifest)
    },
    // `zan test` holds the manifest as `zan build` does.
    Row {
        changes: false,
        ..row("test", &["test"], Start::NoManifest)
    },
    // `zan run` builds the executable as `zan build` does. An option after
    // the name goes to the program, so the test has no name.
    Row {
        changes: false,
        ..row("run", &["run"], Start::NoManifest)
    },
    Row {
        changes: false,
        ..row("lint", &["lint"], Start::NoManifest)
    },
    Row {
        changes: false,
        ..row("check", &["check"], Start::NoManifest)
    },
    // `zan watch` runs Lake as `zan build` does.
    Row {
        changes: false,
        ..row("watch", &["watch"], Start::NoManifest)
    },
    // `lake env` writes a manifest when there is none.
    Row {
        changes: false,
        ..row("tool run", &["tool", "run", "repl"], Start::NoManifest)
    },
    Row {
        changes: false,
        ..row("pool", &["pool"], Start::NoManifest)
    },
    // The toolchain stays, and Mathlib gives a new manifest.
    Row {
        changes: false,
        ..row(
            "init",
            &["+v4.38.0", "init", "--mathlib=v4.38.0"],
            Start::NoLakefile,
        )
    },
];

/// The two options. Each one is an option on the command line or a
/// variable.
const OPTIONS: [(&str, &str); 2] = [("--locked", "ZAN_LOCKED"), ("--frozen", "ZAN_FROZEN")];

struct Home {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Home {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let root = PathBuf::from(
            root.to_str()
                .unwrap()
                .strip_prefix(r"\\?\")
                .unwrap_or(root.to_str().unwrap()),
        );
        let home = Self { _tmp: tmp, root };
        for release in ["v4.37.1", "v4.38.0"] {
            let exe = format!("lean{}", std::env::consts::EXE_SUFFIX);
            home.write(
                &format!("cache/toolchains-v1/leanprover--lean4---{release}/bin/{exe}"),
                "",
            );
        }
        for name in ["tools", "extra", "more"] {
            home.write(
                &format!("{name}/lakefile.toml"),
                &format!("name = \"{name}\"\n"),
            );
        }
        fs::create_dir_all(home.path("home")).unwrap();
        home
    }

    /// The path of `rel` under the root, with the separator of the system.
    fn path(&self, rel: &str) -> PathBuf {
        rel.split('/')
            .fold(self.root.clone(), |path, part| path.join(part))
    }

    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.path(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    /// Make the directory of `start`.
    fn start(&self, start: Start) -> PathBuf {
        let name = match start {
            Start::Drift => "drift",
            Start::HalfWritten => "half-written",
            Start::HalfUpgraded => "half-upgraded",
            Start::NoLakefile => "no-lakefile",
            Start::NoManifest => "no-manifest",
        };
        let file = |rel: &str, text: &str| self.write(&format!("{name}/{rel}"), text);
        file("lean-toolchain", &format!("{V38}\n"));
        let tools = r#"{"version": "1.2.0", "packagesDir": ".lake/packages", "packages": [{"type": "path", "scope": "", "name": "tools", "manifestFile": "lake-manifest.json", "inherited": false, "dir": "../tools", "configFile": "lakefile.toml"}], "name": "app", "lakeDir": ".lake"}"#;
        if start != Start::NoManifest {
            file("lake-manifest.json", tools);
        }
        if start != Start::NoLakefile {
            file(
                "lakefile.toml",
                "name = \"app\"\n\n[[require]]\nname = \"tools\"\npath = \"../tools\"\n\n\
                 [[require]]\nname = \"extra\"\npath = \"../extra\"\n",
            );
        }
        let hash = |text: &str| blake3::hash(text.as_bytes()).to_hex().to_string();
        let (old, new) = (format!("{V38}\n"), format!("{V37}\n"));
        match start {
            Start::Drift | Start::NoLakefile | Start::NoManifest => {}
            Start::HalfWritten => {
                // The packages of Mathlib are missing, so `zan cache get`
                // clones them first.
                file(
                    "lake-manifest.json",
                    r#"{"version": "1.1.0", "packagesDir": ".lake/packages", "packages": [{"url": "http://127.0.0.1:9/mathlib4", "type": "git", "subDir": null, "scope": "", "rev": "1111111111111111111111111111111111111111", "name": "mathlib", "manifestFile": "lake-manifest.json", "inputRev": "master", "inherited": false, "configFile": "lakefile.toml"}], "name": "app", "lakeDir": ".lake"}"#,
                );
                file(".lean-toolchain.zan-update", &new);
                file(
                    ".lake/zan/update.plan",
                    &format!(
                        "zan update plan v2\n{} {} lean-toolchain\n",
                        hash(&old),
                        hash(&new)
                    ),
                );
            }
            Start::HalfUpgraded => {
                // The old file had the other toolchain.
                file(".lake/zan/upgrade/old-0", &new);
                file(
                    ".lake/zan/upgrade/journal.json",
                    &serde_json::json!({
                        "version": 1,
                        "state": "building",
                        "files": [
                            {"path": "lean-toolchain", "old": hash(&new), "new": hash(&old)},
                        ],
                    })
                    .to_string(),
                );
            }
        }
        self.path(name)
    }

    fn zan(&self, cwd: &Path, args: &[&str], vars: &[(&str, &str)]) -> Output {
        let home = self.path("home");
        let mut command = Command::new(BIN);
        command.args(args).current_dir(cwd);
        for name in [
            "ZAN_JSON",
            "ZAN_COLOR",
            "ZAN_OFFLINE",
            "ZAN_LOCKED",
            "ZAN_FROZEN",
            "ZAN_TOOLCHAIN",
            "ELAN_TOOLCHAIN",
            "LAKE_PKG_URL_MAP",
            "RESERVOIR_API_BASE_URL",
            "MATHLIB_CACHE_DIR",
            "NO_PROXY",
            "no_proxy",
        ] {
            command.env_remove(name);
        }
        for name in ["http_proxy", "https_proxy", "HTTP_PROXY", "HTTPS_PROXY"] {
            command.env(name, "http://127.0.0.1:9");
        }
        command
            .env("NO_COLOR", "1")
            .env("LC_ALL", "C")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("ZAN_HOME", self.path("data"))
            .env("ZAN_CACHE_DIR", self.path("cache"))
            .env("ZAN_CONFIG_DIR", self.path("config"))
            .env("ELAN_HOME", self.path("elan"))
            .env("RESERVOIR_API_URL", "http://127.0.0.1:9/api/v1")
            .envs(vars.iter().copied())
            .output()
            .unwrap()
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The two files of a project. `None` if a file does not exist.
fn held(dir: &Path) -> Vec<Option<String>> {
    HELD.iter()
        .map(|name| fs::read_to_string(dir.join(name)).ok())
        .collect()
}

/// All files of a project, without `.lake` and `.git`.
fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.ends_with(".lake") || path.ends_with(".git") {
                continue;
            }
            if path.is_dir() {
                dirs.push(path);
            } else {
                found.insert(path.clone(), fs::read(&path).unwrap());
            }
        }
    }
    found
}

/// A command can start to write a manifest. This test makes its author
/// decide what `--locked` and `--frozen` do with it.
#[test]
fn each_command_has_a_decision() {
    let main = include_str!("../src/main.rs");
    let start = main.find("const AVAILABLE").unwrap();
    let list = &main[start..start + main[start..].find("];").unwrap()];
    let available: BTreeSet<&str> = list
        .lines()
        .skip(1)
        .filter_map(|line| line.trim().strip_prefix('"')?.strip_suffix("\","))
        .collect();
    assert!(available.contains("toolchain pin"), "{available:?}");
    let rows: BTreeSet<&str> = ROWS.iter().map(|row| row.command).collect();
    for command in &available {
        assert!(
            rows.contains(command) != KEEPS.contains(command),
            "put `zan {command}` in ROWS if it can write lake-manifest.json or lean-toolchain, else in KEEPS"
        );
    }
    assert_eq!(available.len(), rows.len() + KEEPS.len());
}

/// Without the options, the commands of the table change a file. So the
/// next test does not pass only because a command does nothing.
#[test]
fn the_commands_of_the_table_change_a_file() {
    for row in ROWS.iter().filter(|row| row.changes) {
        let home = Home::new();
        let dir = home.start(row.start);
        let before = held(&dir);
        let out = home.zan(&dir, row.args, &[]);
        assert_ne!(
            held(&dir),
            before,
            "{:?} in {:?}: {}",
            row.args,
            row.start,
            text(&out.stderr)
        );
    }
}

#[test]
fn locked_and_frozen_hold_the_manifest_and_the_toolchain() {
    for row in ROWS {
        for (option, variable) in OPTIONS {
            for with_variable in [false, true] {
                let home = Home::new();
                let dir = home.start(row.start);
                let before = files(&dir);
                let mut args = row.args.to_vec();
                let mut vars = Vec::new();
                if with_variable {
                    vars.push((variable, "1"));
                } else {
                    args.push(option);
                }
                let out = home.zan(&dir, &args, &vars);
                let stderr = text(&out.stderr);
                let case = format!("{args:?} {vars:?} in {:?}: {stderr}", row.start);
                assert_eq!(files(&dir), before, "{case}");
                if option == "--frozen" && row.frozen_works {
                    assert_eq!(out.status.code(), Some(0), "{case}");
                    continue;
                }
                assert_eq!(out.status.code(), Some(1), "{case}");
                assert!(stderr.contains("error[Z0308]: "), "{case}");
                assert!(stderr.contains(option), "{case}");
                if stderr.contains(&format!("without `{option}`")) {
                    assert_eq!(stderr.contains(variable), with_variable, "{case}");
                }
            }
        }
    }
}

/// The commands that change a file only sometimes work with the options if
/// there is nothing to change.
#[test]
fn a_command_that_changes_nothing_works() {
    let home = Home::new();
    let dir = home.start(Start::Drift);
    let out = home.zan(&dir, &["lock"], &[]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let before = files(&dir);
    for args in [
        &["lock", "--check"][..],
        &["lock", "--normalize"],
        &["sync", "--no-toolchain"],
        &["sync", "--check"],
        &["toolchain", "pin", "v4.38.0"],
        // An override is a setting of zan, not a file of the project.
        &["toolchain", "pin", "--override", "v4.37.1"],
        &["toolchain", "pin", "--override", "--unset"],
        &["tree"],
    ] {
        for (option, _) in OPTIONS {
            let args = [args, &[option]].concat();
            let out = home.zan(&dir, &args, &[]);
            assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
            assert_eq!(files(&dir), before, "{args:?}");
        }
    }
}

/// `zan new` and `zan init` make a project. Its new files are not a change
/// of a project that exists.
#[test]
fn a_new_project_works_with_locked_and_frozen() {
    for (option, _) in OPTIONS {
        let home = Home::new();
        let out = home.zan(&home.root, &["+v4.38.0", "new", "fresh", option], &[]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert!(home.path("fresh/lean-toolchain").is_file());

        // `lean-toolchain` names the toolchain already.
        let dir = home.start(Start::NoLakefile);
        let before = held(&dir);
        let out = home.zan(&dir, &["+v4.38.0", "init", option], &[]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert!(dir.join("lakefile.toml").is_file());
        assert_eq!(held(&dir), before);
    }
}
