//! The resolution order: each pair of steps, in the order of elan.

use std::fs;
use std::path::{Path, PathBuf};

use zan_errors::Code;
use zan_toolchain::{
    Dirs, Error, Owner, Reason, Request, Settings, Source, active, canonical_dir, locate,
};
use zan_version::ToolchainName;

struct Home {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    dirs: Dirs,
}

impl Home {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical_dir(tmp.path());
        let dirs = Dirs {
            cache: root.join("cache"),
            config: root.join("config"),
            elan_home: Some(root.join("elan")),
        };
        Self {
            _tmp: tmp,
            root,
            dirs,
        }
    }

    /// The path of `rel` under the root. Each part is joined, so that the
    /// path uses `\` on Windows, as a canonical path does.
    fn path(&self, rel: &str) -> PathBuf {
        rel.split('/')
            .fold(self.root.clone(), |path, part| path.join(part))
    }

    /// Make `root/<rel>` and give its path.
    fn dir(&self, rel: &str) -> PathBuf {
        let dir = self.path(rel);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn file(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.path(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    /// A directory with `bin/lean`.
    fn toolchain(&self, rel: &str) -> PathBuf {
        let exe = if cfg!(windows) { "lean.exe" } else { "lean" };
        self.file(&format!("{rel}/bin/{exe}"), "");
        self.path(rel)
    }

    fn resolve(&self, request: Request<'_>) -> Result<(String, Reason), Error> {
        let settings = Settings::load(&self.dirs)?;
        let resolution = active(&request, &self.dirs, &settings)?;
        Ok((resolution.active.name.to_string(), resolution.active.reason))
    }

    fn at(&self, cwd: &Path) -> Result<(String, Reason), Error> {
        self.resolve(request(cwd))
    }
}

fn request(cwd: &Path) -> Request<'_> {
    Request {
        argument: None,
        zan_toolchain: None,
        elan_toolchain: None,
        cwd,
    }
}

fn lean4(release: &str) -> String {
    format!("leanprover/lean4:{release}")
}

#[test]
fn argument_comes_before_the_environment() {
    let home = Home::new();
    let cwd = home.dir("p");
    home.file("p/lean-toolchain", "v4.1.0\n");
    let both = Request {
        argument: Some("v4.2.0"),
        zan_toolchain: Some("v4.3.0"),
        elan_toolchain: Some("v4.4.0"),
        cwd: &cwd,
    };
    assert_eq!(
        home.resolve(both).unwrap(),
        (lean4("v4.2.0"), Reason::Argument)
    );
    let env = Request {
        argument: None,
        ..both
    };
    assert_eq!(
        home.resolve(env).unwrap(),
        (lean4("v4.3.0"), Reason::Environment("ZAN_TOOLCHAIN"))
    );
    // An empty value does not count.
    let elan = Request {
        zan_toolchain: Some(""),
        ..env
    };
    assert_eq!(
        home.resolve(elan).unwrap(),
        (lean4("v4.4.0"), Reason::Environment("ELAN_TOOLCHAIN"))
    );
    let none = Request {
        elan_toolchain: Some(""),
        ..elan
    };
    assert_eq!(
        home.resolve(none).unwrap().1,
        Reason::ToolchainFile(home.root.join("p/lean-toolchain"))
    );
}

#[test]
fn environment_comes_before_an_override() {
    let home = Home::new();
    let cwd = home.dir("p");
    zan_toolchain::set_override(&home.dirs, cwd.to_str().unwrap(), Some("v4.1.0")).unwrap();
    let env = Request {
        elan_toolchain: Some("stable"),
        ..request(&cwd)
    };
    assert_eq!(
        home.resolve(env).unwrap(),
        (lean4("stable"), Reason::Environment("ELAN_TOOLCHAIN"))
    );
    assert_eq!(
        home.at(&cwd).unwrap(),
        (
            lean4("v4.1.0"),
            Reason::Override {
                dir: cwd.clone(),
                owner: Owner::Zan
            }
        )
    );
}

#[test]
fn override_comes_before_lean_toolchain_in_the_same_directory() {
    let home = Home::new();
    let project = home.dir("p");
    let deep = home.dir("p/A/B");
    home.file("p/lean-toolchain", "v4.1.0");
    home.file("p/A/lean-toolchain", "v4.2.0");
    zan_toolchain::set_override(&home.dirs, project.to_str().unwrap(), Some("v4.3.0")).unwrap();

    // The override is on `p`, and `p/A/lean-toolchain` is deeper.
    assert_eq!(
        home.at(&deep).unwrap(),
        (
            lean4("v4.2.0"),
            Reason::ToolchainFile(home.root.join("p/A/lean-toolchain"))
        )
    );
    // In `p` the override comes first.
    assert_eq!(home.at(&project).unwrap().0, lean4("v4.3.0"));

    // An override on the deeper directory wins.
    zan_toolchain::set_override(&home.dirs, deep.to_str().unwrap(), Some("v4.4.0")).unwrap();
    assert_eq!(home.at(&deep).unwrap().0, lean4("v4.4.0"));
}

#[test]
fn overrides_of_zan_come_before_overrides_of_elan() {
    let home = Home::new();
    let cwd = home.dir("p");
    let key = cwd.to_str().unwrap().replace('\\', "\\\\");
    home.file(
        "elan/settings.toml",
        &format!(
            "default_toolchain = \"v4.0.0\"\nversion = \"12\"\n\n[overrides]\n\"{key}\" = \"leanprover/lean4:v4.1.0\"\n"
        ),
    );
    assert_eq!(
        home.at(&cwd).unwrap(),
        (
            lean4("v4.1.0"),
            Reason::Override {
                dir: cwd.clone(),
                owner: Owner::Elan
            }
        )
    );
    zan_toolchain::set_override(&home.dirs, cwd.to_str().unwrap(), Some("v4.2.0")).unwrap();
    assert_eq!(home.at(&cwd).unwrap().0, lean4("v4.2.0"));
}

#[test]
fn lean_toolchain_comes_before_leanpkg_toml() {
    let home = Home::new();
    let cwd = home.dir("p");
    let leanpkg = home.file("p/leanpkg.toml", "[package]\nlean_version = \"v4.1.0\"\n");
    assert_eq!(
        home.at(&cwd).unwrap(),
        (lean4("v4.1.0"), Reason::LeanpkgFile(leanpkg.clone()))
    );
    let file = home.file("p/lean-toolchain", "  leanprover/lean4:v4.2.0  \nignored\n");
    assert_eq!(
        home.at(&cwd).unwrap(),
        (lean4("v4.2.0"), Reason::ToolchainFile(file))
    );

    // A `leanpkg.toml` with no `lean_version` does not stop the walk.
    let home = Home::new();
    let cwd = home.dir("p/q");
    home.file("p/q/leanpkg.toml", "[package]\nname = \"q\"\n");
    home.file("p/lean-toolchain", "v4.3.0");
    assert_eq!(home.at(&cwd).unwrap().0, lean4("v4.3.0"));

    // A `lean_version` that is not a string is an error.
    home.file("p/q/leanpkg.toml", "[package]\nlean_version = 4\n");
    let err = home.at(&cwd).unwrap_err();
    assert!(matches!(err, Error::Leanpkg { .. }), "{err:?}");
    assert_eq!(err.code(), Code::ToolchainFileInvalid);
}

#[test]
fn inside_a_toolchain_directory() {
    let home = Home::new();
    let zan = home.toolchain("cache/toolchains-v1/leanprover--lean4---v4.1.0");
    let src = home.dir("cache/toolchains-v1/leanprover--lean4---v4.1.0/src/lean");
    assert_eq!(
        home.at(&src).unwrap(),
        (lean4("v4.1.0"), Reason::InToolchainDirectory(zan))
    );
    let elan = home.toolchain("elan/toolchains/leanprover--lean4-nightly---nightly-2026-12-01");
    assert_eq!(
        home.at(&elan.join("bin")).unwrap(),
        (
            "leanprover/lean4-nightly:nightly-2026-12-01".to_owned(),
            Reason::InToolchainDirectory(elan)
        )
    );
    // A `lean-toolchain` file inside the toolchain comes first.
    home.file(
        "cache/toolchains-v1/leanprover--lean4---v4.1.0/src/lean-toolchain",
        "v4.9.0",
    );
    assert_eq!(home.at(&src).unwrap().0, lean4("v4.9.0"));
}

#[test]
fn the_default_comes_last() {
    let home = Home::new();
    let cwd = home.dir("p");
    let err = home.at(&cwd).unwrap_err();
    assert!(matches!(err, Error::NoToolchain), "{err:?}");
    assert_eq!(err.code(), Code::ToolchainFileInvalid);
    assert!(
        err.to_diagnostic()
            .hints()
            .iter()
            .any(|h| h.contains("zan toolchain default stable"))
    );

    home.file(
        "elan/settings.toml",
        "default_toolchain = \"stable\"\nversion = \"12\"\n",
    );
    assert_eq!(
        home.at(&cwd).unwrap(),
        (lean4("stable"), Reason::Default(Owner::Elan))
    );
    zan_toolchain::set_default(&home.dirs, Some("leanprover/lean4:v4.5.0")).unwrap();
    assert_eq!(
        home.at(&cwd).unwrap(),
        (lean4("v4.5.0"), Reason::Default(Owner::Zan))
    );
    // Any file in the walk comes before the default.
    home.file("lean-toolchain", "v4.6.0");
    assert_eq!(home.at(&cwd).unwrap().0, lean4("v4.6.0"));
}

#[test]
fn the_walk_is_recorded() {
    let home = Home::new();
    let cwd = home.dir("p/A");
    home.file("p/lean-toolchain", "v4.1.0\n");
    let settings = Settings::load(&home.dirs).unwrap();
    let resolution = active(&request(&cwd), &home.dirs, &settings).unwrap();
    let walk: Vec<_> = resolution
        .walk
        .iter()
        .map(|c| (c.dir.clone(), c.toolchain_file.clone()))
        .collect();
    assert_eq!(
        walk,
        [
            (cwd.clone(), None),
            (home.root.join("p"), Some("v4.1.0".to_owned()))
        ]
    );
}

#[test]
fn bad_toolchain_files_are_errors() {
    let home = Home::new();
    let cwd = home.dir("p");
    for text in ["", "\n", "  \nv4.1.0\n", "bad name\n", "./missing\n"] {
        home.file("p/lean-toolchain", text);
        let err = home.at(&cwd).unwrap_err();
        assert!(
            matches!(err, Error::ToolchainFile { .. }),
            "{text:?}: {err:?}"
        );
        assert_eq!(err.code(), Code::ToolchainFileInvalid);
    }
    // Such a file stops the walk, as in elan: the default is not used.
    home.file(
        "elan/settings.toml",
        "default_toolchain = \"stable\"\nversion = \"12\"\n",
    );
    assert!(home.at(&cwd).is_err());
}

#[test]
fn a_relative_path_is_relative_to_the_file() {
    let home = Home::new();
    let toolchain = home.toolchain("p/local-lean");
    let cwd = home.dir("p/A");
    home.file("p/lean-toolchain", "./local-lean\n");
    let (name, _) = home.at(&cwd).unwrap();
    assert_eq!(
        PathBuf::from(name),
        home.root.join("p").join("./local-lean")
    );
    let settings = Settings::load(&home.dirs).unwrap();
    let resolution = active(&request(&cwd), &home.dirs, &settings).unwrap();
    assert!(matches!(resolution.active.name, ToolchainName::Path(_)));
    let (path, source) = locate(&home.dirs, &resolution.active.name).unwrap();
    assert_eq!(source, Source::Path);
    assert_eq!(canonical_dir(&path), toolchain);
}

#[cfg(unix)]
#[test]
fn an_override_applies_through_a_symlink() {
    let home = Home::new();
    let real = home.dir("real");
    let link = home.root.join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    zan_toolchain::set_override(&home.dirs, real.to_str().unwrap(), Some("v4.1.0")).unwrap();
    assert_eq!(home.at(&link).unwrap().0, lean4("v4.1.0"));
}

#[test]
fn locate_prefers_the_copy_of_zan() {
    let home = Home::new();
    let name = zan_toolchain::parse("v4.1.0", &home.root).unwrap();
    assert_eq!(locate(&home.dirs, &name), None);
    let elan = home.toolchain("elan/toolchains/leanprover--lean4---v4.1.0");
    assert_eq!(locate(&home.dirs, &name), Some((elan, Source::Elan)));
    let zan = home.toolchain("cache/toolchains-v1/leanprover--lean4---v4.1.0");
    assert_eq!(locate(&home.dirs, &name), Some((zan, Source::Zan)));
    // A channel is never installed.
    let stable = zan_toolchain::parse("stable", &home.root).unwrap();
    assert_eq!(locate(&home.dirs, &stable), None);
}
