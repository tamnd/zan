//! Paths as Lake joins them.
//!
//! The paths of the resolver are text with `/` as the separator. A path is
//! relative to the workspace directory, unless it starts with `/`.
//!
//! # Windows
//!
//! [`join`] and [`normalize`] know only `/`, as Lake on Unix does. On
//! Windows, Lake also reads `\` as a separator and `C:\x` as an absolute
//! path. The resolver does not copy that. Instead:
//!
//! - The caller gives the paths of the root (`packagesDir`, `lakeDir`, the
//!   lakefile and the manifest) with `/` as the separator.
//! - The paths that come from other people (package names, Reservoir
//!   names, `subDir`, `configFile`, `manifestFile` and an old
//!   `packagesDir`) go through [`is_inside`] before the resolver uses them
//!   to change the disk. [`is_inside`] refuses a part with `\` or a drive
//!   letter on every host. Thus a path that the resolver accepts means the
//!   same on Windows and on Unix.
//! - The paths of a [`crate::Step`] use `/`. The caller splits them at `/`
//!   to make a native path.
//! - The resolver only reads the directory of a path dependency, so that
//!   path can contain `\`. The [`crate::Source`] reads it as the host does.

/// Join two paths as Lake's `joinRelative` does (`Lake/Util/FilePath.lean`):
/// if one path is `.`, the result is the other path. An absolute `b` is the
/// result. Else the result is `a/b`, with no other change, so that `a/../b`
/// stays as it is. Lake writes paths of path dependencies in this form.
///
/// ```
/// use zan_resolver::path::join;
///
/// assert_eq!(join(".", "./deps/q"), "./deps/q");
/// assert_eq!(join("deps/p", "."), "deps/p");
/// assert_eq!(join("deps/p", "../../shared"), "deps/p/../../shared");
/// assert_eq!(join("deps/p", "/opt/x"), "/opt/x");
/// ```
pub fn join(a: &str, b: &str) -> String {
    if b == "." {
        a.to_owned()
    } else if a == "." || b.starts_with('/') {
        b.to_owned()
    } else {
        format!("{a}/{b}")
    }
}

/// Normalize a path with no access to the disk: drop `.` parts and empty
/// parts, and remove a part before each `..`. A `..` at the start stays.
/// The empty path is `.`.
///
/// Lake reads packages through the real path of their directory. Without
/// symbolic links, the real path is the normal path.
///
/// ```
/// use zan_resolver::path::normalize;
///
/// assert_eq!(normalize("deps/p/../../shared"), "shared");
/// assert_eq!(normalize("./deps//q/"), "deps/q");
/// assert_eq!(normalize("a/.."), ".");
/// assert_eq!(normalize("../x"), "../x");
/// assert_eq!(normalize("/opt/./x"), "/opt/x");
/// ```
pub fn normalize(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => match parts.last() {
                Some(&last) if last != ".." => {
                    parts.pop();
                }
                _ if absolute => {}
                _ => parts.push(".."),
            },
            part => parts.push(part),
        }
    }
    let joined = parts.join("/");
    match (absolute, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".to_owned(),
        (false, false) => joined,
    }
}

/// The extension of the last part of a path, as `FilePath.extension` of
/// Lean gives it: the text after the last `.`, if the `.` is not the first
/// character.
pub(crate) fn extension(path: &str) -> Option<&str> {
    let name = path.rsplit('/').next()?;
    if name.is_empty() || name == ".." {
        return None;
    }
    match name.rfind('.') {
        Some(0) | None => None,
        Some(i) => Some(&name[i + 1..]),
    }
}

/// Whether `path` stays inside `dir` after [`normalize`]. With `strict`,
/// `path` must not be `dir` itself.
///
/// Each part of `path` under `dir` must also be a part that means the same
/// on Windows and on Unix: it must not contain `\` and must not start
/// with a drive letter such as `C:`. These checks use only the text.
/// They do not follow symbolic links, so the code that changes the disk
/// must check again (see [`crate::Step`]).
///
/// ```
/// use zan_resolver::path::is_inside;
///
/// let pkgs = ".lake/packages";
/// assert!(is_inside(".lake/packages/mathlib", pkgs, true));
/// assert!(is_inside(".lake/packages/a/b", pkgs, true));
/// assert!(!is_inside(".lake/packages", pkgs, true));
/// assert!(is_inside(".lake/packages", pkgs, false));
/// assert!(!is_inside(".lake/packages/../../x", pkgs, true));
/// assert!(!is_inside("/etc", pkgs, true));
/// assert!(!is_inside(".lake/packages/..\\..\\x", pkgs, true));
/// assert!(!is_inside(".lake/packages/C:\\x", pkgs, true));
/// ```
pub fn is_inside(path: &str, dir: &str, strict: bool) -> bool {
    let (path, dir) = (normalize(path), normalize(dir));
    match strip_dir(&path, &dir) {
        None => false,
        Some(".") => !strict,
        Some(rest) => rest.split('/').all(is_portable_part),
    }
}

/// Whether a part of a path is a plain name on Windows and on Unix.
fn is_portable_part(part: &str) -> bool {
    let bytes = part.as_bytes();
    let drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    !part.contains('\\') && !drive
}

/// Whether a normal path starts with `..`, so that it is outside the
/// directory that it is relative to.
fn goes_up(path: &str) -> bool {
    path == ".." || path.starts_with("../")
}

/// The part of `path` under `dir`, if `path` is `dir` or is in `dir`. Both
/// paths must be normal.
pub(crate) fn strip_dir<'a>(path: &'a str, dir: &str) -> Option<&'a str> {
    if dir == "." {
        return (!path.starts_with('/') && !goes_up(path)).then_some(path);
    }
    if path == dir {
        return Some(".");
    }
    let rest = path.strip_prefix(dir)?.strip_prefix('/')?;
    Some(rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extensions() {
        assert_eq!(extension("lakefile.toml"), Some("toml"));
        assert_eq!(extension("dir/lakefile.lean"), Some("lean"));
        assert_eq!(extension("lakefile"), None);
        assert_eq!(extension(".lakefile"), None);
        assert_eq!(extension("lakefile."), Some(""));
        assert_eq!(extension("a.b/lakefile"), None);
        assert_eq!(extension(".."), None);
    }

    #[test]
    fn dirs() {
        assert_eq!(
            strip_dir(".lake/packages/a/sub", ".lake/packages/a"),
            Some("sub")
        );
        assert_eq!(strip_dir(".lake/packages/a", ".lake/packages/a"), Some("."));
        assert_eq!(strip_dir(".lake/packages/ab", ".lake/packages/a"), None);
        assert_eq!(strip_dir("x", "."), Some("x"));
        assert_eq!(strip_dir("../x", "."), None);
        assert_eq!(strip_dir("..x", "."), Some("..x"));
        assert_eq!(strip_dir("/x", "."), None);
    }

    #[test]
    fn inside() {
        let pkgs = ".lake/packages";
        assert!(is_inside(".lake/packages/«a.b»", pkgs, true));
        assert!(is_inside(".lake/packages/..x", pkgs, true));
        assert!(is_inside(".lake/packages/a/../b", pkgs, true));
        assert!(!is_inside(".lake/packages/a/..", pkgs, true));
        assert!(!is_inside(".lake/packages/.", pkgs, true));
        assert!(!is_inside(".lake/packagesx", pkgs, true));
        assert!(!is_inside(".lake/packages/../packages", pkgs, true));
        assert!(is_inside("x", ".", true));
        assert!(!is_inside(".", ".", true));
        assert!(!is_inside("../x", ".", true));
        assert!(!is_inside("a/../../x", ".", true));
        // A packages directory outside the workspace is the choice of the
        // root, so its own parts may go up.
        assert!(is_inside("../pkgs/a", "../pkgs", true));
        assert!(!is_inside("../pkgs", "../pkgs", true));
    }

    /// Paths that Lake on Windows reads with `\` as a separator or as
    /// absolute paths. The answer is the same on every host.
    #[test]
    fn windows_paths() {
        let pkgs = ".lake/packages";
        for bad in [
            ".lake/packages/C:\\x",
            ".lake/packages/c:x",
            ".lake/packages/a\\..\\b",
            ".lake/packages/..\\..\\x",
            ".lake/packages/\\\\server\\share",
            ".lake/packages/a/Z:",
        ] {
            assert!(!is_inside(bad, pkgs, true), "{bad}");
        }
        assert!(!is_inside("C:\\x", ".", true));
        assert!(!is_inside("a\\..\\b", ".", true));
        // `a:b` is a path relative to drive A. A colon later in the part
        // is not a drive.
        assert!(!is_inside(".lake/packages/a:b", pkgs, true));
        assert!(is_inside(".lake/packages/ab:c", pkgs, true));
    }

    #[test]
    fn normal_paths() {
        assert_eq!(normalize("."), ".");
        assert_eq!(normalize(""), ".");
        assert_eq!(normalize("a/../../b"), "../b");
        assert_eq!(normalize("/.."), "/");
    }
}
