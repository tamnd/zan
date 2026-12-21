//! The platforms that Lean releases have builds for.

use std::fmt;

/// A platform of a Lean release asset.
///
/// The name is the platform part of the asset name, for example `linux` in
/// `lean-4.37.1-linux.tar.zst`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Platform {
    /// Linux on `x86_64`.
    Linux,
    /// Linux on aarch64.
    LinuxAarch64,
    /// macOS on `x86_64`.
    Darwin,
    /// macOS on arm64.
    DarwinAarch64,
    /// Windows on `x86_64`.
    Windows,
}

impl Platform {
    /// All platforms, in the order of the catalogue.
    pub const ALL: [Platform; 5] = [
        Platform::Linux,
        Platform::LinuxAarch64,
        Platform::Darwin,
        Platform::DarwinAarch64,
        Platform::Windows,
    ];

    /// The name in asset names.
    pub const fn as_str(self) -> &'static str {
        match self {
            Platform::Linux => "linux",
            Platform::LinuxAarch64 => "linux_aarch64",
            Platform::Darwin => "darwin",
            Platform::DarwinAarch64 => "darwin_aarch64",
            Platform::Windows => "windows",
        }
    }

    /// Parse the name in asset names.
    pub fn parse(s: &str) -> Option<Platform> {
        Platform::ALL.into_iter().find(|p| p.as_str() == s)
    }

    /// The platform of this build of zan, if Lean has builds for it.
    pub const fn host() -> Option<Platform> {
        if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            Some(Platform::Linux)
        } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
            Some(Platform::LinuxAarch64)
        } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
            Some(Platform::Darwin)
        } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            Some(Platform::DarwinAarch64)
        } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
            Some(Platform::Windows)
        } else {
            None
        }
    }

    pub(crate) const fn code(self) -> u8 {
        match self {
            Platform::Linux => 0,
            Platform::LinuxAarch64 => 1,
            Platform::Darwin => 2,
            Platform::DarwinAarch64 => 3,
            Platform::Windows => 4,
        }
    }

    pub(crate) fn from_code(code: u8) -> Option<Platform> {
        Platform::ALL.get(usize::from(code)).copied()
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Split a release asset name into the version and the platform.
///
/// `lean-4.39.0-nightly-2026-12-20-linux_aarch64.tar.zst` gives
/// `("4.39.0-nightly-2026-12-20", LinuxAarch64)`. Only `.tar.zst` assets
/// match, because zan never needs the `.zip` and `.tar.gz` assets.
pub fn split_asset_name(name: &str) -> Option<(&str, Platform)> {
    let stem = name.strip_prefix("lean-")?.strip_suffix(".tar.zst")?;
    let (version, platform) = stem.rsplit_once('-')?;
    let platform = Platform::parse(platform)?;
    // `linux_aarch64` has no `-`, so the last `-` always ends the version.
    (!version.is_empty()).then_some((version, platform))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        for p in Platform::ALL {
            assert_eq!(Platform::parse(p.as_str()), Some(p));
            assert_eq!(Platform::from_code(p.code()), Some(p));
        }
        assert_eq!(Platform::parse("freebsd"), None);
        assert_eq!(Platform::from_code(5), None);
    }

    #[test]
    fn asset_names() {
        assert_eq!(
            split_asset_name("lean-4.37.1-linux.tar.zst"),
            Some(("4.37.1", Platform::Linux))
        );
        assert_eq!(
            split_asset_name("lean-4.38.0-rc2-darwin_aarch64.tar.zst"),
            Some(("4.38.0-rc2", Platform::DarwinAarch64))
        );
        assert_eq!(
            split_asset_name("lean-4.39.0-nightly-2026-12-20-windows.tar.zst"),
            Some(("4.39.0-nightly-2026-12-20", Platform::Windows))
        );
        assert_eq!(split_asset_name("lean-4.37.1-linux.zip"), None);
        assert_eq!(split_asset_name("lean-4.0.0-m1-linux.tar.gz"), None);
        assert_eq!(split_asset_name("lean--linux.tar.zst"), None);
        assert_eq!(split_asset_name("Makefile"), None);
    }
}
