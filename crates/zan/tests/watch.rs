//! `zan watch` with no real Lean. The project `demo` has one module, and
//! the Lake of its toolchain is a script. For `lake build`, the script
//! writes a line to a log, and some tests make it wait with a child
//! process, as Lake waits for `lean`. For the other commands, it answers
//! `lake translate-config` as in the tests of `zan plan`.

#![cfg(unix)]

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

mod common;

const BIN: &str = env!("CARGO_BIN_EXE_zan");

const LAKEFILE: &str = "name = \"demo\"\n\n[[lean_lib]]\nname = \"Demo\"\n";

/// The longest time that a test waits for a step.
const LIMIT: Duration = Duration::from_secs(60);

struct Ws {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Ws {
    /// The project `demo` and an installed v4.36.0 whose Lake runs
    /// `build` as the shell code `build` says.
    fn new(build: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let ws = Self { _tmp: tmp, root };
        ws.write("demo/lakefile.toml", LAKEFILE);
        ws.write("demo/lean-toolchain", "leanprover/lean4:v4.36.0\n");
        ws.write("demo/Demo.lean", "def hello := 1\n");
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
        common::write_program(&toolchain.join("bin/lean"), "#!/bin/sh\nexit 1\n");
        let lake = format!(
            "#!/bin/sh\nif [ \"$1\" = build ]; then\necho \"$*\" >> '{log}'\n{build}\nexit 0\nfi\nfor out; do :; done\ncp '{config}' \"$out\"\n",
            log = ws.log().display(),
            config = ws.root.join("config.toml").display()
        );
        common::write_program(&toolchain.join("bin/lake"), &lake);
        ws
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn log(&self) -> PathBuf {
        self.root.join("build.log")
    }

    /// The number of runs of `lake build`.
    fn builds(&self) -> usize {
        fs::read_to_string(self.log()).map_or(0, |text| text.lines().count())
    }

    fn command(&self, args: &[&str]) -> Command {
        let home = self.root.join("home");
        let mut command = Command::new(BIN);
        command
            .args(args)
            .current_dir(self.root.join("demo"))
            .env_remove("ZAN_JSON")
            .env_remove("ZAN_COLOR")
            .env_remove("ZAN_OFFLINE")
            .env_remove("ZAN_TOOLCHAIN")
            .env_remove("ZAN_ALLOW_BUILD")
            .env_remove("ELAN_TOOLCHAIN")
            .env_remove("LAKE_CACHE_DIR")
            .env_remove("LAKE_ARTIFACT_CACHE")
            .env_remove("LEAN_GITHASH")
            .env_remove("ZAN_TRACE_INDEX")
            .env("NO_COLOR", "1")
            .env("LC_ALL", "C.UTF-8")
            .env("HOME", &home)
            .env("ZAN_HOME", home.join("data"))
            .env("ZAN_CACHE_DIR", home.join("cache"))
            .env("ZAN_CONFIG_DIR", home.join("config"))
            .env("ELAN_HOME", home.join("elan"));
        command
    }

    /// Start `zan watch Demo`. Its stderr goes to `name.err`.
    fn watch(&self, name: &str) -> Watch {
        self.watch_with(name, &["watch", "Demo"])
    }

    /// Start zan with `args`. Its stderr goes to `name.err`.
    fn watch_with(&self, name: &str, args: &[&str]) -> Watch {
        use std::os::unix::process::CommandExt as _;
        let err = self.root.join(format!("{name}.err"));
        let mut command = self.command(args);
        // A test harness can start the test with SIGINT ignored, and zan
        // keeps an ignored signal ignored.
        #[allow(unsafe_code, reason = "libc has no safe wrapper for signal")]
        // SAFETY: `signal` is safe between fork and exec.
        unsafe {
            command.pre_exec(|| {
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                Ok(())
            });
        }
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(&err).unwrap())
            .spawn()
            .unwrap();
        Watch { child, err }
    }
}

struct Watch {
    child: Child,
    err: PathBuf,
}

impl Watch {
    fn stderr(&self) -> String {
        fs::read_to_string(&self.err).unwrap_or_default()
    }

    /// Send `signal` to zan and wait for it to exit.
    fn stop(&mut self, signal: &str) -> ExitStatus {
        let pid = self.child.id().to_string();
        let sent = Command::new("kill").args([signal, &pid]).status().unwrap();
        assert!(sent.success());
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(start.elapsed() < LIMIT, "zan did not stop");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Wait until `ready` is true. Stop the test if zan exits first.
fn until(watch: &mut Watch, what: &str, ready: impl Fn(&Watch) -> bool) {
    let start = Instant::now();
    while !ready(watch) {
        if let Some(status) = watch.child.try_wait().unwrap() {
            panic!("zan stopped with {status}: {}", watch.stderr());
        }
        assert!(start.elapsed() < LIMIT, "{what}: {}", watch.stderr());
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether the process `pid` is gone. A zombie counts as gone: it runs
/// no code, and its new parent collects it soon.
fn gone(pid: &str) -> bool {
    let ps = Command::new("ps")
        .args(["-o", "stat=", "-p", pid])
        .output()
        .unwrap();
    let stat = String::from_utf8_lossy(&ps.stdout).trim().to_owned();
    stat.is_empty() || stat.starts_with('Z')
}

/// Wait until the processes in the files `pids` are gone.
fn all_gone(pids: &[&Path]) {
    for file in pids {
        let pid = fs::read_to_string(file).unwrap();
        let pid = pid.trim();
        let start = Instant::now();
        while !gone(pid) {
            assert!(start.elapsed() < LIMIT, "process {pid} is still there");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// The shell code of a `lake build` that starts a `lean` that runs for a
/// long time, and waits for it. Run `n` writes the pid of Lake to
/// `dir/lake.n` and the pid of `lean` to `dir/lean.n`.
fn long_build(dir: &Path) -> String {
    let dir = dir.display();
    format!(
        "n=$(cat '{dir}/n' 2>/dev/null || echo 0)
n=$((n + 1))
echo $n > '{dir}/n'
sh -c \"echo \\$\\$ > '{dir}/lean.$n.tmp' && mv '{dir}/lean.$n.tmp' '{dir}/lean.$n' && exec sleep 300\" &
echo $$ > '{dir}'/lake.$n.tmp && mv '{dir}'/lake.$n.tmp '{dir}'/lake.$n
wait"
    )
}

/// The shell code of a `lake build` that waits in its first run until
/// the file `dir/go` exists. Before the wait, it makes `dir/started`.
/// Later runs end at once.
fn first_build_waits(dir: &Path) -> String {
    let dir = dir.display();
    format!(
        "n=$(cat '{dir}/n' 2>/dev/null || echo 0)
n=$((n + 1))
echo $n > '{dir}/n'
if [ $n = 1 ]; then
touch '{dir}/started'
while [ ! -e '{dir}/go' ]; do sleep 0.05; done
fi"
    )
}

// The first round builds. A change of a module builds again. Changes in
// `.lake` and in a file that is not an input do not. Ctrl-C stops zan
// with exit code 0.
#[test]
fn a_change_of_a_module_builds_again() {
    let ws = Ws::new("");
    let mut watch = ws.watch("watch");
    until(&mut watch, "the first build", |_| ws.builds() == 1);
    until(&mut watch, "the end of the first build", |w| {
        w.stderr().contains("Build finished in")
    });

    ws.write("demo/Demo.lean", "def hello := 2\n");
    until(&mut watch, "the second build", |_| ws.builds() == 2);
    until(&mut watch, "the end of the second build", |w| {
        w.stderr().matches("Build finished in").count() == 2
    });

    ws.write("demo/.lake/build/lib/lean/Demo.olean", "olean");
    ws.write("demo/README.md", "demo\n");
    ws.write("demo/build/Old.lean", "\n");
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(ws.builds(), 2, "{}", watch.stderr());

    let status = watch.stop("-INT");
    let stderr = watch.stderr();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert!(
        stderr.starts_with("Watching for changes (preview). Press Ctrl-C to stop.\n"),
        "{stderr}"
    );
    assert!(stderr.contains("] Demo.lean changed\n"), "{stderr}");
    assert_eq!(
        fs::read_to_string(ws.log()).unwrap(),
        "build Demo\nbuild Demo\n"
    );
}

// A change while Lake runs stops Lake and the processes that it started,
// and starts a new round. SIGTERM stops zan and the running Lake, and zan
// exits with 0.
#[test]
fn a_change_stops_the_running_build() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = fs::canonicalize(tmp.path()).unwrap();
    let ws = Ws::new(&long_build(&dir));
    let mut watch = ws.watch("watch");
    until(&mut watch, "the first build", |_| {
        dir.join("lake.1").exists() && dir.join("lean.1").exists()
    });

    ws.write("demo/Demo.lean", "def hello := 2\n");
    until(&mut watch, "the second build", |_| {
        dir.join("lake.2").exists() && dir.join("lean.2").exists()
    });
    all_gone(&[&dir.join("lake.1"), &dir.join("lean.1")]);
    assert!(
        watch
            .stderr()
            .contains("] Demo.lean changed. zan stopped the build.\n"),
        "{}",
        watch.stderr()
    );

    let status = watch.stop("-TERM");
    assert_eq!(status.code(), Some(0), "{}", watch.stderr());
    all_gone(&[&dir.join("lake.2"), &dir.join("lean.2")]);
    assert_eq!(ws.builds(), 2);
}

// Ctrl-C while Lake runs stops Lake and its `lean`, and zan exits with 0.
#[test]
fn ctrl_c_stops_lake_and_its_children() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = fs::canonicalize(tmp.path()).unwrap();
    let ws = Ws::new(&long_build(&dir));
    let mut watch = ws.watch("watch");
    until(&mut watch, "the build", |_| {
        dir.join("lake.1").exists() && dir.join("lean.1").exists()
    });
    let status = watch.stop("-INT");
    assert_eq!(status.code(), Some(0), "{}", watch.stderr());
    all_gone(&[&dir.join("lake.1"), &dir.join("lean.1")]);
}

// A change that comes just before Lake ends gives a new round. zan gets
// the event while Lake runs. Lake then ends before the debounce time, and
// zan must still look at the files when the time comes.
#[test]
fn a_change_just_before_the_end_of_lake_builds_again() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = fs::canonicalize(tmp.path()).unwrap();
    let ws = Ws::new(&first_build_waits(&dir));
    // Lake must end in the debounce time also on a slow machine.
    let mut watch = ws.watch_with("watch", &["watch", "--debounce", "5000", "Demo"]);
    until(&mut watch, "the first build", |_| {
        dir.join("started").exists()
    });

    ws.write("demo/Demo.lean", "def hello := 2\n");
    std::thread::sleep(Duration::from_millis(500));
    fs::write(dir.join("go"), "").unwrap();
    until(&mut watch, "the second build", |_| ws.builds() == 2);
    until(&mut watch, "the end of the second build", |w| {
        w.stderr().matches("Build finished in").count() == 2
    });

    let status = watch.stop("-INT");
    let stderr = watch.stderr();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("] Demo.lean changed\n"), "{stderr}");
    assert!(!stderr.contains("zan stopped the build"), "{stderr}");
}

// One `zan watch` runs in a project at a time. The second one stops at
// once and names the first.
#[test]
fn a_second_watch_stops_at_the_lock() {
    let ws = Ws::new("");
    let mut watch = ws.watch("watch");
    until(&mut watch, "the first build", |_| ws.builds() == 1);
    let out = ws.command(&["watch", "Demo"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    let pid = watch.child.id();
    assert!(
        stderr.contains(&format!("another `zan watch` (process {pid}) runs in")),
        "{stderr}"
    );
    assert_eq!(ws.builds(), 1);
    assert_eq!(watch.stop("-INT").code(), Some(0));
}
