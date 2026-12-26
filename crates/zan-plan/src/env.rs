//! The environment variables of the `lake` that runs the build.
//!
//! The plan must use the environment that Lake really gets, not the
//! environment of the shell: `zan lake` sets `LAKE_CACHE_DIR` if it is not
//! set (see `crates/zan/src/proxy.rs`). The caller gives the value that
//! Lake gets.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// The variables of Lake's environment that change what `lake build`
/// does with the files on the disk. They come from `Lake.Env.compute` in
/// `src/lake/Lake/Config/Env.lean` (v4.36.0).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LakeEnv {
    /// `LAKE_CACHE_DIR` as Lake gets it. Empty means "no system cache":
    /// Lake then uses `.lake/cache` in the root package.
    pub cache_dir: OsString,
    /// `LAKE_ARTIFACT_CACHE`, if Lake can read it as a Boolean.
    pub artifact_cache: Option<bool>,
    /// `LAKE_RESTORE_ARTIFACTS`, if Lake can read it as a Boolean.
    pub restore_artifacts: Option<bool>,
    /// `LAKE_NO_CACHE`: Lake downloads no build of a dependency.
    pub no_cache: bool,
    /// Whether `ELAN_TOOLCHAIN` is set and not empty. Lake looks for a
    /// Reservoir build of a dependency only then.
    pub elan_toolchain: bool,
    /// `MACOSX_DEPLOYMENT_TARGET`, if it is set, also if it is empty. Lake
    /// links an executable for it (`mkBuildContext` in
    /// `src/lake/Lake/Build/Run.lean` from v4.34.0).
    pub deployment_target: Option<String>,
    /// The directory where Lake runs. A relative `LAKE_CACHE_DIR` starts
    /// there.
    pub cwd: PathBuf,
}

impl LakeEnv {
    /// The environment that `get` gives, for a Lake that runs in `cwd`.
    /// `None` if `LAKE_CACHE_DIR` is not set: zan then does not know where
    /// Lake's cache is.
    pub fn new(get: impl Fn(&str) -> Option<OsString>, cwd: PathBuf) -> Option<LakeEnv> {
        let flag = |name: &str| get(name).and_then(|v| env_to_bool(&v));
        Some(LakeEnv {
            cache_dir: get("LAKE_CACHE_DIR")?,
            artifact_cache: flag("LAKE_ARTIFACT_CACHE"),
            restore_artifacts: flag("LAKE_RESTORE_ARTIFACTS"),
            no_cache: flag("LAKE_NO_CACHE").unwrap_or(false),
            elan_toolchain: get("ELAN_TOOLCHAIN").is_some_and(|v| !v.is_empty()),
            deployment_target: get("MACOSX_DEPLOYMENT_TARGET")
                .map(|v| v.to_string_lossy().into_owned()),
            cwd,
        })
    }

    /// `Workspace.lakeCache`: the directory of Lake's artifact cache for
    /// the root package in `root` (`computeLakeCache` in
    /// `src/lake/Lake/Config/Workspace.lean`).
    pub fn lake_cache(&self, root: &Path) -> PathBuf {
        if self.cache_dir.is_empty() {
            root.join(".lake").join("cache")
        } else {
            self.cwd.join(&self.cache_dir)
        }
    }
}

/// Lake's `envToBool?`: `y`, `yes`, `t`, `true`, `on` and `1` are true,
/// `n`, `no`, `f`, `false`, `off` and `0` are false, in any case. Any
/// other value is `None`.
pub fn env_to_bool(value: &OsStr) -> Option<bool> {
    let text = value.to_str()?.to_ascii_lowercase();
    match text.as_str() {
        "y" | "yes" | "t" | "true" | "on" | "1" => Some(true),
        "n" | "no" | "f" | "false" | "off" | "0" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(vars: &[(&str, &str)]) -> Option<LakeEnv> {
        let vars: Vec<(String, OsString)> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), OsString::from(v)))
            .collect();
        LakeEnv::new(
            |name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()),
            PathBuf::from("/work"),
        )
    }

    #[test]
    fn booleans_read_as_in_lake() {
        for yes in ["y", "YES", "t", "True", "on", "1"] {
            assert_eq!(env_to_bool(OsStr::new(yes)), Some(true), "{yes}");
        }
        for no in ["n", "No", "f", "FALSE", "off", "0"] {
            assert_eq!(env_to_bool(OsStr::new(no)), Some(false), "{no}");
        }
        assert_eq!(env_to_bool(OsStr::new("2")), None);
        assert_eq!(env_to_bool(OsStr::new("")), None);
    }

    #[test]
    fn the_cache_directory_follows_lake_cache_dir() {
        assert!(env(&[]).is_none());
        let root = Path::new("/ws");
        let e = env(&[("LAKE_CACHE_DIR", "")]).unwrap_or_else(|| panic!("no env"));
        assert_eq!(e.lake_cache(root), Path::new("/ws/.lake/cache"));
        let e = env(&[("LAKE_CACHE_DIR", "c")]).unwrap_or_else(|| panic!("no env"));
        assert_eq!(e.lake_cache(root), Path::new("/work/c"));
        let e = env(&[
            ("LAKE_CACHE_DIR", "/c"),
            ("LAKE_ARTIFACT_CACHE", "off"),
            ("LAKE_RESTORE_ARTIFACTS", "yes"),
            ("LAKE_NO_CACHE", "maybe"),
            ("ELAN_TOOLCHAIN", "v4.36.0"),
        ])
        .unwrap_or_else(|| panic!("no env"));
        assert_eq!(e.lake_cache(root), Path::new("/c"));
        assert_eq!(e.artifact_cache, Some(false));
        assert_eq!(e.restore_artifacts, Some(true));
        assert!(!e.no_cache);
        assert!(e.elan_toolchain);
        assert_eq!(e.deployment_target, None);
        let e = env(&[("LAKE_CACHE_DIR", ""), ("MACOSX_DEPLOYMENT_TARGET", "13.0")]);
        let target = e.and_then(|e| e.deployment_target);
        assert_eq!(target.as_deref(), Some("13.0"));
    }
}
