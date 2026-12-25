//! The commands of zan in a project with Lean v4.29.1, a release before the
//! oldest that zan reads projects of. The toolchain has a `bin/lake` that
//! only writes its arguments to a log. No test uses the network.

#![cfg(unix)]

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

mod common;

const BIN: &str = env!("CARGO_BIN_EXE_zan");

const TOO_OLD: &str =
    "zan needs Lean v4.30.0 or later for this, and the toolchain is leanprover/lean4:v4.29.1";

struct Project {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Project {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let project = Self {
            root: fs::canonicalize(tmp.path()).unwrap(),
            _tmp: tmp,
        };
        project.write("p/lean-toolchain", "leanprover/lean4:v4.29.1\n");
        project.write("p/lakefile.toml", "name = \"p\"\n");
        project.write(
            "p/lake-manifest.json",
            r#"{"version": "1.1.0", "packagesDir": ".lake/packages", "packages": [], "name": "p", "lakeDir": ".lake"}"#,
        );
        let bin = "cache/toolchains-v1/leanprover--lean4---v4.29.1/bin";
        fs::create_dir_all(project.root.join(bin)).unwrap();
        common::write_program(
            &project.root.join(bin).join("lake"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n",
                project.root.join("log").display()
            ),
        );
        // zan takes a toolchain as installed only with its `lean`.
        common::write_program(&project.root.join(bin).join("lean"), "#!/bin/sh\n");
        project
    }

    /// Make the project need Mathlib, with a checkout that has only its
    /// `lean-toolchain`.
    fn with_mathlib(self) -> Self {
        self.write(
            "p/lake-manifest.json",
            r#"{"version": "1.1.0", "packagesDir": ".lake/packages", "packages": [{"url": "https://github.com/leanprover-community/mathlib4", "type": "git", "subDir": null, "scope": "leanprover-community", "rev": "0123456789012345678901234567890123456789", "name": "mathlib", "manifestFile": "lake-manifest.json", "inputRev": "master", "inherited": false, "configFile": "lakefile.lean"}], "name": "p", "lakeDir": ".lake"}"#,
        );
        self.write(
            "p/.lake/packages/mathlib/lean-toolchain",
            "leanprover/lean4:v4.29.1\n",
        );
        self
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// Run `program` in the project. Give its output, and what Lake got.
    fn run(&self, program: &str, args: &[&str]) -> (Output, String) {
        let log = self.root.join("log");
        let _ = fs::remove_file(&log);
        let home = self.root.join("home");
        fs::create_dir_all(&home).unwrap();
        let mut command = Command::new(program);
        for (name, _) in std::env::vars_os() {
            let text = name.to_string_lossy();
            if ["ZAN_", "ELAN_", "LAKE_", "LEAN_", "MATHLIB_"]
                .iter()
                .any(|p| text.starts_with(p))
            {
                command.env_remove(&name);
            }
        }
        let out = command
            .args(args)
            .current_dir(self.root.join("p"))
            .env("NO_COLOR", "1")
            .env("HOME", &home)
            .env("ZAN_HOME", self.root.join("data"))
            .env("ZAN_CACHE_DIR", self.root.join("cache"))
            .env("ZAN_CONFIG_DIR", self.root.join("config"))
            .env("ELAN_HOME", self.root.join("elan"))
            .env("RESERVOIR_API_URL", "http://127.0.0.1:9/api/v1")
            .output()
            .unwrap();
        (out, fs::read_to_string(&log).unwrap_or_default())
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

// A command that reads the project itself says that Lean is too old, and
// names the commands of Lake. It starts no Lake and changes no file.
#[test]
fn commands_that_read_the_project_say_that_lean_is_too_old() {
    let project = Project::new();
    let files = ["lakefile.toml", "lake-manifest.json", "lean-toolchain"];
    let read = || files.map(|file| fs::read(project.root.join("p").join(file)).unwrap());
    let before = read();
    for args in [
        &["tree"][..],
        &["why", "batteries"],
        &["outdated"],
        &["add", "leanprover-community/batteries"],
        &["remove", "batteries"],
        &["upgrade", "batteries"],
        &["lock"],
        &["lock", "--check"],
        &["lock", "--normalize"],
        &["sync"],
        &["sync", "--check"],
        &["plan"],
        &["why-rebuild", "P"],
        &["cache", "get", "--lake"],
    ] {
        let (out, lake) = project.run(BIN, args);
        let stderr = stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(
            stderr.contains(&format!("error[Z0518]: {TOO_OLD}\n")),
            "{args:?}: {stderr}"
        );
        assert!(
            stderr.contains("`lake build`, `lake update` or `lake exe cache get`"),
            "{args:?}: {stderr}"
        );
        assert_eq!(lake, "", "{args:?}");
        assert!(read() == before, "{args:?}");
    }
}

// A command that only checks the project before it runs Lake still runs it.
#[test]
fn commands_that_run_lake_still_run_it() {
    let project = Project::new();
    for (command, lake_args) in [
        ("build", "build"),
        ("test", "test"),
        ("lint", "lint"),
        ("update", "update"),
    ] {
        let (out, lake) = project.run(BIN, &[command]);
        let stderr = stderr(&out);
        assert_eq!(out.status.code(), Some(0), "{command}: {stderr}");
        assert_eq!(lake, format!("{lake_args}\n"), "{command}: {stderr}");
        if command != "update" {
            let warning =
                format!("warning: zan cannot plan the build, so it does not check it: {TOO_OLD}\n");
            assert!(stderr.contains(&warning), "{command}: {stderr}");
        }
    }
}

// Mathlib's own get does the work for a Mathlib that zan has no support
// for. zan says why.
#[test]
fn cache_get_runs_the_get_of_mathlib() {
    let project = Project::new().with_mathlib();
    let (out, lake) = project.run(BIN, &["cache", "get"]);
    let text = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "{text}");
    assert_eq!(lake, "exe cache get\n", "{text}");
    let warning = format!("{TOO_OLD}. zan runs Mathlib's own `lake exe cache get`");
    assert_eq!(text.matches(&warning).count(), 1, "{text}");

    let (out, lake) = project.run(BIN, &["cache", "get", "--offline"]);
    let text = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert_eq!(lake, "", "{text}");
    assert!(
        text.contains(&format!("error[Z0518]: {TOO_OLD}\n")),
        "{text}"
    );
}

// The proxy gives the command to Lake with no word of zan.
#[test]
fn the_proxy_runs_lake() {
    let project = Project::new().with_mathlib();
    let proxy = project.root.join("bin/lake");
    fs::create_dir_all(proxy.parent().unwrap()).unwrap();
    common::place(BIN.as_ref(), &proxy);
    for args in [&["exe", "cache", "get"][..], &["build"], &["update"]] {
        let (out, lake) = project.run(proxy.to_str().unwrap(), args);
        let stderr = stderr(&out);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {stderr}");
        assert_eq!(lake, format!("{}\n", args.join(" ")), "{stderr}");
        assert_eq!(stderr, "", "{args:?}");
    }
}
