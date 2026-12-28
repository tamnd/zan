//! `zan cache dir`, `size`, `clean`, `prune` and `verify`, and `zan gc`, on a temporary
//! store. No test uses the network.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use zan_store::{Store, TreeId};

const BIN: &str = env!("CARGO_BIN_EXE_zan");
const OLD: &str = "leanprover/lean4:v4.35.0";
const KEPT: &str = "leanprover/lean4:v4.37.1";

struct Home {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Home {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        Self { _tmp: tmp, root }
    }

    fn cache(&self) -> PathBuf {
        self.root.join("cache")
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_env(args, &[])
    }

    fn run_env(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        self.run_in(&self.root, args, env)
    }

    fn run_in(&self, cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
        Command::new(BIN)
            .args(args)
            .current_dir(cwd)
            .env_remove("ZAN_JSON")
            .env_remove("ZAN_COLOR")
            .env_remove("ZAN_TOOLCHAIN")
            .env_remove("ELAN_TOOLCHAIN")
            .env("NO_COLOR", "1")
            .env("ZAN_HOME", self.root.join("data"))
            .env("ZAN_CACHE_DIR", self.cache())
            .env("ZAN_CONFIG_DIR", self.root.join("config"))
            .env("ELAN_HOME", self.root.join("elan"))
            .env_remove("ZAN_LOCK_TIMEOUT")
            .envs(env.iter().copied())
            .output()
            .unwrap()
    }
}

/// A toolchain with real objects and a tree in the store. Its receipt
/// is `days` days old.
fn install(store: &Store, name: &str, days: u64) -> PathBuf {
    let staging = store.staging("install").unwrap();
    fs::create_dir_all(staging.path().join("bin")).unwrap();
    fs::write(staging.path().join("bin/lean"), format!("lean {name}")).unwrap();
    let tree = store.adopt(staging.path()).unwrap().tree.id();
    let receipt = zan_toolchain::Receipt {
        name: name.to_owned(),
        tree,
        files: 1,
        bytes: 10,
    };
    let path = staging.path().join(zan_toolchain::RECEIPT);
    fs::write(&path, receipt.encode()).unwrap();
    set_age(&path, Duration::from_hours(24 * days));
    let dest = store
        .root()
        .join("toolchains-v1")
        .join(zan_version::dir_name(name));
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    store.publish(staging, &dest).unwrap();
    dest
}

fn set_age(path: &Path, age: Duration) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now() - age)
        .unwrap();
}

fn stdout(out: &Output) -> String {
    String::from_utf8(out.stdout.clone()).unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8(out.stderr.clone()).unwrap()
}

/// The events before the `result` line, which has the exit code.
fn json_events(out: &Output) -> Vec<serde_json::Value> {
    let mut events: Vec<serde_json::Value> = stdout(out)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let result = events.pop().unwrap();
    assert_eq!(result["type"], "result", "{result}");
    assert_eq!(result["ok"], out.status.success(), "{result}");
    assert_eq!(
        result["exit_code"].as_i64(),
        out.status.code().map(i64::from),
        "{result}"
    );
    events
}

#[test]
fn dir_writes_the_store_path() {
    let home = Home::new();
    let out = home.run(&["cache", "dir"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out).trim_end(), home.cache().display().to_string());
    let out = home.run(&["--json", "cache", "dir"]);
    let result: serde_json::Value =
        serde_json::from_str(stdout(&out).lines().last().unwrap()).unwrap();
    assert_eq!(
        result["data"],
        serde_json::json!({ "path": home.cache().display().to_string() })
    );
    let events = json_events(&out);
    assert_eq!(events[0]["type"], "cache.dir");
    assert_eq!(events[0]["path"], home.cache().display().to_string());
    assert!(!home.cache().exists());
}

#[test]
fn size_reads_and_does_not_make_a_store() {
    let home = Home::new();
    let out = home.run(&["--json", "cache", "size"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let events = json_events(&out);
    assert_eq!(events[0]["type"], "cache.size");
    assert_eq!(events[0]["exists"], false);
    assert!(!home.cache().exists());

    let store = Store::open(home.cache()).unwrap();
    install(&store, KEPT, 1);
    let out = home.run(&["--json", "cache", "size"]);
    let events = json_events(&out);
    assert_eq!(events[0]["exists"], true);
    let buckets = events[0]["buckets"].as_array().unwrap();
    assert_eq!(buckets[0]["name"], "toolchains-v1");
    assert_eq!(buckets[0]["dirs"], 1);
    assert!(events[0]["bytes"].as_u64().unwrap() > 0);

    let out = home.run(&["cache", "size"]);
    let text = stdout(&out);
    assert!(text.starts_with("Store "), "{text}");
    assert!(text.contains(" on disk"), "{text}");
    assert!(text.contains("  toolchains (1)"), "{text}");
}

// Lake links the artifacts of a project into `lake-v1`. `size` shows that
// part, and `clean` does not count it as freed.
#[cfg(unix)]
#[test]
fn size_and_clean_show_files_shared_with_a_project() {
    let home = Home::new();
    Store::open(home.cache()).unwrap();
    let lake = home.cache().join("lake-v1");
    fs::create_dir_all(&lake).unwrap();
    fs::write(lake.join("a.olean"), vec![1u8; 100_000]).unwrap();
    let project = home.root.join("a.olean");
    fs::hard_link(lake.join("a.olean"), &project).unwrap();

    let out = home.run(&["--json", "cache", "size"]);
    let size = &json_events(&out)[0];
    let shared = size["shared"].as_u64().unwrap();
    assert!(shared >= 100_000, "{size}");
    let buckets = size["buckets"].as_array().unwrap();
    let bucket = buckets.iter().find(|b| b["name"] == "lake-v1").unwrap();
    assert_eq!(bucket["shared"], shared);
    let out = home.run(&["cache", "size"]);
    assert!(
        stdout(&out).contains("shared with files outside the store"),
        "{}",
        stdout(&out)
    );

    let out = home.run(&["--json", "cache", "clean"]);
    let cleaned = events_of(&out).last().unwrap().clone();
    assert!(cleaned["bytes"].as_u64().unwrap() < 100_000, "{cleaned}");
    assert!(project.is_file());
}

// The `lake` proxy keeps the output of `lake --version` in `lake-proxy-v1`.
// `size` names it, prune keeps it, and `prune --ci` and `clean` remove it.
#[test]
fn lake_proxy_answers_are_sized_pruned_and_cleaned() {
    let home = Home::new();
    Store::open(home.cache()).unwrap();
    let dir = home.cache().join("lake-proxy-v1");
    let answers = || {
        fs::read_dir(&dir).map_or(0, |iter| {
            iter.filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("version-")
            })
            .count()
        })
    };
    let write = || {
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("version-0123"), "Lake version 5.0.0\n").unwrap();
    };
    write();

    let out = home.run(&["cache", "size"]);
    let text = stdout(&out);
    assert!(text.contains("  lake proxy answers (1 file)"), "{text}");

    let out = home.run(&["cache", "prune"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(answers(), 1);
    let out = home.run(&["--json", "cache", "prune", "--ci", "--dry-run"]);
    let plan = events_of(&out).last().unwrap().clone();
    assert_eq!(plan["entries"], 1, "{plan}");
    assert_eq!(answers(), 1);
    let out = home.run(&["cache", "prune", "--ci"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(answers(), 0);

    write();
    let out = home.run(&["cache", "clean"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(answers(), 0);
}

// The git repositories of `git-v1` hold history that zan cannot make
// again offline. `size` counts them, and `gc` and plain `prune` keep them,
// also when they are old. `prune --ci` removes them, as the spec says.
#[test]
fn git_repositories_are_sized_and_kept_by_gc_and_prune() {
    let home = Home::new();
    Store::open(home.cache()).unwrap();
    let git = home.cache().join("git-v1");
    let repo = git.join("0123456789abcdef");
    let rev = "8d6c853f11a5172efa0e96b9f2be1a83d861cdd9";
    let files = [
        "HEAD".to_owned(),
        "config".to_owned(),
        "objects/pack/pack-1.pack".to_owned(),
        "objects/pack/pack-1.idx".to_owned(),
        "objects/pack/pack-1.promisor".to_owned(),
        format!("refs/zan/{rev}"),
    ];
    let paths: Vec<PathBuf> = files
        .iter()
        .map(|f| repo.join(f))
        .chain([git.join("0123456789abcdef.lock")])
        // The saved refs of the repository.
        .chain([home.cache().join("index-v1/refs/0123456789abcdef")])
        .collect();
    for path in &paths {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "git data").unwrap();
        set_age(path, Duration::from_hours(24 * 400));
    }
    let all_there = || paths.iter().all(|p| p.is_file());

    let out = home.run(&["cache", "size"]);
    let text = stdout(&out);
    assert!(text.contains("  git (7 files)"), "{text}");
    assert!(text.contains("  index (1 file)"), "{text}");

    let out = home.run(&["cache", "prune"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(all_there());
    let out = home.run(&["gc"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(all_there());
    let out = home.run(&["gc", "--keep-days", "0"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(all_there());

    let out = home.run(&["cache", "prune", "--ci"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!repo.exists());
}

#[test]
fn clean_refuses_a_directory_that_is_not_a_store() {
    let home = Home::new();
    fs::create_dir_all(home.cache()).unwrap();
    fs::write(home.cache().join("notes.txt"), "keep me").unwrap();
    let out = home.run(&["cache", "clean"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("is not a zan store"),
        "{}",
        stderr(&out)
    );
    assert!(home.cache().join("notes.txt").is_file());
}

#[test]
fn clean_removes_the_data_and_keeps_the_store() {
    let home = Home::new();
    let out = home.run(&["cache", "clean"]);
    assert!(out.status.success());
    assert!(
        stderr(&out).contains("Nothing to remove"),
        "{}",
        stderr(&out)
    );

    let store = Store::open(home.cache()).unwrap();
    install(&store, KEPT, 1);
    let out = home.run(&["cache", "clean"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stderr(&out).starts_with("Removed "), "{}", stderr(&out));
    assert!(home.cache().join("CACHEDIR.TAG").is_file());
    assert!(
        fs::read_dir(home.cache().join("toolchains-v1"))
            .unwrap()
            .all(|e| e.unwrap().file_name().to_string_lossy().ends_with(".lock"))
    );
    assert!(
        fs::read_dir(home.cache().join("objects-v1"))
            .unwrap()
            .next()
            .is_none()
    );

    let out = home.run(&["cache", "clean", "mathlib"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("Z0303"), "{}", stderr(&out));
}

#[test]
fn prune_removes_trash_and_keeps_toolchains() {
    let home = Home::new();
    let store = Store::open(home.cache()).unwrap();
    let toolchain = install(&store, KEPT, 90);
    // A trash entry of an earlier run goes. A young part file stays,
    // because a running download can own it.
    let old = store.tmp().join("trash-1");
    fs::create_dir_all(old.join("entry")).unwrap();
    let young = store.tmp().join("download.part");
    fs::write(&young, "young").unwrap();
    let out = home.run(&["--json", "cache", "prune"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let events = json_events(&out);
    let done = events.last().unwrap();
    assert_eq!(done["type"], "cache.pruned");
    assert_eq!(done["tmp"], 1);
    assert_eq!(done["toolchains"], 0);
    assert!(!old.exists());
    assert!(young.exists());
    assert!(toolchain.join("bin/lean").is_file());

    // A dry run counts the toolchains and removes nothing.
    let out = home.run(&["--json", "cache", "prune", "--ci", "--dry-run"]);
    let plan = events_of(&out).last().unwrap().clone();
    assert_eq!(plan["type"], "cache.pruned");
    assert_eq!(plan["dry_run"], true);
    assert_eq!(plan["toolchains"], 1);
    assert!(plan["bytes"].as_u64().unwrap() > 0);
    assert!(toolchain.join("bin/lean").is_file());
    let out = home.run(&["cache", "prune", "--ci", "--dry-run"]);
    assert!(
        stderr(&out).starts_with("Would remove 1 toolchain"),
        "{}",
        stderr(&out)
    );
    assert!(toolchain.join("bin/lean").is_file());

    let out = home.run(&["cache", "prune", "--ci"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stderr(&out).contains("1 toolchain"), "{}", stderr(&out));
    assert!(!toolchain.exists());
}

#[test]
fn zan_lock_timeout_sets_the_wait_for_the_store_lock() {
    let home = Home::new();
    let store = Store::open(home.cache()).unwrap();
    // Another process holds the store lock.
    let lock = fs::File::create(store.root().join(".lock")).unwrap();
    lock.lock().unwrap();
    let start = std::time::Instant::now();
    let out = home.run_env(&["cache", "prune"], &[("ZAN_LOCK_TIMEOUT", "1")]);
    let waited = start.elapsed();
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(stderr(&out).contains("Z0507"), "{}", stderr(&out));
    assert!(waited >= Duration::from_secs(1), "{waited:?}");
    assert!(waited < Duration::from_secs(60), "{waited:?}");
    lock.unlock().unwrap();
    let out = home.run_env(&["cache", "prune"], &[("ZAN_LOCK_TIMEOUT", "1")]);
    assert!(out.status.success(), "{}", stderr(&out));
}

#[test]
fn gc_dry_run_shows_the_plan_and_gc_removes_unused_toolchains() {
    let home = Home::new();
    let store = Store::open(home.cache()).unwrap();
    let old = install(&store, OLD, 90);
    let kept = install(&store, KEPT, 90);
    let config = home.root.join("config");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("zan.toml"),
        format!("[toolchain]\ndefault = \"{KEPT}\"\n"),
    )
    .unwrap();

    let out = home.run(&["gc", "--dry-run"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        text.starts_with("Would remove 1 toolchain, freeing "),
        "{text}"
    );
    assert!(
        text.contains(OLD) && text.contains("unused for 90 days"),
        "{text}"
    );
    assert!(text.contains("Keeping:"), "{text}");
    assert!(text.contains("used by the zan default"), "{text}");
    assert!(old.is_dir());

    let out = home.run(&["--json", "gc", "--dry-run"]);
    let events = json_events(&out);
    let plan = events.last().unwrap();
    assert_eq!(plan["type"], "gc.plan");
    assert_eq!(plan["toolchains"], 1);
    // The objects are new, so they are in the grace period.
    assert_eq!(plan["objects"], 0);
    assert!(plan["young"].as_u64().unwrap() >= 1);
    assert!(plan["toolchain_bytes"].as_u64().unwrap() > 0);
    assert!(
        events
            .iter()
            .any(|e| e["name"] == OLD && e["action"] == "remove")
    );
    assert!(
        events
            .iter()
            .any(|e| e["name"] == KEPT && e["action"] == "keep")
    );

    // A long keep period keeps the old toolchain.
    let out = home.run(&["--json", "gc", "--keep-days", "100"]);
    assert_eq!(events_of(&out).last().unwrap()["toolchains"], 0);
    assert!(old.is_dir());

    let out = home.run(&["gc"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stderr(&out).contains(&format!("Removed {OLD}")),
        "{}",
        stderr(&out)
    );
    assert!(!old.exists());
    assert!(kept.join("bin/lean").is_file());
    let kept_tree: TreeId = zan_toolchain::Receipt::read(&kept).unwrap().unwrap().tree;
    assert!(store.has_tree(&kept_tree));
}

// zan 0.0.9 did not read `--show-settings`, so this command removed the
// toolchain.
#[test]
fn gc_does_not_run_with_an_option_that_is_not_available() {
    let home = Home::new();
    let store = Store::open(home.cache()).unwrap();
    let old = install(&store, OLD, 90);
    for args in [["gc", "--show-settings"], ["--show-settings", "gc"]] {
        let out = home.run(&args);
        assert!(old.is_dir(), "{args:?} ran: {}", stderr(&out));
        assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
        assert!(
            stderr(&out).starts_with("error: `--show-settings` is not available in zan "),
            "{}",
            stderr(&out)
        );
    }
    // An environment variable is only a warning, so gc runs.
    let out = home.run_env(&["gc"], &[("ZAN_REFRESH", "1")]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!old.exists());
}

// The project in the current directory is not in the record, for example
// because the user made it with git. gc keeps its toolchain, and finds it
// from a subdirectory too. In another directory gc removes the toolchain.
#[test]
fn gc_keeps_the_toolchain_of_the_project_in_the_current_directory() {
    let home = Home::new();
    let store = Store::open(home.cache()).unwrap();
    let old = install(&store, OLD, 90);
    let kept = install(&store, KEPT, 90);
    let project = home.root.join("proj");
    let deep = project.join("Proj").join("Basic");
    fs::create_dir_all(&deep).unwrap();
    fs::write(project.join("lean-toolchain"), format!("{KEPT}\n")).unwrap();

    for cwd in [&project, &deep] {
        let out = home.run_in(cwd, &["gc", "--keep-days", "0", "--dry-run"], &[]);
        assert!(out.status.success(), "{}", stderr(&out));
        let text = stdout(&out);
        let line = text
            .lines()
            .skip_while(|line| *line != "Keeping:")
            .find(|line| line.contains(KEPT))
            .unwrap_or_else(|| panic!("gc does not keep the toolchain:\n{text}"));
        assert!(
            line.contains("used by the current directory (") && line.contains("lean-toolchain)"),
            "{line}"
        );
    }

    // Another toolchain for this run does not release the one of the
    // project.
    let args = ["--toolchain", OLD, "gc", "--keep-days", "0"];
    let out = home.run_in(&deep, &args, &[("ZAN_TOOLCHAIN", OLD)]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(kept.is_dir() && old.is_dir(), "{}", stderr(&out));

    let out = home.run_in(&deep, &["gc", "--keep-days", "0"], &[]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(kept.is_dir(), "{}", stderr(&out));
    assert!(!old.exists(), "{}", stderr(&out));

    let out = home.run(&["gc", "--keep-days", "0"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!kept.exists(), "{}", stderr(&out));
}

fn events_of(out: &Output) -> Vec<serde_json::Value> {
    assert!(out.status.success(), "{}", stderr(out));
    json_events(out)
}

/// The time of the last status change of a file, which prune reads: the
/// ctime on Unix and the creation time on other systems.
fn status_time(path: &Path) -> SystemTime {
    let meta = fs::symlink_metadata(path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let nanos = u32::try_from(meta.ctime_nsec()).unwrap();
        SystemTime::UNIX_EPOCH + Duration::new(u64::try_from(meta.ctime()).unwrap(), nanos)
    }
    #[cfg(not(unix))]
    meta.created().unwrap()
}

/// The time in milliseconds after the Unix epoch when the newest object or
/// tree of the store gets older than the grace period.
fn young_until_ms(store: &Store) -> u64 {
    let mut newest = SystemTime::UNIX_EPOCH;
    for shard in fs::read_dir(store.root().join("objects-v1")).unwrap() {
        for object in fs::read_dir(shard.unwrap().path()).unwrap() {
            newest = newest.max(status_time(&object.unwrap().path()));
        }
    }
    for tree in fs::read_dir(store.root().join("trees-v1")).unwrap() {
        newest = newest.max(status_time(&tree.unwrap().path()));
    }
    let until = newest + zan_store::GRACE;
    let ms = until
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    u64::try_from(ms).unwrap()
}

// A toolchain that goes less than an hour after its install leaves young
// data in the store. A running install can own such data, so gc keeps it.
// gc then says how much it kept and when it can remove it. The time holds
// after the deletes of the gc itself.
#[test]
fn gc_says_when_it_can_remove_young_data() {
    let home = Home::new();
    let store = Store::open(home.cache()).unwrap();
    install(&store, OLD, 0);
    let out = home.run(&["toolchain", "uninstall", OLD]);
    assert!(out.status.success(), "{}", stderr(&out));

    // The gc keeps the trash links of the young objects, so it does not
    // make them young again: the dry run before it gives the same time.
    let out = home.run(&["--json", "gc", "--dry-run"]);
    let plan = events_of(&out).pop().unwrap();
    assert_eq!(plan["young_until_ms"], young_until_ms(&store), "{plan}");
    let out = home.run(&["--json", "gc"]);
    let done = events_of(&out).pop().unwrap();
    assert_eq!(done["type"], "gc.done");
    assert_eq!(done["young_until_ms"], plan["young_until_ms"], "{done}");
    assert_eq!(done["objects"], 0);
    assert!(done["young"].as_u64().unwrap() >= 2, "{done}");
    assert!(done["young_bytes"].as_u64().unwrap() > 0, "{done}");
    assert_eq!(done["young_until_ms"], young_until_ms(&store), "{done}");

    let out = home.run(&["gc"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stderr(&out);
    assert!(text.contains("Nothing to remove"), "{text}");
    assert!(
        text.contains(" of data that is less than 1 hour old."),
        "{text}"
    );
    assert!(text.contains("Run `zan gc` again after "), "{text}");
    assert!(!text.contains("Young objects"), "{text}");

    let out = home.run(&["-v", "gc", "--keep-days", "0", "--dry-run"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("No other store data to remove."), "{text}");
    assert!(text.contains("\nWould keep "), "{text}");
    assert!(text.contains("Run `zan gc` after "), "{text}");
    assert!(text.contains("Young objects and trees: "), "{text}");

    let out = home.run(&["--json", "cache", "prune", "--dry-run"]);
    let pruned = events_of(&out).pop().unwrap();
    assert_eq!(pruned["young_until_ms"], young_until_ms(&store), "{pruned}");

    // Without young data the time is null.
    let empty = Home::new();
    Store::open(empty.cache()).unwrap();
    let out = empty.run(&["--json", "gc"]);
    let done = events_of(&out).pop().unwrap();
    assert_eq!(done["young_until_ms"], serde_json::Value::Null, "{done}");
}

// `zan cache size` shows each project in the record: its own files, its
// files that are also in the store, and the Mathlib archives that it uses.
#[test]
fn size_shows_each_recorded_project() {
    let home = Home::new();
    Store::open(home.cache()).unwrap();
    let lake = home.cache().join("lake-v1");
    fs::create_dir_all(&lake).unwrap();
    fs::write(lake.join("a.olean"), vec![1u8; 100_000]).unwrap();
    let mathlib = home.cache().join(zan_store::MATHLIB);
    fs::create_dir_all(&mathlib).unwrap();
    fs::write(mathlib.join("00000000000000ab.ltar"), vec![2u8; 50_000]).unwrap();

    let project = home.root.join("proj");
    let build = project.join(".lake/build");
    fs::create_dir_all(&build).unwrap();
    fs::create_dir_all(project.join(".lake/zan")).unwrap();
    fs::write(project.join("lean-toolchain"), "leanprover/lean4:v4.37.1\n").unwrap();
    fs::write(project.join("Main.lean"), vec![3u8; 30_000]).unwrap();
    fs::hard_link(lake.join("a.olean"), build.join("a.olean")).unwrap();
    fs::write(
        project.join(zan_cache_mathlib::archives::FILE),
        "00000000000000ab.ltar\n00000000000000cd.ltar\n",
    )
    .unwrap();
    let gone = home.root.join("gone");
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let entry = |path: &Path| {
        serde_json::json!({
            "path": path.display().to_string(),
            "toolchain": "leanprover/lean4:v4.37.1",
            "last_used": now,
        })
    };
    let text = serde_json::json!({"version": 1, "projects": [entry(&gone), entry(&project)]});
    fs::create_dir_all(home.root.join("data")).unwrap();
    fs::write(home.root.join("data/projects.json"), text.to_string()).unwrap();

    let out = home.run(&["--json", "cache", "size"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let size = &json_events(&out)[0];
    let projects = size["projects"].as_array().unwrap();
    assert_eq!(projects.len(), 2, "{size}");
    assert_eq!(projects[0]["path"], gone.display().to_string());
    assert_eq!(projects[0]["exists"], false);
    let p = &projects[1];
    assert_eq!(p["path"], project.display().to_string());
    assert_eq!(p["exists"], true);
    assert_eq!(p["toolchain"], "leanprover/lean4:v4.37.1");
    let own = p["own_bytes"].as_u64().unwrap();
    let shared = p["shared_bytes"].as_u64().unwrap();
    assert!(own >= 30_000, "{p}");
    // zan finds the files that a project shares with the store by their
    // inode. On other systems it counts them as files of the project.
    if cfg!(unix) {
        assert!(own < 100_000, "{p}");
        assert!(shared >= 100_000, "{p}");
    }
    // The list names one archive that is not in the store.
    assert_eq!(p["archives"], 1, "{p}");
    assert!(p["archive_bytes"].as_u64().unwrap() >= 50_000, "{p}");

    let out = home.run(&["cache", "size"]);
    let text = stdout(&out);
    assert!(text.contains("\nProjects (2)\n"), "{text}");
    // stderr is not a terminal here, so it has no progress line.
    assert!(stderr(&out).is_empty(), "{}", stderr(&out));
    // The path can be relative or full, so the line is the one with the
    // name of the directory.
    let line = |name: &str| {
        text.lines()
            .find(|l| l.contains(&format!("{name} ")))
            .unwrap_or_else(|| panic!("no line for {name} in\n{text}"))
            .to_owned()
    };
    assert!(line("gone").ends_with("directory missing"), "{text}");
    let proj = line("proj");
    assert!(proj.contains(" own · "), "{text}");
    assert!(proj.contains(" shared · 1 Mathlib archive ("), "{text}");
}

// A record that zan cannot read is a warning, and the store size still
// shows.
#[test]
fn size_with_a_damaged_record_shows_the_store() {
    let home = Home::new();
    Store::open(home.cache()).unwrap();
    fs::create_dir_all(home.root.join("data")).unwrap();
    fs::write(home.root.join("data/projects.json"), "{\"projects\": [").unwrap();
    let out = home.run(&["cache", "size"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).starts_with("Store "), "{}", stdout(&out));
    assert!(!stdout(&out).contains("Projects"), "{}", stdout(&out));
    let err = stderr(&out);
    assert!(err.contains("warning: ") && err.contains("Z0517"), "{err}");
}

/// Write the record of projects in `$ZAN_HOME` with one project.
fn record(home: &Home, project: &Path, toolchain: &str, days: u64) {
    let used = SystemTime::now() - Duration::from_hours(24 * days);
    let secs = used
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let text = serde_json::json!({
        "version": 1,
        "projects": [{
            "path": project.display().to_string(),
            "toolchain": toolchain,
            "last_used": secs,
        }],
    });
    fs::create_dir_all(home.root.join("data")).unwrap();
    fs::write(home.root.join("data/projects.json"), text.to_string()).unwrap();
}

// gc keeps the last toolchain of a recorded project whose directory is
// missing, for example on a disk that is not mounted. When nobody used
// the project in the keep period, gc drops it from the record and removes
// the toolchain.
#[test]
fn gc_keeps_the_toolchain_of_a_missing_project_for_the_keep_period() {
    let home = Home::new();
    let store = Store::open(home.cache()).unwrap();
    let old = install(&store, OLD, 90);
    let gone = home.root.join("gone");
    record(&home, &gone, OLD, 2);

    let out = home.run(&["gc", "--dry-run"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("gone (directory missing)"), "{text}");
    let out = home.run(&["--json", "gc"]);
    let done = events_of(&out).pop().unwrap();
    assert_eq!(done["toolchains"], 0, "{done}");
    assert_eq!(done["projects"], 1, "{done}");
    assert_eq!(done["projects_missing"], 1, "{done}");
    assert!(old.is_dir());

    record(&home, &gone, OLD, 40);
    let out = home.run(&["--json", "gc"]);
    let done = events_of(&out).pop().unwrap();
    assert_eq!(done["toolchains"], 1, "{done}");
    assert_eq!(done["projects"], 0, "{done}");
    assert!(!old.exists());
    let text = fs::read_to_string(home.root.join("data/projects.json")).unwrap();
    assert!(!text.contains("gone"), "{text}");
}

// A record that zan cannot read means that zan cannot tell which projects
// use the store. Then gc removes nothing and says why.
#[test]
fn gc_removes_nothing_when_the_record_of_projects_is_damaged() {
    let home = Home::new();
    let store = Store::open(home.cache()).unwrap();
    let old = install(&store, OLD, 90);
    let file = home.root.join("data/projects.json");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "{\"version\": 1, \"projects\": [").unwrap();

    for args in [&["gc", "--dry-run"][..], &["gc"]] {
        let out = home.run(args);
        assert!(!out.status.success());
        let text = stderr(&out);
        assert!(text.starts_with("error[Z0517]: "), "{text}");
        assert!(text.contains("projects.json"), "{text}");
        assert!(old.is_dir());
    }

    fs::remove_file(&file).unwrap();
    let out = home.run(&["gc"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!old.exists());
}

// gc removes the packs of the git repositories that no package links. A
// package links the pack of its revision with a hard link.
#[cfg(unix)]
#[test]
fn gc_removes_the_git_packs_that_no_package_links() {
    let home = Home::new();
    Store::open(home.cache()).unwrap();
    let packs = home.cache().join("git-v1/0123456789abcdef/zan-packs");
    fs::create_dir_all(&packs).unwrap();
    for stem in ["unused", "linked"] {
        for ext in ["pack", "idx", "tags"] {
            fs::write(packs.join(format!("{stem}.{ext}")), "pack data").unwrap();
        }
    }
    let package = home.root.join("package.pack");
    fs::hard_link(packs.join("linked.pack"), &package).unwrap();

    let out = home.run(&["--json", "gc", "--dry-run"]);
    let plan = events_of(&out).pop().unwrap();
    assert_eq!(plan["packs"], 1, "{plan}");
    assert!(plan["pack_bytes"].as_u64().unwrap() > 0, "{plan}");
    assert!(packs.join("unused.pack").is_file());

    let out = home.run(&["gc"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stderr(&out).contains("1 git pack"), "{}", stderr(&out));
    assert!(!packs.join("unused.pack").exists());
    assert!(!packs.join("unused.idx").exists());
    assert!(packs.join("linked.pack").is_file());
    assert!(packs.join("linked.idx").is_file());
}

// gc keeps the Lake cache, and says how much of it is old.
#[test]
fn gc_reports_the_lake_cache_and_keeps_it() {
    let home = Home::new();
    Store::open(home.cache()).unwrap();
    let file = home.cache().join("lake-v1/artifacts/a.olean");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "olean").unwrap();
    set_age(&file, Duration::from_hours(24 * 90));

    let out = home.run(&["--json", "gc"]);
    let done = events_of(&out).pop().unwrap();
    assert!(done["lake_bytes"].as_u64().unwrap() > 0, "{done}");
    assert_eq!(done["lake_old_bytes"], done["lake_bytes"], "{done}");
    let out = home.run(&["gc"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stderr(&out);
    assert!(text.contains("The Lake cache uses "), "{text}");
    assert!(text.contains("did not change in 30 days"), "{text}");
    assert!(file.is_file());
}

// A Mathlib archive less than an hour old can belong to a `zan cache get`
// that runs now, so gc keeps it even if no project names it.
#[test]
fn gc_keeps_young_mathlib_archives() {
    let home = Home::new();
    Store::open(home.cache()).unwrap();
    let archive = home.cache().join("mathlib-v1/0123.ltar");
    fs::create_dir_all(archive.parent().unwrap()).unwrap();
    fs::write(&archive, "ltar").unwrap();
    set_age(&archive, Duration::from_hours(24 * 90));

    let out = home.run(&["--json", "gc"]);
    let done = events_of(&out).pop().unwrap();
    assert_eq!(done["archives"], 0, "{done}");
    assert!(archive.is_file());
}

/// A complete Mathlib build tree `id` in the store, with one module of
/// the package `.lake/packages/mathlib`, made `days` days ago. Returns
/// the path of the `.olean` file of the module.
fn mathlib_tree(store: &Store, id: &str, days: u64) -> PathBuf {
    mathlib_tree_in(store, zan_store::MATHLIB_TREES, id, days)
}

/// [`mathlib_tree`] in the bucket `bucket`, for example the clone trees.
fn mathlib_tree_in(store: &Store, bucket: &str, id: &str, days: u64) -> PathBuf {
    const PACKAGE: &str = ".lake/packages/mathlib";
    let dir = store.shared_dir(bucket, id);
    let lock = dir.lock_exclusive(|_| {}).unwrap();
    let build = dir.build(store, &lock).unwrap();
    let lib = build
        .path()
        .join(PACKAGE)
        .join(".lake/build/lib/lean/Mathlib");
    fs::create_dir_all(&lib).unwrap();
    let olean = b"olean bytes";
    fs::write(lib.join("Init.olean"), olean).unwrap();
    let trace = serde_json::json!({
        "depHash": "3e568ce349b4d6bd",
        "outputs": { "o": [format!("{}.olean", zan_hash::Hash::of_bytes(olean))] },
    });
    fs::write(lib.join("Init.trace"), trace.to_string()).unwrap();
    build.seal().unwrap();
    let marker = serde_json::json!({
        "format": 1,
        "toolchain": KEPT,
        "mathlib": PACKAGE,
        "modules": 1,
        "packages": [PACKAGE],
    });
    build.publish(marker.to_string().as_bytes()).unwrap();
    set_age(dir.marker_path(), Duration::from_hours(24 * days));
    dir.path()
        .join(PACKAGE)
        .join(".lake/build/lib/lean/Mathlib/Init.olean")
}

const USED_TREE: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const FREE_TREE: &str = "2222222222222222222222222222222222222222222222222222222222222222";

// gc keeps an old build tree that a recorded project links, and removes
// an old tree that no project links.
#[test]
fn gc_removes_the_build_trees_that_no_project_links() {
    let home = Home::new();
    let store = Store::open(home.cache()).unwrap();
    mathlib_tree(&store, USED_TREE, 90);
    mathlib_tree(&store, FREE_TREE, 90);
    let project = home.root.join("project");
    fs::create_dir_all(project.join(".lake/zan")).unwrap();
    fs::write(
        project.join(zan_cache_mathlib::tree::RECORD),
        format!("{USED_TREE}\n"),
    )
    .unwrap();
    record(&home, &project, KEPT, 0);

    let out = home.run(&["--json", "gc", "--dry-run"]);
    let plan = events_of(&out).pop().unwrap();
    assert_eq!(plan["trees"], 1, "{plan}");
    assert!(
        store
            .shared_dir(zan_store::MATHLIB_TREES, FREE_TREE)
            .is_complete()
    );

    let out = home.run(&["--json", "gc"]);
    let done = events_of(&out).pop().unwrap();
    assert_eq!(done["trees"], 1, "{done}");
    assert!(
        store
            .shared_dir(zan_store::MATHLIB_TREES, USED_TREE)
            .is_complete()
    );
    let free = store.shared_dir(zan_store::MATHLIB_TREES, FREE_TREE);
    assert!(!free.path().exists());
    assert!(!free.marker_path().exists());
}

// A project keeps no record of a clone tree, so gc removes a clone tree
// that no `get` used in the keep period, and keeps a newer one.
#[test]
fn gc_removes_the_clone_trees_that_no_get_used() {
    let home = Home::new();
    let store = Store::open(home.cache()).unwrap();
    mathlib_tree_in(&store, zan_store::MATHLIB_CLONE_TREES, USED_TREE, 0);
    mathlib_tree_in(&store, zan_store::MATHLIB_CLONE_TREES, FREE_TREE, 90);

    let out = home.run(&["--json", "gc"]);
    let done = events_of(&out).pop().unwrap();
    assert_eq!(done["trees"], 1, "{done}");
    assert_eq!(done["trees_kept_unused"], 1, "{done}");
    assert!(
        store
            .shared_dir(zan_store::MATHLIB_CLONE_TREES, USED_TREE)
            .is_complete()
    );
    let free = store.shared_dir(zan_store::MATHLIB_CLONE_TREES, FREE_TREE);
    assert!(!free.path().exists());
    assert!(!free.marker_path().exists());
}

// gc and `cache size` count the pack of the `.hash` files at the root of
// a build tree.
#[test]
fn gc_and_size_count_the_hash_pack_of_a_build_tree() {
    const PACK_BYTES: u64 = 1 << 20;
    // Each command writes its process number to the lock file of the tree.
    // Windows counts the length of a file, so a shorter number makes the
    // tree some bytes smaller.
    const LOCK_BYTES: u64 = 16;
    let home = Home::new();
    let store = Store::open(home.cache()).unwrap();
    mathlib_tree(&store, FREE_TREE, 90);
    let project = home.root.join("project");
    fs::create_dir_all(&project).unwrap();
    record(&home, &project, KEPT, 0);
    let size = || {
        let out = home.run(&["--json", "cache", "size"]);
        let event = events_of(&out).remove(0);
        let bucket = event["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["name"] == zan_store::MATHLIB_TREES)
            .unwrap()
            .clone();
        (
            bucket["bytes"].as_u64().unwrap(),
            bucket["files"].as_u64().unwrap(),
        )
    };
    let gc = || {
        let out = home.run(&["--json", "gc", "--dry-run"]);
        let plan = events_of(&out).pop().unwrap();
        assert_eq!(plan["trees"], 1, "{plan}");
        plan["tree_bytes"].as_u64().unwrap()
    };
    let (bytes, files) = size();
    let gc_bytes = gc();

    let pack = store
        .shared_dir(zan_store::MATHLIB_TREES, FREE_TREE)
        .path()
        .join(zan_cache_mathlib::tree::HASH_PACK);
    fs::write(&pack, vec![7; usize::try_from(PACK_BYTES).unwrap()]).unwrap();
    let (with_pack, with_files) = size();
    assert_eq!(with_files, files + 1);
    assert!(
        with_pack + LOCK_BYTES >= bytes + PACK_BYTES,
        "{bytes} {with_pack}"
    );
    let gc_with_pack = gc();
    assert!(
        gc_with_pack + LOCK_BYTES >= gc_bytes + PACK_BYTES,
        "{gc_bytes} {gc_with_pack}"
    );
}

// verify passes a good tree. When a file of a tree changed, it removes the
// marker of the tree, names the file, and fails with Z0106.
#[test]
#[allow(
    clippy::permissions_set_readonly_false,
    reason = "the test damages a file"
)]
fn verify_finds_a_changed_file_in_a_build_tree() {
    let home = Home::new();
    let store = Store::open(home.cache()).unwrap();
    let olean = mathlib_tree(&store, USED_TREE, 0);

    let out = home.run(&["--json", "cache", "verify"]);
    let done = events_of(&out).pop().unwrap();
    assert_eq!(done["type"], "cache.verified");
    assert_eq!(done["trees"], 1, "{done}");
    assert_eq!(done["modules"], 1, "{done}");
    assert_eq!(done["damaged"], 0, "{done}");

    // A tool that runs as root can write into the read-only file.
    let mut perms = fs::metadata(&olean).unwrap().permissions();
    perms.set_readonly(false);
    fs::set_permissions(&olean, perms).unwrap();
    fs::write(&olean, "changed").unwrap();

    let out = home.run(&["cache", "verify"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("Z0106"), "{err}");
    assert!(err.contains("Mathlib/Init.olean"), "{err}");
    assert!(
        !store
            .shared_dir(zan_store::MATHLIB_TREES, USED_TREE)
            .is_complete()
    );

    // Without the marker, the tree is not complete, so verify skips it.
    let out = home.run(&["--json", "cache", "verify"]);
    let done = events_of(&out).pop().unwrap();
    assert_eq!(done["trees"], 0, "{done}");
}

// verify checks the trees that projects clone too. A changed file there
// makes verify remove the marker, so the next `get` makes the tree again.
#[test]
#[allow(
    clippy::permissions_set_readonly_false,
    reason = "the test damages a file"
)]
fn verify_finds_a_changed_file_in_a_clone_tree() {
    let home = Home::new();
    let store = Store::open(home.cache()).unwrap();
    mathlib_tree(&store, USED_TREE, 0);
    let olean = mathlib_tree_in(&store, zan_store::MATHLIB_CLONE_TREES, FREE_TREE, 0);

    let out = home.run(&["--json", "cache", "verify"]);
    let done = events_of(&out).pop().unwrap();
    assert_eq!(done["trees"], 2, "{done}");
    assert_eq!(done["damaged"], 0, "{done}");

    let mut perms = fs::metadata(&olean).unwrap().permissions();
    perms.set_readonly(false);
    fs::set_permissions(&olean, perms).unwrap();
    // The same size, so only the content tells.
    let len = fs::metadata(&olean).unwrap().len();
    fs::write(&olean, vec![b'x'; usize::try_from(len).unwrap()]).unwrap();

    let out = home.run(&["cache", "verify"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("Z0106"), "{err}");
    assert!(err.contains("Mathlib/Init.olean"), "{err}");
    assert!(
        !store
            .shared_dir(zan_store::MATHLIB_CLONE_TREES, FREE_TREE)
            .is_complete()
    );
    assert!(
        store
            .shared_dir(zan_store::MATHLIB_TREES, USED_TREE)
            .is_complete()
    );
}
