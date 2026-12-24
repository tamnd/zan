//! The files that `zan watch` looks at, and the changes between two looks.
//!
//! The events of the system only tell zan when to look. A look is a
//! [`Snapshot`]: the size, the time and the identity of each input of the
//! build. zan builds again only when two snapshots are different. So an
//! event that zan does not need, or a lost event after a rescan, costs one
//! look and never a build.

use std::collections::BTreeMap;
use std::fs::{self, Metadata};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

/// The files other than `.lean` files that change a build.
const NAMES: [&str; 5] = [
    "lakefile.lean",
    "lakefile.toml",
    "lake-manifest.json",
    "lean-toolchain",
    "zan.toml",
];

/// The directories in the root that zan does not look into. Old versions
/// of Lake keep the build and the packages there.
const SKIP_AT_ROOT: [&str; 2] = ["build", "lake-packages"];

/// Whether zan does not look at `rel`, a path relative to the root. zan
/// skips each name that starts with a dot, as `.lake` and `.git`, and the
/// directories of [`SKIP_AT_ROOT`]. A path that is not inside the root is
/// not skipped.
pub(super) fn skipped(rel: &Path) -> bool {
    let mut top = true;
    for part in rel.components() {
        let Component::Normal(name) = part else {
            continue;
        };
        if name.as_encoded_bytes().first() == Some(&b'.') {
            return true;
        }
        if top && SKIP_AT_ROOT.iter().any(|skip| name == *skip) {
            return true;
        }
        top = false;
    }
    false
}

/// Whether zan skips the entry `name` of a directory at depth `depth`
/// below the root.
fn skipped_name(name: &std::ffi::OsStr, depth: usize) -> bool {
    name.as_encoded_bytes().first() == Some(&b'.')
        || (depth == 0 && SKIP_AT_ROOT.iter().any(|skip| name == *skip))
}

/// Whether the file at `rel` is an input of the build: a `.lean` file or
/// one of [`NAMES`].
pub(super) fn is_input(rel: &Path) -> bool {
    rel.extension().is_some_and(|ext| ext == "lean")
        || rel
            .file_name()
            .is_some_and(|name| NAMES.iter().any(|known| name == *known))
}

/// What zan keeps of one input file. Two stamps are equal when the file
/// did not change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
    /// On Unix: the inode and the change time, which a write or a save
    /// with a new file also changes.
    id: (u64, i64, i64),
}

impl Stamp {
    fn of(meta: &Metadata) -> Self {
        #[cfg(unix)]
        let id = {
            use std::os::unix::fs::MetadataExt as _;
            (meta.ino(), meta.ctime(), meta.ctime_nsec())
        };
        #[cfg(not(unix))]
        let id = (0, 0, 0);
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            id,
        }
    }
}

/// The inputs of the build under a root, with a stamp for each.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Snapshot {
    files: BTreeMap<PathBuf, Stamp>,
}

impl Snapshot {
    /// Look at the inputs under `root`. A file or a directory that goes
    /// away during the look is not in the snapshot. zan reads a link to a
    /// file, but does not go into a link to a directory.
    pub(super) fn take(root: &Path) -> Self {
        let mut files = BTreeMap::new();
        let mut todo = vec![(root.to_path_buf(), PathBuf::new())];
        while let Some((dir, rel)) = todo.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            let depth = rel.components().count();
            for entry in entries.flatten() {
                let name = entry.file_name();
                if skipped_name(&name, depth) {
                    continue;
                }
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                let rel = rel.join(&name);
                if kind.is_dir() {
                    todo.push((entry.path(), rel));
                } else if is_input(&rel)
                    && let Ok(meta) = fs::metadata(entry.path())
                    && meta.is_file()
                {
                    files.insert(rel, Stamp::of(&meta));
                }
            }
        }
        Self { files }
    }

    /// The number of input files.
    pub(super) fn len(&self) -> usize {
        self.files.len()
    }

    /// The files that are new, changed or gone in `new`, in order.
    pub(super) fn changed(&self, new: &Snapshot) -> Vec<PathBuf> {
        let mut changed: Vec<PathBuf> = new
            .files
            .iter()
            .filter(|(path, stamp)| self.files.get(*path) != Some(stamp))
            .map(|(path, _)| path.clone())
            .collect();
        changed.extend(
            self.files
                .keys()
                .filter(|path| !new.files.contains_key(*path))
                .cloned(),
        );
        changed.sort();
        changed
    }
}

/// A path relative to the root, with `/` between the names on each
/// system.
pub(super) fn show(rel: &Path) -> String {
    let names: Vec<_> = rel
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect();
    names.join("/")
}

/// The words for the changed files, for example `Demo.lean changed` or
/// `Demo.lean and 2 more files changed`.
pub(super) fn describe(changed: &[PathBuf]) -> String {
    let Some(first) = changed.first() else {
        return "the files changed".to_owned();
    };
    match changed.len() - 1 {
        0 => format!("{} changed", show(first)),
        1 => format!("{} and 1 more file changed", show(first)),
        more => format!("{} and {more} more files changed", show(first)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dot_names_and_old_build_dirs_are_skipped() {
        for path in [
            ".lake/build/lib/Demo.olean",
            ".git/index",
            "Demo/.Foo.lean.swp",
            "build/lib/Demo.olean",
            "lake-packages/mathlib/Mathlib.lean",
        ] {
            assert!(skipped(Path::new(path)), "{path}");
        }
        for path in [
            "Demo.lean",
            "Demo/Basic.lean",
            "Demo/build/Basic.lean",
            "lakefile.toml",
            "",
        ] {
            assert!(!skipped(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn lean_files_and_build_files_are_inputs() {
        for path in [
            "Demo.lean",
            "Demo/Basic.lean",
            "lakefile.lean",
            "lakefile.toml",
            "lake-manifest.json",
            "lean-toolchain",
            "zan.toml",
        ] {
            assert!(is_input(Path::new(path)), "{path}");
        }
        for path in ["README.md", "Demo.lean~", "#Demo.lean#", "Demo/lakefile"] {
            assert!(!is_input(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn a_snapshot_sees_new_changed_and_removed_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let write = |rel: &str, text: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        write("Demo.lean", "def a := 1\n");
        write("Demo/Basic.lean", "def b := 1\n");
        write("lakefile.toml", "name = \"demo\"\n");
        write("README.md", "demo\n");
        write(".lake/build/Demo.lean", "\n");
        write("build/Old.lean", "\n");
        let first = Snapshot::take(root);
        assert_eq!(first.len(), 3);
        assert_eq!(first.changed(&Snapshot::take(root)), Vec::<PathBuf>::new());

        // Files that are not inputs, or that zan skips, change nothing.
        write("README.md", "demo, longer\n");
        write(".lake/build/Demo.lean", "longer\n");
        write("build/Old.lean", "longer\n");
        assert_eq!(first.changed(&Snapshot::take(root)), Vec::<PathBuf>::new());

        write("Demo/Basic.lean", "def b := 2, longer\n");
        write("Demo/New.lean", "\n");
        zan_fs::remove_file(root.join("Demo.lean")).unwrap();
        let second = Snapshot::take(root);
        assert_eq!(
            first.changed(&second),
            vec![
                PathBuf::from("Demo").join("Basic.lean"),
                PathBuf::from("Demo").join("New.lean"),
                PathBuf::from("Demo.lean"),
            ]
        );
    }

    #[test]
    fn the_words_name_the_first_file_and_count_the_rest() {
        let paths = |names: &[&str]| -> Vec<PathBuf> {
            names
                .iter()
                .map(|name| name.split('/').collect::<PathBuf>())
                .collect()
        };
        assert_eq!(describe(&paths(&["Demo.lean"])), "Demo.lean changed");
        assert_eq!(
            describe(&paths(&["Demo/A.lean", "Demo/B.lean"])),
            "Demo/A.lean and 1 more file changed"
        );
        assert_eq!(
            describe(&paths(&["A.lean", "B.lean", "C.lean"])),
            "A.lean and 2 more files changed"
        );
    }
}
