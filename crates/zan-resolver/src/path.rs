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
//!   `packagesDir`) go through [`check_inside`] or [`check_target`] before
//!   the resolver uses them to change the disk. These functions refuse, on
//!   every host, each part that Windows reads in another way than Unix
//!   (see [`PartProblem`]). Thus a path that the resolver accepts means the
//!   same on Windows and on Unix.
//! - The paths of a [`crate::Step`] use `/`. The caller splits them at `/`
//!   to make a native path.
//! - The resolver only reads the directory of a path dependency, so that
//!   path can contain `\`. The [`crate::Source`] reads it as the host does.

use std::fmt;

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

/// Why [`check_inside`] or [`check_target`] refuses a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The path is not inside the directory. With a strict check, the
    /// directory itself is not inside.
    Outside,
    /// A part of the path under the directory is not a plain name.
    Part {
        /// The part.
        part: String,
        /// What is wrong with it.
        problem: PartProblem,
    },
}

/// What is wrong with a part of a path.
///
/// Each problem makes the part mean another thing on Windows than on
/// Unix, or makes it reach the Git directory of a package.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PartProblem {
    /// The part has a character that Windows does not allow in a name or
    /// reads in another way: `\`, `:` (a drive letter, or a stream of
    /// NTFS such as `a:b`), `<`, `>`, `"`, `|`, `?`, `*`, or a control
    /// character.
    Char(char),
    /// The part ends with a dot or a space. Windows removes them, so that
    /// `.. ` becomes `..` and `a.` becomes `a`.
    Trailing(char),
    /// The part is a device name of Windows: `CON`, `PRN`, `AUX`, `NUL`,
    /// `CONIN$`, `CONOUT$`, or `COM` or `LPT` with one digit (also `¹`,
    /// `²` and `³`). The case does not matter, and an extension does not
    /// help: `con.txt` is also the device.
    Device,
    /// The part is `.git`, or `git~1` (its short name on Windows), in any
    /// case. HFS+ on macOS ignores some code points in names, so `.git`
    /// with one of them in it (such as `.g\u{200c}it`) is `.git` too. Only
    /// [`check_target`] refuses this part.
    GitDir,
}

impl fmt::Display for PartProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PartProblem::Char(c) if c.is_control() => {
                write!(f, "has the control character U+{:04X}", u32::from(*c))
            }
            PartProblem::Char(c) => write!(f, "has the character `{c}`"),
            PartProblem::Trailing('.') => f.write_str("ends with a dot"),
            PartProblem::Trailing(_) => f.write_str("ends with a space"),
            PartProblem::Device => f.write_str("is a device name on Windows"),
            PartProblem::GitDir => f.write_str("can name the Git directory of a package"),
        }
    }
}

/// Check that `path` stays inside `dir` after [`normalize`]. With
/// `strict`, `path` must not be `dir` itself.
///
/// Each part of `path` under `dir` must also be a plain name, with the
/// same meaning on Windows and on Unix (see [`PartProblem`]). The parts of
/// `dir` are not checked: `dir` comes from the root. These checks use only
/// the text. They do not follow symbolic links, so the code that changes
/// the disk must check again (see [`crate::Step`]).
///
/// # Errors
///
/// The [`Refusal`], if the path is not inside or has a part that is not a
/// plain name.
pub fn check_inside(path: &str, dir: &str, strict: bool) -> Result<(), Refusal> {
    let (path, dir) = (normalize(path), normalize(dir));
    match strip_dir(&path, &dir) {
        None => Err(Refusal::Outside),
        Some(".") if strict => Err(Refusal::Outside),
        Some(".") => Ok(()),
        Some(rest) => rest
            .split('/')
            .try_for_each(|part| match part_problem(part) {
                Some(problem) => Err(Refusal::Part {
                    part: part.to_owned(),
                    problem,
                }),
                None => Ok(()),
            }),
    }
}

/// Check the target of a clone or a copy: as [`check_inside`] with
/// `strict`, and no part under `dir` is `.git` or `git~1`, in any case.
/// Thus no package writes in the Git directory of another package, as
/// `«a/.git/hooks»` would.
///
/// ```
/// use zan_resolver::path::{PartProblem, Refusal, check_target};
///
/// let pkgs = ".lake/packages";
/// assert_eq!(check_target(".lake/packages/a/b", pkgs), Ok(()));
/// assert_eq!(
///     check_target(".lake/packages/a/.Git/hooks", pkgs),
///     Err(Refusal::Part { part: ".Git".to_owned(), problem: PartProblem::GitDir }),
/// );
/// ```
///
/// # Errors
///
/// The [`Refusal`], as for [`check_inside`].
pub fn check_target(path: &str, dir: &str) -> Result<(), Refusal> {
    check_inside(path, dir, true)?;
    let (path, dir) = (normalize(path), normalize(dir));
    let rest = strip_dir(&path, &dir).unwrap_or_default();
    match rest.split('/').find(|part| is_git_dir(part)) {
        Some(part) => Err(Refusal::Part {
            part: part.to_owned(),
            problem: PartProblem::GitDir,
        }),
        None => Ok(()),
    }
}

/// Whether a part can name the Git directory: `git~1` or `.git` in any
/// case, also with the code points that HFS+ ignores.
fn is_git_dir(part: &str) -> bool {
    if part.eq_ignore_ascii_case("git~1") {
        return true;
    }
    let mut chars = part.chars().filter(|&c| !hfs_ignores(c));
    ".git"
        .chars()
        .all(|g| chars.next().is_some_and(|c| c.eq_ignore_ascii_case(&g)))
        && chars.next().is_none()
}

/// The code points that HFS+ leaves out when it compares names, as
/// `next_hfs_char` in `utf8.c` of Git lists them. Git uses the list to
/// refuse `.git` in a tree. zan uses it only to find `.git`: other names
/// can have these code points.
fn hfs_ignores(c: char) -> bool {
    matches!(
        c,
        '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}'
    )
}

/// Whether `path` stays inside `dir`: [`check_inside`] gives no refusal.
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
    check_inside(path, dir, strict).is_ok()
}

/// What is wrong with a part of a normal path, if it is not a plain name
/// on Windows and on Unix. `.` and `..` are not plain names, but a normal
/// path has them only at the start, where [`strip_dir`] sees them.
fn part_problem(part: &str) -> Option<PartProblem> {
    if let Some(c) = part
        .chars()
        .find(|&c| c.is_control() || matches!(c, '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*'))
    {
        return Some(PartProblem::Char(c));
    }
    if let Some(c) = part.chars().next_back().filter(|&c| c == '.' || c == ' ') {
        return Some(PartProblem::Trailing(c));
    }
    // Windows reads the name before the first dot, with no spaces at its
    // end, as the device.
    let stem = part
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ');
    let device = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"]
        .iter()
        .any(|d| stem.eq_ignore_ascii_case(d))
        || ["COM", "LPT"].iter().any(|d| {
            stem.get(..3).is_some_and(|s| s.eq_ignore_ascii_case(d))
                && stem.get(3..).is_some_and(|n| {
                    (n.len() == 1 && n.as_bytes()[0].is_ascii_digit())
                        || matches!(n, "\u{b9}" | "\u{b2}" | "\u{b3}")
                })
        });
    device.then_some(PartProblem::Device)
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
        // `a:b` is a path relative to drive A, and `ab:c` is the stream
        // `c` of the file `ab` on NTFS.
        assert!(!is_inside(".lake/packages/a:b", pkgs, true));
        assert!(!is_inside(".lake/packages/ab:c", pkgs, true));
    }

    fn problem(part: &str) -> Option<PartProblem> {
        match check_inside(&format!("pkgs/{part}"), "pkgs", true) {
            Ok(()) => None,
            Err(Refusal::Part { part: p, problem }) => {
                assert_eq!(p, part);
                Some(problem)
            }
            Err(Refusal::Outside) => panic!("{part:?} is outside"),
        }
    }

    #[test]
    fn parts() {
        use PartProblem::{Char, Device, Trailing};
        for (part, want) in [
            // Windows removes dots and spaces at the end of a name.
            (".. ", Trailing(' ')),
            (".. .", Trailing('.')),
            ("...", Trailing('.')),
            ("a.", Trailing('.')),
            ("a ", Trailing(' ')),
            // Characters that Windows does not allow or reads in another way.
            ("ab:c", Char(':')),
            ("a\0b", Char('\0')),
            ("a\tb", Char('\t')),
            ("a\u{1b}[0m", Char('\u{1b}')),
            ("a\u{7f}", Char('\u{7f}')),
            ("a<b", Char('<')),
            ("a>b", Char('>')),
            ("a\"b", Char('"')),
            ("a|b", Char('|')),
            ("a?b", Char('?')),
            ("a*b", Char('*')),
            // Device names, with an extension and in any case.
            ("CON", Device),
            ("con", Device),
            ("Prn", Device),
            ("aux.lean", Device),
            ("NUL.tar.gz", Device),
            ("nul .txt", Device),
            ("COM0", Device),
            ("com9", Device),
            ("LPT1", Device),
            ("lpt5.x", Device),
            ("COM\u{b9}", Device),
            ("LPT\u{b3}", Device),
            ("CONIN$", Device),
            ("conout$.x", Device),
        ] {
            assert_eq!(problem(part), Some(want), "{part:?}");
        }
        for part in [
            "mathlib",
            "..x",
            ".x",
            ".lake",
            "a.b",
            "«a.b»",
            "a b",
            "console",
            "nullable",
            "COM10",
            "LPT",
            "COMx",
            "auxiliary.lean",
            "con-x",
            ".git",
            "Lean4Ü",
        ] {
            assert_eq!(problem(part), None, "{part:?}");
        }
        assert_eq!(Char('\0').to_string(), "has the control character U+0000");
        assert_eq!(Char(':').to_string(), "has the character `:`");
    }

    #[test]
    fn targets() {
        let pkgs = ".lake/packages";
        for bad in [
            "a/.git/hooks",
            ".git",
            "a/.GIT",
            "x/Git~1/hooks",
            "GIT~1",
            // HFS+ leaves these code points out of names.
            ".g\u{200c}it",
            "\u{feff}.git/hooks",
            ".GIT\u{206f}",
            "a/.\u{200e}\u{202a}g\u{200d}i\u{200f}t\u{202e}",
        ] {
            let refusal = check_target(&format!("{pkgs}/{bad}"), pkgs).unwrap_err();
            assert!(
                matches!(
                    refusal,
                    Refusal::Part {
                        problem: PartProblem::GitDir,
                        ..
                    }
                ),
                "{bad}"
            );
        }
        for good in [
            "a",
            "a/b",
            ".github",
            "a/.gitignore",
            "git",
            "git~2",
            ".gi\u{200b}t",
            "\u{200c}",
            "a\u{200d}b",
            "g\u{200c}it~1",
        ] {
            assert_eq!(
                check_target(&format!("{pkgs}/{good}"), pkgs),
                Ok(()),
                "{good}"
            );
        }
        assert_eq!(check_target(pkgs, pkgs), Err(Refusal::Outside));
        assert_eq!(
            check_target(".lake/packages/../x", pkgs),
            Err(Refusal::Outside)
        );
        // The directory itself is the choice of the root.
        assert_eq!(check_target("w/.git/pkgs/a", "w/.git/pkgs"), Ok(()));
        // The other paths may hold `.git`: they are only read.
        assert!(is_inside(".lake/packages/a/.git/x", pkgs, true));
    }

    #[test]
    fn normal_paths() {
        assert_eq!(normalize("."), ".");
        assert_eq!(normalize(""), ".");
        assert_eq!(normalize("a/../../b"), "../b");
        assert_eq!(normalize("/.."), "/");
    }
}
