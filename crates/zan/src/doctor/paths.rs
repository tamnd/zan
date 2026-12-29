//! The length of the build file paths of a project.
//!
//! On Windows, Lean and Lake fail on paths over 260 characters, and
//! `LongPathsEnabled` does not change that. `installer/long-paths.ps1` tests
//! the real programs with each value of the setting.
//!
//! zan calculates the paths from the names of the source files. The build
//! directory does not have the files that Lake could not write.

use std::ffi::OsString;
use std::fs::{self, FileType};
use std::path::{Component, Path};

use serde_json::Value;

use super::Check;

/// `MAX_PATH` of Windows. It counts the NUL at the end, so a path of this
/// length is too long.
const MAX_PATH: usize = 260;

/// Where Lake puts the build files of a package, in the package.
const LIB: &str = ".lake/build/lib/lean/";

/// The longest name that Lean and Lake v4.37.1 add to a module path: the
/// temporary file of `lean` for the `.olean.private` file, with the process
/// ID (`src/library/module.cpp` of Lean). The IDs of Windows have no fixed
/// length; this one has 5 digits. The longest name of a file that stays is
/// `.olean.private.hash`.
const LONGEST_EXTENSION: &str = ".olean.private.tmp.12345";

/// The module of Mathlib with the longest path. It is from the file list of
/// the Git tag v4.37.1 (commit 58f6e1abecd1), 8,785 files in `Mathlib/`.
const MATHLIB_LONGEST: &str =
    "Mathlib/Analysis/SpecialFunctions/ContinuousFunctionalCalculus/Rpow/IntegralRepresentation";

/// The most directory entries that zan reads, so that `zan doctor` stays
/// quick. Mathlib v4.37.1 has about 11,000 files and directories. At this
/// limit, zan uses at least the length of Mathlib (see [`longest`]).
const MAX_ENTRIES: usize = 60_000;

/// The project that zan checks.
pub(super) struct Project<'a> {
    pub(super) root: &'a Path,
    /// The directory of the packages, `.lake/packages`.
    pub(super) packages: &'a Path,
    /// False if the manifest is there and does not name Mathlib.
    pub(super) mathlib: bool,
}

/// The number of characters of `path` as Windows counts them, without the
/// `\\?\` prefix.
fn length(path: &Path) -> usize {
    let text = path.to_string_lossy();
    text.strip_prefix(r"\\?\")
        .unwrap_or(&text)
        .encode_utf16()
        .count()
}

/// The longest path of a build file in a project, from the root.
struct Longest {
    length: usize,
    /// True if this is the length of [`MATHLIB_LONGEST`], and not of a file
    /// that zan found.
    assumed: bool,
}

/// The check of the project, or of the current directory if it is not in a
/// project. `setting` is `LongPathsEnabled`, which is only in the JSON.
pub(super) fn check(cwd: &Path, project: Option<&Project<'_>>, setting: Option<u32>) -> Check {
    let check = match project {
        Some(project) => project_check(length(project.root), &longest(project, MAX_ENTRIES)),
        None => ok("current directory", length(cwd)),
    };
    check.extra(
        "long_paths_enabled",
        setting.map_or(Value::Null, |value| Value::from(value != 0)),
    )
}

fn ok(what: &str, length: usize) -> Check {
    let detail = format!("{what}: {length} characters");
    Check::ok("Windows", "path length", detail)
}

fn project_check(root: usize, longest: &Longest) -> Check {
    // One character is the separator after the root.
    let total = root + 1 + longest.length;
    if total < MAX_PATH {
        return ok("project path", root);
    }
    let with = if longest.assumed { " with Mathlib" } else { "" };
    let most = MAX_PATH.saturating_sub(longest.length + 2);
    Check::warn(
        "Windows",
        "path length",
        format!(
            "the project path has {root} characters, so the build files{with} have paths of up to {total}; Lean and Lake fail on paths over 260 characters"
        ),
    )
    .fix(format!(
        "move the project to a shorter directory, with a path of at most {most} characters"
    ))
}

/// Find the longest path that a build file of the project can have.
///
/// If zan did not see all source files, the result is the longest name that
/// it found, and at least [`MATHLIB_LONGEST`]. So a part of the files never
/// gives "fits" for a directory where Mathlib does not fit.
fn longest(project: &Project<'_>, max_entries: usize) -> Longest {
    let mut walk = Walk {
        left: max_entries,
        complete: true,
    };
    let build = LIB.len() + LONGEST_EXTENSION.len();
    let mut found = walk.longest_module(project.root, 0) + build;
    let mut has_mathlib = false;
    // `.lake` is hidden, so the walk of the project did not look in it.
    if is_real_dir_in(project.root, project.packages) {
        let prefix = length(project.packages) - length(project.root);
        for (name, kind) in walk.entries(project.packages) {
            if !kind.is_dir() {
                continue;
            }
            let dir = project.packages.join(&name);
            let module = walk.longest_module(&dir, 0);
            has_mathlib |= name == "mathlib" && module > 0;
            found = found.max(prefix + length(Path::new(&name)) + 1 + module + build);
        }
    } else if project.packages.exists() {
        walk.complete = false;
    }
    let mathlib = ".lake/packages/mathlib/".len() + MATHLIB_LONGEST.len() + build;
    let needed = !walk.complete || (project.mathlib && !has_mathlib);
    let assumed = needed && mathlib > found;
    Longest {
        length: if assumed { mathlib } else { found },
        assumed,
    }
}

/// Tell if `dir` is a directory below `root` with no symbolic link and no
/// junction between them.
fn is_real_dir_in(root: &Path, dir: &Path) -> bool {
    let Ok(rest) = dir.strip_prefix(root) else {
        return false;
    };
    let mut path = root.to_path_buf();
    rest.components().all(|part| {
        path.push(part);
        matches!(part, Component::Normal(_))
            && fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir())
    })
}

/// A search in the directories of a project. It never follows a symbolic
/// link or a junction: for both, Rust gives a file type that is not a
/// directory.
struct Walk {
    /// How many more entries zan reads.
    left: usize,
    /// False if zan did not see all files: at the limit, after an error, or
    /// if there is a link.
    complete: bool,
}

impl Walk {
    /// The names and the types in `dir`, up to the limit and without links.
    fn entries(&mut self, dir: &Path) -> Vec<(OsString, FileType)> {
        let Ok(entries) = fs::read_dir(dir) else {
            self.complete = false;
            return Vec::new();
        };
        let mut found = Vec::new();
        for entry in entries {
            if self.left == 0 {
                self.complete = false;
                break;
            }
            self.left -= 1;
            // On Windows the type comes with the entry.
            match entry.and_then(|e| Ok((e.file_name(), e.file_type()?))) {
                Ok((_, kind)) if kind.is_symlink() => self.complete = false,
                Ok(entry) => found.push(entry),
                Err(_) => self.complete = false,
            }
        }
        found
    }

    /// The length of the longest `.lean` file in `dir`, without `.lean`,
    /// with `base` characters before the names. It does not look in hidden
    /// directories.
    fn longest_module(&mut self, dir: &Path, base: usize) -> usize {
        let mut longest = 0;
        for (name, kind) in self.entries(dir) {
            let text = name.to_string_lossy();
            if kind.is_dir() && !text.starts_with('.') {
                let base = base + text.encode_utf16().count() + 1;
                longest = longest.max(self.longest_module(&dir.join(&name), base));
            } else if kind.is_file()
                && let Some(stem) = text.strip_suffix(".lean")
            {
                longest = longest.max(base + stem.encode_utf16().count());
            }
        }
        longest
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor::Status;

    /// The longest build file of Mathlib, from the root of a project.
    const MATHLIB_LENGTH: usize = 158;

    fn write(root: &Path, file: &str) {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "").unwrap();
    }

    fn find(root: &Path, mathlib: bool) -> Longest {
        let packages = root.join(".lake").join("packages");
        let project = Project {
            root,
            packages: &packages,
            mathlib,
        };
        longest(&project, MAX_ENTRIES)
    }

    #[test]
    fn a_short_path_gives_a_plain_line() {
        let longest = Longest {
            length: 158,
            assumed: true,
        };
        let check = project_check(34, &longest);
        assert_eq!(check.status, Status::Ok);
        assert_eq!(check.detail, "project path: 34 characters");
        assert_eq!(check.fix, None);
        // 100 + 1 + 158 = 259 is the longest path that Windows takes.
        assert_eq!(project_check(100, &longest).status, Status::Ok);
        assert_eq!(project_check(101, &longest).status, Status::Warn);
    }

    #[test]
    fn a_long_path_gives_a_warning_with_the_limit() {
        let check = project_check(
            120,
            &Longest {
                length: 158,
                assumed: true,
            },
        );
        assert_eq!(check.status, Status::Warn);
        assert!(
            check
                .detail
                .contains("with Mathlib have paths of up to 279;"),
            "{}",
            check.detail
        );
        assert!(check.fix.unwrap().contains("at most 100 characters"));
    }

    #[test]
    fn outside_a_project_only_the_json_has_the_setting() {
        let check = check(Path::new(r"\\?\C:\work"), None, Some(1));
        assert_eq!(check.status, Status::Ok);
        assert_eq!(check.detail, "current directory: 7 characters");
        assert_eq!(check.to_json()["long_paths_enabled"], true);
    }

    #[test]
    fn a_project_without_packages_uses_the_names_of_mathlib() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "Demo/Basic.lean");
        let mathlib = find(dir.path(), true);
        assert!(mathlib.assumed);
        let file = format!(".lake/packages/mathlib/{LIB}{MATHLIB_LONGEST}{LONGEST_EXTENSION}");
        assert_eq!(mathlib.length, file.len());
        assert_eq!(mathlib.length, MATHLIB_LENGTH);
        let own = find(dir.path(), false);
        assert!(!own.assumed);
        let file = format!("{LIB}Demo/Basic{LONGEST_EXTENSION}");
        assert_eq!(own.length, file.len());
    }

    #[test]
    fn the_files_of_the_packages_give_the_longest_path() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "Demo.lean");
        write(dir.path(), ".lake/packages/mathlib/Mathlib/Data/Nat.lean");
        write(
            dir.path(),
            ".lake/packages/mathlib/docs/a_long_name_that_is_not_lean.md",
        );
        write(
            dir.path(),
            ".lake/packages/mathlib/.lake/build/A/B/C/D/E/F/G/H/I.lean",
        );
        let found = find(dir.path(), true);
        assert!(!found.assumed);
        let file = format!(".lake/packages/mathlib/{LIB}Mathlib/Data/Nat{LONGEST_EXTENSION}");
        assert_eq!(found.length, file.len());
    }

    #[test]
    fn a_part_of_the_files_never_gives_less_than_mathlib() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..5 {
            write(dir.path(), &format!("A{i}.lean"));
        }
        let packages = dir.path().join(".lake").join("packages");
        let project = Project {
            root: dir.path(),
            packages: &packages,
            mathlib: false,
        };
        assert!(!longest(&project, 5).assumed);
        let part = longest(&project, 4);
        assert!(part.assumed);
        assert_eq!(part.length, MATHLIB_LENGTH);

        // A longer name that zan found stays.
        let dir = tempfile::tempdir().unwrap();
        let name = "B".repeat(200);
        write(dir.path(), &format!("{name}.lean"));
        write(dir.path(), "sub/C.lean");
        let project = Project {
            root: dir.path(),
            ..project
        };
        let part = longest(&project, 2);
        assert!(!part.assumed);
        assert_eq!(part.length, LIB.len() + 200 + LONGEST_EXTENSION.len());
    }

    /// Make a link to a directory: a junction on Windows, which needs no
    /// rights.
    fn link_dir(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        {
            let out = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .args([link, target])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        }
    }

    #[test]
    fn links_are_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        let outside = dir.path().join("outside");
        let name = "B".repeat(150);
        write(&outside, &format!("{name}.lean"));
        write(&root, "Demo.lean");
        link_dir(&outside, &root.join("Linked"));
        // The file behind the link is longer. zan does not look there, and
        // takes at least the length of Mathlib.
        let found = find(&root, false);
        assert!(found.assumed);
        assert_eq!(found.length, MATHLIB_LENGTH);

        // A package that is a link.
        let root = dir.path().join("package");
        write(&root, "Demo.lean");
        fs::create_dir_all(root.join(".lake").join("packages")).unwrap();
        link_dir(&outside, &root.join(".lake").join("packages").join("dep"));
        let found = find(&root, false);
        assert!(found.assumed);
        assert_eq!(found.length, MATHLIB_LENGTH);

        // The same if the directory of the packages is a link.
        let root = dir.path().join("other");
        write(&root, "Demo.lean");
        fs::create_dir(root.join(".lake")).unwrap();
        link_dir(&outside, &root.join(".lake").join("packages"));
        assert_eq!(find(&root, false).length, MATHLIB_LENGTH);
    }
}
