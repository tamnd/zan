//! Paths in the zan output style.

use std::path::{Component, Path};

/// Show a path to a person.
///
/// A path inside `cwd` is relative. A path under `home` starts with `~/` on
/// Unix and macOS. On Windows, zan does not shorten the home directory,
/// because users copy paths into Explorer. Other paths are absolute.
pub fn display_path(path: &Path, cwd: Option<&Path>, home: Option<&Path>) -> String {
    if let Some(rel) = cwd.and_then(|cwd| path.strip_prefix(cwd).ok()) {
        if rel.as_os_str().is_empty() {
            return ".".to_owned();
        }
        return lossy(rel);
    }
    if cfg!(not(windows))
        && let Some(rel) = home.and_then(|home| path.strip_prefix(home).ok())
    {
        if rel.as_os_str().is_empty() {
            return "~".to_owned();
        }
        return format!("~/{}", lossy(rel));
    }
    lossy(path)
}

fn lossy(path: &Path) -> String {
    // Join the components with `/` on Unix and keep the native form on Windows.
    if cfg!(windows) {
        return path.to_string_lossy().into_owned();
    }
    let mut out = String::new();
    for (i, c) in path.components().enumerate() {
        match c {
            Component::RootDir => out.push('/'),
            other => {
                if i > 0 && !out.ends_with('/') {
                    out.push('/');
                }
                out.push_str(&other.as_os_str().to_string_lossy());
            }
        }
    }
    out
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    #[test]
    fn inside_cwd_is_relative() {
        let cwd = Path::new("/home/u/fermat");
        let home = Path::new("/home/u");
        assert_eq!(
            display_path(
                Path::new("/home/u/fermat/Fermat/Basic.lean"),
                Some(cwd),
                Some(home)
            ),
            "Fermat/Basic.lean"
        );
        assert_eq!(
            display_path(Path::new("/home/u/fermat"), Some(cwd), Some(home)),
            "."
        );
    }

    #[test]
    fn under_home_uses_tilde() {
        let cwd = Path::new("/home/u/fermat");
        let home = Path::new("/home/u");
        assert_eq!(
            display_path(Path::new("/home/u/.local/share/zan"), Some(cwd), Some(home)),
            "~/.local/share/zan"
        );
        assert_eq!(
            display_path(Path::new("/home/u"), Some(cwd), Some(home)),
            "~"
        );
    }

    #[test]
    fn elsewhere_is_absolute() {
        assert_eq!(
            display_path(
                Path::new("/opt/lean"),
                Some(Path::new("/home/u")),
                Some(Path::new("/home/u"))
            ),
            "/opt/lean"
        );
        assert_eq!(
            display_path(Path::new("/opt/lean"), None, None),
            "/opt/lean"
        );
    }

    #[test]
    fn home_prefix_must_match_whole_components() {
        assert_eq!(
            display_path(Path::new("/home/user2/x"), None, Some(Path::new("/home/u"))),
            "/home/user2/x"
        );
    }

    #[test]
    fn invalid_utf8_is_lossy() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let p = Path::new(OsStr::from_bytes(b"/tmp/a\xffb"));
        assert_eq!(display_path(p, None, None), "/tmp/a\u{fffd}b");
    }
}
