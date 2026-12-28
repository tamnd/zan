//! `zan publish` with a real Git remote in a directory, and no real Lean.
//! The `bin/lake` of the toolchain reads the version from the lakefile, and
//! writes each command to a log.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

mod common;

const BIN: &str = env!("CARGO_BIN_EXE_zan");

/// The file `no-tests` means that there is no test driver, and `fail` is a
/// pattern of the command that fails.
const LAKE: &str = r#"#!/bin/sh
if [ "$1" = -f ]; then
  for out; do :; done
  exec cp "$2" "$out"
fi
echo "$*" >> 'ROOT/log'
case "$*" in
  reservoir-config)
    version=$(sed -n 's/^version = "\(.*\)"$/\1/p' lakefile.toml)
    files=
    [ ! -f LICENSE ] || files='"LICENSE"'
    echo "{\"name\": \"demo\", \"version\": \"${version:-0.0.0}\", \"licenseFiles\": [$files], \"doIndex\": true}"
    exit ;;
  version-tags) exec git tag --list "$(cat 'ROOT/pattern' 2>/dev/null || echo 'v[0-9]*')" ;;
  check-test) [ ! -f 'ROOT/no-tests' ]; exit ;;
esac
if [ "$1" = "$(cat 'ROOT/fail' 2>/dev/null)" ]; then
  exit 1
fi
if [ "$1" = build ] && [ -f 'ROOT/changes' ]; then
  echo "def two := 2" >> Demo.lean
fi
exit 0
"#;

const LAKEFILE: &str = r#"name = "demo"
version = "1.2.0"
testDriver = "Tests"

[[lean_lib]]
name = "Demo"

[[lean_lib]]
name = "Tests"
"#;

const MANIFEST: &str = r#"{"version": "1.1.0", "packagesDir": ".lake/packages", "name": "demo", "lakeDir": ".lake", "packages": []}"#;

struct Ws {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

/// One run of zan, with the commands that the Lake of the test got.
#[derive(Debug)]
struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    lake: Vec<String>,
}

impl Ws {
    /// The project `demo`, committed and pushed to `remote.git`.
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let ws = Self { _tmp: tmp, root };
        ws.write("demo/lakefile.toml", LAKEFILE);
        ws.write("demo/lake-manifest.json", MANIFEST);
        ws.write("demo/lean-toolchain", "leanprover/lean4:v4.36.0\n");
        ws.write("demo/.gitignore", "/.lake\n");
        ws.write("demo/LICENSE", "A license\n");
        ws.write("demo/Demo.lean", "def one := 1\n");
        ws.write("demo/Tests.lean", "def one := 1\n");
        ws.toolchain();
        let remote = ws.root.join("remote.git");
        ws.git_in(&ws.root, &["init", "-q", "--bare", "remote.git"]);
        ws.git(&["init", "-q", "-b", "main"]);
        ws.git(&["remote", "add", "origin", remote.to_str().unwrap()]);
        ws.commit_and_push();
        ws
    }

    fn toolchain(&self) {
        let toolchain = self
            .root
            .join("home/cache/toolchains-v1/leanprover--lean4---v4.36.0");
        fs::create_dir_all(toolchain.join("bin")).unwrap();
        common::mathlib_toolchain(
            &toolchain,
            &self.root.join("none"),
            "#!/bin/sh\ncat > /dev/null\n",
        );
        common::write_program(&toolchain.join("bin/lean"), "#!/bin/sh\nexit 1\n");
        common::write_program(
            &toolchain.join("bin/lake"),
            &LAKE.replace("ROOT", &self.root.display().to_string()),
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
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// The environment of git and zan: no settings of the user.
    fn environment(&self, command: &mut Command) {
        let home = self.root.join("home");
        for name in [
            "ZAN_JSON",
            "ZAN_COLOR",
            "ZAN_OFFLINE",
            "ZAN_LOCKED",
            "ZAN_FROZEN",
            "ZAN_TOOLCHAIN",
            "ZAN_ALLOW_BUILD",
            "ZAN_BUILD_GATE",
            "ELAN_TOOLCHAIN",
            "LAKE_CACHE_DIR",
            "LAKE_ARTIFACT_CACHE",
            "LEAN_GITHASH",
            "GIT_ALLOW_PROTOCOL",
            "GIT_DIR",
        ] {
            command.env_remove(name);
        }
        command
            .env("NO_COLOR", "1")
            .env("LC_ALL", "C.UTF-8")
            .env("HOME", &home)
            .env("ZAN_HOME", home.join("data"))
            .env("ZAN_CACHE_DIR", home.join("cache"))
            .env("ZAN_CONFIG_DIR", home.join("config"))
            .env("ELAN_HOME", home.join("elan"))
            // No connection: port 9 of this machine has no server.
            .env("RESERVOIR_API_URL", "http://127.0.0.1:9")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid");
    }

    fn git_in(&self, dir: &Path, args: &[&str]) -> String {
        let mut command = Command::new("git");
        command.args(args).current_dir(dir);
        self.environment(&mut command);
        let out = command.output().unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn git(&self, args: &[&str]) -> String {
        self.git_in(&self.root.join("demo"), args)
    }

    fn commit(&self) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", "A change"]);
    }

    fn commit_and_push(&self) {
        self.commit();
        self.git(&["push", "-q", "-u", "origin", "main"]);
    }

    /// The tags of the remote.
    fn remote_tags(&self) -> String {
        self.git_in(&self.root.join("remote.git"), &["tag"])
    }

    fn zan(&self, args: &[&str]) -> Run {
        let log = self.root.join("log");
        let _ = fs::remove_file(&log);
        let mut command = Command::new(BIN);
        command.args(args).current_dir(self.root.join("demo"));
        self.environment(&mut command);
        let out = command.output().unwrap();
        Run {
            code: out.status.code(),
            stdout: String::from_utf8(out.stdout).unwrap(),
            stderr: String::from_utf8(out.stderr).unwrap(),
            lake: fs::read_to_string(&log)
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect(),
        }
    }

    /// `zan publish --yes` fails, says `why`, and leaves no tag.
    fn refuses(&self, why: &str) {
        let run = self.zan(&["publish", "--yes"]);
        assert_eq!(run.code, Some(1), "{run:?}");
        assert!(run.stderr.contains("error[Z0322]"), "{run:?}");
        assert!(run.stderr.contains(why), "{why}: {run:?}");
        assert_eq!(self.remote_tags(), "");
        assert_eq!(self.git(&["tag"]), "");
    }
}

#[test]
fn a_version_goes_out_after_the_build_and_the_tests() {
    let ws = Ws::new();
    let run = ws.zan(&["publish", "--dry-run"]);
    assert_eq!(run.code, Some(0), "{run:?}");
    assert!(run.stderr.contains("`demo` 1.2.0 is ready"), "{run:?}");
    assert_eq!(ws.remote_tags(), "");

    let run = ws.zan(&["publish", "--yes"]);
    assert_eq!(run.code, Some(0), "{run:?}");
    assert!(run.stderr.contains("pushed the tag `v1.2.0`"), "{run:?}");
    assert!(run.stderr.contains("`origin` is not on GitHub"), "{run:?}");
    let ran = |word: &str| run.lake.iter().position(|line| line.starts_with(word));
    assert!(ran("build").unwrap() < ran("test").unwrap(), "{run:?}");
    let commit = ws.git(&["rev-parse", "HEAD"]);
    let remote = ws.root.join("remote.git");
    assert_eq!(
        ws.git_in(&remote, &["rev-parse", "v1.2.0^{commit}"]),
        commit
    );
    // The tag has a message, so it has a date too.
    assert_eq!(ws.git_in(&remote, &["cat-file", "-t", "v1.2.0"]), "tag");

    // The second time there is nothing to do.
    let run = ws.zan(&["publish", "--yes", "--json"]);
    assert_eq!(run.code, Some(0), "{run:?}");
    assert!(run.stdout.contains(r#""pushed":false"#), "{run:?}");
    assert_eq!(run.lake, ["reservoir-config"]);
}

#[test]
fn zan_does_not_push_without_an_answer() {
    let ws = Ws::new();
    let run = ws.zan(&["publish"]);
    assert_eq!(run.code, Some(2), "{run:?}");
    assert!(run.stderr.contains("`--yes`"), "{run:?}");
    assert!(run.lake.is_empty(), "{run:?}");
    assert_eq!(ws.remote_tags(), "");
}

#[test]
fn a_project_that_is_not_ready() {
    let ws = Ws::new();
    ws.write("demo/New.lean", "");
    ws.refuses("not committed: `New.lean`");
    ws.commit();
    ws.refuses("`origin` does not have the current commit");
    ws.git(&["push", "-q"]);
    ws.write(
        "demo/lakefile.toml",
        &LAKEFILE.replace("version = \"1.2.0\"\n", ""),
    );
    ws.commit_and_push();
    ws.refuses("lakefile.toml has no version");
    ws.write("demo/lakefile.toml", LAKEFILE);
    fs::remove_file(ws.root.join("demo/lake-manifest.json")).unwrap();
    ws.commit_and_push();
    ws.refuses("there is no lake-manifest.json");
    ws.write("demo/lake-manifest.json", MANIFEST);
    ws.write("demo/.gitignore", "/.lake\n/lake-manifest.json\n");
    ws.commit_and_push();
    ws.refuses("Git does not have lake-manifest.json");
}

#[test]
fn a_package_outside_the_repository() {
    let ws = Ws::new();
    let require = |dir: &str| {
        ws.write(
            &format!("demo/{dir}/lakefile.toml"),
            "name = \"dep\"\n\n[[lean_lib]]\nname = \"Dep\"\n",
        );
        ws.write(&format!("demo/{dir}/Dep.lean"), "");
        ws.write(
            "demo/lakefile.toml",
            &format!("{LAKEFILE}\n[[require]]\nname = \"dep\"\npath = \"{dir}\"\n"),
        );
        ws.write(
            "demo/lake-manifest.json",
            &MANIFEST.replace(
                r#""packages": []"#,
                &format!(
                    r#""packages": [{{"type": "path", "name": "dep", "dir": "{dir}", "scope": "", "inherited": false, "manifestFile": "lake-manifest.json", "configFile": "lakefile.toml"}}]"#
                ),
            ),
        );
        ws.commit_and_push();
    };
    require("../dep");
    ws.refuses("the package `dep` is in `../dep`, which is not in the repository");
    require("dep");
    let run = ws.zan(&["publish", "--dry-run"]);
    assert_eq!(run.code, Some(0), "{run:?}");
}

#[test]
fn a_version_that_the_remote_has() {
    let ws = Ws::new();
    assert_eq!(ws.zan(&["publish", "--yes"]).code, Some(0));
    ws.write("demo/Demo.lean", "def one := 2\n");
    ws.commit_and_push();
    let run = ws.zan(&["publish", "--yes"]);
    assert_eq!(run.code, Some(1), "{run:?}");
    assert!(run.stderr.contains("Raise the version"), "{run:?}");
    // The same when only this clone has the tag.
    ws.git(&["push", "-q", "--delete", "origin", "v1.2.0"]);
    let run = ws.zan(&["publish", "--yes"]);
    assert_eq!(run.code, Some(1), "{run:?}");
    assert!(run.stderr.contains("git tag -d v1.2.0"), "{run:?}");
    ws.git(&["tag", "-d", "v1.2.0"]);
    assert_eq!(ws.zan(&["publish", "--yes"]).code, Some(0));
}

#[test]
fn a_build_or_a_test_that_fails_stops_it() {
    let ws = Ws::new();
    for word in ["build", "test"] {
        ws.write("fail", word);
        let run = ws.zan(&["publish", "--yes"]);
        assert_eq!(run.code, Some(1), "{word}: {run:?}");
        assert!(run.stderr.contains("zan published nothing"), "{run:?}");
        assert_eq!(ws.remote_tags(), "");
    }
    // `--no-verify` runs none of the two.
    let run = ws.zan(&["publish", "--yes", "--no-verify"]);
    assert_eq!(run.code, Some(0), "{run:?}");
    assert_eq!(ws.remote_tags(), "v1.2.0");
}

#[test]
fn a_build_that_changes_a_file_stops_it() {
    let ws = Ws::new();
    ws.write("changes", "");
    ws.refuses("the build or the tests changed `Demo.lean`");
}

#[test]
fn a_project_with_no_tests() {
    let ws = Ws::new();
    ws.write("no-tests", "");
    let run = ws.zan(&["publish", "--yes"]);
    assert_eq!(run.code, Some(0), "{run:?}");
    assert!(run.stderr.contains("no test driver"), "{run:?}");
    assert!(!run.lake.iter().any(|line| line == "test"), "{run:?}");
}

#[test]
fn a_tag_that_does_not_reach_the_remote_goes_away() {
    let ws = Ws::new();
    // Reservoir would not take the tag for a version.
    ws.write("pattern", "release-*");
    ws.refuses("`versionTags` in the lakefile does not match the tag `v1.2.0`");
    fs::remove_file(ws.root.join("pattern")).unwrap();
    common::write_program(
        &ws.root.join("remote.git/hooks/pre-receive"),
        "#!/bin/sh\necho no tags today >&2\nexit 1\n",
    );
    let run = ws.zan(&["publish", "--yes"]);
    assert_eq!(run.code, Some(1), "{run:?}");
    assert!(run.stderr.contains("no tags today"), "{run:?}");
    assert_eq!(ws.git(&["tag"]), "");
}

#[test]
fn a_directory_with_no_repository_or_no_remote() {
    let ws = Ws::new();
    let run = ws.zan(&["publish", "--yes", "--remote", "other"]);
    assert_eq!(run.code, Some(1), "{run:?}");
    assert!(run.stderr.contains("no remote `other`"), "{run:?}");
    fs::remove_dir_all(ws.root.join("demo/.git")).unwrap();
    let run = ws.zan(&["publish", "--yes"]);
    assert_eq!(run.code, Some(1), "{run:?}");
    assert!(run.stderr.contains("not in a Git repository"), "{run:?}");
}
