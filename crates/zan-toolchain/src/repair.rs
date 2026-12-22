//! The repair of a toolchain that an older zan installed with hard links.
//!
//! zan 0.0.4 and older made each file of a toolchain a hard link of its
//! store object. On macOS, `lake` then fails at times with `Library not
//! loaded: @rpath/libLake_shared.dylib`, and the path in the message is
//! the object path. zan now puts a clone (or a copy) at the names of the
//! files that dyld loads (see [`zan_fs::loaded_by_dyld`]). The proxy
//! repairs a toolchain of an older zan the first time it runs a program
//! from it.

use std::fs;
use std::path::{Path, PathBuf};

use zan_fs::{LockOptions, clone_or_copy};

use crate::Dirs;

/// The start of the name of a temporary file of the repair.
const TEMP: &str = ".zan-repair-";

/// The result of [`repair_links`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Repaired {
    /// The files that are now a clone or a copy, in the order of the
    /// repair.
    pub fixed: Vec<PathBuf>,
    /// The files that are still hard links, because the clone and the copy
    /// both failed.
    pub failed: Vec<PathBuf>,
    /// Another process held the lock of the toolchain, so nothing changed.
    pub busy: bool,
}

/// The files of the toolchain `dir` that dyld loads and that have more
/// than one name, in the order of the repair: the files out of `bin`
/// first, then the files in `bin`. Each group is sorted by path.
///
/// On systems other than Unix the list is empty.
pub fn hard_linked(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    walk(dir, &mut found, &mut |_| {});
    let bin = dir.join("bin");
    found.sort_by(|a, b| (a.starts_with(&bin), a).cmp(&(b.starts_with(&bin), b)));
    found
}

/// Replace each file of [`hard_linked`] with a clone, or with a copy if
/// the file system refuses the clone. `last` is the program that the proxy
/// is about to run. It is the last file to change, so the programs and
/// libraries that it loads are ready before it.
///
/// The repair runs only for a toolchain in `toolchains-v1` of zan. zan
/// takes the lock `toolchains-v1/<dir>.lock` without a wait. If another
/// process holds it, nothing changes. Each file changes with one rename,
/// so a program that runs now keeps its file. If the repair stops in the
/// middle, the next run finds the files that are still hard links. An
/// error never stops the repair: the file stays a hard link, and the
/// temporary file is removed. The modes and times of the store objects do
/// not change.
pub fn repair_links(dirs: &Dirs, dir: &Path, last: &Path) -> Repaired {
    let mut repaired = Repaired::default();
    let toolchains = dirs.toolchains();
    let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
        return repaired;
    };
    if dir.parent() != Some(toolchains.as_path())
        || !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir())
    {
        return repaired;
    }
    let Ok(_lock) = LockOptions::exclusive().try_lock(&toolchains.join(format!("{name}.lock")))
    else {
        repaired.busy = true;
        return repaired;
    };
    let mut files = Vec::new();
    // No other repair runs, so a temporary file is from a repair that
    // stopped.
    walk(dir, &mut files, &mut |temp| {
        let _ = fs::remove_file(temp);
    });
    let bin = dir.join("bin");
    files.sort_by(|a, b| {
        let key = |p: &PathBuf| (p.as_path() == last, p.starts_with(&bin));
        (key(a), a).cmp(&(key(b), b))
    });
    for file in files {
        if replace(&file) {
            repaired.fixed.push(file);
        } else {
            repaired.failed.push(file);
        }
    }
    repaired
}

/// Put a clone or a copy of `file` at its name. The result is `false` if
/// the file is still the same inode.
fn replace(file: &Path) -> bool {
    let Some(name) = file.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let temp = file.with_file_name(format!("{TEMP}{}-{name}", std::process::id()));
    let _ = fs::remove_file(&temp);
    let done = clone_or_copy(file, &temp).is_ok() && fs::rename(&temp, file).is_ok();
    if !done {
        let _ = fs::remove_file(&temp);
    }
    done
}

/// Add the files under `dir` that dyld loads and that have more than one
/// name to `found`. Symbolic links are not followed. `temp` gets each
/// temporary file of a repair.
#[cfg(unix)]
fn walk(dir: &Path, found: &mut Vec<PathBuf>, temp: &mut dyn FnMut(&Path)) {
    use std::os::unix::fs::MetadataExt as _;

    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            walk(&path, found, temp);
            continue;
        }
        if !kind.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(TEMP) {
            temp(&path);
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.nlink() > 1 && zan_fs::loaded_by_dyld(name, meta.mode() & 0o111 != 0) {
            found.push(path);
        }
    }
}

/// On systems other than Unix, zan finds no files.
#[cfg(not(unix))]
fn walk(_dir: &Path, _found: &mut Vec<PathBuf>, _temp: &mut dyn FnMut(&Path)) {}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    use super::*;

    struct Fixture {
        _tmp: tempfile::TempDir,
        dirs: Dirs,
        dir: PathBuf,
        objects: PathBuf,
    }

    /// A toolchain whose programs and libraries are hard links of files in
    /// `objects`, as an older zan installed them.
    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = Dirs {
            cache: tmp.path().join("cache"),
            config: tmp.path().join("config"),
            elan_home: None,
        };
        let dir = dirs.toolchains().join("leanprover--lean4---v4.0.0");
        let objects = tmp.path().join("objects");
        fs::create_dir_all(&objects).unwrap();
        let files = [
            ("bin/lake", 0o555),
            ("bin/lean", 0o555),
            ("lib/lean/libleanshared.dylib", 0o444),
            ("lib/lean/libLake_shared.so", 0o444),
            ("lib/lean/Init.olean", 0o444),
            ("include/lean.h", 0o444),
        ];
        for (i, (rel, mode)) in files.iter().enumerate() {
            let object = objects.join(i.to_string());
            fs::write(&object, rel.as_bytes()).unwrap();
            fs::set_permissions(&object, fs::Permissions::from_mode(*mode)).unwrap();
            let path = dir.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::hard_link(&object, &path).unwrap();
        }
        Fixture {
            _tmp: tmp,
            dirs,
            dir,
            objects,
        }
    }

    fn links(path: &Path) -> u64 {
        fs::metadata(path).unwrap().nlink()
    }

    #[test]
    fn programs_and_libraries_are_found_libraries_first() {
        let fx = fixture();
        let found: Vec<_> = hard_linked(&fx.dir)
            .into_iter()
            .map(|p| p.strip_prefix(&fx.dir).unwrap().to_owned())
            .collect();
        assert_eq!(
            found,
            [
                "lib/lean/libLake_shared.so",
                "lib/lean/libleanshared.dylib",
                "bin/lake",
                "bin/lean",
            ]
            .map(PathBuf::from)
        );
    }

    #[test]
    fn the_repair_leaves_one_name_and_the_program_is_last() {
        let fx = fixture();
        let lake = fx.dir.join("bin/lake");
        let modes = |dir: &Path| {
            let mut all: Vec<_> = fs::read_dir(dir)
                .unwrap()
                .map(|e| {
                    let meta = e.unwrap().metadata().unwrap();
                    (meta.mode(), meta.modified().unwrap())
                })
                .collect();
            all.sort();
            all
        };
        let before = modes(&fx.objects);
        let repaired = repair_links(&fx.dirs, &fx.dir, &lake);
        assert!(!repaired.busy);
        assert_eq!(repaired.failed, Vec::<PathBuf>::new());
        assert_eq!(repaired.fixed.len(), 4);
        assert_eq!(repaired.fixed.last(), Some(&lake));
        assert_eq!(hard_linked(&fx.dir), Vec::<PathBuf>::new());
        for file in &repaired.fixed {
            assert_eq!(links(file), 1);
            let rel = file.strip_prefix(&fx.dir).unwrap().to_str().unwrap();
            assert_eq!(fs::read(file).unwrap(), rel.as_bytes());
        }
        assert_eq!(fs::metadata(&lake).unwrap().mode() & 0o777, 0o555);
        assert_eq!(links(&fx.dir.join("lib/lean/Init.olean")), 2);
        assert_eq!(modes(&fx.objects), before);
        // The second run finds nothing to do.
        assert_eq!(repair_links(&fx.dirs, &fx.dir, &lake), Repaired::default());
    }

    #[test]
    fn a_stopped_repair_goes_on_at_the_next_run() {
        let fx = fixture();
        let lake = fx.dir.join("bin/lake");
        let lean = fx.dir.join("bin/lean");
        // The first run stopped after the libraries and `bin/lean`, and
        // left a temporary file.
        for rel in ["lib/lean/libLake_shared.so", "lib/lean/libleanshared.dylib"] {
            assert!(replace(&fx.dir.join(rel)));
        }
        assert!(replace(&lean));
        let temp = fx.dir.join(format!("bin/{TEMP}1-lake"));
        fs::hard_link(&lake, &temp).unwrap();
        assert_eq!(links(&lake), 3);
        assert_eq!(links(&lean), 1);
        let repaired = repair_links(&fx.dirs, &fx.dir, &lake);
        assert_eq!(repaired.fixed, std::slice::from_ref(&lake));
        assert!(!temp.exists());
        assert_eq!(links(&lake), 1);
    }

    #[test]
    fn a_held_lock_skips_the_repair() {
        let fx = fixture();
        let lake = fx.dir.join("bin/lake");
        let lock = fx.dirs.toolchains().join("leanprover--lean4---v4.0.0.lock");
        let _held = LockOptions::exclusive().lock(&lock, |_| {}).unwrap();
        let repaired = repair_links(&fx.dirs, &fx.dir, &lake);
        assert!(repaired.busy);
        assert_eq!(repaired.fixed, Vec::<PathBuf>::new());
        assert_eq!(links(&lake), 2);
    }

    #[test]
    fn a_toolchain_out_of_the_store_is_not_changed() {
        let fx = fixture();
        let other = fx.dir.parent().unwrap().parent().unwrap().join("linked");
        fs::rename(&fx.dir, &other).unwrap();
        let lake = other.join("bin/lake");
        assert_eq!(repair_links(&fx.dirs, &other, &lake), Repaired::default());
        assert_eq!(links(&lake), 2);
    }

    #[test]
    fn an_error_leaves_the_hard_link_and_no_temporary_file() {
        let fx = fixture();
        let lake = fx.dir.join("bin/lake");
        let bin = fx.dir.join("bin");
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o555)).unwrap();
        let repaired = repair_links(&fx.dirs, &fx.dir, &lake);
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        // root can write to a read-only directory.
        if repaired.failed.is_empty() {
            return;
        }
        assert_eq!(repaired.fixed.len(), 2);
        assert_eq!(repaired.failed, [fx.dir.join("bin/lean"), lake.clone()]);
        assert_eq!(links(&lake), 2);
        let names: Vec<_> = fs::read_dir(&bin)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 2);
    }
}
