#![no_main]
//! Paths of packages. The first line of the input is a directory, and the
//! second line is a path that a package wants to have in it.

use std::path::{Component, Path};

use libfuzzer_sys::fuzz_target;
use zan_resolver::path::{check_inside, check_target, join, normalize};

fuzz_target!(|text: &str| {
    let Some((dir, name)) = text.split_once('\n') else {
        return;
    };
    let path = join(dir, name);
    for path in [dir, name, &path] {
        is_normal(&normalize(path), path);
    }
    // Lake reads an empty directory as `/`, and zan does the same.
    if dir.is_empty() {
        return;
    }
    assert_eq!(normalize(&path), normalize(&join(&normalize(dir), name)));

    let dir_parts = parts(&normalize(dir));
    let path_parts = parts(&normalize(&path));
    let target = check_target(&path, dir).is_ok();
    if target {
        assert_eq!(check_inside(&path, dir, true), Ok(()));
    }
    if check_inside(&path, dir, false).is_ok() {
        let inside = path_parts.strip_prefix(dir_parts.as_slice());
        let inside = inside.expect("the path is in the directory");
        assert_eq!(check_inside(&path, dir, true).is_ok(), !inside.is_empty());
        for part in inside {
            is_plain(part);
            if target {
                assert!(!part.eq_ignore_ascii_case(".git"));
                assert!(!part.eq_ignore_ascii_case("git~1"));
            }
        }
    }
    // A plain name is good in each directory but the root of the disk.
    if normalize(dir) != "/" {
        assert_eq!(check_target(&join(dir, "mathlib"), dir), Ok(()));
    }
});

/// The parts of a path, as the standard library reads them.
fn parts(path: &str) -> Vec<String> {
    let parts = Path::new(path).components();
    parts
        .filter(|part| *part != Component::CurDir)
        .map(|part| part.as_os_str().to_str().expect("text").to_owned())
        .collect()
}

/// A normal path has `..` only at the start, and never `.` or an empty part.
fn is_normal(path: &str, from: &str) {
    assert_eq!(normalize(path), path, "from {from:?}");
    assert_eq!(path.starts_with('/'), from.starts_with('/'));
    if path == "." || path == "/" {
        return;
    }
    let mut start = !path.starts_with('/');
    for part in path.strip_prefix('/').unwrap_or(path).split('/') {
        start &= part == "..";
        assert!(!matches!(part, "" | "."), "{path:?} from {from:?}");
        assert!(start || part != "..", "{path:?} from {from:?}");
    }
}

/// Windows and Unix read the name in the same way.
fn is_plain(part: &str) {
    assert!(!matches!(part, "" | "." | ".."));
    assert!(
        !part.contains(['\\', ':', '\0', '\n', '*', '?']),
        "{part:?}"
    );
    assert!(!part.ends_with(['.', ' ']), "{part:?}");
    let stem = part.split('.').next().unwrap_or_default();
    for device in ["con", "nul", "aux", "prn", "com1", "lpt9"] {
        assert!(!stem.eq_ignore_ascii_case(device), "{part:?}");
    }
}
