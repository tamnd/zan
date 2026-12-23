//! The names of the cache files against `lake exe cache lookup` of real
//! Mathlib versions.
//!
//! Each fixture in `tests/fixtures/cache-key/<tag>` has some small modules
//! of Mathlib `<tag>` with all the Mathlib modules that they import, the
//! three root files, `Cache/{IO,Hashing,Lean}.lean`, and `lookup.txt`: the
//! module and the file name that `lake exe cache lookup` of that Mathlib
//! gave for it. The `cache-v432` job on CI made them.

use std::fs;
use std::path::{Path, PathBuf};

use zan_cache_mathlib::hash::{
    content_hash, file_hash, hash_modules, ltar_name, path_hash, root_hash,
};
use zan_cache_mathlib::key::{IO_FILE, Key};
use zan_cache_mathlib::{Error, Project};
use zan_imports::Name;

/// Each fixture and the `rootHashGeneration` of its Mathlib.
const TAGS: [(&str, u64); 7] = [
    ("v4.30.0", 4),
    ("v4.31.0", 4),
    ("v4.32.0", 4),
    ("v4.32.2", 4),
    ("v4.33.0", 5),
    ("v4.36.0", 5),
    ("v4.38.0-rc2", 5),
];

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// A copy of the fixture of `tag` that [`Project::open`] accepts: Mathlib
/// itself, with an empty `Mathlib.lean` and an empty directory for each
/// package of the manifest.
fn checkout(tag: &str) -> (tempfile::TempDir, PathBuf) {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/cache-key")
        .join(tag);
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("mathlib4");
    copy(&fixture, &root);
    fs::write(root.join("Mathlib.lean"), "").unwrap();
    (dir, root)
}

fn open(root: &Path) -> Project {
    loop {
        match Project::open(root) {
            Ok(project) => return project,
            Err(Error::PackageMissing { dir, .. }) => fs::create_dir_all(root.join(dir)).unwrap(),
            Err(e) => panic!("{}: {e}", root.display()),
        }
    }
}

/// The lines of `lookup.txt`: each module and its file name.
fn lookups(root: &Path) -> Vec<(Name, String)> {
    let text = fs::read_to_string(root.join("lookup.txt")).unwrap();
    let lines: Vec<(Name, String)> = text
        .lines()
        .map(|line| {
            let (module, file) = line.split_once(' ').unwrap();
            (Name::parse(module), file.to_owned())
        })
        .collect();
    assert!(!lines.is_empty(), "{}", root.display());
    lines
}

fn source(module: &Name) -> PathBuf {
    let mut path: PathBuf = module.to_string_unescaped().split('.').collect::<PathBuf>();
    path.set_extension("lean");
    path
}

/// The file name of `module` that zan computes.
fn name_of(project: &Project, module: &Name) -> Option<String> {
    let hashes = hash_modules(project, &[(module.clone(), source(module))], 1).unwrap();
    hashes
        .modules
        .iter()
        .find(|m| &m.name == module)
        .map(|m| ltar_name(m.hash))
}

#[test]
fn the_names_are_the_names_of_cache_lookup() {
    for (tag, generation) in TAGS {
        let (_dir, root) = checkout(tag);
        assert_eq!(Key::read(&root).unwrap().generation, generation, "{tag}");
        let project = open(&root);
        for (module, file) in lookups(&root) {
            assert_eq!(
                name_of(&project, &module).as_deref(),
                Some(file.as_str()),
                "{tag} {module:?}"
            );
        }
    }
}

/// Replace `from` by `to` in the `Cache/IO.lean` of `root`. `from` must be
/// there once.
fn edit_io(root: &Path, from: &str, to: &str) {
    let path = root.join(IO_FILE);
    let text = fs::read_to_string(&path).unwrap();
    assert_eq!(text.matches(from).count(), 1);
    fs::write(&path, text.replace(from, to)).unwrap();
}

#[test]
fn a_new_generation_in_io_lean_changes_the_names() {
    let (_dir, root) = checkout("v4.33.0");
    edit_io(
        &root,
        "def rootHashGeneration : UInt64 := 5",
        "def rootHashGeneration : UInt64 := 6",
    );
    assert_eq!(Key::read(&root).unwrap().generation, 6);
    let project = open(&root);
    for (module, file) in lookups(&root) {
        let name = name_of(&project, &module).unwrap();
        assert_ne!(name, file, "{module:?}");
    }
    // The first module imports no module of the cache, so its hash is
    // simple to compute here.
    let (module, _) = lookups(&root).remove(0);
    let content = content_hash(&fs::read(root.join(source(&module))).unwrap());
    let hash = file_hash(
        root_hash(&root, 6).unwrap(),
        path_hash(&module),
        content,
        &[],
    );
    assert_eq!(name_of(&project, &module), Some(ltar_name(hash)));
}

#[test]
fn without_the_generation_zan_does_not_guess() {
    let line = "def rootHashGeneration : UInt64 := 4";
    for to in [
        String::new(),
        format!("-- {line}"),
        format!("{line}\n{line}"),
        "def rootHashGeneration : UInt64 := 2 + 2".to_owned(),
    ] {
        let (_dir, root) = checkout("v4.32.2");
        edit_io(&root, line, &to);
        match Key::read(&root) {
            Err(Error::CacheKey { why }) => assert!(why.contains("rootHashGeneration"), "{why}"),
            other => panic!("{to:?}: {other:?}"),
        }
        let project = open(&root);
        let (module, _) = lookups(&root).remove(0);
        let result = hash_modules(&project, &[(module.clone(), source(&module))], 1);
        assert!(matches!(result, Err(Error::CacheKey { .. })), "{to:?}");
    }
}
