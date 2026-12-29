//! `zan add` and `zan remove` on local Git repositories. The toolchains
//! are names only: a workspace with `lakefile.toml` needs no Lean. No test
//! uses the network.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod common;

use common::recorded;

const BIN: &str = env!("CARGO_BIN_EXE_zan");

const V38: &str = "leanprover/lean4:v4.38.0";

/// The lakefile of the workspace before a test changes it.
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

    fn zan(&self, cwd: &Path, args: &[&str]) -> Output {
        self.zan_env(cwd, args, &[])
    }

    /// As [`Home::zan`], with more environment variables.
    fn zan_env(&self, cwd: &Path, args: &[&str], vars: &[(&str, &str)]) -> Output {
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
        command.envs(vars.iter().copied());
        command.output().unwrap()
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

    /// A Git repository `name` with a `lakefile.toml` and the toolchain
    /// `toolchain`, its `file://` URL and its commit.
    fn package(&self, name: &str, toolchain: &str) -> (String, String) {
        self.package_with(name, toolchain, "")
    }

    /// As [`Home::package`], with `more` at the end of the lakefile.
    fn package_with(&self, name: &str, toolchain: &str, more: &str) -> (String, String) {
        let dir = self.dir(&format!("up/{name}"));
        self.git(&dir, &["init", "-q"]);
        fs::write(
            dir.join("lakefile.toml"),
            format!("name = \"{name}\"\n{more}"),
        )
        .unwrap();
        fs::write(dir.join("lean-toolchain"), format!("{toolchain}\n")).unwrap();
        self.git(&dir, &["add", "-A"]);
        self.git(&dir, &["commit", "-q", "-m", "first"]);
        let commit = self.git(&dir, &["rev-parse", "HEAD"]);
        (file_url(&dir), commit)
    }

    /// A workspace `app` with the lakefile `lakefile`.
    fn workspace(&self, lakefile: &str) -> PathBuf {
        let ws = self.dir("ws");
        fs::write(ws.join("lakefile.toml"), lakefile).unwrap();
        fs::write(ws.join("lean-toolchain"), format!("{V38}\n")).unwrap();
        ws
    }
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

fn manifest(ws: &Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(ws.join("lake-manifest.json")).unwrap()).unwrap()
}

fn clone_of(ws: &Path, name: &str) -> PathBuf {
    ws.join(".lake").join("packages").join(name)
}

/// The `data` of `zan add` and `zan remove`. A debug build of zan also checks its fields.
#[test]
fn add_and_remove_with_json() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (url, _) = home.package("dep", V38);
    let ws = home.workspace(APP);
    let data = |args: &[&str]| {
        let run = home.zan(&ws, args);
        assert!(run.status.success(), "{run:?}");
        let stdout = String::from_utf8(run.stdout).unwrap();
        let last = stdout.lines().last().unwrap();
        let result: serde_json::Value = serde_json::from_str(last).unwrap();
        result["data"].clone()
    };
    let files = serde_json::json!(["lakefile.toml", "lake-manifest.json"]);
    let add = ["add", "dep", "--git", &url, "--json"];
    let first = data(&add);
    assert_eq!(first["written"], files);
    assert_eq!(first["changed"], 1);
    let again = data(&add);
    assert_eq!(again["written"], serde_json::json!([]));
    assert_eq!(again["changed"], 0);
    let removed = data(&["remove", "dep", "--json"]);
    assert_eq!(removed["written"], files);
    assert_eq!(removed["changed"], 0);
}

#[test]
fn add_then_remove_a_git_package() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (url, commit) = home.package("dep", V38);
    let ws = home.workspace(APP);

    let stderr = ok(&home.zan(&ws, &["add", "dep", "--git", &url]));
    let short = &commit[..7];
    assert!(
        stderr.contains(&format!(
            "Resolved dep → {url}@main (rev {short}, toolchain matches)"
        )),
        "{stderr}"
    );
    assert!(stderr.contains("Added `dep` to lakefile.toml"), "{stderr}");
    assert!(
        stderr.contains("Updated lake-manifest.json (1 package added)"),
        "{stderr}"
    );
    assert!(stderr.contains("Checked out 1 package in"), "{stderr}");
    let lakefile = fs::read_to_string(ws.join("lakefile.toml")).unwrap();
    assert!(lakefile.contains(&format!("git = \"{url}\"")), "{lakefile}");
    assert!(lakefile.contains("rev = \"main\""), "{lakefile}");
    assert!(
        lakefile.ends_with("[[lean_lib]]\nname = \"App\"\n"),
        "{lakefile}"
    );
    let m = manifest(&ws);
    assert_eq!(m["packages"][0]["name"], "dep");
    assert_eq!(m["packages"][0]["rev"], commit.as_str());
    let clone = clone_of(&ws, "dep");
    assert_eq!(home.git(&clone, &["rev-parse", "HEAD"]), commit);
    assert!(!ws.join(".lake").join("zan").join("update.plan").exists());

    // The same package again changes nothing in the lakefile.
    let stderr = ok(&home.zan(&ws, &["add", "dep", "--git", &url, "--rev", "main"]));
    assert!(!stderr.contains("Added"), "{stderr}");
    assert_eq!(
        fs::read_to_string(ws.join("lakefile.toml")).unwrap(),
        lakefile
    );

    let stderr = ok(&home.zan(&ws, &["remove", "dep"]));
    assert!(
        stderr.contains("Removed `dep` from lakefile.toml"),
        "{stderr}"
    );
    assert!(
        stderr.contains("Updated lake-manifest.json (1 package removed)"),
        "{stderr}"
    );
    assert!(stderr.contains("Removed .lake/packages/dep"), "{stderr}");
    assert_eq!(fs::read_to_string(ws.join("lakefile.toml")).unwrap(), APP);
    assert_eq!(manifest(&ws)["packages"], serde_json::json!([]));
    assert!(!clone.exists());
}

/// A new project often has a patch release that a package has no tag for.
#[test]
fn add_takes_the_same_minor_version_with_a_note() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (url, commit) = home.package("dep", V38);
    home.git(&home.dir("up/dep"), &["tag", "v4.38.0"]);
    let ws = home.workspace(APP);
    let toolchain = "leanprover/lean4:v4.38.1\n";
    fs::write(ws.join("lean-toolchain"), toolchain).unwrap();

    let stderr = ok(&home.zan(&ws, &["add", "dep", "--git", &url]));
    let short = &commit[..7];
    assert!(
        stderr.contains(&format!(
            "Resolved dep → {url}@v4.38.0 (rev {short}, same minor version)"
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "dep has no revision for leanprover/lean4:v4.38.1; using v4.38.0, \
             which was made for v4.38.0"
        ),
        "{stderr}"
    );
    assert!(!stderr.contains("Z0407"), "{stderr}");
    assert_eq!(manifest(&ws)["packages"][0]["rev"], commit.as_str());
    assert_eq!(
        fs::read_to_string(ws.join("lean-toolchain")).unwrap(),
        toolchain
    );
    // `zan outdated` shows the same choice.
    let out = home.zan(&ws, &["outdated"]);
    ok(&out);
    let stdout = text(&out.stdout);
    assert!(stdout.contains(" v4.38.0 (for v4.38.0) "), "{stdout}");

    // Another minor version is an error, with a command that works.
    fs::write(ws.join("lakefile.toml"), APP).unwrap();
    fs::write(ws.join("lean-toolchain"), "leanprover/lean4:v4.39.1\n").unwrap();
    let stderr = fails(&home.zan(&ws, &["add", "dep", "--git", &url]), "Z0404");
    assert!(stderr.contains("`zan toolchain pin v4.38.0`"), "{stderr}");
    assert!(!stderr.contains("toolchain-match"), "{stderr}");
}

#[test]
fn remove_keeps_a_clone_with_work_of_the_user() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (url, _) = home.package("dep", V38);
    let (other, _) = home.package("other", V38);
    let ws = home.workspace(APP);
    ok(&home.zan(&ws, &["add", "dep", "--git", &url]));
    ok(&home.zan(&ws, &["add", "other", "--git", &other]));

    // A change that is not in a commit.
    let clone = clone_of(&ws, "dep");
    fs::write(clone.join("lakefile.toml"), "name = \"dep\"\n-- mine\n").unwrap();
    let stderr = ok(&home.zan(&ws, &["remove", "dep"]));
    assert!(
        stderr.contains("zan kept .lake/packages/dep: it has changes that are not in a commit"),
        "{stderr}"
    );
    assert!(clone.join("lakefile.toml").is_file());

    // A clone that zan did not make, as one of Lake.
    let clone = clone_of(&ws, "other");
    home.git(&clone, &["config", "--unset", "zan.store"]);
    let stderr = ok(&home.zan(&ws, &["remove", "other"]));
    assert!(
        stderr.contains("zan kept .lake/packages/other: zan did not make it"),
        "{stderr}"
    );
    assert!(clone.is_dir());
    assert_eq!(fs::read_to_string(ws.join("lakefile.toml")).unwrap(), APP);
}

#[test]
fn remove_keeps_a_clone_with_other_commits() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (url, commit) = home.package("dep", V38);
    let ws = home.workspace(APP);
    ok(&home.zan(&ws, &["add", "dep", "--git", &url]));

    // A commit on a branch, and HEAD back at the revision of the manifest.
    let clone = clone_of(&ws, "dep");
    home.git(&clone, &["checkout", "-q", "-b", "mine"]);
    fs::write(clone.join("Mine.lean"), "def mine := 1\n").unwrap();
    home.git(&clone, &["add", "-A"]);
    home.git(&clone, &["commit", "-q", "-m", "mine"]);
    home.git(&clone, &["checkout", "-q", "--detach", &commit]);
    let stderr = ok(&home.zan(&ws, &["remove", "dep"]));
    assert!(
        stderr.contains(
            "zan kept .lake/packages/dep: it has commits that no remote or Git store of zan has"
        ),
        "{stderr}"
    );
    assert!(clone.is_dir());
}

#[test]
fn a_package_that_another_needs_stays() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (dep, _) = home.package("dep", V38);
    let (lib, _) = home.package_with(
        "lib",
        V38,
        &format!("\n[[require]]\nname = \"dep\"\ngit = \"{dep}\"\nrev = \"main\"\n"),
    );
    let ws = home.workspace(APP);
    ok(&home.zan(&ws, &["add", "dep", "--git", &dep]));
    ok(&home.zan(&ws, &["add", "lib", "--git", &lib]));

    // zan fetches a file URL of a dependency only when the user gives it.
    let map = format!("{{\"dep\": \"{dep}\"}}");
    let stderr = ok(&home.zan_env(&ws, &["remove", "dep"], &[("LAKE_PKG_URL_MAP", &map)]));
    assert!(
        stderr.contains("Removed `dep` from lakefile.toml"),
        "{stderr}"
    );
    assert!(
        stderr.contains("dep stays in lake-manifest.json, because lib needs it"),
        "{stderr}"
    );
    let names: Vec<_> = manifest(&ws)["packages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(names.contains(&"dep".to_owned()), "{names:?}");
    assert!(clone_of(&ws, "dep").is_dir());
}

/// A packages directory that zan can read but not change: the files are
/// written, and the checkout fails.
#[cfg(unix)]
#[test]
fn a_failed_checkout_says_what_is_written() {
    use std::os::unix::fs::PermissionsExt;
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (url, _) = home.package("dep", V38);
    let ws = home.workspace(APP);
    let packages = ws.join(".lake").join("packages");
    fs::create_dir_all(&packages).unwrap();
    fs::set_permissions(&packages, fs::Permissions::from_mode(0o555)).unwrap();
    let restore = || fs::set_permissions(&packages, fs::Permissions::from_mode(0o755)).unwrap();
    // root can write in any directory, so the test means nothing there.
    if fs::write(packages.join("probe"), "").is_ok() {
        fs::remove_file(packages.join("probe")).unwrap();
        restore();
        return;
    }
    let out = home.zan(&ws, &["add", "dep", "--git", &url]);
    restore();
    assert!(!out.status.success());
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("zan already wrote lakefile.toml and lake-manifest.json"),
        "{stderr}"
    );
    assert!(
        stderr.contains("the packages directory is not complete"),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "Run `lake build`: Lake checks out the packages at the revisions of lake-manifest.json"
        ),
        "{stderr}"
    );
    assert!(!stderr.contains("lake update"), "{stderr}");
    assert_eq!(manifest(&ws)["packages"][0]["name"], "dep");
}

/// A packages directory that zan cannot change: the manifest is complete,
/// and the error names the clone that stays.
#[cfg(unix)]
#[test]
fn a_clone_that_zan_cannot_remove_is_named() {
    use std::os::unix::fs::PermissionsExt;
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (url, _) = home.package("dep", V38);
    let ws = home.workspace(APP);
    ok(&home.zan(&ws, &["add", "dep", "--git", &url]));

    let packages = ws.join(".lake").join("packages");
    fs::set_permissions(&packages, fs::Permissions::from_mode(0o555)).unwrap();
    let restore = || fs::set_permissions(&packages, fs::Permissions::from_mode(0o755)).unwrap();
    // root can write in any directory, so the test means nothing there.
    if fs::write(packages.join("probe"), "").is_ok() {
        fs::remove_file(packages.join("probe")).unwrap();
        restore();
        return;
    }
    let out = home.zan(&ws, &["remove", "dep"]);
    restore();
    assert!(!out.status.success());
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("zan already wrote lakefile.toml and lake-manifest.json"),
        "{stderr}"
    );
    assert!(
        stderr.contains("zan could not remove .lake/packages/dep"),
        "{stderr}"
    );
    assert!(
        stderr.contains("hint: Delete .lake/packages/dep yourself when you do not need it"),
        "{stderr}"
    );
    assert!(!stderr.contains("lake update"), "{stderr}");
    assert_eq!(manifest(&ws)["packages"], serde_json::json!([]));
    assert!(clone_of(&ws, "dep").is_dir());
}

#[test]
fn add_a_path_package() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let tools = home.dir("tools");
    fs::write(tools.join("lakefile.toml"), "name = \"tools\"\n").unwrap();
    let ws = home.workspace(APP);
    let stderr = ok(&home.zan(&ws, &["add", "tools", "--path", "../tools"]));
    assert!(
        stderr.contains("Added `tools` to lakefile.toml"),
        "{stderr}"
    );
    let lakefile = fs::read_to_string(ws.join("lakefile.toml")).unwrap();
    assert!(lakefile.contains("path = \"../tools\""), "{lakefile}");
    assert_eq!(manifest(&ws)["packages"][0]["type"], "path");

    // zan never touches the directory of a path package.
    ok(&home.zan(&ws, &["remove", "tools"]));
    assert!(tools.join("lakefile.toml").is_file());
    assert_eq!(fs::read_to_string(ws.join("lakefile.toml")).unwrap(), APP);
}

#[test]
fn remove_with_no_manifest_changes_only_the_lakefile() {
    let home = Home::new();
    let ws = home.workspace(&format!(
        "{APP}\n[[require]]\nname = \"dep\"\ngit = \"https://example.invalid/dep\"\nrev = \"main\"\n"
    ));
    // What a `zan remove` that was killed left.
    let left = ws.join(".lake/packages/.zan-copy-1-2-3");
    fs::create_dir_all(left.join("sub")).unwrap();
    fs::write(left.join("sub").join("a.lean"), "").unwrap();
    let stderr = ok(&home.zan(&ws, &["remove", "dep"]));
    assert!(!left.exists());
    assert!(
        stderr.contains("Removed `dep` from lakefile.toml"),
        "{stderr}"
    );
    assert_eq!(fs::read_to_string(ws.join("lakefile.toml")).unwrap(), APP);
    assert!(!ws.join("lake-manifest.json").exists());
}

#[test]
fn unknown_names_change_nothing() {
    let home = Home::new();
    let ws = home.workspace(APP);
    let stderr = fails(&home.zan(&ws, &["add", "fermat"]), "Z0303");
    assert!(stderr.contains("leanprover-community/fermat"), "{stderr}");
    fails(&home.zan(&ws, &["remove", "fermat"]), "Z0303");
    assert_eq!(fs::read_to_string(ws.join("lakefile.toml")).unwrap(), APP);

    let out = home.zan(&ws, &["add", "a", "b", "--rev", "main"]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
}

#[test]
fn lakefile_lean_gets_the_lines_to_paste() {
    let home = Home::new();
    let ws = home.dir("ws");
    let lean = "import Lake\nopen Lake DSL\n\nrequire dep from git \"https://example.invalid/dep\" @ \"main\"\n\npackage app\n";
    fs::write(ws.join("lakefile.lean"), lean).unwrap();
    fs::write(ws.join("lean-toolchain"), format!("{V38}\n")).unwrap();

    let out = home.zan(
        &ws,
        &[
            "add",
            "tools",
            "--git",
            "https://example.invalid/tools",
            "--rev",
            "v1",
        ],
    );
    let stderr = fails(&out, "Z0302");
    assert!(
        stderr
            .contains("  require \"tools\" from git \"https://example.invalid/tools\" @ \"v1\"\n"),
        "{stderr}"
    );
    assert!(stderr.contains("lake update tools"), "{stderr}");

    let stderr = fails(&home.zan(&ws, &["remove", "dep"]), "Z0302");
    assert!(stderr.contains("lakefile.lean:4 (dep)"), "{stderr}");
    fails(&home.zan(&ws, &["remove", "nothing"]), "Z0303");
    assert_eq!(fs::read_to_string(ws.join("lakefile.lean")).unwrap(), lean);
}

/// An installed toolchain `name` that says it is Lean `version`. Its
/// `lean` and `lake` only write their arguments to `runs`, and its Lake
/// has `Lake.CLI.Sandbox`.
#[cfg(unix)]
fn fake_toolchain(home: &Home, name: &str, version: &str) -> PathBuf {
    let rel = format!(
        "elan/toolchains/{}",
        name.replace('/', "--").replace(':', "---")
    );
    let dir = home.dir(&rel);
    let bin = home.dir(&format!("{rel}/bin"));
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$(basename \"$0\") $*\" >> '{}'\n",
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
    fs::create_dir_all(lib.join("Lake").join("CLI")).unwrap();
    fs::write(lib.join("Lake").join("CLI").join("Sandbox.olean"), "").unwrap();
    dir
}

/// `lake --sandbox update` does not add a package, so the hint of `zan
/// add` gives no command.
#[cfg(unix)]
#[test]
fn lake_sandbox_stops_add_before_the_lakefile_of_the_package() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let toolchain = fake_toolchain(&home, V38, "4.38.0");
    let (other, _) = home.package("other", V38);
    let ws = home.workspace(APP);
    ok(&home.zan(&ws, &["add", "other", "--git", &other]));
    let dep = home.dir("up/dep");
    home.git(&dep, &["init", "-q"]);
    fs::write(
        dep.join("lakefile.lean"),
        "import Lake\nopen Lake DSL\npackage dep\n",
    )
    .unwrap();
    fs::write(dep.join("lean-toolchain"), format!("{V38}\n")).unwrap();
    home.git(&dep, &["add", "-A"]);
    home.git(&dep, &["commit", "-q", "-m", "first"]);
    let lakefile = fs::read(ws.join("lakefile.toml")).unwrap();
    let manifest = fs::read(ws.join("lake-manifest.json")).unwrap();

    let out = home.zan_env(
        &ws,
        &["add", "dep", "--git", &file_url(&dep)],
        &[("LAKE_SANDBOX", "1")],
    );
    let stderr = fails(&out, "Z0318");
    // `zan add` first says which revision it chose.
    let first = stderr.lines().find(|l| l.starts_with("error")).unwrap();
    assert!(first.starts_with("error[Z0318]: "), "{stderr}");
    assert!(
        first.ends_with(
            "lakefile.lean: LAKE_SANDBOX is set, and zan has no sandbox for the code of this lakefile"
        ),
        "{stderr}"
    );
    assert_eq!(first.matches("lakefile.lean").count(), 1, "{stderr}");
    // The headline already says why, so there is no `cause:` line.
    assert_eq!(stderr.matches("LAKE_SANDBOX is set").count(), 1, "{stderr}");
    assert!(
        stderr.contains("give `--sandbox` to the Lake command"),
        "{stderr}"
    );
    assert!(!stderr.contains("lake --sandbox update"), "{stderr}");
    assert!(
        stderr.contains("If you trust this lakefile, set LAKE_INADVISABLY_NO_SANDBOX=1"),
        "{stderr}"
    );
    assert_eq!(fs::read(ws.join("lakefile.toml")).unwrap(), lakefile);
    assert_eq!(fs::read(ws.join("lake-manifest.json")).unwrap(), manifest);
    assert!(!clone_of(&ws, "dep").exists());
    assert!(!toolchain.join("runs").exists());
}

/// A repository `c` with two commits, and a repository `mathlib` that
/// requires `c` at `main` and has its first commit in the manifest. The
/// workspace `app` requires `mathlib`.
struct Inherited {
    home: Home,
    ws: PathBuf,
    /// The URL of `c`.
    url: String,
    /// The commit of `c` that Mathlib pins.
    pinned: String,
    /// The newest commit of `c`.
    newest: String,
}

impl Inherited {
    /// `rev` is the `rev` of `c` in the lakefile of `mathlib`. It is also a
    /// tag of the first commit of `c`, if it is not `main`.
    fn new(rev: &str) -> Self {
        let home = Home::new();
        let (url, pinned) = home.package("c", V38);
        let c = home.dir("up/c");
        if rev != "main" {
            home.git(&c, &["tag", rev]);
        }
        let (mathlib_url, _) = home.package_with(
            "mathlib",
            V38,
            &format!("\n[[require]]\nname = \"c\"\ngit = \"{url}\"\nrev = \"{rev}\"\n"),
        );
        let mathlib = home.dir("up/mathlib");
        ok(&home.zan(&mathlib, &["update"]));
        home.git(&mathlib, &["add", "lake-manifest.json"]);
        home.git(&mathlib, &["commit", "-q", "-m", "pin"]);

        fs::write(c.join("README"), "two\n").unwrap();
        home.git(&c, &["add", "-A"]);
        home.git(&c, &["commit", "-q", "-m", "two"]);
        let newest = home.git(&c, &["rev-parse", "HEAD"]);
        let ws = home.workspace(APP);
        let app = Self {
            home,
            ws,
            url,
            pinned,
            newest,
        };
        app.run(&["add", "mathlib", "--git", &mathlib_url, "--rev", "main"]);
        assert_eq!(app.rev(), app.pinned);
        app
    }

    /// Run zan, which must succeed, and give its stderr. zan fetches a file
    /// URL of a dependency only when the user gives it.
    fn run(&self, args: &[&str]) -> String {
        let map = format!("{{\"c\": \"{}\"}}", self.url);
        ok(&self
            .home
            .zan_env(&self.ws, args, &[("LAKE_PKG_URL_MAP", &map)]))
    }

    /// The commit of `c` in the manifest of the workspace.
    fn rev(&self) -> String {
        let manifest = manifest(&self.ws);
        let entry = manifest["packages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == "c")
            .unwrap();
        entry["rev"].as_str().unwrap().to_owned()
    }

    fn lakefile(&self) -> String {
        fs::read_to_string(self.ws.join("lakefile.toml")).unwrap()
    }
}

/// Another commit than the pin of Mathlib makes the Mathlib cache useless.
#[test]
fn add_keeps_the_revision_of_an_inherited_package() {
    if !git_works() {
        return;
    }
    let app = Inherited::new("main");
    let stderr = app.run(&["add", "c", "--git", &app.url]);
    assert_eq!(app.rev(), app.pinned, "{stderr}");
    let short = &app.pinned[..7];
    assert!(
        stderr.contains(&format!(
            "Resolved c → {}@{short} (rev {short}, already in the manifest)",
            app.url
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "the project already has c through another package, so zan keeps that revision"
        ),
        "{stderr}"
    );
    assert!(!stderr.contains("Z0408"), "{stderr}");
    // The branch `main` moves, so the lakefile has the commit.
    let lakefile = app.lakefile();
    assert!(
        lakefile.contains(&format!("rev = \"{}\"", app.pinned)),
        "{lakefile}"
    );

    // A tag stays at its commit, so the lakefile has the tag.
    let app = Inherited::new("v1");
    let stderr = app.run(&["add", "c", "--git", &app.url]);
    assert_eq!(app.rev(), app.pinned, "{stderr}");
    let lakefile = app.lakefile();
    assert!(lakefile.contains("rev = \"v1\""), "{lakefile}");
}

#[test]
fn add_warns_when_the_revision_is_not_the_pin_of_mathlib() {
    if !git_works() {
        return;
    }
    let app = Inherited::new("main");
    let stderr = app.run(&["add", "c", "--git", &app.url, "--rev", "main"]);
    assert_eq!(app.rev(), app.newest, "{stderr}");
    assert!(
        stderr.contains(&format!(
            "warning[Z0408]: Your lakefile gives c at {}, but Mathlib pins it at {}",
            &app.newest[..7],
            &app.pinned[..7]
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains("the Mathlib cache does not fit"),
        "{stderr}"
    );
    assert!(
        stderr.contains("`zan remove c` to use the revision of Mathlib again"),
        "{stderr}"
    );

    // The hint is right.
    let stderr = app.run(&["remove", "c"]);
    assert_eq!(app.rev(), app.pinned, "{stderr}");

    // The pin of Mathlib gives no warning.
    let stderr = app.run(&["add", "c", "--git", &app.url, "--rev", &app.pinned]);
    assert_eq!(app.rev(), app.pinned, "{stderr}");
    assert!(!stderr.contains("Z0408"), "{stderr}");
}

// `zan gc` keeps the toolchain of a recorded project. zan writes one line a
// day for a project, so each command runs with an empty record.
#[test]
fn add_and_remove_record_the_project() {
    if !git_works() {
        return;
    }
    let home = Home::new();
    let (url, _) = home.package("dep", V38);
    let ws = home.workspace(APP);
    let expected = [(ws.clone(), V38.to_owned())];
    let forget = || fs::remove_dir_all(home.root.join("data")).unwrap();

    ok(&home.zan(&ws, &["add", "dep", "--git", &url]));
    assert_eq!(recorded(&home.root.join("data")), expected);
    forget();
    ok(&home.zan(&ws, &["remove", "dep"]));
    assert_eq!(recorded(&home.root.join("data")), expected);
    forget();

    // The manifest does not have the package, so zan runs no resolver.
    let lakefile = format!("{APP}\n[[require]]\nname = \"dep\"\ngit = \"{url}\"\n");
    fs::write(ws.join("lakefile.toml"), lakefile).unwrap();
    ok(&home.zan(&ws, &["remove", "dep"]));
    assert_eq!(recorded(&home.root.join("data")), expected);
}
