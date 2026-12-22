//! A zan checkout under a real Lake. Set `ZAN_TEST_LAKE_BIN` to the `bin`
//! directory of a Lean toolchain and run the ignored tests:
//!
//! ```text
//! ZAN_TEST_LAKE_BIN=~/.elan/toolchains/leanprover--lean4---v4.36.0/bin \
//!     cargo test -p zan-git --test lake -- --ignored
//! ```

mod common;

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::Fixture;
use zan_git::{GitStore, Rev, Verdict, verify};

struct Lake {
    bin: PathBuf,
    minor: u32,
}

impl Lake {
    fn find() -> Option<Self> {
        let bin = PathBuf::from(std::env::var_os("ZAN_TEST_LAKE_BIN")?);
        let out = Command::new(bin.join("lake"))
            .arg("--version")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        // "Lake version 5.0.0-src+... (Lean version 4.36.0)"
        let lean = text.split("Lean version ").nth(1).unwrap();
        let minor = lean.split('.').nth(1).unwrap().parse().unwrap();
        Some(Self { bin, minor })
    }

    /// Runs `lake` in `dir`. Gives the exit status and all output.
    fn run(&self, fx: &Fixture, dir: &Path, args: &[&str]) -> (bool, String) {
        let mut path = OsString::from(&self.bin);
        path.push(":/usr/local/bin:/usr/bin:/bin");
        let out = Command::new(self.bin.join("lake"))
            .args(args)
            .current_dir(dir)
            .envs(fx.env.iter().map(|(k, v)| (k, v)))
            .env("PATH", path)
            .env("LAKE_CACHE_DIR", fx.path("lakecache"))
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.success(), text)
    }
}

/// Copies a directory tree into new files, with no hard links. On Unix
/// it keeps symbolic links as they are.
fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            copy_dir(&entry.path(), &target);
        } else if kind.is_symlink() {
            copy_link(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// Makes a symbolic link at `to` with the target of the link `from`.
#[cfg(unix)]
fn copy_link(from: &Path, to: &Path) {
    std::os::unix::fs::symlink(fs::read_link(from).unwrap(), to).unwrap();
}

/// Copies the file that the link `from` points to. Windows needs a
/// privilege for symbolic links.
#[cfg(not(unix))]
fn copy_link(from: &Path, to: &Path) {
    fs::copy(from, to).unwrap();
}

/// Makes the upstream a Lake package and a project that needs it.
fn setup(fx: &Fixture) -> (PathBuf, Rev) {
    let up = fx.path("up");
    fs::write(
        up.join("lakefile.toml"),
        "name = \"dep\"\ndefaultTargets = [\"Dep\"]\n\n[[lean_lib]]\nname = \"Dep\"\n",
    )
    .unwrap();
    fx.git(&up, &["commit", "-qam", "lean_lib"]);
    let bare = fx.bare.to_string_lossy().into_owned();
    fx.git(&up, &["push", "-q", &bare, "main"]);
    let rev: Rev = fx.git(&up, &["rev-parse", "HEAD"]).trim().parse().unwrap();
    let project = fx.path("project");
    fs::create_dir_all(&project).unwrap();
    fs::write(
        project.join("lakefile.toml"),
        format!(
            "name = \"root\"\ndefaultTargets = [\"Root\"]\n\n[[require]]\nname = \"dep\"\ngit = \"{}\"\nrev = \"main\"\n\n[[lean_lib]]\nname = \"Root\"\n",
            fx.url
        ),
    )
    .unwrap();
    fs::write(project.join("Root.lean"), "import Dep\n#eval dep\n").unwrap();
    (project, rev)
}

#[test]
#[ignore = "needs a Lean toolchain in ZAN_TEST_LAKE_BIN"]
fn lake_uses_a_zan_checkout() {
    let Some(lake) = Lake::find() else {
        return;
    };
    let fx = Fixture::new();
    let (project, rev) = setup(&fx);

    // Lake's own clone gives the manifest.
    let reference = fx.path("reference");
    copy_dir(&project, &reference);
    let (ok, out) = lake.run(&fx, &reference, &["update"]);
    assert!(ok, "{out}");
    let manifest = fs::read_to_string(reference.join("lake-manifest.json")).unwrap();
    assert!(manifest.contains(rev.as_str()), "{manifest}");
    fs::write(project.join("lake-manifest.json"), &manifest).unwrap();

    let store = fx.store("store");
    let repos = GitStore::new(&store, fx.zan_git());
    let pkg = project.join(".lake/packages/dep");
    fx.checkout(&repos, &rev, &pkg);
    let (ok, out) = lake.run(&fx, &project, &["build"]);
    assert!(ok, "{out}");
    for word in [
        "cloning",
        "fetching",
        "checking out",
        "URL",
        "local changes",
    ] {
        assert!(!out.contains(word), "lake said {word:?}:\n{out}");
    }
    assert_eq!(fx.git(&pkg, &["status", "--porcelain"]), "");
    assert_eq!(verify(&pkg, &rev, &fx.url).unwrap(), Verdict::Ok);

    // zan and its store are gone, as after an uninstall, and the upstream
    // cannot be reached. Lake builds the project and finds no change.
    let offline = fx.path("offline");
    copy_dir(&project, &offline);
    let off_pkg = offline.join(".lake/packages/dep");
    fs::remove_dir_all(offline.join(".lake/build")).unwrap();
    let _ = fs::remove_dir_all(off_pkg.join(".lake"));
    zan_store::remove_tree(store.root()).unwrap();
    fx.go_offline();
    assert_eq!(verify(&off_pkg, &rev, &fx.url).unwrap(), Verdict::Ok);
    let (ok, out) = lake.run(&fx, &offline, &["build"]);
    assert!(ok, "{out}");
    for word in [
        "cloning",
        "fetching",
        "checking out",
        "URL",
        "local changes",
        "error",
        "warning",
    ] {
        assert!(!out.contains(word), "lake said {word:?}:\n{out}");
    }
    assert_eq!(fx.git(&off_pkg, &["status", "--porcelain"]), "");
    fx.git(&off_pkg, &["diff", "--exit-code", "HEAD"]);
    fx.git(&off_pkg, &["fsck", "--no-progress"]);
    // The same answers as in the clone by Lake.
    let lake_pkg = reference.join(".lake/packages/dep");
    for args in [
        &["describe", "--tags"][..],
        &["describe"],
        &["log", "--format=%H %s"],
        &["tag", "--merged", "HEAD"],
    ] {
        assert_eq!(fx.result(&off_pkg, args), fx.result(&lake_pkg, args));
    }
    fx.go_online();

    // The URL in the package is not the URL of the manifest, and the
    // upstream has a new commit.
    let up2 = fx.path("up2.git");
    copy_dir(&fx.bare, &up2);
    fx.git(
        &pkg,
        &["remote", "set-url", "origin", &common::file_url(&up2)],
    );
    let up = fx.path("up");
    fs::write(up.join("Dep.lean"), "def dep : Nat := 5\n").unwrap();
    fx.git(&up, &["commit", "-qam", "c4"]);
    let bare = fx.bare.to_string_lossy().into_owned();
    fx.git(&up, &["push", "-q", &bare, "main"]);
    let (ok, build) = lake.run(&fx, &project, &["build"]);
    assert!(ok, "{build}");
    let (ok, update) = lake.run(&fx, &project, &["update"]);
    assert!(ok, "{update}");
    let new_rev: Rev = fx.git(&up, &["rev-parse", "HEAD"]).trim().parse().unwrap();
    let verdict = verify(&pkg, &new_rev, &fx.url).unwrap();
    if lake.minor <= 34 {
        // Old Lake deletes the package and clones it again.
        assert!(update.contains("URL has changed; deleting"), "{update}");
        assert_eq!(verdict, Verdict::NotZan);
    } else {
        // New Lake sets the URL and keeps the checkout.
        assert!(build.contains("remote URL changed"), "{build}");
        assert!(!update.contains("deleting"), "{update}");
        assert_eq!(verdict, Verdict::Ok);
    }
    assert_eq!(
        fx.git(&pkg, &["remote", "get-url", "origin"]).trim(),
        fx.url
    );
    assert_eq!(fx.git(&pkg, &["status", "--porcelain"]), "");
    fx.git(&pkg, &["fsck", "--no-progress"]);
}
