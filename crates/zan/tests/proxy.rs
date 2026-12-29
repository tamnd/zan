//! The proxies, with toolchains whose programs are shell scripts. No test
//! uses the network.

#![cfg(unix)]

use std::ffi::OsStr;
use std::fs;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, SystemTime};

mod common;

const BIN: &str = env!("CARGO_BIN_EXE_zan");

/// A script that writes its arguments and its environment.
const SCRIPT: &str = r#"#!/bin/sh
for arg in "$@"; do printf 'arg:%s\n' "$arg"; done
printf 'ELAN_TOOLCHAIN=%s\n' "$ELAN_TOOLCHAIN"
printf 'ZAN_TOOLCHAIN=%s\n' "$ZAN_TOOLCHAIN"
printf 'LEAN_RECURSION_COUNT=%s\n' "$LEAN_RECURSION_COUNT"
printf 'PATH=%s\n' "$PATH"
printf 'LAKE_CACHE_DIR=%s\n' "${LAKE_CACHE_DIR-unset}"
printf 'ELAN=%s\n' "${ELAN-unset}"
printf 'LAKE=%s\n' "${LAKE-unset}"
if [ -n "$SIGNAL" ]; then kill -"$SIGNAL" $$; fi
exit "${EXIT:-0}"
"#;

struct Home {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Home {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        // The cache files of a small Mathlib, which `CLONING_LAKE` copies.
        zan_cache_mathlib::key::sample::write(&root.join("cache-key"), 5).unwrap();
        Self { _tmp: tmp, root }
    }

    fn dir(&self, rel: &str) -> PathBuf {
        let dir = self.root.join(rel);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn file(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    /// Write the program `text` at `rel`. See the `common` module for why
    /// the test process must not write it itself.
    fn program_file(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        common::write_program(&path, text);
        path
    }

    fn script(&self, rel: &str) -> PathBuf {
        self.program_file(rel, SCRIPT)
    }

    /// Make an installed toolchain of zan whose `lean` is the script.
    fn installed(&self, release: &str) -> PathBuf {
        let dir = format!("cache/toolchains-v1/leanprover--lean4---{release}");
        self.script(&format!("{dir}/bin/lean"));
        self.root.join(dir)
    }

    /// Make an installed toolchain whose `program` is the shell script
    /// `body`.
    fn program(&self, release: &str, program: &str, body: &str) {
        self.installed(release);
        let dir = format!("cache/toolchains-v1/leanprover--lean4---{release}");
        self.program_file(
            &format!("{dir}/bin/{program}"),
            &format!("#!/bin/sh\n{body}"),
        );
    }

    /// Put zan in `dir` with the name `name`.
    fn proxy(&self, dir: &str, name: &str) -> PathBuf {
        let path = self.dir(dir).join(name);
        common::place(Path::new(BIN), &path);
        path
    }

    fn command(&self, program: &Path, cwd: &Path, path: &[&Path]) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(cwd)
            .env_remove("ZAN_JSON")
            .env_remove("ZAN_COLOR")
            .env_remove("ZAN_OFFLINE")
            .env_remove("ZAN_NATIVE_TLS")
            .env_remove("ZAN_CA_BUNDLE")
            .env_remove("SSL_CERT_FILE")
            .env_remove("ZAN_TOOLCHAIN")
            .env_remove("ELAN_TOOLCHAIN")
            .env_remove("LEAN_RECURSION_COUNT")
            .env_remove("ELAN_NO_OVERRIDE_NOTICE")
            .env_remove("ZAN_NO_OVERRIDE_NOTICE")
            .env_remove("LAKE_CACHE_DIR")
            .env_remove("LAKE")
            .env_remove("ELAN")
            .env_remove("XDG_CACHE_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env("HOME", self.root.join("home"))
            .env("NO_COLOR", "1")
            .env("ZAN_HOME", self.root.join("data"))
            .env("ZAN_CACHE_DIR", self.root.join("cache"))
            .env("ZAN_LEANTAR", "toolchain")
            .env("ZAN_CONFIG_DIR", self.root.join("config"))
            .env("ELAN_HOME", self.root.join("elan"))
            .env("ZAN_TEST_CACHE_KEY", self.root.join("cache-key"))
            .env(
                "PATH",
                std::env::join_paths(
                    path.iter()
                        .copied()
                        .chain([Path::new("/usr/bin"), Path::new("/bin")]),
                )
                .unwrap(),
            );
        command
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn ok(out: &Output) -> String {
    assert!(
        out.status.success(),
        "status: {:?}\nstdout: {}\nstderr: {}",
        out.status,
        text(&out.stdout),
        text(&out.stderr)
    );
    text(&out.stdout)
}

fn line<'a>(stdout: &'a str, key: &str) -> &'a str {
    stdout
        .lines()
        .find_map(|line| line.strip_prefix(key))
        .unwrap_or_else(|| panic!("no {key} in {stdout}"))
}

#[test]
fn the_program_gets_the_arguments_and_the_environment() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "leanprover/lean4:v4.37.1\n");
    let toolchain = home.installed("v4.37.1");
    let lean = home.proxy("bin", "lean");
    let bin = lean.parent().unwrap();

    let out = home
        .command(&lean, &project, &[bin])
        .args([
            OsStr::new("a b"),
            OsStr::new("--run"),
            OsStr::new(""),
            OsStr::from_bytes(b"x\xffy"),
        ])
        .output()
        .unwrap();
    ok(&out);
    assert!(out.stderr.is_empty(), "{}", text(&out.stderr));
    let mut want = b"arg:a b\narg:--run\narg:\narg:x\xffy\n".to_vec();
    want.extend_from_slice(b"ELAN_TOOLCHAIN=leanprover/lean4:v4.37.1\n");
    assert!(out.stdout.starts_with(&want), "{}", text(&out.stdout));
    let stdout = text(&out.stdout);
    assert_eq!(line(&stdout, "ZAN_TOOLCHAIN="), "leanprover/lean4:v4.37.1");
    assert_eq!(line(&stdout, "LEAN_RECURSION_COUNT="), "1");
    // The proxies come first on `PATH`, as with elan, and then the
    // toolchain.
    let path = line(&stdout, "PATH=");
    let first: Vec<&str> = path.split(':').take(2).collect();
    let want = [bin.to_path_buf(), toolchain.join("bin")];
    assert_eq!(
        first,
        want.iter().map(|d| d.to_str().unwrap()).collect::<Vec<_>>(),
        "{path}"
    );
}

#[test]
fn the_exit_status_passes_through() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.37.1\n");
    home.installed("v4.37.1");
    let lean = home.proxy("bin", "lean");
    let bin = lean.parent().unwrap();

    let out = home
        .command(&lean, &project, &[bin])
        .env("EXIT", "42")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(42));

    let out = home
        .command(&lean, &project, &[bin])
        .env("SIGNAL", "SEGV")
        .output()
        .unwrap();
    assert_eq!(out.status.signal(), Some(11), "{:?}", out.status);
}

#[test]
fn a_plus_argument_selects_the_toolchain() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.37.1\n");
    home.installed("v4.37.1");
    home.installed("v4.36.0");
    let lean = home.proxy("bin", "lean");
    let bin = lean.parent().unwrap();

    let out = home
        .command(&lean, &project, &[bin])
        .args(["+v4.36.0", "x"])
        .output()
        .unwrap();
    let stdout = ok(&out);
    assert!(
        stdout.starts_with("arg:x\nELAN_TOOLCHAIN=leanprover/lean4:v4.36.0\n"),
        "{stdout}"
    );

    // As in elan, an empty `+` names the current directory.
    let out = home
        .command(&lean, &project, &[bin])
        .args(["+", "x"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).starts_with("error[Z0501]: "),
        "{}",
        text(&out.stderr)
    );
    let stage = home.dir("stage");
    home.script("stage/bin/lean");
    let out = home
        .command(&lean, &stage, &[bin])
        .args(["+", "x"])
        .output()
        .unwrap();
    // elan gives the path as it reads it: `.` joined with the empty name.
    let stdout = ok(&out);
    assert!(stdout.starts_with("arg:x\nELAN_TOOLCHAIN=./\n"), "{stdout}");
}

#[test]
fn an_override_prints_the_notes_of_elan() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.37.1\n");
    home.installed("v4.36.0");
    home.installed("v4.37.1");
    let lean = home.proxy("bin", "lean");
    let bin = lean.parent().unwrap();
    home.file(
        "config/overrides.toml",
        &format!(
            "[overrides]\n\"{}\" = \"leanprover/lean4:v4.36.0\"\n",
            project.display()
        ),
    );

    let out = home.command(&lean, &project, &[bin]).output().unwrap();
    let stdout = ok(&out);
    assert!(
        stdout.contains("ELAN_TOOLCHAIN=leanprover/lean4:v4.36.0\n"),
        "{stdout}"
    );
    let dir = project.display();
    assert_eq!(
        text(&out.stderr),
        format!(
            "note: using toolchain 'leanprover/lean4:v4.36.0' from override set on '{dir}'\n\
             note: to remove: zan toolchain pin --override --unset --path '{dir}' | to suppress: ELAN_NO_OVERRIDE_NOTICE=1\n"
        )
    );

    let out = home
        .command(&lean, &project, &[bin])
        .env("ELAN_NO_OVERRIDE_NOTICE", "1")
        .output()
        .unwrap();
    ok(&out);
    assert!(out.stderr.is_empty(), "{}", text(&out.stderr));

    // The override of elan names the command of elan.
    fs::remove_file(home.root.join("config/overrides.toml")).unwrap();
    home.file(
        "elan/settings.toml",
        &format!(
            "version = \"12\"\n\n[overrides]\n\"{}\" = \"leanprover/lean4:v4.36.0\"\n",
            project.display()
        ),
    );
    let out = home.command(&lean, &project, &[bin]).output().unwrap();
    ok(&out);
    assert!(
        text(&out.stderr).contains(&format!(
            "note: to remove: elan override unset --path '{dir}' |"
        )),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn a_missing_program_comes_from_path() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.37.1\n");
    home.installed("v4.37.1");
    let tool = home.proxy("bin", "leanfoo");
    let bin = tool.parent().unwrap();

    // Only the proxy has the name: the proxy does not run itself.
    let out = home.command(&tool, &project, &[bin]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = text(&out.stderr);
    assert!(
        stderr.starts_with("error[Z0501]: `leanprover/lean4:v4.37.1` has no program `leanfoo`"),
        "{stderr}"
    );

    let other = home.script("other/leanfoo");
    let out = home
        .command(&tool, &project, &[bin, other.parent().unwrap()])
        .arg("x")
        .output()
        .unwrap();
    let stdout = ok(&out);
    assert!(
        stdout.starts_with("arg:x\nELAN_TOOLCHAIN=leanprover/lean4:v4.37.1\n"),
        "{stdout}"
    );
    assert_eq!(line(&stdout, "LEAN_RECURSION_COUNT="), "1");
}

#[test]
fn proxies_that_call_each_other_stop() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.37.1\n");
    home.installed("v4.37.1");
    let first = home.proxy("bin", "leanfoo");
    let second = home.proxy("bin2", "leanfoo");
    let out = home
        .command(
            &first,
            &project,
            &[first.parent().unwrap(), second.parent().unwrap()],
        )
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = text(&out.stderr);
    assert!(stderr.starts_with("error[Z0501]: "), "{stderr}");
    assert!(stderr.contains("`LEAN_RECURSION_COUNT` is 5"), "{stderr}");
}

#[test]
fn a_toolchain_that_is_not_installed_is_installed() {
    let home = Home::new();
    let project = home.dir("p");
    let file = home.file("p/lean-toolchain", "v4.36.0\n");
    let lean = home.proxy("bin", "lean");
    let bin = lean.parent().unwrap();
    let out = home
        .command(&lean, &project, &[bin])
        // Nothing listens on port 9, so the install fails.
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = text(&out.stderr);
    assert!(
        stderr.starts_with(&format!(
            "note: installing leanprover/lean4:v4.36.0, from {}\n",
            file.display()
        )),
        "{stderr}"
    );
    assert_eq!(errors(&stderr), 1, "{stderr}");

    // Offline, zan does not say that it installs something.
    let out = home
        .command(&lean, &project, &[bin])
        .env("ZAN_OFFLINE", "1")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = text(&out.stderr);
    assert!(stderr.starts_with("error[Z0101]: "), "{stderr}");
}

#[test]
fn the_proxy_reads_the_flags_and_the_cert_file() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.36.0\n");
    let lean = home.proxy("bin", "lean");
    let bin = lean.parent().unwrap();
    let missing = home.root.join("missing.pem");
    let out = home
        .command(&lean, &project, &[bin])
        .env("ZAN_CA_BUNDLE", &missing)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = text(&out.stderr);
    assert!(stderr.contains(&missing.display().to_string()), "{stderr}");

    let out = home
        .command(&lean, &project, &[bin])
        .env("ZAN_NATIVE_TLS", "on")
        .env("ZAN_CA_BUNDLE", &missing)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));

    for value in ["TRUE", "yes"] {
        let out = home
            .command(&lean, &project, &[bin])
            .env("ZAN_OFFLINE", value)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(text(&out.stderr).contains("Z0101"), "{}", text(&out.stderr));
    }
}

// The output of `lean` and `lake` stays as it is, so the proxies do not
// warn about the variables of options that have no effect.
#[test]
fn the_proxies_do_not_warn_about_variables_with_no_effect() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.36.0\n");
    home.program("v4.36.0", "lake", "echo built\n");
    for name in ["lean", "lake"] {
        let program = home.proxy("bin", name);
        let out = home
            .command(&program, &project, &[program.parent().unwrap()])
            .args(["build"])
            .env("ZAN_MEM", "many")
            .env("ZAN_REFRESH", "1")
            .env("ZAN_PREVIEW", "1")
            .env("ZAN_CONFIG_FILE", "zan.toml")
            .output()
            .unwrap();
        assert!(!ok(&out).is_empty(), "{name}");
        assert_eq!(text(&out.stderr), "", "{name}");
    }
}

// A hook of a package can start `lean` from `PATH`: the post-update hook
// of Mathlib v4.30.0 runs `lean --print-prefix` to find `leantar`. With no
// `lean` on `PATH`, the program still gets the `lean` of its toolchain.
#[test]
fn lake_finds_the_lean_of_its_toolchain_with_no_lean_on_path() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lakefile.toml", "name = \"p\"\n");
    home.file("p/lean-toolchain", "v4.37.1\n");
    // `program` writes the default `lean` again, so `lean` comes last.
    home.program("v4.37.1", "lake", "exec lean --print-prefix\n");
    home.program(
        "v4.37.1",
        "lean",
        "[ \"$1\" = --print-prefix ] && cd \"$(dirname \"$0\")/..\" && echo \"prefix:$(pwd)\"\n",
    );
    let dir = home
        .root
        .join("cache/toolchains-v1/leanprover--lean4---v4.37.1");
    let want = format!("prefix:{}\n", dir.display());

    // The `lake` proxy, in a directory with no `lean` proxy.
    let lake = home.proxy("bin", "lake");
    let out = home
        .command(&lake, &project, &[lake.parent().unwrap()])
        .arg("build")
        .output()
        .unwrap();
    assert_eq!(ok(&out), want);

    // `zan build`, with no proxy on `PATH`. zan puts the output of Lake on
    // stderr.
    let out = home
        .command(Path::new(BIN), &project, &[])
        .arg("build")
        .output()
        .unwrap();
    ok(&out);
    assert!(text(&out.stderr).contains(&want), "{}", text(&out.stderr));
}

/// The arguments of `zan build`, its environment and the value of
/// `LEAN_NUM_THREADS` that Lake sees.
type JobsCase<'a> = (&'a [&'a str], &'a [(&'a str, &'a str)], &'a str);

/// Lake has no option for the number of jobs. `zan build -j N` gives N to
/// Lake as `LEAN_NUM_THREADS`, the size of the task pool of Lake. Without
/// `-j`, zan does not touch the variable.
#[test]
fn zan_build_gives_jobs_to_lake_as_lean_num_threads() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lakefile.toml", "name = \"p\"\n");
    home.file("p/lean-toolchain", "v4.37.1\n");
    home.program(
        "v4.37.1",
        "lake",
        "echo \"lake $* threads=${LEAN_NUM_THREADS-unset}\"\n",
    );
    let build = |args: &[&str], env: &[(&str, &str)]| {
        let mut command = home.command(Path::new(BIN), &project, &[]);
        command
            .arg("build")
            .args(args)
            .env_remove("LEAN_NUM_THREADS");
        for (k, v) in env {
            command.env(k, v);
        }
        let out = command.output().unwrap();
        ok(&out);
        text(&out.stderr)
    };
    for engine in ["", "auto", "native"] {
        let err = build(&["-j", "2"], &[("ZAN_BUILD_ENGINE", engine)]);
        assert!(err.contains("lake build threads=2"), "{engine}: {err}");
        // The fake toolchain has no `Init.olean`, so the engine cannot plan
        // and Lake builds. zan says nothing about `-j`.
        assert!(!err.contains("-j"), "{engine}: {err}");
    }
    let cases: [JobsCase<'_>; 4] = [
        (&[], &[], "unset"),
        (&[], &[("LEAN_NUM_THREADS", "7")], "7"),
        (&["-j", "2"], &[("LEAN_NUM_THREADS", "7")], "2"),
        (&[], &[("ZAN_JOBS", "3")], "3"),
    ];
    for (args, env, want) in cases {
        let err = build(args, env);
        assert!(
            err.contains(&format!("lake build threads={want}")),
            "{args:?} {env:?}: {err}"
        );
    }
    // Lake has no limit for the memory, and zan says so.
    let err = build(&["--mem", "50%"], &[]);
    assert!(err.contains("note: Lake does the build"), "{err}");
    // The option is stronger than the variable.
    let native = [("ZAN_BUILD_ENGINE", "native")];
    let note = "not the engine of zan";
    assert!(build(&[], &native).contains(note));
    assert!(build(&["--engine", "native"], &[]).contains(note));
    assert!(!build(&["--engine", "lake"], &native).contains(note));
    // With `auto`, it is normal that Lake does some builds.
    assert!(!build(&["--engine", "auto"], &native).contains(note));
    assert!(build(&["--engine", "auto", "-v"], &[]).contains(note));
    build(&["--engine", "auto", "--verify-with-lake"], &[]);
    // There is no build with no job.
    let out = home
        .command(Path::new(BIN), &project, &[])
        .args(["build", "-j", "0"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
    // Lake cannot check its own build.
    let out = home
        .command(Path::new(BIN), &project, &[])
        .args(["build", "--verify-with-lake"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
}

// A hook that runs `lean +v4.36.0` gets that toolchain through the `lean`
// proxy, as with elan. The `lean` of the toolchain of Lake does not know
// `+`.
#[test]
fn lake_gets_the_toolchain_that_it_names_with_a_plus() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lakefile.toml", "name = \"p\"\n");
    home.file("p/lean-toolchain", "v4.37.1\n");
    home.program("v4.37.1", "lake", "exec lean +v4.36.0 --version\n");
    home.program("v4.36.0", "lean", "echo \"v4.36.0 $*\"\n");
    let lake = home.proxy("bin", "lake");
    home.proxy("bin", "lean");

    let out = home
        .command(&lake, &project, &[lake.parent().unwrap()])
        .arg("build")
        .output()
        .unwrap();
    assert_eq!(ok(&out), "v4.36.0 --version\n");
}

/// `ZAN_LOCKED` and `ZAN_FROZEN` are for the commands of zan. The user can
/// have them in the shell, and `lake` must work as it does with elan.
#[test]
fn the_proxies_do_not_use_zan_locked_and_zan_frozen() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lakefile.toml", "name = \"p\"\n");
    home.file("p/lean-toolchain", "v4.36.0\n");
    let manifest = home.file("p/lake-manifest.json", "old\n");
    home.program("v4.36.0", "lean", "echo \"$*\"\n");
    home.program(
        "v4.36.0",
        "lake",
        "if [ \"$1\" = update ]; then echo new > lake-manifest.json; fi\necho \"$*\"\n",
    );
    let lean = home.proxy("bin", "lean");
    let lake = home.proxy("bin", "lake");
    for (program, arg) in [(&lean, "A.lean"), (&lake, "build"), (&lake, "update")] {
        let out = home
            .command(program, &project, &[program.parent().unwrap()])
            .arg(arg)
            .env("ZAN_LOCKED", "1")
            .env("ZAN_FROZEN", "1")
            .output()
            .unwrap();
        assert!(ok(&out).contains(arg), "{arg}");
        assert_eq!(text(&out.stderr), "", "{arg}");
    }
    assert_eq!(fs::read_to_string(manifest).unwrap(), "new\n");
}

#[test]
fn no_toolchain_is_an_error() {
    let home = Home::new();
    let project = home.dir("p");
    let lean = home.proxy("bin", "lean");
    let out = home
        .command(&lean, &project, &[lean.parent().unwrap()])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).starts_with("error[Z0310]: "),
        "{}",
        text(&out.stderr)
    );
}

/// Make a toolchain of elan whose `lean` is the script.
fn elan_toolchain(home: &Home, dir_name: &str) -> PathBuf {
    home.script(&format!("elan/toolchains/{dir_name}/bin/lean"));
    home.root.join("elan/toolchains").join(dir_name)
}

#[test]
fn offline_a_channel_is_the_newest_installed_toolchain() {
    let home = Home::new();
    elan_toolchain(&home, "leanprover--lean4---v4.9.0");
    let newest = elan_toolchain(&home, "leanprover--lean4---v4.10.0");
    elan_toolchain(&home, "leanprover--lean4---v4.11.0-rc1");
    let project = home.dir("p");
    home.file("p/lean-toolchain", "leanprover/lean4:stable\n");
    let lean = home.proxy("bin", "lean");
    let out = home
        .command(&lean, &project, &[lean.parent().unwrap()])
        .env("ZAN_OFFLINE", "1")
        .output()
        .unwrap();
    let stdout = ok(&out);
    assert_eq!(line(&stdout, "ELAN_TOOLCHAIN="), "leanprover/lean4:v4.10.0");
    assert_eq!(
        text(&out.stderr),
        "note: zan is offline, so it uses 'leanprover/lean4:v4.10.0', the newest installed toolchain of the channel\n"
    );
    assert!(newest.is_dir());
    // As elan, the proxy adds the project to `known-projects`.
    let known = fs::read_to_string(home.root.join("elan/known-projects")).unwrap();
    assert_eq!(known, project.to_str().unwrap());

    // With no release of the channel, zan stops.
    home.file("p/lean-toolchain", "leanprover/lean4-nightly:nightly\n");
    let out = home
        .command(&lean, &project, &[lean.parent().unwrap()])
        .env("ZAN_OFFLINE", "1")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).starts_with("error[Z0101]: "),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn a_broken_link_is_not_installed() {
    let home = Home::new();
    home.dir("elan/toolchains");
    std::os::unix::fs::symlink(
        home.root.join("missing"),
        home.root.join("elan/toolchains/mylink"),
    )
    .unwrap();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "mylink\n");
    let lean = home.proxy("bin", "lean");
    let out = home
        .command(&lean, &project, &[lean.parent().unwrap()])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = text(&out.stderr);
    assert!(
        stderr.starts_with("error[Z0501]: `mylink` has no program `lean`"),
        "{stderr}"
    );
}

#[test]
fn an_absolute_path_needs_bin_lean() {
    let home = Home::new();
    let project = home.dir("p");
    let missing = home.root.join("missing");
    home.file("p/lean-toolchain", &format!("{}\n", missing.display()));
    let lean = home.proxy("bin", "lean");
    let out = home
        .command(&lean, &project, &[lean.parent().unwrap()])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = text(&out.stderr);
    assert!(stderr.starts_with("error[Z0310]: "), "{stderr}");
    assert!(stderr.contains("no Lean toolchain found at"), "{stderr}");
}

#[test]
fn lake_uses_the_cache_of_zan_and_no_elan() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.37.1\n");
    home.installed("v4.37.1");
    home.script("cache/toolchains-v1/leanprover--lean4---v4.37.1/bin/lake");
    let lake = home.proxy("bin", "lake");
    let bin = lake.parent().unwrap();

    let out = home
        .command(&lake, &project, &[bin])
        .arg("build")
        .output()
        .unwrap();
    let stdout = ok(&out);
    assert!(stdout.starts_with("arg:build\n"), "{stdout}");
    let cache = home.root.join("cache/lake-v1");
    assert_eq!(line(&stdout, "LAKE_CACHE_DIR="), cache.to_str().unwrap());
    assert_eq!(line(&stdout, "ELAN="), "");

    // A value of the user stays, also an empty value.
    for value in ["", "/x"] {
        let out = home
            .command(&lake, &project, &[bin])
            .env("LAKE_CACHE_DIR", value)
            .output()
            .unwrap();
        assert_eq!(line(&ok(&out), "LAKE_CACHE_DIR="), value);
    }

    // The exit status and the signal of Lake pass through.
    let out = home
        .command(&lake, &project, &[bin])
        .env("EXIT", "42")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(42));
    let out = home
        .command(&lake, &project, &[bin])
        .env("SIGNAL", "TERM")
        .output()
        .unwrap();
    assert_eq!(out.status.signal(), Some(15), "{:?}", out.status);
}

/// The Mathlib build directory of a project, as a fake Lake sees it.
const MATHLIB_LIB: &str = ".lake/packages/mathlib/.lake/build/lib/lean/Mathlib";

// Lake v4.28 and older writes the `.ilean` files in place, as `>` in a
// shell does. Before such a Lake runs in a project that links a Mathlib
// build tree, the proxy gives the project its own copy of each linked
// file, so the tree keeps its bytes. A newer Lake runs with the links.
#[test]
fn an_older_lake_gets_copies_of_the_linked_files() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let home = Home::new();
    let tree = [
        home.file("tree/A.ilean", "tree"),
        home.file("tree/A.olean", "olean"),
    ];
    for file in &tree {
        fs::set_permissions(file, fs::Permissions::from_mode(0o444)).unwrap();
    }
    let lake = home.proxy("bin", "lake");
    let bin = lake.parent().unwrap();
    let link = |release: &str| {
        let project = home.dir(&format!("p-{release}"));
        home.file(
            &format!("p-{release}/lean-toolchain"),
            &format!("{release}\n"),
        );
        home.file(
            &format!("p-{release}/.lake/zan/mathlib-tree-v1"),
            &format!("{}\n", "a".repeat(64)),
        );
        let lib = project.join(MATHLIB_LIB);
        fs::create_dir_all(&lib).unwrap();
        for file in &tree {
            fs::hard_link(file, lib.join(file.file_name().unwrap())).unwrap();
        }
        (project, lib)
    };

    let (project, lib) = link("v4.29.0");
    home.program("v4.29.0", "lake", "echo built\n");
    let out = home
        .command(&lake, &project, &[bin])
        .arg("build")
        .output()
        .unwrap();
    assert_eq!(ok(&out), "built\n");
    assert_eq!(text(&out.stderr), "");
    assert_eq!(fs::metadata(lib.join("A.ilean")).unwrap().nlink(), 2);
    assert!(project.join(".lake/zan/mathlib-tree-v1").is_file());

    let (project, lib) = link("v4.24.0");
    home.program(
        "v4.24.0",
        "lake",
        &format!("printf new > {MATHLIB_LIB}/A.ilean && echo built\n"),
    );
    let out = home
        .command(&lake, &project, &[bin])
        .arg("build")
        .output()
        .unwrap();
    assert_eq!(ok(&out), "built\n");
    assert!(
        text(&out.stderr).contains("writes some build files in place"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(fs::read_to_string(lib.join("A.ilean")).unwrap(), "new");
    assert_eq!(fs::read_to_string(&tree[0]).unwrap(), "tree");
    for file in &tree {
        let meta = fs::metadata(file).unwrap();
        assert_eq!((meta.mode() & 0o777, meta.nlink()), (0o444, 2));
        let mine = fs::metadata(lib.join(file.file_name().unwrap())).unwrap();
        assert_eq!((mine.mode() & 0o777, mine.nlink()), (0o644, 1));
    }
    assert_eq!(
        fs::metadata(lib.join("A.olean"))
            .unwrap()
            .modified()
            .unwrap(),
        fs::metadata(&tree[1]).unwrap().modified().unwrap()
    );
    assert!(!project.join(".lake/zan/mathlib-tree-v1").exists());

    // With no links, the next run copies nothing and prints nothing.
    let out = home
        .command(&lake, &project, &[bin])
        .arg("build")
        .output()
        .unwrap();
    assert_eq!(ok(&out), "built\n");
    assert_eq!(text(&out.stderr), "");
}

/// A Lake that finds its cache as `Lake/Config/Env.lean` does, and writes
/// an artifact there. `LAKE_CACHE_DIR` comes first, and an empty value turns
/// the cache off. Then, under elan, the cache is in the toolchain directory.
/// Then it is in `~/.cache/lake`. If `$NEXT` is not the toolchain of the
/// project, it writes `$NEXT` to `lean-toolchain` and stops with exit code
/// 4, as `lake update` does.
const CACHE_LAKE: &str = r#"
if [ -n "${LAKE_CACHE_DIR+set}" ]; then
  cache="$LAKE_CACHE_DIR"
elif [ -n "${ELAN_HOME+set}" ] && [ -n "${ELAN-elan}" ] && [ -n "$ELAN_TOOLCHAIN" ]; then
  dir="$(printf '%s' "$ELAN_TOOLCHAIN" | sed 's|/|--|g; s|:|---|g')"
  cache="$ELAN_HOME/toolchains/$dir/lake/cache"
else
  cache="${XDG_CACHE_HOME:-$HOME/.cache}/lake"
fi
if [ -n "$cache" ]; then
  mkdir -p "$cache/artifacts"
  echo "$ELAN_TOOLCHAIN" > "$cache/artifacts/$(printf '%s' "$ELAN_TOOLCHAIN" | cksum | cut -d ' ' -f 1).olean"
fi
if [ -n "$NEXT" ] && [ "$(cat lean-toolchain)" != "$NEXT" ]; then
  echo "$NEXT" > lean-toolchain
  exit 4
fi
"#;

/// The `lake/cache` directories below `dir`.
fn lake_caches(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return found;
    };
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() && !path.is_symlink() {
            if path.ends_with("lake/cache") {
                found.push(path.clone());
            }
            found.extend(lake_caches(&path));
        }
    }
    found
}

#[test]
fn lake_makes_no_cache_in_a_toolchain() {
    let home = Home::new();
    // A toolchain of zan, and a toolchain of elan with the same Lake.
    home.program("v4.37.1", "lake", CACHE_LAKE);
    let elan_dir = home.dir("elan/toolchains/leanprover--lean4---v4.36.0/bin");
    for (program, body) in [("lean", ""), ("lake", CACHE_LAKE)] {
        common::write_program(&elan_dir.join(program), &format!("#!/bin/sh\n{body}"));
    }
    let lake = home.proxy("bin", "lake");
    let bin = lake.parent().unwrap();
    let toolchains = [
        home.root.join("cache/toolchains-v1"),
        home.root.join("elan/toolchains"),
    ];

    // Without zan, as elan runs it, the fake Lake makes a cache in the
    // toolchain of elan.
    let project = home.dir("p");
    let out = home
        .command(&elan_dir.join("lake"), &project, &[])
        .env("ELAN_TOOLCHAIN", "leanprover/lean4:v4.36.0")
        .output()
        .unwrap();
    ok(&out);
    let cache = home
        .root
        .join("elan/toolchains/leanprover--lean4---v4.36.0/lake/cache");
    assert_eq!(lake_caches(&toolchains[1]), std::slice::from_ref(&cache));
    fs::remove_dir_all(cache.parent().unwrap()).unwrap();

    // Through zan, Lake of elan changes the toolchain to the one of zan, and
    // zan runs it again. Both runs use the cache of zan.
    home.file("p/lean-toolchain", "v4.36.0\n");
    let out = home
        .command(&lake, &project, &[bin])
        .arg("update")
        .env("NEXT", "v4.37.1")
        .output()
        .unwrap();
    ok(&out);
    assert!(text(&out.stderr).contains("so zan runs Lake again"));
    for dir in &toolchains {
        assert_eq!(lake_caches(dir), Vec::<PathBuf>::new());
    }
    assert!(!home.root.join("home/.cache/lake").exists());
    let artifacts = fs::read_dir(home.root.join("cache/lake-v1/artifacts"))
        .unwrap()
        .map(|e| fs::read_to_string(e.unwrap().path()).unwrap())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        artifacts,
        ["leanprover/lean4:v4.36.0\n", "leanprover/lean4:v4.37.1\n"]
            .map(str::to_owned)
            .into()
    );

    // An empty `LAKE_CACHE_DIR` turns the cache off, so no cache is made.
    fs::remove_dir_all(home.root.join("cache/lake-v1")).unwrap();
    let out = home
        .command(&lake, &project, &[bin])
        .arg("build")
        .env("LAKE_CACHE_DIR", "")
        .output()
        .unwrap();
    ok(&out);
    assert_eq!(lake_caches(&home.root), Vec::<PathBuf>::new());
    assert!(!home.root.join("cache/lake-v1").exists());
    assert!(!home.root.join("home/.cache/lake").exists());
}

#[test]
fn lake_runs_again_when_it_changes_the_toolchain() {
    let home = Home::new();
    let project = home.dir("p");
    let file = home.file("p/lean-toolchain", "v4.36.0\n");
    // As Lake does: write the new toolchain, and stop with exit code 4.
    home.program(
        "v4.36.0",
        "lake",
        "echo \"old $*\"; echo v4.37.1 > lean-toolchain; exit 4\n",
    );
    home.program("v4.37.1", "lake", "echo \"new $*\"\n");
    let lake = home.proxy("bin", "lake");
    let bin = lake.parent().unwrap();

    let out = home
        .command(&lake, &project, &[bin])
        .args(["update", "x"])
        .output()
        .unwrap();
    assert_eq!(ok(&out), "old update x\nnew update x\n");
    assert_eq!(
        text(&out.stderr),
        "note: Lake changed the toolchain from leanprover/lean4:v4.36.0 \
         to leanprover/lean4:v4.37.1, so zan runs Lake again\n"
    );

    // Exit code 4 with the same toolchain is the result of Lake.
    home.program("v4.37.1", "lake", "echo same; exit 4\n");
    let out = home.command(&lake, &project, &[bin]).output().unwrap();
    assert_eq!(out.status.code(), Some(4));
    assert_eq!(text(&out.stdout), "same\n");
    assert!(out.stderr.is_empty(), "{}", text(&out.stderr));

    // zan runs Lake again only one time.
    fs::write(&file, "v4.36.0\n").unwrap();
    home.program(
        "v4.37.1",
        "lake",
        "echo new; echo v4.36.0 > lean-toolchain; exit 4\n",
    );
    let out = home.command(&lake, &project, &[bin]).output().unwrap();
    assert_eq!(out.status.code(), Some(4));
    assert_eq!(text(&out.stdout), "old \nnew\n");
}

// The build gate checks the second run of Lake after
// Lake changed the toolchain, as it checked the first. With `-v`, each
// check says why it does not check this build.
#[test]
fn the_build_gate_checks_lake_again_with_the_new_toolchain() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.36.0\n");
    home.file("p/lakefile.toml", "name = \"p\"\n");
    home.file("p/lake-manifest.json", MATHLIB_MANIFEST);
    home.program(
        "v4.36.0",
        "lake",
        "echo old; echo v4.37.1 > lean-toolchain; exit 4\n",
    );
    home.program("v4.37.1", "lake", "echo new\n");
    let lake = home.proxy("bin", "lake");
    let bin = lake.parent().unwrap();

    let out = home
        .command(&lake, &project, &[bin])
        .args(["build", "-v", "-K", "x=1"])
        .env_remove("ZAN_BUILD_GATE")
        .output()
        .unwrap();
    assert_eq!(ok(&out), "old\nnew\n");
    let skip = "note: the build gate of zan does not check this build: `lake build` has `-K`\n";
    assert_eq!(
        text(&out.stderr),
        format!(
            "{skip}note: Lake changed the toolchain from leanprover/lean4:v4.36.0 \
             to leanprover/lean4:v4.37.1, so zan runs Lake again\n{skip}"
        )
    );
}

#[test]
fn the_language_server_gets_the_lake_proxy() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.37.1\n");
    home.installed("v4.37.1");
    let lean = home.proxy("bin", "lean");
    let bin = lean.parent().unwrap();

    // No `lake` proxy: no `LAKE`.
    let out = home
        .command(&lean, &project, &[bin])
        .arg("--server")
        .output()
        .unwrap();
    assert_eq!(line(&ok(&out), "LAKE="), "unset");

    let lake = home.proxy("bin", "lake");
    let out = home
        .command(&lean, &project, &[bin])
        .arg("--server")
        .output()
        .unwrap();
    assert_eq!(line(&ok(&out), "LAKE="), lake.to_str().unwrap());

    let out = home.command(&lean, &project, &[bin]).output().unwrap();
    assert_eq!(line(&ok(&out), "LAKE="), "unset");

    let out = home
        .command(&lean, &project, &[bin])
        .arg("--server")
        .env("LAKE", "/my/lake")
        .output()
        .unwrap();
    assert_eq!(line(&ok(&out), "LAKE="), "/my/lake");
}

/// A Lake that writes each call to `$FAKE_LAKE_LOG`, and changes the
/// environment as Lake does.
const FAKE_LAKE: &str = r#"echo "$*" >> "$FAKE_LAKE_LOG"
if [ "$1" = --version ]; then echo "Lake version fake"; exit 0; fi
if [ "$1" = setup-file ]; then
  if [ "$3" = - ]; then cat > "$FAKE_LAKE_LOG.stdin"; fi
  if [ -n "$SETUP_EXIT" ]; then echo "out of date" >&2; exit "$SETUP_EXIT"; fi
  if [ -n "$SETUP_RUN" ]; then eval "$SETUP_RUN"; fi
  printf '%s\n' "$SETUP_ANSWER"
  exit 0
fi
if grep -q broken lakefile.toml 2>/dev/null; then
  echo "error: broken configuration" >&2
  if [ "$1" = serve ]; then
    shift; if [ "$1" = -- ]; then shift; fi
    echo "warning: package configuration has errors, falling back to plain \`lean --server\`" >&2
    export LAKE="$0" LAKE_INVALID_CONFIG="error: broken configuration"
    exec "${0%/lake}/lean" --server "$@"
  fi
  exit 1
fi
if [ -n "$LAKE_WARN" ]; then echo "warning: $LAKE_WARN" >&2; fi
if [ "$1" = env ] || [ "$1" = serve ]; then
  export NEW=new LEAN_PATH="/t/lib${LEAN_PATH+:$LEAN_PATH}" PATH="/t/bin:$PATH"
  export LAKE="$0" LEAN="${0%/lake}/lean"
  unset GONE
  if [ "$1" = serve ]; then
    shift; if [ "$1" = -- ]; then shift; fi
    exec "$LEAN" --server $SERVER_ARGS "$@"
  fi
  shift
  if [ $# -eq 0 ]; then
    printf 'NEW=%s\nLEAN_PATH=%s\nPATH=%s\n' "$NEW" "$LEAN_PATH" "$PATH"
    exit 0
  fi
  exec "$@"
fi
exit 9
"#;

/// A project with a fake Lake, and the `lake` proxy.
fn fake_lake(home: &Home) -> (PathBuf, PathBuf) {
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.37.1\n");
    home.file("p/lakefile.toml", "name = \"p\"\n");
    home.program("v4.37.1", "lake", FAKE_LAKE);
    let lake = home.proxy("bin", "lake");
    (project, lake)
}

/// The `bin` directory of the toolchain of [`fake_lake`].
fn toolchain_bin(home: &Home) -> String {
    home.root
        .join("cache/toolchains-v1/leanprover--lean4---v4.37.1/bin")
        .display()
        .to_string()
}

fn calls(home: &Home) -> usize {
    fs::read_to_string(home.root.join("lake.log"))
        .unwrap_or_default()
        .lines()
        .count()
}

#[test]
fn lake_version_is_recorded() {
    let home = Home::new();
    let (project, lake) = fake_lake(&home);
    let bin = lake.parent().unwrap();
    for _ in 0..2 {
        let out = home
            .command(&lake, &project, &[bin])
            .arg("--version")
            .env("FAKE_LAKE_LOG", home.root.join("lake.log"))
            .output()
            .unwrap();
        assert_eq!(ok(&out), "Lake version fake\n");
    }
    assert_eq!(calls(&home), 1);
}

#[test]
fn lake_env_is_recorded() {
    let home = Home::new();
    let (project, lake) = fake_lake(&home);
    let bin = lake.parent().unwrap();
    let env = |path: &[&Path], extra: &[(&str, &str)]| {
        let mut command = home.command(&lake, &project, path);
        command
            .arg("env")
            .env("FAKE_LAKE_LOG", home.root.join("lake.log"));
        for (name, value) in extra {
            command.env(name, value);
        }
        ok(&command.output().unwrap())
    };

    let first = env(&[bin], &[]);
    // The proxy puts its own directory and then the toolchain first on
    // `PATH`.
    let tc = toolchain_bin(&home);
    let path = format!("/t/bin:{0}:{tc}:{0}:/usr/bin:/bin", bin.display());
    assert_eq!(first, format!("NEW=new\nLEAN_PATH=/t/lib\nPATH={path}\n"));
    assert_eq!(env(&[bin], &[]), first);
    assert_eq!(calls(&home), 1);

    // Lake puts its directories before `PATH` and `LEAN_PATH`, so zan
    // does the same without Lake.
    let other = home.dir("other");
    let out = env(&[bin, &other], &[("LEAN_PATH", "/x")]);
    assert_eq!(calls(&home), 2, "LEAN_PATH was not set before");
    let path = format!(
        "/t/bin:{0}:{tc}:{0}:{1}:/usr/bin:/bin",
        bin.display(),
        other.display()
    );
    assert_eq!(out, format!("NEW=new\nLEAN_PATH=/t/lib:/x\nPATH={path}\n"));
    let out = env(&[bin], &[("LEAN_PATH", "/y")]);
    assert_eq!(calls(&home), 2);
    assert!(out.contains("LEAN_PATH=/t/lib:/y\n"), "{out}");

    // A variable of Lake, or a change to the configuration, runs Lake again.
    env(&[bin], &[("LEAN_PATH", "/y"), ("SOMETHING_ELSE", "1")]);
    assert_eq!(calls(&home), 2);
    env(&[bin], &[("LEAN_PATH", "/y"), ("LAKE_NO_CACHE", "1")]);
    assert_eq!(calls(&home), 3);
    fs::write(project.join("lakefile.toml"), "name = \"q\"\n").unwrap();
    env(&[bin], &[]);
    assert_eq!(calls(&home), 4);
    env(&[bin], &[]);
    assert_eq!(calls(&home), 4);
}

#[test]
fn lake_env_runs_the_program_with_the_recorded_environment() {
    let home = Home::new();
    let (project, lake) = fake_lake(&home);
    let bin = lake.parent().unwrap();
    let run = |gone: &str| {
        home.command(&lake, &project, &[bin])
            .args(["env", "sh", "-c"])
            .arg(r#"echo "$NEW|$LEAN_PATH|${GONE-unset}|$PATH|$*"; exit 3"#)
            .args(["sh", "a b"])
            .env("FAKE_LAKE_LOG", home.root.join("lake.log"))
            .env("GONE", gone)
            .output()
            .unwrap()
    };
    let first = run("x");
    assert_eq!(first.status.code(), Some(3), "{}", text(&first.stderr));
    // The proxy puts its own directory and then the toolchain first on
    // `PATH`.
    let tc = toolchain_bin(&home);
    let path = format!("/t/bin:{0}:{tc}:{0}:/usr/bin:/bin", bin.display());
    assert_eq!(
        text(&first.stdout),
        format!("new|/t/lib|unset|{path}|a b\n")
    );
    let second = run("x");
    assert_eq!(second.status.code(), Some(3));
    assert_eq!(second.stdout, first.stdout);
    assert_eq!(calls(&home), 1);
    assert!(
        !fs::read_dir(project.join(".lake/zan"))
            .unwrap()
            .any(|entry| entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")),
        "the recorder file stays"
    );
}

#[test]
fn lake_env_without_a_workspace_runs_lake() {
    let home = Home::new();
    let (project, lake) = fake_lake(&home);
    fs::remove_file(project.join("lakefile.toml")).unwrap();
    for _ in 0..2 {
        let out = home
            .command(&lake, &project, &[lake.parent().unwrap()])
            .arg("env")
            .env("FAKE_LAKE_LOG", home.root.join("lake.log"))
            .output()
            .unwrap();
        ok(&out);
    }
    assert_eq!(calls(&home), 2);
    assert!(!project.join(".lake").exists());
}

/// Give `file`, a file or a directory, a time of one hour ago, so that it
/// did not change while Lake ran.
fn backdate(file: &Path) {
    set_time(file, SystemTime::now() - Duration::from_secs(3600));
}

fn set_time(file: &Path, time: SystemTime) {
    fs::File::open(file).unwrap().set_modified(time).unwrap();
}

/// Wait until the files that changed now are older than the 2 seconds in
/// which zan does not record an answer that depends on a changed source or
/// configuration file. A test cannot put back the ctime of a file.
fn wait_racy() {
    std::thread::sleep(Duration::from_millis(2100));
}

/// A project with the built module `A`, and the answer of Lake for a file
/// that imports it.
fn setup_project(home: &Home) -> (PathBuf, PathBuf, String) {
    let (project, lake) = fake_lake(home);
    let source = home.file("p/A.lean", "import C\ndef a := 1\n");
    let lib = project.join(".lake/build/lib/lean");
    let olean = home.file("p/.lake/build/lib/lean/A.olean", "olean");
    home.file("p/.lake/build/lib/lean/A.ilean", "ilean");
    let trace = format!(r#"{{"inputs": [["{}", "0123"]]}}"#, source.display());
    fs::write(lib.join("A.trace"), trace).unwrap();
    // A imports C, and the answer does not name C.
    let imported = home.file("p/C.lean", "def c := 1\n");
    home.file("p/.lake/build/lib/lean/C.olean", "olean");
    home.file("p/.lake/build/lib/lean/C.trace", r#"{"depHash": "00"}"#);
    let toolchain = home
        .root
        .join("cache/toolchains-v1/leanprover--lean4---v4.37.1");
    home.file(
        "cache/toolchains-v1/leanprover--lean4---v4.37.1/lib/lean/Init.olean",
        "olean",
    );
    for file in [
        source,
        imported,
        project.join("lakefile.toml"),
        project.join("lean-toolchain"),
        toolchain.join("bin/lake"),
    ] {
        backdate(&file);
    }
    wait_racy();
    let answer = format!(
        r#"{{"dynlibs":[],"importArts":{{"A":[["{}"]]}},"isModule":false,"name":"B","options":{{}},"package":"p","plugins":[]}}"#,
        olean.display()
    );
    (project, lake, answer)
}

/// Run `lake setup-file B.lean -` with `header` on stdin and `extra` after
/// the arguments.
fn setup_file(
    home: &Home,
    project: &Path,
    lake: &Path,
    answer: &str,
    header: &str,
    extra: &[&str],
) -> Output {
    setup_file_running(home, project, lake, answer, header, extra, "")
}

/// [`setup_file`], and Lake runs the shell commands `script` in `project`
/// before it answers.
fn setup_file_running(
    home: &Home,
    project: &Path,
    lake: &Path,
    answer: &str,
    header: &str,
    extra: &[&str],
    script: &str,
) -> Output {
    let mut child = home
        .command(lake, project, &[lake.parent().unwrap()])
        .args(["setup-file", "B.lean", "-"])
        .args(extra)
        .env("FAKE_LAKE_LOG", home.root.join("lake.log"))
        .env("SETUP_ANSWER", answer)
        .env("SETUP_RUN", script)
        .env("ZAN_DEBUG_SETUP_FILE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(header.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

const HEADER: &str = r#"{"imports":[{"module":"A","importAll":false,"isExported":false,"isMeta":false}],"isModule":false}"#;

#[test]
fn lake_setup_file_is_recorded() {
    let home = Home::new();
    let (project, lake, answer) = setup_project(&home);
    let run = |header: &str, extra: &[&str]| {
        ok(&setup_file(&home, &project, &lake, &answer, header, extra))
    };

    assert_eq!(run(HEADER, &[]), format!("{answer}\n"));
    assert_eq!(
        fs::read_to_string(home.root.join("lake.log.stdin")).unwrap(),
        HEADER,
        "Lake gets the header"
    );
    assert_eq!(calls(&home), 1);
    assert_eq!(run(HEADER, &[]), format!("{answer}\n"));
    assert_eq!(calls(&home), 1);

    // Another header or option is another request.
    run(&HEADER.replace("false}]", "true}]"), &[]);
    assert_eq!(calls(&home), 2);
    run(HEADER, &["--no-build"]);
    run(HEADER, &["--no-build"]);
    assert_eq!(calls(&home), 3);
    run(HEADER, &[]);
    assert_eq!(calls(&home), 3);

    // A change to an artifact, a trace, a source or the configuration runs
    // Lake again, also for the module C that A imports. The directory of
    // the artifacts has a time in the future, so it is always recent, and
    // zan stats each artifact in it.
    let lib = project.join(".lake/build/lib/lean");
    set_time(&lib, SystemTime::now() + Duration::from_secs(3600));
    let mut expected = 3;
    for file in [
        lib.join("A.olean"),
        lib.join("A.ilean"),
        lib.join("A.trace"),
        project.join("A.lean"),
        lib.join("C.olean"),
        lib.join("C.trace"),
        project.join("C.lean"),
        project.join("lakefile.toml"),
    ] {
        let mut text = fs::read(&file).unwrap();
        text.push(b' ');
        fs::write(&file, text).unwrap();
        backdate(&file);
        if file.extension().is_some_and(|e| e == "lean" || e == "toml") {
            wait_racy();
        }
        run(HEADER, &[]);
        expected += 1;
        assert_eq!(calls(&home), expected, "{}", file.display());
        run(HEADER, &[]);
        assert_eq!(calls(&home), expected, "{}", file.display());
    }
    fs::remove_file(lib.join("A.ilean")).unwrap();
    run(HEADER, &[]);
    assert_eq!(calls(&home), expected + 1);
}

/// The record of `lake setup-file` in `project`.
fn setup_record(project: &Path) -> Vec<u8> {
    let dir = project.join(".lake/zan/setup-file-v3");
    let mut records = fs::read_dir(dir).unwrap();
    let record = records.next().unwrap().unwrap().path();
    assert!(records.next().is_none());
    fs::read(record).unwrap()
}

#[test]
fn lake_setup_file_with_an_old_build_directory() {
    let home = Home::new();
    let (project, lake, answer) = setup_project(&home);
    let lib = project.join(".lake/build/lib/lean");
    backdate(&lib);
    let run = || ok(&setup_file(&home, &project, &lake, &answer, HEADER, &[]));
    assert_eq!(run(), format!("{answer}\n"));
    assert_eq!(run(), format!("{answer}\n"));
    assert_eq!(calls(&home), 1);
    let record = setup_record(&project);

    // Lake builds another module in the same directory. The artifacts of
    // A and C are the same, so zan gives the recorded answer, and keeps the
    // new time of the directory in the record.
    home.file("p/.lake/build/lib/lean/D.olean", "olean");
    assert_eq!(run(), format!("{answer}\n"));
    assert_eq!(setup_record(&project), record, "the directory is recent");
    backdate(&lib);
    assert_eq!(run(), format!("{answer}\n"));
    assert_eq!(calls(&home), 1);
    assert_ne!(setup_record(&project), record);

    // A change in place of an artifact, with no change to its directory,
    // its trace or its source: Lake does not build again and gives the
    // same answer, and zan gives the recorded answer.
    let mut olean = fs::OpenOptions::new()
        .append(true)
        .open(lib.join("A.olean"))
        .unwrap();
    olean.write_all(b" ").unwrap();
    drop(olean);
    assert_eq!(run(), format!("{answer}\n"));
    assert_eq!(calls(&home), 1);
    // When the directory changes again, zan stats the artifacts and sees
    // the change.
    home.file("p/.lake/build/lib/lean/E.olean", "olean");
    run();
    assert_eq!(calls(&home), 2);

    // A removed artifact changes the directory, and Lake runs.
    backdate(&lib);
    assert_eq!(run(), format!("{answer}\n"));
    assert_eq!(calls(&home), 2);
    fs::remove_file(lib.join("A.ilean")).unwrap();
    backdate(&lib);
    run();
    assert_eq!(calls(&home), 3);
}

/// A record of an older zan is a miss once. zan removes the old
/// directory when it records the answer, and the next run is a hit.
#[test]
fn lake_setup_file_replaces_the_records_of_an_older_zan() {
    let home = Home::new();
    let (project, lake, answer) = setup_project(&home);
    backdate(&project.join(".lake/build/lib/lean"));
    let run = || ok(&setup_file(&home, &project, &lake, &answer, HEADER, &[]));
    let zan = project.join(".lake/zan");
    for old in ["setup-file-v1", "setup-file-v2"] {
        let dir = zan.join(old);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("record"), "zan setup-file v2\nk\n").unwrap();
    }
    assert_eq!(run(), format!("{answer}\n"));
    assert_eq!(calls(&home), 1);
    assert!(!zan.join("setup-file-v1").exists());
    assert!(!zan.join("setup-file-v2").exists());
    setup_record(&project);
    assert_eq!(run(), format!("{answer}\n"));
    assert_eq!(calls(&home), 1);
}

#[test]
fn lake_setup_file_sees_the_real_path_of_the_file() {
    // With the header on stdin, Lake does not read the file, but it finds
    // the module from the real path of the file. With no file, its answer
    // is for a file outside the workspace. A replay of 400 requests on
    // Batteries found this: zan gave this answer after the file came back.
    let home = Home::new();
    let (project, lake, answer) = setup_project(&home);
    let outside = answer.replace(r#""name":"B""#, r#""name":"_unknown""#);
    let run = |answer: &str| ok(&setup_file(&home, &project, &lake, answer, HEADER, &[]));

    // B.lean does not exist.
    assert_eq!(run(&outside), format!("{outside}\n"));
    assert_eq!(run(&outside), format!("{outside}\n"));
    assert_eq!(calls(&home), 1);

    // The file comes back: Lake runs, then the new answer is recorded.
    let source = home.file("p/B.lean", "import A\n");
    backdate(&source);
    assert_eq!(run(&answer), format!("{answer}\n"));
    assert_eq!(run(&answer), format!("{answer}\n"));
    assert_eq!(calls(&home), 2);

    // An edit of the file does not change the request, because the header
    // is on stdin.
    fs::write(&source, "import A\ndef b := 1\n").unwrap();
    backdate(&source);
    assert_eq!(run(&answer), format!("{answer}\n"));
    assert_eq!(calls(&home), 2);

    // The file is removed again: the answer of the file outside the
    // workspace is a new request for Lake, then it is recorded again.
    fs::remove_file(&source).unwrap();
    assert_eq!(run(&outside), format!("{outside}\n"));
    assert_eq!(calls(&home), 3);
    assert_eq!(run(&outside), format!("{outside}\n"));
    assert_eq!(calls(&home), 3);

    // B.lean is a symbolic link: its real path is another file, and Lake
    // looks for the module of that path.
    let elsewhere = home.file("q/B.lean", "import A\n");
    std::os::unix::fs::symlink(&elsewhere, &source).unwrap();
    assert_eq!(run(&outside), format!("{outside}\n"));
    assert_eq!(calls(&home), 4);
    assert_eq!(run(&outside), format!("{outside}\n"));
    assert_eq!(calls(&home), 4);
    // The link now points at a file of the project.
    let inside = home.file("p/Inside.lean", "import A\n");
    fs::remove_file(&source).unwrap();
    std::os::unix::fs::symlink(&inside, &source).unwrap();
    assert_eq!(run(&answer), format!("{answer}\n"));
    assert_eq!(calls(&home), 5);
    assert_eq!(run(&answer), format!("{answer}\n"));
    assert_eq!(calls(&home), 5);
}

#[test]
fn lake_setup_file_sees_the_real_path_of_each_package() {
    // Lake uses the real path of each package directory. A package
    // directory can be a link into a store that keeps each version of a
    // package in its own directory, with the files that did not change as
    // hard links. Then a change of version changes no file that zan stats.
    let home = Home::new();
    let (project, lake, answer) = setup_project(&home);
    let old = home.file("store/dep-1/lakefile.toml", "name = \"dep\"\n");
    let new = home.root.join("store/dep-2/lakefile.toml");
    fs::create_dir_all(new.parent().unwrap()).unwrap();
    fs::hard_link(&old, &new).unwrap();
    backdate(&old);
    let current = home.root.join("store/current");
    std::os::unix::fs::symlink(old.parent().unwrap(), &current).unwrap();
    fs::create_dir_all(project.join(".lake/packages")).unwrap();
    std::os::unix::fs::symlink(&current, project.join(".lake/packages/dep")).unwrap();
    wait_racy();
    let run = || ok(&setup_file(&home, &project, &lake, &answer, HEADER, &[]));

    assert_eq!(run(), format!("{answer}\n"));
    assert_eq!(run(), format!("{answer}\n"));
    assert_eq!(calls(&home), 1);

    // The package goes to the next version.
    fs::remove_file(&current).unwrap();
    std::os::unix::fs::symlink(new.parent().unwrap(), &current).unwrap();
    assert_eq!(run(), format!("{answer}\n"));
    assert_eq!(calls(&home), 2);
    assert_eq!(run(), format!("{answer}\n"));
    assert_eq!(calls(&home), 2);
}

#[test]
fn lake_setup_file_records_only_safe_answers() {
    let home = Home::new();
    let (project, lake, answer) = setup_project(&home);

    // A failure is not recorded, and its exit code passes through.
    for _ in 0..2 {
        let out = home
            .command(&lake, &project, &[lake.parent().unwrap()])
            .args(["setup-file", "B.lean", "-"])
            .env("FAKE_LAKE_LOG", home.root.join("lake.log"))
            .env("SETUP_EXIT", "3")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(text(&out.stderr), "out of date\n");
    }
    assert_eq!(calls(&home), 2);

    // A source that changed just now can change again with the same time.
    fs::write(project.join("A.lean"), "def a := 2\n").unwrap();
    for _ in 0..2 {
        ok(&setup_file(&home, &project, &lake, &answer, HEADER, &[]));
    }
    assert_eq!(calls(&home), 4);
    backdate(&project.join("A.lean"));
    wait_racy();

    // Shared libraries have sources that zan does not know.
    let libraries = answer.replace(r#""dynlibs":[]"#, r#""dynlibs":["/x.so"]"#);
    for _ in 0..2 {
        let out = setup_file(&home, &project, &lake, &libraries, HEADER, &[]);
        assert_eq!(ok(&out), format!("{libraries}\n"));
    }
    assert_eq!(calls(&home), 6);
    for _ in 0..2 {
        ok(&setup_file(&home, &project, &lake, &answer, HEADER, &[]));
    }
    assert_eq!(calls(&home), 7);
}

#[test]
fn lake_setup_file_with_no_mode_does_not_build_the_probe() {
    let home = Home::new();
    let (project, lake, answer) = setup_project(&home);
    home.file("p/B.lean", "import A\n");
    // The header of v4.37.1, the tag that is on with no mode.
    let toolchain = home
        .root
        .join("cache/toolchains-v1/leanprover--lean4---v4.37.1");
    let mut header = [0u8; 88];
    header[..5].copy_from_slice(b"olean");
    header[5] = 4;
    header[7..13].copy_from_slice(b"4.37.1");
    header[40..80].copy_from_slice(b"6be762c4573d467cf3159beda61a8e74cc269a36");
    fs::write(toolchain.join("lib/lean/Init.olean"), header).unwrap();
    // A `lean` that counts its runs: a compile of the probe would run it.
    home.program(
        "v4.37.1",
        "lean",
        "echo run >> \"$(dirname \"$0\")/../lean-runs\"; exit 1\n",
    );
    // The header as the language server writes it.
    let header = r#"{"imports":[{"importAll":false,"isExported":false,"isMeta":false,"module":"A"}],"isModule":false}"#;
    let out = setup_file(&home, &project, &lake, &answer, header, &[]);
    assert_eq!(ok(&out), format!("{answer}\n"));
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("zan: setup-file: native: declined: probe: not built"),
        "{stderr}"
    );
    assert_eq!(calls(&home), 1, "Lake gives the answer");
    assert!(
        !toolchain.join("lean-runs").exists(),
        "zan compiled the probe"
    );
    assert!(!home.root.join("cache/tools-v1/probe").exists(), "{stderr}");
    assert!(!project.join(".lake/zan/probe").exists(), "{stderr}");
}

#[test]
fn lake_setup_file_with_a_change_while_lake_runs() {
    let home = Home::new();
    let (project, lake, answer) = setup_project(&home);
    let lib = project.join(".lake/build/lib/lean");
    // The answer is always the answer of Lake. The result is what zan
    // did with it, from `ZAN_DEBUG_SETUP_FILE`.
    let run = |script: &str| {
        let out = setup_file_running(&home, &project, &lake, &answer, HEADER, &[], script);
        assert_eq!(ok(&out), format!("{answer}\n"));
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        // On v4.37.1 zan first tries its own answer, and the fake
        // toolchain makes it decline.
        let lines: Vec<&str> = stderr
            .lines()
            .filter_map(|line| line.strip_prefix("zan: setup-file: "))
            .filter(|line| !line.starts_with("native: declined: "))
            .collect();
        assert_eq!(lines.len(), 1, "{stderr}");
        lines[0].split(" (").next().unwrap().to_owned()
    };
    let records = project.join(".lake/zan");

    // Lake builds A again: it writes the trace and the artifacts. The
    // sources did not change, so zan records the answer.
    let build = format!(
        "printf '{{\"inputs\": [[\"{}\", \"0124\"]]}}' > {lib}/A.trace; printf olean2 > {lib}/A.olean",
        project.join("A.lean").display(),
        lib = lib.display(),
    );
    assert_eq!(run(&build), "recorded");
    assert_eq!(run(""), "from the record");
    assert_eq!(calls(&home), 1, "a build keeps the record");

    // A source changes while Lake runs, more than 2 seconds before Lake
    // ends. Its mtime is old at the end of Lake, but its ctime is not. The
    // test removes the records before each change, so the change runs Lake
    // and the next run shows if zan recorded the answer.
    let changes = [
        ("printf ' ' >> A.lean; sleep 2.1", "not recorded: source"),
        // The mtime is put back, and only the ctime tells the change.
        (
            "touch -r A.lean A.time; printf ' ' >> C.lean; touch -r A.time C.lean; rm A.time",
            "not recorded: source",
        ),
        // The source of C was not there when Lake started, and it appears
        // with an old mtime.
        ("cp -p C.away C.lean; rm C.away", "not recorded: source"),
        (
            "printf ' ' >> lakefile.toml; touch -r A.lean lakefile.toml",
            "not recorded: config",
        ),
    ];
    let mut expected = 1;
    for (script, outcome) in changes {
        wait_racy();
        let _ = fs::remove_dir_all(&records);
        if script.contains("C.away") {
            fs::rename(project.join("C.lean"), project.join("C.away")).unwrap();
        }
        assert_eq!(run(script), outcome, "{script}");
        run("");
        expected += 2;
        assert_eq!(calls(&home), expected, "{script}");
    }

    // The configuration changes just before Lake starts, and its mtime is
    // put back.
    wait_racy();
    let _ = fs::remove_dir_all(&records);
    let config = project.join("lakefile.toml");
    let mut text = fs::read(&config).unwrap();
    text.push(b' ');
    fs::write(&config, text).unwrap();
    backdate(&config);
    assert_eq!(run(""), "not recorded: config");
    run("");
    expected += 2;
    assert_eq!(calls(&home), expected);

    // Lake writes the manifest on its first run. That answer is not
    // recorded, and the next one is.
    wait_racy();
    let _ = fs::remove_dir_all(&records);
    let manifest = r#"printf '{"version": "1.1.0", "packages": []}' > lake-manifest.json"#;
    assert_eq!(run(manifest), "not recorded: config");
    wait_racy();
    assert_eq!(run(""), "recorded");
    assert_eq!(run(""), "from the record");
    assert_eq!(calls(&home), expected + 2);
}

#[test]
fn lake_setup_file_without_a_workspace_runs_lake() {
    let home = Home::new();
    let (project, lake, answer) = setup_project(&home);
    fs::remove_file(project.join("lakefile.toml")).unwrap();
    for _ in 0..2 {
        ok(&setup_file(&home, &project, &lake, &answer, HEADER, &[]));
        assert_eq!(
            fs::read_to_string(home.root.join("lake.log.stdin")).unwrap(),
            HEADER
        );
    }
    assert_eq!(calls(&home), 2);
    assert!(!project.join(".lake/zan").exists());
}

/// A `lean` that writes what the server gets: its arguments, some of its
/// environment, and the first line on stdin.
const LEAN_SERVER: &str = r#"for arg in "$@"; do printf 'arg:%s\n' "$arg"; done
printf 'LAKE=%s\nNEW=%s\nLEAN_PATH=%s\nGONE=%s\n' "$LAKE" "$NEW" "$LEAN_PATH" "${GONE-unset}"
printf 'LAKE_INVALID_CONFIG=%s\n' "${LAKE_INVALID_CONFIG-unset}"
read -r line; printf 'stdin:%s\n' "$line"
exit 5
"#;

/// Run `lake serve` with `args` after `serve` and `extra` variables, and
/// write a line on stdin.
fn serve(
    home: &Home,
    project: &Path,
    lake: &Path,
    args: &[&str],
    extra: &[(&str, &str)],
) -> Output {
    let mut command = home.command(lake, project, &[lake.parent().unwrap()]);
    command
        .arg("serve")
        .args(args)
        .env("FAKE_LAKE_LOG", home.root.join("lake.log"))
        .env("GONE", "x")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in extra {
        command.env(name, value);
    }
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"initialize\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stderr));
    out
}

fn serve_project(home: &Home) -> (PathBuf, PathBuf) {
    let (project, lake) = fake_lake(home);
    home.program("v4.37.1", "lean", LEAN_SERVER);
    (project, lake)
}

fn real_lake(home: &Home) -> String {
    let lake = home
        .root
        .join("cache/toolchains-v1/leanprover--lean4---v4.37.1/bin/lake");
    lake.to_str().unwrap().to_owned()
}

#[test]
fn lake_serve_gives_the_lake_proxy_to_the_server() {
    let home = Home::new();
    let (project, lake) = serve_project(&home);
    let want = format!(
        "arg:--server\narg:-Dx=1\narg:a b\nLAKE={}\nNEW=new\nLEAN_PATH=/t/lib\nGONE=unset\n\
         LAKE_INVALID_CONFIG=unset\nstdin:initialize\n",
        lake.display()
    );
    for _ in 0..2 {
        let out = serve(&home, &project, &lake, &["--", "-Dx=1", "a b"], &[]);
        assert_eq!(text(&out.stdout), want);
        assert!(out.stderr.is_empty(), "{}", text(&out.stderr));
    }
    // Lake ran one time, for the environment.
    assert_eq!(calls(&home), 1);
    let log = fs::read_to_string(home.root.join("lake.log")).unwrap();
    assert!(log.starts_with("env "), "{log}");

    let out = serve(&home, &project, &lake, &[], &[]);
    assert!(text(&out.stdout).starts_with("arg:--server\nLAKE="));
    assert_eq!(calls(&home), 1);
}

#[test]
fn lake_serve_with_a_broken_configuration_runs_lake() {
    let home = Home::new();
    let (project, lake) = serve_project(&home);
    fs::write(project.join("lakefile.toml"), "broken\n").unwrap();
    let out = serve(&home, &project, &lake, &["--", "-Dx=1"], &[]);
    assert_eq!(
        text(&out.stdout),
        format!(
            "arg:--server\narg:-Dx=1\nLAKE={}\nNEW=\nLEAN_PATH=\nGONE=x\n\
             LAKE_INVALID_CONFIG=error: broken configuration\nstdin:initialize\n",
            real_lake(&home)
        )
    );
    // Only the messages of `lake serve`, not those of `lake env`.
    assert_eq!(
        text(&out.stderr),
        "error: broken configuration\n\
         warning: package configuration has errors, falling back to plain `lean --server`\n"
    );
    assert_eq!(calls(&home), 2);
    assert!(!project.join(".lake/zan/env-v1.json").exists());
}

#[test]
fn lake_serve_with_warnings_is_not_recorded() {
    let home = Home::new();
    let (project, lake) = serve_project(&home);
    for n in 1..=2 {
        let out = serve(
            &home,
            &project,
            &lake,
            &[],
            &[("LAKE_WARN", "old manifest")],
        );
        assert_eq!(text(&out.stderr), "warning: old manifest\n");
        assert_eq!(line(&text(&out.stdout), "LAKE="), lake.to_str().unwrap());
        assert_eq!(calls(&home), n);
    }
}

#[test]
fn lake_serve_with_server_args_runs_lake() {
    let home = Home::new();
    let (project, lake) = serve_project(&home);
    fs::write(
        project.join("lakefile.toml"),
        "name = \"p\"\nmoreGlobalServerArgs = [\"-Dy=2\"]\n",
    )
    .unwrap();
    let out = serve(&home, &project, &lake, &[], &[("SERVER_ARGS", "-Dy=2")]);
    let stdout = text(&out.stdout);
    assert!(
        stdout.starts_with("arg:--server\narg:-Dy=2\nLAKE="),
        "{stdout}"
    );
    assert_eq!(line(&stdout, "LAKE="), real_lake(&home));
    assert_eq!(
        fs::read_to_string(home.root.join("lake.log")).unwrap(),
        "serve\n"
    );

    // An option that zan does not know goes to Lake too.
    fs::write(project.join("lakefile.toml"), "name = \"p\"\n").unwrap();
    let out = serve(&home, &project, &lake, &["-R"], &[]);
    assert_eq!(line(&text(&out.stdout), "LAKE="), real_lake(&home));
    assert_eq!(calls(&home), 2);
}

/// A Lake that makes a small Mathlib on `lake env`, as the real Lake
/// clones a package of the manifest that is not on disk. It writes its
/// arguments to `$FAKE_LAKE_LOG`. `lake exe` fails if the file `fail` is in
/// the project, and other commands fail.
const CLONING_LAKE: &str = r#"
printf '%s\n' "$*" >> "$FAKE_LAKE_LOG"
if [ "$1" = exe ]; then
  if [ -e fail ]; then exit 7; fi
  exit 0
fi
if [ "$*" != env ]; then exit 7; fi
m=.lake/packages/mathlib
mkdir -p "$m/.git"
echo 1111111111111111111111111111111111111111 > "$m/.git/HEAD"
printf 'v4.37.1\n' > "$m/lean-toolchain"
echo '-- Mathlib' > "$m/lakefile.lean"
printf '{"version": "1.1.0", "packagesDir": ".lake/packages", "packages": [], "name": "mathlib", "lakeDir": ".lake"}' > "$m/lake-manifest.json"
: > "$m/Mathlib.lean"
cp -R "$ZAN_TEST_CACHE_KEY/Cache" "$m/"
echo "LAKE=on-stdout"
"#;

/// Package overrides with no entry.
const NO_OVERRIDES: &str = r#"{"schemaVersion": "1.2.0", "packages": []}"#;

const MATHLIB_MANIFEST: &str = r#"{"version": "1.1.0", "packagesDir": ".lake/packages", "packages": [{"url": "https://github.com/leanprover-community/mathlib4", "type": "git", "subDir": null, "scope": "leanprover-community", "rev": "1111111111111111111111111111111111111111", "name": "mathlib", "manifestFile": "lake-manifest.json", "inputRev": "master", "inherited": false, "configFile": "lakefile.lean"}], "name": "p", "lakeDir": ".lake"}"#;

#[test]
fn lake_exe_cache_get_in_a_fresh_clone_lets_lake_clone_the_packages() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.37.1\n");
    home.file("p/lake-manifest.json", MATHLIB_MANIFEST);
    // A lakefile newer than the manifest, as `git clone` writes them.
    home.file("p/lakefile.toml", "name = \"p\"\n");
    home.program("v4.37.1", "lake", CLONING_LAKE);
    home.program("v4.37.1", "leantar", "cat > /dev/null\n");
    let log = home.root.join("lake.log");
    let lake = home.proxy("bin", "lake");
    let bin = lake.parent().unwrap();
    let server = Server::start(&ltar_body(), Answer::Body);
    let out = home
        .command(&lake, &project, &[bin])
        .args(["exe", "cache", "get"])
        .env("FAKE_LAKE_LOG", &log)
        .env("MATHLIB_CACHE_GET_URL", server.url())
        .output()
        .unwrap();
    let stderr = text(&out.stderr);
    // Lake ran once, for `lake env`, and did not build `cache`.
    assert_eq!(fs::read_to_string(&log).unwrap(), "env\n", "{stderr}");
    assert!(
        stderr.contains(
            "note: the package `mathlib` is not in `.lake/packages/mathlib`, so Lake clones the packages first"
        ),
        "{stderr}"
    );
    // Then zan hashed Mathlib, and got its file.
    assert!(out.status.success(), "{stderr}");
    assert!(server.requests() > 0, "{stderr}");
    assert!(!text(&out.stdout).contains("on-stdout"));
    assert_eq!(
        fs::read_to_string(project.join("lake-manifest.json")).unwrap(),
        MATHLIB_MANIFEST
    );
}

#[test]
fn cache_get_reports_a_failed_clone() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.37.1\n");
    home.file("p/lake-manifest.json", MATHLIB_MANIFEST);
    home.file("p/lakefile.toml", "name = \"p\"\n");
    home.program("v4.37.1", "lake", "echo 'error: no network' >&2\nexit 1\n");
    let lake = home.proxy("bin", "lake");
    let bin = lake.parent().unwrap();
    let out = home
        .command(&lake, &project, &[bin])
        .args(["exe", "cache", "get"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = text(&out.stderr);
    assert!(stderr.contains("error: no network"), "{stderr}");
    assert!(stderr.contains("Z0303"), "{stderr}");
    assert!(stderr.contains("`lake env` failed"), "{stderr}");
}

#[test]
fn a_lake_run_lets_the_next_cache_get_skip_lake() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.37.1\n");
    let manifest = home.file("p/lake-manifest.json", MATHLIB_MANIFEST);
    backdate(&manifest);
    // A lakefile newer than the manifest, as `git clone` writes them.
    let lakefile = home.file("p/lakefile.toml", "name = \"p\"\n");
    home.program("v4.37.1", "lake", CLONING_LAKE);
    home.program("v4.37.1", "leantar", "cat > /dev/null\n");
    let log = home.root.join("lake.log");
    let lake = home.proxy("bin", "lake");
    let bin = lake.parent().unwrap();
    let server = Server::start(&ltar_body(), Answer::Body);
    // Run `lake exe cache get`, and give what Lake wrote to its log.
    let get = || {
        let out = home
            .command(&lake, &project, &[bin])
            .args(["exe", "cache", "get"])
            .env("FAKE_LAKE_LOG", &log)
            .env("MATHLIB_CACHE_GET_URL", server.url())
            .output()
            .unwrap();
        let lines = fs::read_to_string(&log).unwrap_or_default();
        let _ = fs::remove_file(&log);
        (lines, text(&out.stderr))
    };

    // The first run lets Lake clone Mathlib. Then zan gets the cache.
    let (lines, stderr) = get();
    assert_eq!(lines, "env\n", "{stderr}");
    assert!(server.requests() > 0, "{stderr}");
    // The lakefile is still newer than the manifest, but Lake read both
    // files and exited with status 0. So zan does the second run.
    let (lines, stderr) = get();
    assert_eq!(lines, "", "{stderr}");
    assert_eq!(errors(&stderr), 0, "{stderr}");
    // A new time on the lakefile changes nothing.
    fs::File::options()
        .write(true)
        .open(&lakefile)
        .unwrap()
        .set_modified(SystemTime::now())
        .unwrap();
    assert_eq!(get().0, "");

    // A changed file sends the next run to Lake. Lake exits with status 0,
    // so zan does the run after it.
    let edits = [
        ("lakefile.toml", "name = \"p\"\n# a comment\n".to_owned()),
        ("lake-manifest.json", format!("{MATHLIB_MANIFEST}\n")),
        ("lean-toolchain", "leanprover/lean4:v4.37.1\n".to_owned()),
    ];
    for (name, contents) in edits {
        fs::write(project.join(name), contents).unwrap();
        backdate(&manifest);
        assert_eq!(get().0, "exe cache get\n", "{name}");
        assert_eq!(get().0, "", "{name}");
    }

    // After a failed Lake run, the next run goes to Lake again.
    fs::write(&lakefile, "name = \"p\"\n# another comment\n").unwrap();
    home.file("p/fail", "");
    assert_eq!(get().0, "exe cache get\n");
    fs::remove_file(project.join("fail")).unwrap();
    assert_eq!(get().0, "exe cache get\n");
    assert_eq!(get().0, "");
}

const EMPTY_MANIFEST: &str = r#"{"version": "1.1.0", "packagesDir": ".lake/packages", "packages": [], "name": "mathlib", "lakeDir": ".lake"}"#;

const MISSING_NOTE: &str = "note: the package `mathlib` is not in `.lake/packages/mathlib`";

/// A manifest entry for the Git package `name`.
fn git_entry(name: &str, url: &str, rev: &str) -> String {
    format!(
        r#"{{"url": "{url}", "type": "git", "subDir": null, "scope": "", "rev": "{rev}", "name": "{name}", "manifestFile": "lake-manifest.json", "inputRev": "main", "inherited": false, "configFile": "lakefile.lean"}}"#
    )
}

/// The manifest of the project `p` with these entries.
fn project_manifest(entries: &[String]) -> String {
    format!(
        r#"{{"version": "1.1.0", "packagesDir": ".lake/packages", "packages": [{}], "name": "p", "lakeDir": ".lake"}}"#,
        entries.join(", ")
    )
}

/// Run git in `dir` with no configuration of the user.
fn git(home: &Home, dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("HOME", home.root.join("home"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "zan test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "zan test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", text(&out.stderr));
    text(&out.stdout).trim().to_owned()
}

/// A Git repository with a small Mathlib. Gives its `file://` URL and
/// its commit.
fn mathlib_repo(home: &Home) -> (String, String) {
    let dir = home.dir("up/mathlib");
    git(home, &dir, &["init", "-q"]);
    home.file("up/mathlib/lean-toolchain", "v4.37.1\n");
    home.file("up/mathlib/lakefile.lean", "-- Mathlib\n");
    home.file("up/mathlib/lake-manifest.json", EMPTY_MANIFEST);
    home.file("up/mathlib/Mathlib.lean", "");
    zan_cache_mathlib::key::sample::write(&dir, 5).unwrap();
    git(home, &dir, &["add", "-A"]);
    git(home, &dir, &["commit", "-q", "-m", "first"]);
    let rev = git(home, &dir, &["rev-parse", "HEAD"]);
    (format!("file://{}", dir.display()), rev)
}

/// A small Mathlib in `p/.lake/packages/mathlib`, as Lake clones it.
fn mathlib_on_disk(home: &Home, toolchain: &str) {
    let m = "p/.lake/packages/mathlib";
    home.file(
        &format!("{m}/.git/HEAD"),
        "1111111111111111111111111111111111111111\n",
    );
    home.file(&format!("{m}/lean-toolchain"), &format!("{toolchain}\n"));
    home.file(&format!("{m}/lakefile.lean"), "-- Mathlib\n");
    home.file(&format!("{m}/lake-manifest.json"), EMPTY_MANIFEST);
    home.file(&format!("{m}/Mathlib.lean"), "");
    zan_cache_mathlib::key::sample::write(&home.root.join(m), 5).unwrap();
}

/// The `.ltar` files in the Mathlib cache of the store.
fn archives(home: &Home) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(home.root.join("cache/mathlib-v1")) else {
        return Vec::new();
    };
    entries
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "ltar"))
        .collect()
}

/// The lines of stderr that start an error.
fn errors(stderr: &str) -> usize {
    stderr.lines().filter(|l| l.starts_with("error")).count()
}

/// What a [`Server`] does with each request.
#[derive(Clone, Copy)]
enum Answer {
    /// Send the body.
    Body,
    /// Send the body after 2 seconds.
    Late,
    /// Send the headers and 4 bytes of the body, then nothing.
    Stall,
    /// Read the request and send nothing, as a proxy that hangs.
    Hang,
    /// Send the body for the first `n` requests, and `404 Not Found` for
    /// the rest.
    First(usize),
    /// Send `403 Forbidden` after 1 second.
    Forbidden,
    /// Send the headers, then one byte each 50 ms for 2 minutes.
    Trickle,
}

/// A small HTTP server on this computer.
struct Server {
    addr: std::net::SocketAddr,
    requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Server {
    fn start(body: &[u8], answer: Answer) -> Self {
        use std::io::{BufRead as _, BufReader};
        use std::sync::atomic::Ordering;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = std::sync::Arc::clone(&requests);
        let body = body.to_vec();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let body = body.clone();
                let count = std::sync::Arc::clone(&count);
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    loop {
                        line.clear();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                    }
                    let number = count.fetch_add(1, Ordering::SeqCst);
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    match answer {
                        Answer::Body => {
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.write_all(&body);
                        }
                        Answer::Late => {
                            std::thread::sleep(Duration::from_secs(2));
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.write_all(&body);
                        }
                        Answer::Stall => {
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.write_all(&body[..4]);
                            std::thread::sleep(Duration::from_secs(120));
                        }
                        Answer::Hang => std::thread::sleep(Duration::from_secs(120)),
                        Answer::First(n) if number < n => {
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.write_all(&body);
                        }
                        Answer::First(_) => {
                            let _ = stream.write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            );
                        }
                        Answer::Forbidden => {
                            std::thread::sleep(Duration::from_secs(1));
                            let _ = stream.write_all(
                                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            );
                        }
                        Answer::Trickle => {
                            let _ = stream.write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 2400\r\nConnection: close\r\n\r\n",
                            );
                            for _ in 0..2400 {
                                if stream.write_all(b"\0").is_err() {
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(50));
                            }
                        }
                    }
                });
            }
        });
        Self { addr, requests }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn requests(&self) -> usize {
        self.requests.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// The body of a `.ltar` file: the magic, a trace hash and a little more.
fn ltar_body() -> Vec<u8> {
    let mut body = b"LTR3".to_vec();
    body.extend_from_slice(&7u64.to_le_bytes());
    body.extend_from_slice(b"./.lake/build/lib/lean/Mathlib.trace\0");
    body
}

/// Run `command` and give its output. zan must stop within a minute, so a
/// thread that never ends fails the test.
fn output_within(command: &mut Command) -> Output {
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (send, recv) = std::sync::mpsc::channel();
    std::thread::spawn(move || send.send(child.wait_with_output()));
    recv.recv_timeout(Duration::from_secs(60))
        .expect("zan did not stop")
        .unwrap()
}

/// Start `command`, send it SIGINT (Ctrl+C) when `ready` is true, and give
/// its output. zan must stop soon after the signal.
fn interrupt_when(command: &mut Command, ready: impl Fn() -> bool) -> Output {
    use std::os::unix::process::CommandExt as _;
    // A shell starts a command in the background with SIGINT ignored, and
    // zan keeps it ignored. So the test can run that way too, the command
    // starts with the default.
    #[allow(unsafe_code, reason = "libc has no safe wrapper for signal")]
    // SAFETY: `signal` is safe between fork and exec.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            Ok(())
        });
    }
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id().to_string();
    let (send, recv) = std::sync::mpsc::channel();
    std::thread::spawn(move || send.send(child.wait_with_output()));
    let start = std::time::Instant::now();
    while !ready() {
        if let Ok(out) = recv.try_recv() {
            panic!("zan stopped too early: {}", text(&out.unwrap().stderr));
        }
        assert!(start.elapsed() < Duration::from_secs(60), "never ready");
        std::thread::sleep(Duration::from_millis(20));
    }
    let status = Command::new("kill").args(["-INT", &pid]).status().unwrap();
    assert!(status.success());
    recv.recv_timeout(Duration::from_secs(20))
        .expect("zan did not stop after Ctrl+C")
        .unwrap()
}

#[test]
fn cache_get_clones_the_packages_itself_and_keeps_local_changes() {
    let home = Home::new();
    let (url, rev) = mathlib_repo(&home);
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.37.1\n");
    home.file("p/lakefile.lean", "-- p\n");
    let aux = git_entry(
        "aux",
        "file:///nonexistent/aux",
        "2222222222222222222222222222222222222222",
    );
    home.file(
        "p/lake-manifest.json",
        &project_manifest(&[git_entry("mathlib", &url, &rev), aux]),
    );
    // A checkout that the user changed. zan must not touch it.
    let local = home.file("p/.lake/packages/aux/Local.lean", "-- my change\n");
    home.program(
        "v4.37.1",
        "lake",
        "printf '%s\\n' \"$*\" >> \"$FAKE_LAKE_LOG\"\nexit 7\n",
    );
    home.program("v4.37.1", "leantar", "cat > /dev/null\n");
    let log = home.root.join("lake.log");
    let lake = home.proxy("bin", "lake");
    let bin = lake.parent().unwrap();
    let out = output_within(
        home.command(Path::new(BIN), &project, &[bin])
            .args(["cache", "get"])
            .env("FAKE_LAKE_LOG", &log)
            .env("ZAN_OFFLINE", "1"),
    );
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains(&format!("{MISSING_NOTE}, so zan clones the packages first")),
        "{stderr}"
    );
    assert!(!log.exists(), "{stderr}");
    let mathlib = project.join(".lake/packages/mathlib");
    assert!(mathlib.join("Mathlib.lean").is_file(), "{stderr}");
    assert_eq!(git(&home, &mathlib, &["rev-parse", "HEAD"]), rev);
    assert_eq!(fs::read_to_string(&local).unwrap(), "-- my change\n");
    // Then zan hashed Mathlib. It is offline, so the file is missing.
    assert!(stderr.contains("Z0101"), "{stderr}");
}

// When the manifest alone does not say what to clone, Lake does it, as
// before.
#[test]
fn cache_get_lets_lake_clone_when_the_manifest_is_not_enough() {
    // The name of the case, the manifest and the environment.
    type Case<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)]);
    let old = MATHLIB_MANIFEST
        .replace(r#""version": "1.1.0""#, r#""version": 7"#)
        .replace(r#""scope": "leanprover-community", "#, "");
    let cases: [Case; 3] = [
        ("overrides", MATHLIB_MANIFEST, &[]),
        ("url map", MATHLIB_MANIFEST, &[("LAKE_PKG_URL_MAP", "{}")]),
        ("old manifest", &old, &[]),
    ];
    for (case, manifest, vars) in cases {
        let home = Home::new();
        let project = home.dir("p");
        home.file("p/lean-toolchain", "v4.37.1\n");
        home.file("p/lake-manifest.json", manifest);
        home.file("p/lakefile.lean", "-- p\n");
        if case == "overrides" {
            home.file("p/.lake/package-overrides.json", NO_OVERRIDES);
        }
        home.program("v4.37.1", "lake", CLONING_LAKE);
        home.program("v4.37.1", "leantar", "cat > /dev/null\n");
        let log = home.root.join("lake.log");
        let lake = home.proxy("bin", "lake");
        let bin = lake.parent().unwrap();
        let server = Server::start(&ltar_body(), Answer::Body);
        let out = output_within(
            home.command(Path::new(BIN), &project, &[bin])
                .args(["cache", "get"])
                .env("FAKE_LAKE_LOG", &log)
                .env("MATHLIB_CACHE_GET_URL", server.url())
                .envs(vars.iter().copied()),
        );
        let stderr = text(&out.stderr);
        assert_eq!(
            fs::read_to_string(&log).unwrap_or_default(),
            "env\n",
            "{case}: {stderr}"
        );
        assert!(
            stderr.contains(&format!(
                "{MISSING_NOTE}, so Lake clones the packages first"
            )),
            "{case}: {stderr}"
        );
        assert!(server.requests() > 0, "{case}: {stderr}");
    }
}

#[test]
fn cache_get_reports_a_failed_clone_of_zan() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.37.1\n");
    home.file("p/lakefile.lean", "-- p\n");
    let missing = home.root.join("nonexistent");
    home.file(
        "p/lake-manifest.json",
        &project_manifest(&[git_entry(
            "mathlib",
            &format!("file://{}", missing.display()),
            "1111111111111111111111111111111111111111",
        )]),
    );
    home.program("v4.37.1", "leantar", "cat > /dev/null\n");
    let out = output_within(
        home.command(Path::new(BIN), &project, &[])
            .args(["cache", "get"])
            .env("ZAN_OFFLINE", "1"),
    );
    assert!(!out.status.success());
    let stderr = text(&out.stderr);
    assert_eq!(errors(&stderr), 1, "{stderr}");
    assert!(stderr.contains("nonexistent"), "{stderr}");
    assert!(!project.join(".lake/packages/mathlib").exists());
}

#[test]
fn offline_cache_get_without_the_toolchain_gives_one_error() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.36.0\n");
    home.file("p/lakefile.lean", "-- p\n");
    home.file("p/lake-manifest.json", MATHLIB_MANIFEST);
    mathlib_on_disk(&home, "v4.36.0");
    let out = output_within(
        home.command(Path::new(BIN), &project, &[])
            .args(["cache", "get"])
            .env("ZAN_OFFLINE", "1"),
    );
    assert_eq!(out.status.code(), Some(1));
    let stderr = text(&out.stderr);
    assert_eq!(errors(&stderr), 1, "{stderr}");
    assert!(stderr.contains("Z0101"), "{stderr}");
    assert!(
        !home
            .root
            .join("cache/toolchains-v1/leanprover--lean4---v4.36.0")
            .exists()
    );
}

// `--link-mode copy` gives the project its own copy of each file that a
// Mathlib build tree linked. This needs no network, so it works offline.
// With no link mode, zan keeps the links.
#[test]
fn cache_get_with_link_mode_copy_copies_the_linked_files_offline() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.37.1\n");
    home.file("p/lakefile.lean", "-- p\n");
    home.file("p/lake-manifest.json", MATHLIB_MANIFEST);
    mathlib_on_disk(&home, "v4.37.1");
    home.program("v4.37.1", "leantar", "cat > /dev/null\n");
    let record = home.file(
        "p/.lake/zan/mathlib-tree-v1",
        &format!("{}\n", "a".repeat(64)),
    );
    let tree = [
        home.file("tree/A.ilean", "ilean"),
        home.file("tree/A.olean", "olean"),
    ];
    let lib = project.join(MATHLIB_LIB);
    fs::create_dir_all(&lib).unwrap();
    for file in &tree {
        fs::set_permissions(file, fs::Permissions::from_mode(0o444)).unwrap();
        fs::hard_link(file, lib.join(file.file_name().unwrap())).unwrap();
    }
    let get = |args: &[&str]| {
        let out = output_within(
            home.command(Path::new(BIN), &project, &[])
                .args(args)
                .args(["cache", "get"])
                .env("ZAN_OFFLINE", "1")
                .env_remove("ZAN_LINK_MODE"),
        );
        text(&out.stderr)
    };

    let stderr = get(&[]);
    assert!(!stderr.contains("Copied"), "{stderr}");
    assert!(record.is_file(), "{stderr}");
    assert_eq!(fs::metadata(lib.join("A.olean")).unwrap().nlink(), 2);

    let stderr = get(&["--link-mode", "copy"]);
    assert!(
        stderr.contains("Copied 2 build files that a Mathlib build tree linked into the project"),
        "{stderr}"
    );
    assert!(!record.exists(), "{stderr}");
    for file in &tree {
        let meta = fs::metadata(file).unwrap();
        assert_eq!((meta.mode() & 0o777, meta.nlink()), (0o444, 1));
        let name = file.file_name().unwrap();
        let mine = fs::metadata(lib.join(name)).unwrap();
        assert_eq!((mine.mode() & 0o777, mine.nlink()), (0o644, 1));
        assert_eq!(fs::read(lib.join(name)).unwrap(), fs::read(file).unwrap());
    }

    // With no record, the next get copies nothing.
    let stderr = get(&["--link-mode", "copy"]);
    assert!(!stderr.contains("Copied"), "{stderr}");
}

/// A command for `zan cache get` in `p` that gets the files from `server`.
/// Every request to another computer goes to `proxy`, so no test reaches
/// the network.
fn get_from(home: &Home, server: &Server, proxy: &str) -> Command {
    let mut command = home.command(Path::new(BIN), &home.root.join("p"), &[]);
    command
        .args(["cache", "get"])
        .env("MATHLIB_CACHE_GET_URL", server.url())
        .env_remove("MATHLIB_CACHE_DIR")
        .env_remove("MATHLIB_CACHE_BASE_URL")
        .env("HTTPS_PROXY", proxy)
        .env("HTTP_PROXY", proxy)
        .env("ALL_PROXY", proxy)
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .env("ZAN_HTTP_TIMEOUT", "5");
    command
}

// The server answers each request, and has no file: zan got nothing, so
// that is an error and not a summary of the plan.
#[test]
fn a_get_of_no_file_is_an_error() {
    let home = Home::new();
    home.file("p/lean-toolchain", "v4.36.0\n");
    home.file("p/lakefile.lean", "-- p\n");
    home.file("p/lake-manifest.json", MATHLIB_MANIFEST);
    mathlib_on_disk(&home, "v4.36.0");
    home.program("v4.36.0", "leantar", "cat > /dev/null\n");
    let server = Server::start(&ltar_body(), Answer::First(0));
    let out = output_within(&mut get_from(&home, &server, "http://127.0.0.1:9"));
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert_eq!(errors(&stderr), 1, "{stderr}");
    assert!(
        stderr.contains("the cache server does not have any of the 1 file, so zan got no file"),
        "{stderr}"
    );
    assert!(!stderr.contains("Got the Mathlib cache"), "{stderr}");
    assert_eq!(server.requests(), 1, "{stderr}");
}

/// The directory of v4.36.0 in the store of `home`, and its lock file.
fn v4_36_dirs(home: &Home) -> (PathBuf, PathBuf) {
    let toolchains = home.root.join("cache/toolchains-v1");
    let name = "leanprover--lean4---v4.36.0";
    (
        toolchains.join(name),
        toolchains.join(format!("{name}.lock")),
    )
}

/// Run `zan cache get` in a Mathlib project with v4.36.0, which is not
/// installed. Each cache file gives `403 Forbidden` after 1 second, and
/// the archive of the toolchain comes from `toolchains`. The get must
/// fail at once, with its own error, and not wait for the install.
fn a_failed_get(home: &Home, toolchains: &Server) -> String {
    home.file("p/lean-toolchain", "v4.36.0\n");
    home.file("p/lakefile.lean", "-- p\n");
    home.file("p/lake-manifest.json", MATHLIB_MANIFEST);
    mathlib_on_disk(home, "v4.36.0");
    let cache = Server::start(&ltar_body(), Answer::Forbidden);
    let start = std::time::Instant::now();
    let out = output_within(
        get_from(home, &cache, "http://127.0.0.1:9")
            .env("ZAN_MIRROR", format!("toolchains={}", toolchains.url())),
    );
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(cache.requests() > 0, "{stderr}");
    assert!(stderr.contains("403"), "{stderr}");
    assert!(!stderr.contains("waiting for the install"), "{stderr}");
    assert!(
        start.elapsed() < Duration::from_secs(20),
        "{:?}: {stderr}",
        start.elapsed()
    );
    let (dir, _) = v4_36_dirs(home);
    assert!(!dir.exists(), "{stderr}");
    stderr
}

// zan installs the toolchain in the same process. A failed get stops the
// download: no toolchain and no staging directory stay, and the lock is
// free. The slow download alone would take 2 minutes.
#[test]
fn a_failed_get_stops_the_install_of_the_toolchain() {
    let home = Home::new();
    let toolchains = Server::start(b"", Answer::Trickle);
    let stderr = a_failed_get(&home, &toolchains);
    assert_eq!(toolchains.requests(), 1, "{stderr}");
    let (_, lock) = v4_36_dirs(&home);
    let lock = fs::File::open(lock).unwrap();
    assert!(lock.try_lock().is_ok(), "{stderr}");
    let tmp = home.root.join("cache/tmp");
    let left: Vec<_> = fs::read_dir(&tmp).map_or_else(
        |_| Vec::new(),
        |entries| entries.map(|e| e.unwrap().file_name()).collect(),
    );
    assert!(left.is_empty(), "{left:?}: {stderr}");
}

// Another process installs the toolchain and holds its lock. A failed get
// stops its wait for the lock, and the other process keeps it.
#[test]
fn a_failed_get_stops_its_wait_for_another_install() {
    let home = Home::new();
    let toolchains = Server::start(b"", Answer::Trickle);
    let (_, lock) = v4_36_dirs(&home);
    fs::create_dir_all(lock.parent().unwrap()).unwrap();
    let other = fs::File::create(&lock).unwrap();
    other.lock().unwrap();
    let stderr = a_failed_get(&home, &toolchains);
    assert_eq!(toolchains.requests(), 0, "{stderr}");
    let again = fs::File::open(&lock).unwrap();
    assert!(again.try_lock().is_err(), "{stderr}");
    drop(other);
}

// The server has 1 of the 3 files. The summary gives the true numbers.
#[test]
fn a_get_with_missing_files_says_how_many_it_got() {
    let home = Home::new();
    home.file("p/lean-toolchain", "v4.36.0\n");
    home.file("p/lakefile.lean", "-- p\n");
    home.file("p/lake-manifest.json", MATHLIB_MANIFEST);
    mathlib_on_disk(&home, "v4.36.0");
    let m = "p/.lake/packages/mathlib";
    home.file(
        &format!("{m}/Mathlib.lean"),
        "import Mathlib.A\nimport Mathlib.B\n",
    );
    home.file(&format!("{m}/Mathlib/A.lean"), "-- A\n");
    home.file(&format!("{m}/Mathlib/B.lean"), "-- B\n");
    home.program("v4.36.0", "leantar", "cat > /dev/null\n");
    let server = Server::start(&ltar_body(), Answer::First(1));
    let out = output_within(&mut get_from(&home, &server, "http://127.0.0.1:9"));
    let stderr = text(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(server.requests(), 3, "{stderr}");
    assert!(
        stderr.contains("Got the Mathlib cache for 1 of 3 modules"),
        "{stderr}"
    );
    assert!(
        stderr.contains("the cache server does not have 2 files"),
        "{stderr}"
    );
}

// Without `Cache/IO.lean`, zan cannot compute the names of the files. It
// says so in one line and runs Mathlib's own `lake exe cache get`, with
// its exit code.
#[test]
fn without_the_cache_key_mathlib_gets_the_files() {
    let warning = "Mathlib has no `Cache/IO.lean`. zan runs Mathlib's own `lake exe cache get`";
    for (lake_exit, code) in [(0, Some(0)), (7, Some(1))] {
        let home = Home::new();
        home.file("p/lean-toolchain", "v4.36.0\n");
        home.file("p/lakefile.lean", "-- p\n");
        home.file("p/lake-manifest.json", MATHLIB_MANIFEST);
        mathlib_on_disk(&home, "v4.36.0");
        fs::remove_dir_all(home.root.join("p/.lake/packages/mathlib/Cache")).unwrap();
        let log = home.root.join("lake.log");
        home.program(
            "v4.36.0",
            "lake",
            &format!(
                "printf '%s\\n' \"$*\" >> '{}'\nexit {lake_exit}\n",
                log.display()
            ),
        );
        home.program("v4.36.0", "leantar", "cat > /dev/null\n");
        let server = Server::start(&ltar_body(), Answer::Body);
        let out = output_within(&mut get_from(&home, &server, "http://127.0.0.1:9"));
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), code, "{stderr}");
        assert_eq!(stderr.matches(warning).count(), 1, "{stderr}");
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            "exe cache get\n",
            "{stderr}"
        );
        assert_eq!(server.requests(), 0, "{stderr}");
        assert!(!stderr.contains("Got the Mathlib cache"), "{stderr}");
        if lake_exit != 0 {
            assert!(
                stderr.contains("Mathlib's `lake exe cache get` failed"),
                "{stderr}"
            );
        }
    }
}

// The toolchain install fails while the files download. zan starts no
// more downloads, gives the error of the install once, and keeps the files
// that it has for the next run. The install fails at once here, so the
// one file can come before or after the failure.
#[test]
fn a_failed_install_keeps_the_downloaded_files() {
    let home = Home::new();
    home.file("p/lean-toolchain", "v4.36.0\n");
    home.file("p/lakefile.lean", "-- p\n");
    home.file("p/lake-manifest.json", MATHLIB_MANIFEST);
    mathlib_on_disk(&home, "v4.36.0");
    let server = Server::start(&ltar_body(), Answer::Body);
    // Nothing listens on port 9, so the install fails.
    let out = output_within(&mut get_from(&home, &server, "http://127.0.0.1:9"));
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert_eq!(errors(&stderr), 1, "{stderr}");
    assert!(
        stderr.contains("installing leanprover/lean4:v4.36.0"),
        "{stderr}"
    );
    let requests = server.requests();
    assert!(requests <= 1, "{stderr}");
    assert_eq!(archives(&home).len(), requests, "{stderr}");

    // With the toolchain, the next run gets the file if it is not there
    // yet, and unpacks it.
    let unpacks = home.root.join("leantar.log");
    home.program(
        "v4.36.0",
        "leantar",
        &format!("cat > /dev/null\necho \"$*\" >> '{}'\n", unpacks.display()),
    );
    let out = output_within(&mut get_from(&home, &server, "http://127.0.0.1:9"));
    let stderr = text(&out.stderr);
    assert_eq!(server.requests(), 1, "{stderr}");
    assert_eq!(
        fs::read_to_string(&unpacks)
            .unwrap_or_default()
            .lines()
            .count(),
        1,
        "{stderr}"
    );
}

// Ctrl+C while the install hangs and the files are already in the cache:
// zan stops, and the next run finds the files.
#[test]
fn ctrl_c_during_the_install_keeps_the_downloaded_files() {
    let home = Home::new();
    home.file("p/lean-toolchain", "v4.36.0\n");
    home.file("p/lakefile.lean", "-- p\n");
    home.file("p/lake-manifest.json", MATHLIB_MANIFEST);
    mathlib_on_disk(&home, "v4.36.0");
    let server = Server::start(&ltar_body(), Answer::Body);
    let proxy = Server::start(b"", Answer::Hang);
    let out = interrupt_when(&mut get_from(&home, &server, &proxy.url()), || {
        proxy.requests() > 0 && archives(&home).len() == 1
    });
    assert_eq!(out.status.signal(), Some(2), "{}", text(&out.stderr));
    assert_eq!(archives(&home).len(), 1);
    assert!(
        !home
            .root
            .join("cache/toolchains-v1/leanprover--lean4---v4.36.0")
            .exists()
    );
}

// Ctrl+C in the middle of a download, after Lake cloned the packages:
// zan stops and leaves no part of the file in the cache.
#[test]
fn ctrl_c_after_lake_stops_the_download() {
    let home = Home::new();
    home.file("p/lean-toolchain", "v4.37.1\n");
    home.file("p/lakefile.lean", "-- p\n");
    home.file("p/lake-manifest.json", MATHLIB_MANIFEST);
    // With overrides, Lake clones the packages.
    home.file("p/.lake/package-overrides.json", NO_OVERRIDES);
    home.program("v4.37.1", "lake", CLONING_LAKE);
    home.program("v4.37.1", "leantar", "cat > /dev/null\n");
    let log = home.root.join("lake.log");
    let server = Server::start(&ltar_body(), Answer::Stall);
    let mut command = get_from(&home, &server, "http://127.0.0.1:9");
    command.env("FAKE_LAKE_LOG", &log);
    let out = interrupt_when(&mut command, || server.requests() > 0);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.signal(), Some(2), "{stderr}");
    assert_eq!(fs::read_to_string(&log).unwrap(), "env\n");
    assert_eq!(archives(&home), Vec::<PathBuf>::new());
}

// zan was started with Ctrl+C ignored, as `nohup` or `trap '' INT` do. After
// Lake cloned the packages, Ctrl+C must still not stop zan.
#[test]
fn ignored_ctrl_c_stays_ignored_after_lake() {
    let home = Home::new();
    home.file("p/lean-toolchain", "v4.37.1\n");
    home.file("p/lakefile.lean", "-- p\n");
    home.file("p/lake-manifest.json", MATHLIB_MANIFEST);
    home.file("p/.lake/package-overrides.json", NO_OVERRIDES);
    home.program("v4.37.1", "lake", CLONING_LAKE);
    // zan writes the list of files to `leantar`, so it must read it.
    home.program("v4.37.1", "leantar", "cat > /dev/null\n");
    let log = home.root.join("lake.log");
    let server = Server::start(&ltar_body(), Answer::Late);
    let mut zan = get_from(&home, &server, "http://127.0.0.1:9");
    zan.env("FAKE_LAKE_LOG", &log);
    // `exec` keeps the process, so the signal goes to zan.
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", "trap '' INT; exec \"$@\"", "sh"])
        .arg(zan.get_program())
        .args(zan.get_args());
    for (key, value) in zan.get_envs() {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
    command.current_dir(zan.get_current_dir().unwrap());
    let out = interrupt_when(&mut command, || server.requests() > 0);
    let stderr = text(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(fs::read_to_string(&log).unwrap(), "env\n");
    assert_eq!(archives(&home).len(), 1, "{stderr}");
}

/// A fake probe: it counts its runs in `runs` next to it, fails for a
/// lakefile with `FAIL`, and else writes a package with no requirements.
const FAKE_PROBE: &str = r#"#!/bin/sh
here=$(dirname "$0")
echo run >> "$here/runs"
out="" ws=. rel=. file=lakefile.lean
while [ $# -gt 0 ]; do
  case "$1" in
    --out) out=$2 ;;
    --ws) ws=$2 ;;
    --rel-dir) rel=$2 ;;
    --file) file=$2 ;;
  esac
  shift 2
done
cfg="$ws/$rel/$file"
: > "$out"
if grep -q FAIL "$cfg"; then
  echo "$cfg:1:0: error: unknown identifier 'boom'" >&2
  exit 1
fi
printf '{"schema":"zan-probe/1","probe":{"epoch":EPOCH,"lean_githash":"GITHASH","platform":"test"},"package":{"name":"p"},"requires":[],"lean_libs":[],"lean_exes":[],"input_files":[],"input_dirs":[],"custom_targets":[],"facets":[],"scripts":[],"cache_services":[],"post_update_hooks":0,"default_targets":[],"inputs":{"lakefile":"%s","imports":[],"options":{}},"lake_constants":{}}\n' "$file" > "$out"
"#;

/// The files of `lib/lean` in the toolchain `v4.38.0-rc2` that zan reads
/// for the probe: an `Init.olean` with `githash`, and empty libraries.
/// Gives the directory of the toolchain.
fn libs_of_rc2(home: &Home, githash: &str) -> PathBuf {
    let toolchain = home
        .root
        .join("cache/toolchains-v1/leanprover--lean4---v4.38.0-rc2");
    let lib = toolchain.join("lib/lean");
    fs::create_dir_all(&lib).unwrap();
    let mut header = [0u8; 88];
    header[..5].copy_from_slice(b"olean");
    header[5] = 2;
    header[7..17].copy_from_slice(b"4.38.0-rc2");
    header[40..80].copy_from_slice(githash.as_bytes());
    fs::write(lib.join("Init.olean"), header).unwrap();
    fs::write(lib.join("Lake.olean"), b"").unwrap();
    for name in ["Lake_shared", "Init_shared", "leanshared"] {
        fs::write(lib.join(format!("lib{name}.so")), b"").unwrap();
    }
    toolchain
}

/// The `require` of mathlib, as the probe writes it.
const MATHLIB_REQUIRE: &str = r#"{"name":"mathlib","scope":"leanprover-community","version":null,"src":null,"options":{},"static":true,"pos":null}"#;

/// A built probe for `githash` that names the package as `--name` says. The
/// package `p` requires mathlib. Gives the directory of all probes and the
/// directory of this probe.
fn named_probe(home: &Home, githash: &str) -> (PathBuf, PathBuf) {
    let epoch = zan_probe::for_githash(githash).unwrap();
    let probes = home.root.join("cache/tools-v1/probe");
    let dir = probes.join(epoch.number.to_string()).join(githash);
    let text_of_probe = FAKE_PROBE
        .replace("GITHASH", githash)
        .replace("EPOCH", &epoch.number.to_string())
        .replace(
            "    --file) file=$2 ;;\n",
            "    --file) file=$2 ;;\n    --name) name=$2 ;;\n",
        )
        .replace("out=\"\" ws=.", "name=p out=\"\" ws=.")
        .replace(
            r#""package":{"name":"p"}"#,
            r#""package":{"name":"'"$name"'"}"#,
        )
        .replace(
            ": > \"$out\"\n",
            &format!(
                ": > \"$out\"\nrequires=\n[ \"$name\" = p ] && requires='{MATHLIB_REQUIRE}'\n"
            ),
        )
        .replace(r#""requires":[]"#, r#""requires":['"$requires"']"#);
    assert!(text_of_probe.contains("--name) name=$2"), "{text_of_probe}");
    assert!(text_of_probe.contains("\"$name\""), "{text_of_probe}");
    assert!(text_of_probe.contains("requires='{"), "{text_of_probe}");
    assert!(text_of_probe.contains("\"$requires\""), "{text_of_probe}");
    home.program_file(
        dir.join("zan-probe")
            .strip_prefix(&home.root)
            .unwrap()
            .to_str()
            .unwrap(),
        &text_of_probe,
    );
    fs::write(
        dir.join("source.b3"),
        epoch.source_hash().to_hex().as_bytes(),
    )
    .unwrap();
    (probes, dir)
}

// The gate of the proxy reads a `lakefile.lean` with no saved output with
// the probe, but only if the probe is built: it does not compile it before
// Lake. The probe saves its output, so the next `lake build` does not run
// it again. If the probe fails, Lake runs and gives its own error, and zan
// says nothing (with `-v`, one note).
#[test]
fn the_build_gate_runs_the_probe_only_when_it_is_built() {
    const GITHASH: &str = "f0762daa887268d43a6198ba4c4eed7f8e3ad59b";
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.38.0-rc2\n");
    home.file("p/lakefile.lean", "import Lake\nopen Lake DSL\npackage p\n");
    home.file("p/lake-manifest.json", MATHLIB_MANIFEST);
    // zan does not get a package that is there.
    home.file(
        "p/.lake/packages/mathlib/.git/HEAD",
        "1111111111111111111111111111111111111111\n",
    );
    home.program("v4.38.0-rc2", "lake", ECHO_LAKE);
    // A `lean` that counts its runs: a compile of the probe would run it.
    home.program(
        "v4.38.0-rc2",
        "lean",
        "echo run >> \"$(dirname \"$0\")/../lean-runs\"; exit 1\n",
    );
    let toolchain = libs_of_rc2(&home, GITHASH);
    let lake = home.proxy("bin", "lake");
    let bin = lake.parent().unwrap();
    let run = |verbose: bool| {
        let mut command = home.command(&lake, &project, &[bin]);
        command
            .arg("build")
            .env_remove("ZAN_BUILD_GATE")
            .env("EXIT", "3");
        if verbose {
            command.arg("-v");
        }
        let out = command.output().unwrap();
        assert_eq!(out.status.code(), Some(3), "{}", text(&out.stderr));
        assert!(
            text(&out.stdout).contains("arg:build\n"),
            "{}",
            text(&out.stdout)
        );
        text(&out.stderr)
    };
    let note = "note: the build gate of zan does not check this build: ";

    // No probe: zan does not compile it, and Lake runs.
    assert_eq!(run(false), "");
    assert!(run(true).starts_with(note));
    assert!(
        !toolchain.join("lean-runs").exists(),
        "zan compiled the probe"
    );

    // A built probe runs one time, and the next build takes its output.
    let epoch = zan_probe::for_githash(GITHASH).unwrap();
    let dir = home
        .root
        .join("cache/tools-v1/probe")
        .join(epoch.number.to_string())
        .join(GITHASH);
    let text_of_probe = FAKE_PROBE
        .replace("GITHASH", GITHASH)
        .replace("EPOCH", &epoch.number.to_string());
    home.program_file(
        dir.join("zan-probe")
            .strip_prefix(&home.root)
            .unwrap()
            .to_str()
            .unwrap(),
        &text_of_probe,
    );
    fs::write(
        dir.join("source.b3"),
        epoch.source_hash().to_hex().as_bytes(),
    )
    .unwrap();
    let runs = || fs::read_to_string(dir.join("runs")).map_or(0, |s| s.lines().count());
    run(false);
    assert_eq!(runs(), 1);
    run(false);
    assert_eq!(runs(), 1, "the second build ran the probe again");
    assert!(
        !toolchain.join("lean-runs").exists(),
        "zan compiled the probe"
    );

    // A lakefile that the probe cannot read: Lake gives the error.
    home.file(
        "p/lakefile.lean",
        "import Lake\nopen Lake DSL\npackage p\n-- FAIL\n",
    );
    assert_eq!(run(false), "");
    assert_eq!(runs(), 2);
    let stderr = run(true);
    assert!(stderr.starts_with(note), "{stderr}");
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
}

// The load of the gate after `lake build --no-build` does not compile the
// probe either. A first build with a built probe saves the probe outputs
// of the two `lakefile.toml`. Then the probe is not built, the clone of
// mathlib is not at the commit of the manifest, and the record of `zan
// cache get` makes the moved check unsure, so the gate lets Lake check out
// the commit. That commit has a `lakefile.lean` with no saved output, so
// zan cannot plan, and Lake runs the build with the warning.
#[test]
fn the_build_gate_does_not_compile_the_probe_after_lake_checks_out() {
    const GITHASH: &str = "f0762daa887268d43a6198ba4c4eed7f8e3ad59b";
    const REV: &str = "1111111111111111111111111111111111111111";
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.38.0-rc2\n");
    home.file(
        "p/lakefile.toml",
        "name = \"p\"\n\n[[require]]\nname = \"mathlib\"\nscope = \"leanprover-community\"\n",
    );
    // With no extension, Lake takes `lakefile.lean`, else `lakefile.toml`.
    home.file(
        "p/lake-manifest.json",
        &MATHLIB_MANIFEST.replace("\"lakefile.lean\"", "\"lakefile\""),
    );
    let clone = project.join(".lake/packages/mathlib");
    home.file(
        "p/.lake/packages/mathlib/lakefile.toml",
        "name = \"mathlib\"\n",
    );
    home.file("p/.lake/packages/mathlib/.git/HEAD", &format!("{REV}\n"));
    // `lake build --no-build` checks out the commit of the manifest, which
    // has a `lakefile.lean`.
    home.program(
        "v4.38.0-rc2",
        "lake",
        &format!(
            r#"echo "$*" >> "$FAKE_LAKE_LOG"
if [ "$2" = --no-build ]; then
  printf '%s\n' {REV} > .lake/packages/mathlib/.git/HEAD
  printf 'import Lake\nopen Lake DSL\npackage mathlib\n' > .lake/packages/mathlib/lakefile.lean
fi
"#
        ),
    );
    // A `lean` that counts its runs: a compile of the probe would run it.
    home.program(
        "v4.38.0-rc2",
        "lean",
        "echo run >> \"$(dirname \"$0\")/../lean-runs\"; exit 1\n",
    );
    let toolchain = libs_of_rc2(&home, GITHASH);
    // A built probe that names the package as `--name` says.
    let (probes, dir) = named_probe(&home, GITHASH);
    let log = home.root.join("lake.log");
    let lake = home.proxy("bin", "lake");
    let bin = lake.parent().unwrap();
    let build = || {
        let out = home
            .command(&lake, &project, &[bin])
            .arg("build")
            .env_remove("ZAN_BUILD_GATE")
            .env("FAKE_LAKE_LOG", &log)
            .output()
            .unwrap();
        let stderr = text(&out.stderr);
        assert!(out.status.success(), "{stderr}");
        let lake = fs::read_to_string(&log).unwrap();
        fs::remove_file(&log).unwrap();
        (lake, stderr)
    };
    let runs = || fs::read_to_string(dir.join("runs")).map_or(0, |s| s.lines().count());

    // The first build saves the outputs of the two lakefiles.
    assert_eq!(build().0, "build\n");
    assert_eq!(runs(), 2);

    fs::remove_dir_all(&probes).unwrap();
    home.file(
        "p/.lake/packages/mathlib/.git/HEAD",
        "2222222222222222222222222222222222222222\n",
    );
    home.file(
        "p/.lake/zan/cache-get-v2.json",
        &format!(
            r#"{{"rev":"{REV}","toolchain":"leanprover/lean4:v4.38.0-rc2","missing":0,"needed":false}}"#
        ),
    );
    let (lake, stderr) = build();
    assert_eq!(lake, "build --no-build\nbuild\n", "{stderr}");
    assert!(clone.join("lakefile.lean").exists());
    assert!(
        stderr.contains("zan cannot tell if Lake compiles modules of `mathlib`"),
        "{stderr}"
    );
    assert!(
        !toolchain.join("lean-runs").exists(),
        "zan compiled the probe: {stderr}"
    );
    assert!(!probes.exists(), "{stderr}");
}

/// A Lake that writes its arguments and its environment, with no
/// `ZAN_BUILD_GATE`, and exits with `$EXIT`.
const ECHO_LAKE: &str = r#"for arg in "$@"; do printf 'arg:%s\n' "$arg"; done
env | grep -v '^ZAN_BUILD_GATE=' | sort
exit "${EXIT:-0}"
"#;

// Case 13 of the build gate: with no `ZAN_BUILD_GATE`, the proxy runs Lake
// with no check for each flag, target and state that the gate does not
// know. Lake then gets the same arguments and environment, and zan exits
// with the same code, as with no gate.
#[test]
fn the_build_gate_lets_lake_run_when_it_cannot_check() {
    let home = Home::new();
    let project = home.dir("p");
    home.file("p/lean-toolchain", "v4.37.1\n");
    home.file("p/lakefile.toml", "name = \"p\"\n");
    home.file("p/lake-manifest.json", MATHLIB_MANIFEST);
    home.program("v4.37.1", "lake", ECHO_LAKE);
    let lake = home.proxy("bin", "lake");
    let bin = lake.parent().unwrap();
    let lines = [
        "build -K x=1",
        "build -R",
        "build --reconfigure",
        "build --old",
        "build -H",
        "build --rehash",
        "build --no-build",
        "build --no-cache",
        "build --try-cache",
        "-f other.lean build",
        "build -U",
        "build --unknown-flag",
        "build -- A",
    ];
    let run = |line: &str, gate: bool| {
        let mut command = home.command(&lake, &project, &[bin]);
        command.args(line.split_whitespace()).env("EXIT", "3");
        if gate {
            command.env_remove("ZAN_BUILD_GATE");
        } else {
            command.env("ZAN_BUILD_GATE", "0");
        }
        command.output().unwrap()
    };
    let check = |line: &str| {
        let without = run(line, false);
        let with = run(line, true);
        assert_eq!(without.status.code(), Some(3), "{line}");
        assert_eq!(with.status.code(), Some(3), "{line}");
        assert_eq!(text(&with.stdout), text(&without.stdout), "{line}");
        assert!(
            text(&with.stdout).contains("arg:build\n"),
            "{line}: {}",
            text(&with.stdout)
        );
        with
    };
    for line in lines {
        let with = check(line);
        assert_eq!(text(&with.stderr), "", "{line}");
    }
    // The clone is at the commit of the manifest, but zan has no saved
    // output of the probe and no built probe: the gate cannot plan, and
    // Lake runs.
    home.file(
        "p/.lake/packages/mathlib/.git/HEAD",
        "1111111111111111111111111111111111111111\n",
    );
    for line in ["build", "build -q A", "build A"] {
        let with = check(line);
        assert_eq!(text(&with.stderr), "", "{line}");
    }
    // With `-v`, the proxy says why it did not check the build.
    let note = "note: the build gate of zan does not check this build: ";
    for line in ["build -v -K x=1", "build -v", "-v build --old"] {
        let stderr = text(&check(line).stderr);
        assert!(stderr.starts_with(note), "{line}: {stderr}");
    }
}
