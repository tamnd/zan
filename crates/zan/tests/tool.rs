//! `zan tool run` with no real Lean. The repository of the tool is on this
//! disk, and the `bin/lake` of the toolchain makes a shell script from it.
//! `.github/tool-run/run.py` does the same with the real `repl`.

#![cfg(unix)]

use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

mod common;

const BIN: &str = env!("CARGO_BIN_EXE_zan");

/// The tool directory of `repl` v4.36.0.
const TOOL: &str =
    "home/cache/tools-v1/run/leanprover--lean4---v4.36.0/leanprover-community--repl--v4.36.0--repl";

/// `lake build` waits while the file `held` is there, if the test made the
/// file `hold`. It then writes into the directory where it started.
const LAKE: &str = r#"#!/bin/sh
echo "$*" >> '@DIR@/log'
case "$1" in
  build)
    echo "out: lake $*"
    echo "path: ${LEAN_PATH-none}" >> '@DIR@/log'
    if mv '@DIR@/hold' '@DIR@/held' 2> /dev/null; then
      echo $$ > '@DIR@/pid.new'
      mv '@DIR@/pid.new' '@DIR@/pid'
      while [ -e '@DIR@/held' ]; do sleep 0.05; done
    fi
    [ ! -e '@DIR@/fail' ] || exit 1
    mkdir -p .lake/build/bin
    cp tool .lake/build/bin/repl.new
    chmod 755 .lake/build/bin/repl.new
    mv .lake/build/bin/repl.new .lake/build/bin/repl
    : > '@DIR@/ended'
    ;;
  env)
    [ ! -e '@DIR@/fail-env' ] || exit 1
    printf 'LEAN_SYSROOT=%s\nLEAN_PATH=./.lake/build/lib/lean:%s\nLEAN_GITHASH=\nPATH=%s\n' /sys "$LEAN_PATH" "$PATH"
    ;;
esac
"#;

/// Each commit of the repository has a tool that prints another number.
const PROGRAM: &str = r#"#!/bin/sh
echo "tool NUMBER"
for arg; do echo "arg: $arg"; done
echo "cwd: $PWD"
echo "sysroot: $LEAN_SYSROOT"
echo "lean path: ${LEAN_PATH-none}"
echo "githash: ${LEAN_GITHASH-none}"
echo "tool stderr" >&2
while read -r line; do echo "in: $line"; done
exit 7
"#;

struct Ws {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Ws {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let ws = Self { _tmp: tmp, root };
        ws.write("demo/lakefile.toml", "name = \"demo\"\n");
        ws.write("demo/lean-toolchain", "leanprover/lean4:v4.36.0\n");
        ws.write("demo/sub/file", "");
        ws.write("empty/file", "");
        ws.write(
            "home/config/zan.toml",
            "[toolchain]\ndefault = \"leanprover/lean4:v4.36.0\"\n",
        );
        let toolchain = ws.toolchain();
        fs::create_dir_all(toolchain.join("bin")).unwrap();
        common::mathlib_toolchain(
            &toolchain,
            &ws.root.join("none"),
            "#!/bin/sh\ncat > /dev/null\n",
        );
        common::write_program(&toolchain.join("bin/lean"), "#!/bin/sh\nexit 1\n");
        common::write_program(
            &toolchain.join("bin/lake"),
            &LAKE.replace("@DIR@", &ws.root.display().to_string()),
        );
        fs::create_dir_all(ws.repo()).unwrap();
        ws.git(&["init", "-q"]);
        ws.commit("1");
        ws.git(&["tag", "-a", "-m", "x", "v4.36.0"]);
        ws
    }

    fn toolchain(&self) -> PathBuf {
        self.root
            .join("home/cache/toolchains-v1/leanprover--lean4---v4.36.0")
    }

    fn repo(&self) -> PathBuf {
        self.root.join("git/leanprover-community/repl")
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// Run git in the repository of the tool.
    fn git(&self, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
            .args(args)
            .current_dir(self.repo())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// Commit a tool that prints `number`.
    fn commit(&self, number: &str) {
        self.write(
            "git/leanprover-community/repl/tool",
            &PROGRAM.replace("NUMBER", number),
        );
        self.write(
            "git/leanprover-community/repl/lakefile.toml",
            "name = \"REPL\"\n",
        );
        self.write(
            "git/leanprover-community/repl/lean-toolchain",
            "leanprover/lean4:v4.36.0\n",
        );
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", number]);
    }

    fn command(&self, program: &Path, dir: &str, args: &[&str]) -> Command {
        let home = self.root.join("home");
        let mut command = Command::new(program);
        command.args(args).current_dir(self.root.join(dir));
        for name in [
            "ZAN_JSON",
            "ZAN_COLOR",
            "ZAN_OFFLINE",
            "ZAN_TOOLCHAIN",
            "ZAN_ALLOW_BUILD",
            "ZAN_BUILD_GATE",
            "ELAN_TOOLCHAIN",
            "LAKE_CACHE_DIR",
            "LAKE_ARTIFACT_CACHE",
            "LAKE_SANDBOX",
            "LEAN_GITHASH",
            "LEAN_PATH",
            "LEAN_SYSROOT",
            "GIT_ALLOW_PROTOCOL",
        ] {
            command.env_remove(name);
        }
        command
            .env("NO_COLOR", "1")
            .env("LC_ALL", "C.UTF-8")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("ZAN_HOME", home.join("data"))
            .env("ZAN_CACHE_DIR", home.join("cache"))
            .env("ZAN_CONFIG_DIR", home.join("config"))
            .env("ELAN_HOME", home.join("elan"))
            .env(
                "ZAN_MIRROR",
                format!(
                    "https://github.com=file://{}",
                    self.root.join("git").display()
                ),
            )
            .stdin(Stdio::null());
        command
    }

    fn zan(&self, dir: &str, args: &[&str]) -> Command {
        self.command(Path::new(BIN), dir, args)
    }

    fn run(&self, dir: &str, args: &[&str]) -> Output {
        let mut command = self.zan(dir, args);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        ended(command.spawn().unwrap())
    }

    /// Run the tool in the project and check that it is the one of commit
    /// `number`.
    fn check(&self, number: &str) {
        let output = self.run("demo", &["tool", "run", "repl"]);
        assert_eq!(output.status.code(), Some(7), "{output:?}");
        let first = format!("tool {number}\n");
        assert!(output.stdout.starts_with(first.as_bytes()), "{output:?}");
    }

    /// Start zan, and wait until Lake waits in a build.
    fn start_held(&self) -> Child {
        self.write("hold", "");
        let _ = fs::remove_file(self.root.join("pid"));
        let mut command = self.zan("demo", &["tool", "run", "repl"]);
        // A shell starts a command in the background with SIGINT ignored,
        // and zan keeps it ignored. The test can run that way too.
        #[allow(unsafe_code, reason = "libc has no safe wrapper for signal")]
        // SAFETY: `signal` is safe between fork and exec.
        unsafe {
            command.pre_exec(|| {
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                Ok(())
            });
        }
        let child = command
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        until("the build starts", || self.root.join("pid").exists());
        child
    }

    /// The number of builds that Lake did or started.
    fn builds(&self) -> usize {
        let log = fs::read_to_string(self.root.join("log")).unwrap_or_default();
        log.lines().filter(|line| *line == "build repl").count()
    }

    /// The work directories of builds.
    fn work(&self) -> Vec<PathBuf> {
        let Ok(entries) = fs::read_dir(self.root.join("home/cache/tmp")) else {
            return Vec::new();
        };
        entries
            .map(|e| e.unwrap().path())
            .filter(|p| {
                let name = p.file_name().unwrap().to_str().unwrap();
                name.starts_with("work.")
            })
            .collect()
    }

    /// What is in `tmp/` and in the bucket of the tool, for a failure.
    fn left(&self) -> String {
        let bucket = Path::new(TOOL).parent().unwrap();
        let mut dirs = vec![self.root.join("home/cache/tmp"), self.root.join(bucket)];
        let mut text = String::new();
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = entry.path();
                let name = path.strip_prefix(&self.root).unwrap();
                writeln!(text, "{}", name.display()).unwrap();
                if path.is_dir() && name.components().count() < 8 {
                    dirs.push(path);
                }
            }
        }
        text
    }

    fn gc(&self, args: &[&str]) -> Value {
        let args = [&["--json", "gc"], args].concat();
        let output = self.run("demo", &args);
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|event| event["tools"].is_u64())
            .unwrap()
    }
}

/// Wait for the end of a process, but not for ever.
fn ended(child: Child) -> Output {
    let pid = child.id().to_string();
    let (send, recv) = std::sync::mpsc::channel();
    std::thread::spawn(move || send.send(child.wait_with_output()));
    recv.recv_timeout(Duration::from_secs(120))
        .unwrap_or_else(|_| {
            signal("-KILL", &pid);
            panic!("zan did not stop");
        })
        .unwrap()
}

fn until(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(60), "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap()
}

#[test]
fn the_tool_gets_the_environment_of_the_project() {
    let ws = Ws::new();
    // The environment of another project, which the build must not see.
    let mut command = ws.zan("demo/sub", &["tool", "run", "repl", "--", "-x", "a b"]);
    command
        .env("LEAN_PATH", "own")
        .env("LEAN_GITHASH", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"{}\n").unwrap();
    let output = ended(child);
    let root = ws.root.display();
    assert_eq!(
        text(&output.stdout),
        format!(
            "tool 1\narg: -x\narg: a b\ncwd: {root}/demo/sub\nsysroot: /sys\n\
             lean path: {root}/demo/./.lake/build/lib/lean:own\ngithash: none\nin: {{}}\n"
        ),
        "{output:?}"
    );
    assert_eq!(output.status.code(), Some(7));
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("Building repl v4.36.0 for leanprover/lean4:v4.36.0"),
        "{stderr}"
    );
    assert!(stderr.contains("out: lake build repl"), "{stderr}");
    assert!(stderr.ends_with("tool stderr\n"), "{stderr}");
    let log = fs::read_to_string(ws.root.join("log")).unwrap();
    assert_eq!(log, "build repl\npath: none\nenv\n");
    assert_eq!(ws.work(), [""; 0].map(PathBuf::from));

    // The marker has the commit, not the object of the tag.
    let marker = fs::read_to_string(ws.root.join(format!("{TOOL}.ok"))).unwrap();
    assert!(marker.contains(&ws.git(&["rev-parse", "HEAD"])), "{marker}");
}

#[test]
fn outside_a_project_the_tool_gets_the_default_toolchain() {
    let ws = Ws::new();
    let zanx = ws.root.join("zanx");
    common::place(Path::new(BIN), &zanx);
    let output = ws
        .command(&zanx, "empty", &["repl", "--version"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert_eq!(
        text(&output.stdout),
        format!(
            "tool 1\narg: --version\ncwd: {}/empty\nsysroot: {}\nlean path: none\ngithash: none\n",
            ws.root.display(),
            ws.toolchain().display()
        )
    );
    let log = fs::read_to_string(ws.root.join("log")).unwrap();
    assert_eq!(log, "build repl\npath: none\n");

    let output = ws
        .command(&zanx, "empty", &["+v4.36.0", "repl"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert_eq!(text(&output.stderr), "tool stderr\n");
}

#[test]
fn a_built_tool_stays_when_the_tag_moves() {
    let ws = Ws::new();
    ws.check("1");
    let old = ws.git(&["rev-parse", "HEAD"]);
    ws.commit("2");
    ws.git(&["tag", "-f", "v4.36.0"]);
    ws.check("1");
    assert_eq!(ws.builds(), 1);
    // A built tool needs no network, and it runs with `LAKE_SANDBOX`.
    let output = ws
        .zan("demo", &["--offline", "tool", "run", "repl"])
        .env("LAKE_SANDBOX", "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    // A commit is a version of its own.
    for (commit, number) in [(old, "1"), (ws.git(&["rev-parse", "HEAD"]), "2")] {
        let output = ws.run("demo", &["tool", "run", &format!("repl@{commit}")]);
        let first = format!("tool {number}\n");
        assert!(output.stdout.starts_with(first.as_bytes()), "{output:?}");
    }
    assert_eq!(ws.builds(), 3);
}

#[test]
fn a_missing_version_names_the_nearest_ones() {
    let ws = Ws::new();
    ws.git(&["tag", "v4.37.0"]);
    ws.git(&["tag", "v4.35.0"]);
    ws.git(&["tag", "-d", "v4.36.0"]);
    let output = ws.run("demo", &["--json", "tool", "run", "repl"]);
    assert_eq!(output.stdout, b"", "{output:?}");
    assert!(!output.status.success());
    let stderr = text(&output.stderr);
    for part in ["Z0404", "v4.35.0 and v4.37.0", "`zanx repl@v4.35.0`"] {
        assert!(stderr.contains(part), "{part}: {stderr}");
    }
    let output = ws.run("demo", &["tool", "run", "repl@main"]);
    assert!(text(&output.stderr).contains("Z0404"), "{output:?}");
    assert_eq!(ws.builds(), 0);

    // The user can choose another version.
    let output = ws.run("demo", &["tool", "run", "repl@v4.37.0"]);
    assert_eq!(output.status.code(), Some(7), "{output:?}");
}

#[test]
fn errors_go_to_stderr_and_nothing_is_built() {
    let ws = Ws::new();
    let zan = |args: &[&str], env: &[(&str, &str)]| {
        let output = ws
            .zan("demo", args)
            .envs(env.iter().copied())
            .output()
            .unwrap();
        assert_eq!(output.stdout, b"", "{output:?}");
        assert!(!output.status.success(), "{output:?}");
        text(&output.stderr).to_owned()
    };
    let run = ["--json", "tool", "run", "repl"];
    let stderr = zan(&["--json", "tool", "run", "other"], &[]);
    assert!(stderr.contains("zan knows `repl`"), "{stderr}");
    let stderr = zan(&run, &[("ZAN_OFFLINE", "1")]);
    assert!(stderr.contains("Z0101"), "{stderr}");
    let stderr = zan(&run, &[("LAKE_SANDBOX", "1")]);
    assert!(stderr.contains("Z0318"), "{stderr}");
    assert_eq!(ws.builds(), 0);

    ws.write("fail", "");
    let stderr = zan(&run, &[]);
    assert!(stderr.contains("Z0202"), "{stderr}");
    assert!(!ws.root.join(TOOL).exists());
    assert_eq!(ws.work(), [""; 0].map(PathBuf::from));
    fs::remove_file(ws.root.join("fail")).unwrap();

    ws.write("fail-env", "");
    let stderr = zan(&run, &[]);
    assert!(stderr.contains("`lake env` failed"), "{stderr}");
    fs::remove_file(ws.root.join("fail-env")).unwrap();
    ws.check("1");
    assert_eq!(ws.builds(), 2);
}

#[test]
fn two_runs_at_once_build_one_time() {
    let ws = Ws::new();
    let first = ws.start_held();
    let second = ws
        .zan("demo", &["tool", "run", "repl"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    fs::remove_file(ws.root.join("held")).unwrap();
    let second = ended(second);
    let first = ended(first);
    assert_eq!(first.status.code(), Some(7), "{first:?}");
    assert_eq!(second.status.code(), Some(7), "{second:?}");
    assert_eq!(ws.builds(), 1);
}

#[test]
fn ctrl_c_stops_the_build() {
    let ws = Ws::new();
    let child = ws.start_held();
    let lake = fs::read_to_string(ws.root.join("pid")).unwrap();
    signal("-INT", &child.id().to_string());
    assert_eq!(ended(child).status.code(), Some(130));
    assert!(!signal("-0", lake.trim()), "lake still runs");
    assert_eq!(ws.work(), [""; 0].map(PathBuf::from));
    assert!(!ws.root.join(TOOL).exists());
    ws.check("1");
}

/// Send a signal, and tell if the process was there.
fn signal(signal: &str, pid: &str) -> bool {
    Command::new("kill")
        .args([signal, pid])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// zan is killed, and its Lake goes on. The later build is in another
/// directory, and gc keeps the first one until Lake ends.
#[test]
fn a_lake_of_a_killed_zan_cannot_change_a_later_build() {
    let ws = Ws::new();
    let mut child = ws.start_held();
    child.kill().unwrap();
    ended(child);
    let old = ws.work();
    assert_eq!(old.len(), 1);
    ws.commit("2");
    ws.git(&["tag", "-f", "v4.36.0"]);
    ws.check("2");
    assert_eq!(ws.work(), old);
    ws.gc(&["--keep-days", "0", "--dry-run"]);
    ws.gc(&[]);
    assert_eq!(ws.work(), old);

    let _ = fs::remove_file(ws.root.join("ended"));
    fs::remove_file(ws.root.join("held")).unwrap();
    until("Lake ends", || ws.root.join("ended").exists());
    assert!(old[0].join("src/.lake/build/bin/repl").is_file());
    until("gc removes the directory", || {
        ws.gc(&[]);
        ws.work().is_empty()
    });
    ws.check("2");
    assert_eq!(ws.builds(), 2);
}

#[test]
fn a_kill_during_the_clone_leaves_nothing_to_run() {
    let ws = Ws::new();
    let git = Command::new("/bin/sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    fs::create_dir(ws.root.join("path")).unwrap();
    common::write_program(
        &ws.root.join("path/git"),
        &format!(
            "#!/bin/sh\ncase \" $* \" in *' WORD '*)\n  if mv '{0}/hold' '{0}/held' 2> /dev/null; then\n    \
             while [ -e '{0}/held' ]; do sleep 0.05; done\n  fi ;;\nesac\nexec '{1}' \"$@\"\n",
            ws.root.display(),
            text(&git.stdout).trim()
        )
        .replace("WORD", "fetch"),
    );
    let path = format!(
        "{}:{}",
        ws.root.join("path").display(),
        std::env::var("PATH").unwrap()
    );
    ws.write("hold", "");
    let mut child = ws
        .zan("demo", &["tool", "run", "repl"])
        .env("PATH", path)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    until("the fetch starts", || ws.root.join("held").exists());
    child.kill().unwrap();
    ended(child);
    assert!(!ws.root.join(TOOL).exists());
    assert_eq!(ws.builds(), 0);
    fs::remove_file(ws.root.join("held")).unwrap();
    ws.check("1");
}

/// Kill zan at many points between the end of Lake and the run of the tool.
#[test]
fn a_kill_near_the_rename_never_leaves_a_bad_tool() {
    let ws = Ws::new();
    let tool = ws.root.join(TOOL);
    let good = PROGRAM.replace("NUMBER", "1");
    let (mut before, mut after) = (0, 0);
    for round in 0..25 {
        let _ = fs::remove_file(ws.root.join("ended"));
        let mut child = ws
            .zan("demo", &["tool", "run", "repl"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        until("Lake ends", || ws.root.join("ended").exists());
        std::thread::sleep(Duration::from_millis(round * 4));
        child.kill().unwrap();
        ended(child);
        // The tool of another commit shows if zan runs an old program.
        if ws.root.join(format!("{TOOL}.ok")).exists() {
            after += 1;
            assert_eq!(fs::read_to_string(tool.join("repl")).unwrap(), good);
            ws.check("1");
        } else {
            before += 1;
        }
        // gc removes what is left and the tool, so each round builds.
        ws.gc(&["--keep-days", "0"]);
        let start = Instant::now();
        while !ws.work().is_empty() || tool.exists() {
            assert!(
                start.elapsed() < Duration::from_secs(60),
                "round {round}: gc leaves\n{}",
                ws.left()
            );
            ws.gc(&["--keep-days", "0"]);
        }
    }
    assert_eq!(before + after, 25);
    ws.check("1");
}

/// The states that a kill between two steps leaves: a program with no
/// marker, and a finished build that is not in the store.
#[test]
fn a_directory_with_no_marker_never_runs() {
    let ws = Ws::new();
    fs::create_dir_all(ws.root.join(TOOL)).unwrap();
    let bad = ws.root.join(TOOL).join("repl");
    common::write_program(&bad, "#!/bin/sh\necho bad\n");
    let work = ws.root.join("home/cache/tmp/work.tool-repl-1-1-1");
    fs::create_dir_all(work.join("src/.lake/build/bin")).unwrap();
    fs::write(work.join(".lock"), "").unwrap();
    common::write_program(
        &work.join("src/.lake/build/bin/repl"),
        "#!/bin/sh\necho bad\n",
    );
    ws.check("1");
    ws.check("1");
    assert_eq!(ws.builds(), 1);
    ws.gc(&[]);
    assert!(!work.exists());
    ws.check("1");
    assert_eq!(ws.builds(), 1);
}

/// gc removes a tool directory with no marker at once, for each point where
/// a build can stop.
#[test]
fn gc_removes_a_directory_with_no_marker() {
    let ws = Ws::new();
    let tool = ws.root.join(TOOL);
    // Make the store.
    ws.check("1");
    assert_eq!(ws.gc(&["--keep-days", "0"])["tools"], 1);
    for mode in [None, Some(0o755), Some(0o555)] {
        fs::create_dir_all(&tool).unwrap();
        if let Some(mode) = mode {
            fs::write(tool.join("repl"), "x").unwrap();
            fs::set_permissions(tool.join("repl"), fs::Permissions::from_mode(mode)).unwrap();
        }
        assert_eq!(ws.gc(&[])["tools"], 1);
        assert!(!tool.exists(), "{mode:?}: {}", ws.left());
    }
}

#[test]
fn gc_keeps_a_tool_in_use_and_a_new_one() {
    let ws = Ws::new();
    ws.check("1");
    let gc = ws.gc(&[]);
    assert_eq!(
        (&gc["tools"], &gc["tools_kept_unused"]),
        (&0.into(), &1.into())
    );

    // The tool waits for its input, and holds the lock with no zan.
    let mut child = ws
        .zan("demo", &["tool", "run", "repl"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut first = [0; 7];
    std::io::Read::read_exact(child.stdout.as_mut().unwrap(), &mut first).unwrap();
    assert_eq!(&first, b"tool 1\n");
    let gc = ws.gc(&["--keep-days", "0"]);
    assert_eq!((&gc["tools"], &gc["tools_busy"]), (&0.into(), &1.into()));
    let output = ws.run("demo", &["cache", "clean"]);
    assert!(output.status.success(), "{output:?}");
    assert!(ws.root.join(TOOL).join("repl").is_file());
    drop(child.stdin.take());
    assert_eq!(ended(child).status.code(), Some(7));

    let gc = ws.gc(&["--keep-days", "0", "--dry-run"]);
    assert_eq!(gc["tools"], 1);
    assert!(ws.root.join(TOOL).join("repl").is_file());
    let gc = ws.gc(&["--keep-days", "0"]);
    assert_eq!(gc["tools"], 1);
    assert!(!ws.root.join(TOOL).exists());
}

#[test]
fn gc_removes_the_tools_of_a_removed_toolchain() {
    let ws = Ws::new();
    ws.check("1");
    fs::remove_dir_all(ws.toolchain()).unwrap();
    let gc = ws.gc(&[]);
    assert_eq!(gc["tools"], 1);
    assert!(!ws.root.join(TOOL).exists());
}
