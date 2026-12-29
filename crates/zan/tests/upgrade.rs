//! `zan upgrade` on local Git repositories. The toolchains are fake: their
//! `lake` writes its arguments to a file and does what the test says. No
//! test uses the network.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod common;

const BIN: &str = env!("CARGO_BIN_EXE_zan");

const V37: &str = "leanprover/lean4:v4.37.0";
const V38: &str = "leanprover/lean4:v4.38.0";

/// The lakefile of the workspace before the `require`s.
const APP: &str = "name = \"app\"\n\n[[lean_lib]]\nname = \"App\"\n";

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
        fs::create_dir_all(home.root.join("home")).unwrap();
        fs::write(
            home.gitconfig(),
            "[user]\n\tname = zan test\n\temail = test@example.invalid\n\
             [init]\n\tdefaultBranch = main\n\
             [advice]\n\tdetachedHead = false\n\
             [protocol \"file\"]\n\tallow = always\n\
             [core]\n\tautocrlf = false\n",
        )
        .unwrap();
        home
    }

    fn gitconfig(&self) -> PathBuf {
        self.root.join("home").join(".gitconfig")
    }

    fn env(&self, command: &mut Command) {
        command
            .env("HOME", self.root.join("home"))
            .env("USERPROFILE", self.root.join("home"))
            .env("GIT_CONFIG_GLOBAL", self.gitconfig())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("LC_ALL", "C");
    }

    /// The command `zan args` in `cwd`.
    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        command
            .args(args)
            .current_dir(cwd)
            .env_remove("ZAN_JSON")
            .env_remove("ZAN_COLOR")
            .env_remove("ZAN_OFFLINE")
            .env_remove("ZAN_TOOLCHAIN")
            .env_remove("ELAN_TOOLCHAIN")
            .env_remove("LAKE_PKG_URL_MAP")
            .env_remove("LAKE_SANDBOX")
            .env_remove("LAKE_INADVISABLY_NO_SANDBOX")
            .env("NO_COLOR", "1")
            .env("ZAN_CACHE_DIR", self.root.join("cache"))
            .env("ZAN_CONFIG_DIR", self.root.join("config"))
            .env("ZAN_HOME", self.root.join("data"))
            .env("ELAN_HOME", self.root.join("elan"))
            // No test may reach Reservoir.
            .env("RESERVOIR_API_URL", "http://127.0.0.1:9/api/v1");
        self.env(&mut command);
        command
    }

    fn zan(&self, cwd: &Path, args: &[&str]) -> Output {
        self.command(cwd, args).output().unwrap()
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let mut command = Command::new("git");
        command.arg("-C").arg(dir).args(args);
        self.env(&mut command);
        let out = command.output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", text(&out.stderr));
        text(&out.stdout).trim().to_owned()
    }

    fn dir(&self, rel: &str) -> PathBuf {
        let dir = self.root.join(rel);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A Git repository `name` with one commit and one tag for each of
    /// `tags`, a tag and its toolchain. `more` goes at the end of each
    /// lakefile. Gives the `file://` URL and the commit of each tag.
    fn tagged(&self, name: &str, tags: &[(&str, &str)], more: &str) -> (String, Vec<String>) {
        let dir = self.dir(&format!("up/{name}"));
        self.git(&dir, &["init", "-q"]);
        let mut commits = Vec::new();
        for (tag, toolchain) in tags {
            fs::write(
                dir.join("lakefile.toml"),
                format!("name = \"{name}\"\n{more}"),
            )
            .unwrap();
            fs::write(dir.join("lean-toolchain"), format!("{toolchain}\n")).unwrap();
            fs::write(dir.join("version"), tag).unwrap();
            self.git(&dir, &["add", "-A"]);
            self.git(&dir, &["commit", "-q", "-m", tag]);
            self.git(&dir, &["tag", tag]);
            commits.push(self.git(&dir, &["rev-parse", "HEAD"]));
        }
        (file_url(&dir), commits)
    }

    /// A workspace `app` with the toolchain `toolchain` and a `require` of
    /// each of `requires`, a name, a URL and a revision.
    fn workspace(&self, toolchain: &str, requires: &[(&str, &str, &str)]) -> PathBuf {
        let ws = self.dir("ws");
        let mut lakefile = APP.to_owned();
        for (name, url, rev) in requires {
            write!(
                lakefile,
                "\n[[require]]\nname = \"{name}\"\ngit = \"{url}\"\nrev = \"{rev}\"\n"
            )
            .unwrap();
        }
        fs::write(ws.join("lakefile.toml"), lakefile).unwrap();
        fs::write(ws.join("lean-toolchain"), format!("{toolchain}\n")).unwrap();
        ws
    }
}

/// An installed toolchain `name` that says it is Lean `version`. Its
/// `lean` and `lake` write their arguments to `runs`. Then `lake build`
/// runs `build`, a shell command.
#[cfg(unix)]
fn fake_toolchain(home: &Home, name: &str, version: &str, build: &str) -> PathBuf {
    let rel = format!(
        "elan/toolchains/{}",
        name.replace('/', "--").replace(':', "---")
    );
    let dir = home.dir(&rel);
    let bin = home.dir(&format!("{rel}/bin"));
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$(basename \"$0\") $*\" >> '{}'\n\
         if [ \"$(basename \"$0\")\" = lake ] && [ \"$1\" = build ]; then {build}; fi\n",
        dir.join("runs").display()
    );
    for program in ["lean", "lake"] {
        common::write_program(&bin.join(program), &script);
    }
    let lib = home.dir(&format!("{rel}/lib/lean"));
    let mut header = [0u8; 88];
    header[..5].copy_from_slice(b"olean");
    header[5] = 2;
    header[7..7 + version.len()].copy_from_slice(version.as_bytes());
    header[40..80].copy_from_slice("1".repeat(40).as_bytes());
    fs::write(lib.join("Init.olean"), header).unwrap();
    dir
}

fn file_url(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    if text.starts_with('/') {
        format!("file://{text}")
    } else {
        format!("file:///{text}")
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn ok(out: &Output) -> String {
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        text(&out.stdout),
        text(&out.stderr)
    );
    text(&out.stderr)
}

/// The stderr of a run that fails with `code`.
fn fails(out: &Output, code: &str) -> String {
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains(code), "{stderr}");
    stderr
}

fn git_works() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

fn read(ws: &Path, rel: &str) -> String {
    fs::read_to_string(ws.join(rel)).unwrap()
}

fn manifest(ws: &Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(ws.join("lake-manifest.json")).unwrap()).unwrap()
}

/// The commit of the package `name` in the manifest.
fn pin(ws: &Path, name: &str) -> String {
    let m = manifest(ws);
    let entry = m["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == name)
        .unwrap();
    entry["rev"].as_str().unwrap().to_owned()
}

fn clone_of(ws: &Path, name: &str) -> PathBuf {
    ws.join(".lake").join("packages").join(name)
}

fn zan_dir(ws: &Path) -> PathBuf {
    ws.join(".lake").join("zan")
}

fn report(ws: &Path) -> serde_json::Value {
    let path = zan_dir(ws).join("upgrade-report.json");
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

/// A workspace that requires `dep` at `v1`, after `zan update`. `dep` has
/// the tags `v1` and `v2`, both for v4.38.0. Gives the workspace and the
/// commits of the tags.
fn dep_at_v1(home: &Home) -> (PathBuf, Vec<String>) {
    let (url, commits) = home.tagged("dep", &[("v1", V38), ("v2", V38)], "");
    let ws = home.workspace(V38, &[("dep", &url, "v1")]);
    ok(&home.zan(&ws, &["update"]));
    assert_eq!(pin(&ws, "dep"), commits[0]);
    (ws, commits)
}

#[test]
fn upgrade_a_package_with_no_build() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (ws, commits) = dep_at_v1(&home);

    let stderr = ok(&home.zan(&ws, &["upgrade", "dep", "--no-build"]));
    assert!(stderr.contains("Target: dep v2"), "{stderr}");
    assert!(stderr.contains("Updated requirement dep: rev"), "{stderr}");
    assert!(read(&ws, "lakefile.toml").contains("rev = \"v2\""));
    assert_eq!(pin(&ws, "dep"), commits[1]);
    assert_eq!(
        home.git(&clone_of(&ws, "dep"), &["rev-parse", "HEAD"]),
        commits[1]
    );
    let report = report(&ws);
    assert_eq!(report["package"], "dep");
    assert_eq!(report["rev"], "v2");
    assert_eq!(report["build"], "skipped");
    assert_eq!(report["applied"], true);
    assert_eq!(report["requires"][0]["old"], "v1");

    // The package is at its target now.
    let stderr = ok(&home.zan(&ws, &["upgrade", "dep", "--no-build"]));
    assert!(
        stderr.contains("dep asks for v2 already, so zan changed nothing"),
        "{stderr}"
    );
    let run = home.zan(&ws, &["upgrade", "dep", "--no-build", "--json"]);
    let stdout = String::from_utf8_lossy(&run.stdout);
    let data = r#""data":{"package":"dep","rev":"v2","applied":false}"#;
    assert!(stdout.contains(data), "{run:?}");
}

#[test]
fn a_dry_run_writes_nothing() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (ws, commits) = dep_at_v1(&home);
    let lakefile = read(&ws, "lakefile.toml");
    let manifest = read(&ws, "lake-manifest.json");

    let stderr = ok(&home.zan(&ws, &["upgrade", "dep", "--dry-run"]));
    assert!(stderr.contains("would write lakefile.toml"), "{stderr}");
    assert!(
        stderr.contains("would write lake-manifest.json"),
        "{stderr}"
    );
    assert!(stderr.contains("would run `lake build`"), "{stderr}");
    assert_eq!(read(&ws, "lakefile.toml"), lakefile);
    assert_eq!(read(&ws, "lake-manifest.json"), manifest);
    assert_eq!(
        home.git(&clone_of(&ws, "dep"), &["rev-parse", "HEAD"]),
        commits[0]
    );
    assert!(!zan_dir(&ws).join("upgrade-report.json").exists());
}

#[cfg(unix)]
#[test]
fn a_build_that_works_keeps_the_upgrade() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let toolchain = fake_toolchain(&home, V38, "4.38.0", "exit 0");
    let (ws, commits) = dep_at_v1(&home);

    let stderr = ok(&home.zan(&ws, &["upgrade", "dep"]));
    assert!(stderr.contains("Upgraded dep to v2"), "{stderr}");
    let runs = fs::read_to_string(toolchain.join("runs")).unwrap();
    assert!(runs.contains("lake build"), "{runs}");
    assert_eq!(pin(&ws, "dep"), commits[1]);
    assert!(!zan_dir(&ws).join("upgrade").exists());
    let report = report(&ws);
    assert_eq!(report["build"], "ok");
    assert_eq!(report["applied"], true);
}

#[cfg(unix)]
#[test]
fn a_failed_build_puts_the_old_state_back() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    fake_toolchain(&home, V38, "4.38.0", "exit 1");
    let (ws, commits) = dep_at_v1(&home);
    let lakefile = read(&ws, "lakefile.toml");
    let manifest = read(&ws, "lake-manifest.json");

    let stderr = fails(&home.zan(&ws, &["upgrade", "dep"]), "Z0402");
    assert!(
        stderr.contains("the upgrade to dep v2 did not apply: `lake build` failed"),
        "{stderr}"
    );
    assert!(
        stderr.contains("zan put back the old lakefile.toml, lake-manifest.json"),
        "{stderr}"
    );
    assert_eq!(read(&ws, "lakefile.toml"), lakefile);
    assert_eq!(read(&ws, "lake-manifest.json"), manifest);
    assert_eq!(
        home.git(&clone_of(&ws, "dep"), &["rev-parse", "HEAD"]),
        commits[0]
    );
    assert!(!zan_dir(&ws).join("upgrade").exists());
    let report = report(&ws);
    assert_eq!(report["build"], "failed");
    assert_eq!(report["applied"], false);
}

#[test]
fn upgrade_mathlib_takes_the_newest_release_and_its_toolchain() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let v39 = "leanprover/lean4:v4.39.0-rc1";
    let (mathlib, _) = home.tagged(
        "mathlib",
        &[("v4.37.0", V37), ("v4.38.0", V38), ("v4.39.0-rc1", v39)],
        "",
    );
    let (batteries, commits) = home.tagged(
        "batteries",
        &[("v4.37.0", V37), ("v4.38.0", V38), ("v4.39.0-rc1", v39)],
        "",
    );
    let ws = home.workspace(
        V37,
        &[
            ("mathlib", &mathlib, "v4.37.0"),
            ("batteries", &batteries, "v4.37.0"),
        ],
    );
    ok(&home.zan(&ws, &["update"]));

    let stderr = ok(&home.zan(&ws, &["upgrade", "--no-build"]));
    assert!(
        stderr.contains(&format!(
            "Target: mathlib v4.38.0 (toolchain {V38}, from {V37})"
        )),
        "{stderr}"
    );
    let lakefile = read(&ws, "lakefile.toml");
    assert!(!lakefile.contains("v4.37.0"), "{lakefile}");
    assert_eq!(
        lakefile.matches("rev = \"v4.38.0\"").count(),
        2,
        "{lakefile}"
    );
    assert_eq!(read(&ws, "lean-toolchain"), format!("{V38}\n"));
    assert_eq!(pin(&ws, "batteries"), commits[1]);
    assert_eq!(report(&ws)["toolchain"]["new"], V38);

    // With an old `lean-toolchain`, the upgrade is not complete.
    fs::write(ws.join("lean-toolchain"), format!("{V37}\n")).unwrap();
    let stderr = fails(&home.zan(&ws, &["upgrade"]), "Z0402");
    let wrong = format!("lean-toolchain does not have {V38}");
    assert!(stderr.contains(&wrong), "{stderr}");
    assert!(stderr.contains("Run `zan update mathlib`"), "{stderr}");
    ok(&home.zan(&ws, &["update", "mathlib"]));
    assert_eq!(read(&ws, "lean-toolchain"), format!("{V38}\n"));
    let stderr = ok(&home.zan(&ws, &["upgrade"]));
    assert!(stderr.contains("already"), "{stderr}");
}

/// If the lakefile asks for the target but the rest of the project does
/// not have it, zan names the command that completes the upgrade.
#[test]
fn a_half_changed_project_is_not_at_its_target() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (ws, commits) = dep_at_v1(&home);
    let old = read(&ws, "lakefile.toml");
    let edited = old.replace("\"v1\"", "\"v2\"");
    assert_ne!(old, edited);
    fs::write(ws.join("lakefile.toml"), &edited).unwrap();
    let unfinished = |line: &str, fix: &str| {
        for args in [&["upgrade", "dep"][..], &["upgrade", "dep", "--no-build"]] {
            let stderr = fails(&home.zan(&ws, args), "Z0402");
            assert!(!stderr.contains("already"), "{stderr}");
            assert!(stderr.contains(line), "{stderr}");
            assert!(stderr.contains(fix), "{stderr}");
        }
    };
    let complete = || {
        assert_eq!(pin(&ws, "dep"), commits[1]);
        assert_eq!(
            home.git(&clone_of(&ws, "dep"), &["rev-parse", "HEAD"]),
            commits[1]
        );
        let stderr = ok(&home.zan(&ws, &["upgrade", "dep"]));
        assert!(stderr.contains("already"), "{stderr}");
    };

    unfinished(
        "lake-manifest.json does not have dep v2",
        "Run `zan update dep`",
    );
    assert_eq!(pin(&ws, "dep"), commits[0]);
    ok(&home.zan(&ws, &["update", "dep"]));
    complete();

    home.git(&clone_of(&ws, "dep"), &["checkout", "-q", &commits[0]]);
    unfinished(
        "these checkouts are not at their revisions in lake-manifest.json: dep",
        "Run `zan sync`",
    );
    ok(&home.zan(&ws, &["sync", "--no-artifacts", "--no-toolchain"]));
    complete();

    // With no checkouts at all, the project is as a new clone of it.
    fs::remove_dir_all(ws.join(".lake")).unwrap();
    let stderr = ok(&home.zan(&ws, &["upgrade", "dep"]));
    assert!(stderr.contains("already"), "{stderr}");
}

#[test]
fn names_that_zan_cannot_upgrade() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    // zan fetches no file URL that a dependency gives, so the URL of
    // `sub` comes from `LAKE_PKG_URL_MAP`.
    let (sub, _) = home.tagged("sub", &[("v1", V38)], "");
    let more =
        "\n[[require]]\nname = \"sub\"\ngit = \"https://example.invalid/sub\"\nrev = \"v1\"\n";
    let (dep, _) = home.tagged("dep", &[("v1", V38)], more);
    let ws = home.workspace(V38, &[("dep", &dep, "v1")]);
    let map = format!("{{\"sub\": \"{sub}\"}}");
    let zan = |args: &[&str]| {
        home.command(&ws, args)
            .env("LAKE_PKG_URL_MAP", &map)
            .output()
            .unwrap()
    };
    ok(&zan(&["update"]));
    let lakefile = read(&ws, "lakefile.toml");

    let stderr = fails(&zan(&["upgrade", "nothing"]), "Z0303");
    assert!(stderr.contains("`nothing` is not a dependency"), "{stderr}");
    let stderr = fails(&zan(&["upgrade", "sub"]), "Z0303");
    assert!(
        stderr.contains("`sub` comes from another package"),
        "{stderr}"
    );
    let stderr = fails(&zan(&["upgrade"]), "Z0303");
    assert!(
        stderr.contains("this project does not require Mathlib"),
        "{stderr}"
    );
    let stderr = fails(&zan(&["upgrade", "--locked", "dep"]), "error");
    assert!(stderr.contains("`--locked` does not allow"), "{stderr}");
    assert_eq!(read(&ws, "lakefile.toml"), lakefile);
}

#[test]
fn lakefile_lean_gets_the_changes_to_make() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (url, _) = home.tagged("dep", &[("v1", V38), ("v2", V38)], "");
    let ws = home.dir("ws");
    let lean = format!(
        "import Lake\nopen Lake DSL\n\nrequire dep from git \"{url}\" @ \"v1\"\n\npackage app\n"
    );
    fs::write(ws.join("lakefile.lean"), &lean).unwrap();
    fs::write(ws.join("lean-toolchain"), format!("{V38}\n")).unwrap();

    let out = home
        .command(&ws, &["upgrade", "dep"])
        .env("LAKE_PKG_URL_MAP", format!("{{\"dep\": \"{url}\"}}"))
        .output()
        .unwrap();
    let stderr = fails(&out, "Z0302");
    assert!(stderr.contains("lakefile.lean:4: dep:"), "{stderr}");
    assert!(stderr.contains("v2"), "{stderr}");
    assert!(stderr.contains("lake update dep"), "{stderr}");
    assert_eq!(read(&ws, "lakefile.lean"), lean);
}

/// Criterion 2.6 of the spec: a kill at any point of `zan upgrade` leaves
/// the lakefile, the manifest and `lean-toolchain` all old or all new,
/// after the next command of zan that writes the project.
#[cfg(unix)]
#[test]
fn a_kill_leaves_all_files_old_or_all_new() {
    use std::time::Instant;

    if !git_works() {
        return;
    }
    let home = Home::new();
    fake_toolchain(&home, V37, "4.37.0", "exit 0");
    fake_toolchain(&home, V38, "4.38.0", "sleep 0.2");
    // The new `dep` needs the new toolchain, so `lean-toolchain` changes
    // too.
    let (url, commits) = home.tagged("dep", &[("v1", V37), ("v2", V38)], "");
    let ws = home.workspace(V37, &[("dep", &url, "v1")]);
    ok(&home.zan(&ws, &["update"]));
    let files = ["lakefile.toml", "lake-manifest.json", "lean-toolchain"];
    let old: Vec<String> = files.iter().map(|f| read(&ws, f)).collect();
    let upgrade = ["upgrade", "dep", "--to", "v2"];

    // One full run gives the time to spread the kills over.
    let start = Instant::now();
    ok(&home.zan(&ws, &upgrade));
    let full = start.elapsed();
    let new: Vec<String> = files.iter().map(|f| read(&ws, f)).collect();
    assert_ne!(old, new);
    assert_eq!(pin(&ws, "dep"), commits[1]);
    assert_eq!(new[2], format!("{V38}\n"));

    let reset = || {
        for (file, text) in files.iter().zip(&old) {
            fs::write(ws.join(file), text).unwrap();
        }
        fs::remove_dir_all(ws.join(".lake").join("packages")).unwrap();
    };
    // A fixed sequence of points, so that a failure is easy to repeat.
    let mut seed: u64 = 0x2026_1223;
    for round in 0..20 {
        reset();
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let permille = (seed >> 33) % 1000;
        let point = full.mul_f64(f64::from(u32::try_from(permille).unwrap()) / 1000.0);
        let mut child = home
            .command(&ws, &upgrade)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(point);
        let _ = child.kill();
        let _ = child.wait();

        let journal = zan_dir(&ws).join("upgrade").join("journal.json").exists();
        let now: Vec<String> = files.iter().map(|f| read(&ws, f)).collect();
        assert!(
            journal || now == old || now == new,
            "round {round} at {point:?}: {now:?}"
        );
        // The next `zan update` puts the old files back if the journal is
        // there. It keeps old files old and new files new.
        ok(&home.zan(&ws, &["update"]));
        let after: Vec<String> = files.iter().map(|f| read(&ws, f)).collect();
        assert!(
            after == old || after == new,
            "round {round} at {point:?}: {after:?}"
        );
        if journal {
            assert_eq!(after, old, "round {round} at {point:?}");
        }
        assert!(!zan_dir(&ws).join("upgrade").exists());
    }
}

/// With `--no-build`, a kill in the checkouts must not leave the new files
/// with the old packages: the next `zan upgrade` then found `dep` at its
/// target and changed nothing.
#[cfg(unix)]
#[test]
fn a_kill_in_the_checkouts_with_no_build_is_repaired() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (ws, commits) = dep_at_v1(&home);
    let old = read(&ws, "lakefile.toml");
    let head = || home.git(&clone_of(&ws, "dep"), &["rev-parse", "HEAD"]);
    let upgrade = ["upgrade", "dep", "--no-build"];

    // This `git` kills zan at the first call after the new lakefile is in
    // place, so the kill always comes in the checkouts.
    let bin = home.dir("bin");
    let path = std::env::var_os("PATH").unwrap();
    common::write_program(
        &bin.join("git"),
        &format!(
            "#!/bin/sh\nif grep -q v2 '{}'; then kill -9 $PPID; exit 1; fi\n\
             PATH=\"${{PATH#*:}}\"\nexec git \"$@\"\n",
            ws.join("lakefile.toml").display()
        ),
    );
    let mut paths = vec![bin];
    paths.extend(std::env::split_paths(&path));
    let kill = || {
        let out = home
            .command(&ws, &upgrade)
            .env("PATH", std::env::join_paths(&paths).unwrap())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), None, "{}", text(&out.stderr));
        assert!(read(&ws, "lakefile.toml").contains("v2"));
    };

    kill();
    ok(&home.zan(&ws, &upgrade));
    assert!(read(&ws, "lakefile.toml").contains("v2"));
    assert_eq!(pin(&ws, "dep"), commits[1]);
    assert_eq!(head(), commits[1]);
    assert!(!zan_dir(&ws).join("upgrade").exists());

    // `zan sync` puts all of the old state back.
    fs::write(ws.join("lakefile.toml"), &old).unwrap();
    ok(&home.zan(&ws, &["update"]));
    assert_eq!(head(), commits[0]);
    kill();
    ok(&home.zan(&ws, &["sync", "--no-artifacts", "--no-toolchain"]));
    assert_eq!(read(&ws, "lakefile.toml"), old);
    assert_eq!(pin(&ws, "dep"), commits[0]);
    assert_eq!(head(), commits[0]);
}
