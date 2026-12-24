//! `zan cache stage` and `zan cache unstage` on temporary directories. No
//! test uses the network.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use zan_hash::Hash;

const BIN: &str = env!("CARGO_BIN_EXE_zan");
const SCHEMA: &str = "2026-03-17";
const OLEAN: &[u8] = b"olean bytes";
const ILEAN: &[u8] = b"ilean bytes";

/// A project `demo`, a Lake cache with two artifacts and the mappings
/// that name them.
struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new(toolchain: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let project = root.join("project");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("lean-toolchain"), format!("{toolchain}\n")).unwrap();
        fs::write(
            project.join("lake-manifest.json"),
            r#"{"version": "1.1.0", "packagesDir": ".lake/packages", "packages": [], "name": "demo", "lakeDir": ".lake"}"#,
        )
        .unwrap();
        let artifacts = root.join("built/artifacts");
        fs::create_dir_all(&artifacts).unwrap();
        fs::write(artifacts.join(format!("{}.olean", hash(OLEAN))), OLEAN).unwrap();
        fs::write(artifacts.join(format!("{}.ilean", hash(ILEAN))), ILEAN).unwrap();
        fs::write(
            project.join("mappings.jsonl"),
            format!(
                "\"{SCHEMA}\"\n[\"0000000000000001\",{{\"o\":[\"{}.olean\"],\"i\":\"{}.ilean\"}}]\n",
                hash(OLEAN),
                hash(ILEAN)
            ),
        )
        .unwrap();
        Self { _tmp: tmp, root }
    }

    fn project(&self) -> PathBuf {
        self.root.join("project")
    }

    /// Run zan in the project with `cache` as the Lake cache.
    fn run(&self, cache: &str, args: &[&str]) -> Output {
        Command::new(BIN)
            .args(args)
            .current_dir(self.project())
            .env_remove("ZAN_JSON")
            .env_remove("ZAN_COLOR")
            .env_remove("ZAN_TOOLCHAIN")
            .env_remove("ELAN_TOOLCHAIN")
            .env_remove("LAKE_CONFIG")
            .env("NO_COLOR", "1")
            .env("ZAN_OFFLINE", "1")
            .env("HOME", self.root.join("home"))
            .env("ZAN_HOME", self.root.join("data"))
            .env("ZAN_CACHE_DIR", self.root.join("cache"))
            .env("ZAN_CONFIG_DIR", self.root.join("config"))
            .env("ELAN_HOME", self.root.join("elan"))
            .env("LAKE_CACHE_DIR", self.root.join(cache))
            .output()
            .unwrap()
    }

    fn stage(&self) {
        let out = self.run("built", &["cache", "stage", "mappings.jsonl", "staging"]);
        assert!(out.status.success(), "{}", stderr(&out));
    }

    fn outputs_file(&self, cache: &str) -> PathBuf {
        self.root
            .join(cache)
            .join("outputs/demo/0000000000000001.json")
    }
}

fn hash(bytes: &[u8]) -> Hash {
    Hash::of_bytes(bytes)
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

#[test]
fn stage_copies_the_mappings_and_the_artifacts() {
    let f = Fixture::new("leanprover/lean4:v4.38.0-rc2");
    f.stage();
    let staging = f.project().join("staging");
    assert_eq!(
        read(&staging.join("outputs.jsonl")),
        read(&f.project().join("mappings.jsonl"))
    );
    assert_eq!(
        fs::read(staging.join(format!("{}.olean", hash(OLEAN)))).unwrap(),
        OLEAN
    );
    assert_eq!(
        fs::read(staging.join(format!("{}.ilean", hash(ILEAN)))).unwrap(),
        ILEAN
    );
}

// The version trap. Lake v4.36 writes no `scope` key when `unstage` has
// no `--scope`. Lake v4.37 and later write `"scope": false`.
#[test]
fn unstage_writes_the_scope_key_as_lake_v4_36_does() {
    let f = Fixture::new("leanprover/lean4:v4.36.0");
    f.stage();
    let out = f.run("fresh", &["cache", "unstage", "staging"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = read(&f.outputs_file("fresh"));
    assert!(!text.contains("scope"), "{text}");
    assert!(text.contains(r#""service": null"#), "{text}");
}

#[test]
fn unstage_writes_the_scope_key_as_lake_v4_37_does() {
    for toolchain in ["leanprover/lean4:v4.37.1", "leanprover/lean4:v4.38.0-rc2"] {
        let f = Fixture::new(toolchain);
        f.stage();
        let out = f.run("fresh", &["cache", "unstage", "staging"]);
        assert!(out.status.success(), "{}", stderr(&out));
        let text = read(&f.outputs_file("fresh"));
        assert!(text.contains(r#""scope": false"#), "{toolchain}: {text}");
        let artifact = f
            .root
            .join("fresh/artifacts")
            .join(format!("{}.olean", hash(OLEAN)));
        assert_eq!(fs::read(artifact).unwrap(), OLEAN);
    }
}

#[test]
fn unstage_refuses_a_damaged_artifact_and_writes_no_outputs() {
    let f = Fixture::new("leanprover/lean4:v4.38.0-rc2");
    f.stage();
    let staged = f
        .project()
        .join("staging")
        .join(format!("{}.ilean", hash(ILEAN)));
    fs::write(&staged, b"damaged").unwrap();
    let out = f.run("fresh", &["cache", "unstage", "staging"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let text = stderr(&out);
    assert!(text.contains(&format!("{}.ilean", hash(ILEAN))), "{text}");
    assert!(text.contains("damaged"), "{text}");
    assert!(!f.root.join("fresh/outputs").exists());
}

#[test]
fn unstage_needs_a_service_for_a_scope_and_a_known_package() {
    let f = Fixture::new("leanprover/lean4:v4.38.0-rc2");
    f.stage();
    let out = f.run("fresh", &["cache", "unstage", "staging", "--scope", "a/b"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("`--scope` and `--repo` require `--service`"),
        "{}",
        stderr(&out)
    );
    let out = f.run("fresh", &["cache", "unstage", "staging", "other"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("unknown package `other`"),
        "{}",
        stderr(&out)
    );
    let out = f.run(
        "fresh",
        &["cache", "unstage", "staging", "--service", "nope"],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(!f.root.join("fresh/outputs").exists());
}
