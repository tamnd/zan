//! Paths as Lake joins them.
//!
//! The paths of the resolver are text with `/` as the separator. A path is
//! relative to the workspace directory, unless it starts with `/`.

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

/// The part of `path` under `dir`, if `path` is `dir` or is in `dir`. Both
/// paths must be normal.
pub(crate) fn strip_dir<'a>(path: &'a str, dir: &str) -> Option<&'a str> {
    if dir == "." {
        return (!path.starts_with('/') && !path.starts_with("..")).then_some(path);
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
    }

    #[test]
    fn normal_paths() {
        assert_eq!(normalize("."), ".");
        assert_eq!(normalize(""), ".");
        assert_eq!(normalize("a/../../b"), "../b");
        assert_eq!(normalize("/.."), "/");
    }
}
