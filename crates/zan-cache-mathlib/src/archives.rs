//! The list of the `.ltar` files that a project uses.
//!
//! After a `get`, zan writes the names of the `.ltar` files of the
//! project to `.lake/zan/mathlib-archives-v1`, one name on each line.
//! `zan gc` reads the lists of the projects that it knows, and keeps
//! each `.ltar` file in the store that a list names. A list can be
//! old, for example after `lake update`. It still keeps the files that
//! it names, and gc keeps the other files until they are older than
//! its keep period.

use std::fs;
use std::path::Path;

/// The list, relative to the project.
pub const FILE: &str = ".lake/zan/mathlib-archives-v1";

/// Read the list of the project in `root`: the names of its files, for
/// example `00000000000000ab.ltar`. A project with no list, or a list
/// that zan cannot read, gives no names.
pub fn read(root: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(root.join(FILE)) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The list exists.
pub(crate) fn exists(root: &Path) -> bool {
    root.join(FILE).is_file()
}

/// Write the list of the project in `root`. With `add`, zan adds the
/// names to the old list, for a `get` of some modules only. If there is
/// no old list, `add` writes nothing: a list of some modules would make
/// [`crate::fresh`] skip the full `get` that writes the full list.
/// Errors are ignored: without a list, gc keeps the newer files.
pub(crate) fn save(root: &Path, names: impl Iterator<Item = String>, add: bool) {
    let file = root.join(FILE);
    let mut all: Vec<String> = names.collect();
    if add {
        match fs::read_to_string(&file) {
            Ok(text) => all.extend(text.lines().map(str::to_owned)),
            Err(_) => return,
        }
    }
    all.retain(|name| !name.is_empty());
    all.sort();
    all.dedup();
    let mut text = all.join("\n");
    text.push('\n');
    if let Some(dir) = file.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = zan_fs::write_atomic(&file, text.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> impl Iterator<Item = String> {
        list.iter().map(|name| (*name).to_owned())
    }

    #[test]
    fn a_get_of_some_modules_adds_to_a_list_and_makes_none() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        assert_eq!(read(root), Vec::<String>::new());
        save(root, names(&["c.ltar"]), true);
        assert!(!exists(root));
        save(root, names(&["b.ltar", "a.ltar"]), false);
        assert_eq!(read(root), ["a.ltar", "b.ltar"]);
        save(root, names(&["c.ltar", "a.ltar"]), true);
        assert_eq!(read(root), ["a.ltar", "b.ltar", "c.ltar"]);
        save(root, names(&["d.ltar"]), false);
        assert_eq!(read(root), ["d.ltar"]);
    }
}
