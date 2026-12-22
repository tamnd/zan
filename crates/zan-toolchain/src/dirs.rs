//! The directories of zan and elan.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::{Error, TOOLCHAINS};

/// The directories that the toolchain commands use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dirs {
    /// The store (`$ZAN_CACHE_DIR`).
    pub cache: PathBuf,
    /// The user settings (`$ZAN_CONFIG_DIR`): `zan.toml` and
    /// `overrides.toml`.
    pub config: PathBuf,
    /// The home of elan, if zan found one. zan reads it. As elan does, zan
    /// adds projects to its `known-projects` file and writes nothing else.
    pub elan_home: Option<PathBuf>,
}

impl Dirs {
    /// Find the directories.
    ///
    /// `cache_dir` comes from `--cache-dir`. Without it, the store is in
    /// `ZAN_CACHE_DIR`, else in `%LOCALAPPDATA%\zan\cache` on Windows, and
    /// `$XDG_CACHE_HOME/zan` or `~/.cache/zan` on other systems. The settings
    /// are in `ZAN_CONFIG_DIR`, else in `%APPDATA%\zan\config` on Windows,
    /// and in `$XDG_CONFIG_HOME/zan` or `~/.config/zan` on other systems. The
    /// home of elan is `ELAN_HOME`, or `.elan` in the home directory.
    /// `lookup` reads an environment variable, for example
    /// `std::env::var_os`.
    pub fn from_lookup(
        cache_dir: Option<PathBuf>,
        lookup: impl Fn(&str) -> Option<OsString>,
    ) -> Result<Self, Error> {
        let var = |name: &str| lookup(name).filter(|v| !v.is_empty()).map(PathBuf::from);
        let home = if cfg!(windows) {
            var("USERPROFILE")
        } else {
            var("HOME")
        };
        let cache = match cache_dir.or_else(|| var("ZAN_CACHE_DIR")) {
            Some(dir) => dir,
            None if cfg!(windows) => var("LOCALAPPDATA")
                .map(|d| d.join("zan").join("cache"))
                .ok_or(Error::NoHome("LOCALAPPDATA"))?,
            None => match var("XDG_CACHE_HOME").filter(|d| d.is_absolute()) {
                Some(dir) => dir.join("zan"),
                None => home
                    .as_ref()
                    .map(|h| h.join(".cache").join("zan"))
                    .ok_or(Error::NoHome("HOME"))?,
            },
        };
        let config = match var("ZAN_CONFIG_DIR") {
            Some(dir) => dir,
            None if cfg!(windows) => var("APPDATA")
                .map(|d| d.join("zan").join("config"))
                .ok_or(Error::NoHome("APPDATA"))?,
            None => match var("XDG_CONFIG_HOME").filter(|d| d.is_absolute()) {
                Some(dir) => dir.join("zan"),
                None => home
                    .as_ref()
                    .map(|h| h.join(".config").join("zan"))
                    .ok_or(Error::NoHome("HOME"))?,
            },
        };
        let elan_home = var("ELAN_HOME").or_else(|| home.map(|h| h.join(".elan")));
        Ok(Self {
            cache,
            config,
            elan_home,
        })
    }

    /// The directory of zan's toolchains in the store.
    pub fn toolchains(&self) -> PathBuf {
        self.cache.join(TOOLCHAINS)
    }

    /// The settings file of elan, `settings.toml`.
    pub fn elan_settings(&self) -> Option<PathBuf> {
        self.elan_home.as_deref().map(|h| h.join("settings.toml"))
    }

    /// The directory of elan's toolchains.
    pub fn elan_toolchains(&self) -> Option<PathBuf> {
        self.elan_home.as_deref().map(|h| h.join("toolchains"))
    }

    /// The directory of an elan toolchain, if it has `bin/lean`.
    pub(crate) fn elan_toolchain(&self, dir_name: &str) -> Option<PathBuf> {
        let path = self.elan_toolchains()?.join(dir_name);
        has_lean(&path).then_some(path)
    }
}

/// True if `dir/bin/lean` (`lean.exe` on Windows) is a file.
pub(crate) fn has_lean(dir: &Path) -> bool {
    let exe = if cfg!(windows) { "lean.exe" } else { "lean" };
    dir.join("bin").join(exe).is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            vars.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    fn cache_dir_wins() {
        let vars = [("ZAN_CONFIG_DIR", "/cfg")];
        let dirs = Dirs::from_lookup(Some("/x".into()), lookup(&vars)).unwrap();
        assert_eq!(dirs.cache, PathBuf::from("/x"));
        assert_eq!(dirs.config, PathBuf::from("/cfg"));
        assert_eq!(dirs.elan_home, None);
        assert_eq!(dirs.toolchains(), PathBuf::from("/x").join("toolchains-v1"));

        let vars = [("ZAN_CONFIG_DIR", "/cfg"), ("ZAN_CACHE_DIR", "/y")];
        let dirs = Dirs::from_lookup(None, lookup(&vars)).unwrap();
        assert_eq!(dirs.cache, PathBuf::from("/y"));
        let dirs = Dirs::from_lookup(Some("/x".into()), lookup(&vars)).unwrap();
        assert_eq!(dirs.cache, PathBuf::from("/x"));
    }

    #[cfg(unix)]
    #[test]
    fn unix_defaults() {
        let dirs = Dirs::from_lookup(None, lookup(&[("HOME", "/h")])).unwrap();
        assert_eq!(dirs.cache, PathBuf::from("/h/.cache/zan"));
        assert_eq!(dirs.config, PathBuf::from("/h/.config/zan"));
        assert_eq!(dirs.elan_home, Some(PathBuf::from("/h/.elan")));
        assert_eq!(
            dirs.elan_settings(),
            Some(PathBuf::from("/h/.elan/settings.toml"))
        );

        let vars = [
            ("HOME", "/h"),
            ("XDG_CACHE_HOME", "/c"),
            ("XDG_CONFIG_HOME", "/g"),
            ("ELAN_HOME", "/e"),
        ];
        let dirs = Dirs::from_lookup(None, lookup(&vars)).unwrap();
        assert_eq!(dirs.cache, PathBuf::from("/c/zan"));
        assert_eq!(dirs.config, PathBuf::from("/g/zan"));
        assert_eq!(dirs.elan_home, Some(PathBuf::from("/e")));

        // A relative XDG directory is not used, as the XDG rules say.
        let vars = [("HOME", "/h"), ("XDG_CACHE_HOME", "c")];
        let dirs = Dirs::from_lookup(None, lookup(&vars)).unwrap();
        assert_eq!(dirs.cache, PathBuf::from("/h/.cache/zan"));

        assert!(matches!(
            Dirs::from_lookup(None, lookup(&[])),
            Err(Error::NoHome("HOME"))
        ));
    }
}
