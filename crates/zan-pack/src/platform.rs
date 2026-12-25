//! The names of the platforms in a bundle and on the command line.

use zan_catalogue::Platform;

/// The name of a platform in a bundle, for example `macos-aarch64`.
///
/// The catalogue has other names, which are those of the archives of Lean,
/// for example `darwin_aarch64`.
pub const fn platform_name(platform: Platform) -> &'static str {
    match platform {
        Platform::Linux => "linux-x86_64",
        Platform::LinuxAarch64 => "linux-aarch64",
        Platform::Darwin => "macos-x86_64",
        Platform::DarwinAarch64 => "macos-aarch64",
        Platform::Windows => "windows-x86_64",
    }
}

/// The platform with a name of [`platform_name`].
pub fn parse_platform(name: &str) -> Option<Platform> {
    Platform::ALL
        .into_iter()
        .find(|p| platform_name(*p) == name)
}

/// The Rust target of the zan binary for a platform. On Linux it is the
/// static one, which runs with each C library.
pub const fn zan_target(platform: Platform) -> &'static str {
    match platform {
        Platform::Linux => "x86_64-unknown-linux-musl",
        Platform::LinuxAarch64 => "aarch64-unknown-linux-musl",
        Platform::Darwin => "x86_64-apple-darwin",
        Platform::DarwinAarch64 => "aarch64-apple-darwin",
        Platform::Windows => "x86_64-pc-windows-msvc",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_name_gives_its_platform() {
        for platform in Platform::ALL {
            assert_eq!(parse_platform(platform_name(platform)), Some(platform));
        }
        assert_eq!(parse_platform("linux"), None);
        assert_eq!(parse_platform("Linux-x86_64"), None);
    }
}
