//! The check of the store after the stress run. No worker runs then.
//!
//! 1. The store lock and the lock of each toolchain are free.
//! 2. Each object has the content of its name, and each tree too.
//! 3. Each toolchain has a receipt, its tree is in the store, each file
//!    matches the tree and each object of the tree is in the store.
//! 4. Each finished project still has the files of its tree.
//! 5. An install of each toolchain into the store, as the kills left it,
//!    works and gives the same tree as an install in a new store. Each file
//!    of the toolchain matches the tree. The workers often remove all
//!    toolchains at the end, so this step gives step 6 toolchains to check.
//! 6. A prune with no grace period empties `tmp/` and keeps each object of
//!    the toolchains. Steps 2 and 3 run again after it, and each toolchain
//!    of step 5 must still be there.

use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;

use zan_catalogue::Platform;
use zan_fs::LockOptions;
use zan_store::{Node, ObjectId, PruneOptions, Store, Tree, TreeId};
use zan_toolchain::{Dirs, Outcome, Receipt};

use super::worker::{client, installed_trees, join};
use super::{Result, server};

/// What the check found.
#[derive(Debug, Default)]
pub(super) struct Report {
    /// The problems. An empty list is a pass.
    pub(super) problems: Vec<String>,
    /// The number of objects before the final prune.
    pub(super) objects: u64,
    /// The number of installed toolchains.
    pub(super) toolchains: u64,
    /// The number of finished projects.
    pub(super) projects: u64,
    /// The number of `tmp/` entries before the final prune.
    pub(super) tmp: u64,
}

/// Check the store under `root`.
pub(super) fn run(root: &Path, port: u16) -> Result<Report> {
    let mut report = Report::default();
    let store_root = root.join("store");
    let store = Store::open(&store_root)?;
    let dirs = Dirs {
        cache: store_root.clone(),
        config: root.join("config"),
        elan_home: None,
    };

    locks(&store_root, &mut report.problems)?;
    report.objects = objects(&store_root, &mut report.problems)?;
    trees(&store_root, &mut report.problems)?;
    report.toolchains = toolchains(&store, &mut report.problems)?;
    report.projects = projects(&root.join("projects"), &mut report.problems)?;
    report.tmp = names(store.tmp())?.len() as u64;

    reinstall(root, &store, port, &mut report.problems)?;

    let lock = store.lock(|_| {})?;
    zan_toolchain::remove_stale_stamps(&dirs, &lock)?;
    let mut options = PruneOptions::new(installed_trees(&dirs)?);
    options.grace = Duration::ZERO;
    options.tmp_age = Duration::ZERO;
    store.prune(&lock, &options)?;
    drop(lock);
    for name in names(store.tmp())? {
        report.problems.push(format!(
            "tmp/{name} is left after a prune with no grace period"
        ));
    }
    objects(&store_root, &mut report.problems)?;
    trees(&store_root, &mut report.problems)?;
    let left = toolchains(&store, &mut report.problems)?;
    if left < server::VERSIONS.len() as u64 {
        report.problems.push(format!(
            "{left} toolchains are left after the prune, and step 5 installed {}",
            server::VERSIONS.len()
        ));
    }
    Ok(report)
}

/// The names in a directory. A missing directory has none.
fn names(dir: &Path) -> io::Result<Vec<String>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut names = Vec::new();
    for entry in entries {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    Ok(names)
}

/// Whether a name is a lock file.
fn is_lock(name: &str) -> bool {
    Path::new(name).extension().is_some_and(|e| e == "lock")
}

/// Take each lock of the store without a wait.
fn locks(store: &Path, problems: &mut Vec<String>) -> Result<()> {
    let mut paths = vec![store.join(".lock")];
    let toolchains = store.join("toolchains-v1");
    for name in names(&toolchains)? {
        if is_lock(&name) {
            paths.push(toolchains.join(name));
        }
    }
    for path in paths {
        if path.exists()
            && let Err(e) = LockOptions::exclusive().try_lock(&path)
        {
            problems.push(format!("{} is still locked: {e}", path.display()));
        }
    }
    Ok(())
}

/// Hash each object. Gives the number of objects.
fn objects(store: &Path, problems: &mut Vec<String>) -> Result<u64> {
    let objects = store.join("objects-v1");
    let mut count = 0;
    for shard in names(&objects)? {
        for name in names(&objects.join(&shard))? {
            let path = objects.join(&shard).join(&name);
            let hex = name.strip_suffix(".x").unwrap_or(&name);
            let Ok(id) = hex.parse::<ObjectId>() else {
                problems.push(format!("objects-v1/{shard}/{name} is not an object"));
                continue;
            };
            if !hex.starts_with(&shard) {
                problems.push(format!("objects-v1/{shard}/{name} is in the wrong shard"));
            }
            if ObjectId::of(&fs::read(&path)?) != id {
                problems.push(format!(
                    "objects-v1/{shard}/{name} does not have the content of its name"
                ));
            }
            count += 1;
        }
    }
    Ok(count)
}

/// Hash and decode each tree.
fn trees(store: &Path, problems: &mut Vec<String>) -> Result<()> {
    let trees = store.join("trees-v1");
    for name in names(&trees)? {
        let Some(id) = name
            .strip_suffix(".tree")
            .and_then(|hex| hex.parse::<TreeId>().ok())
        else {
            problems.push(format!("trees-v1/{name} is not a tree"));
            continue;
        };
        let bytes = fs::read(trees.join(&name))?;
        if TreeId::of(&bytes) != id {
            problems.push(format!(
                "trees-v1/{name} does not have the content of its name"
            ));
        } else if let Err(e) = Tree::decode(&bytes) {
            problems.push(format!("trees-v1/{name} is not valid: {e}"));
        }
    }
    Ok(())
}

/// Check each toolchain. Gives the number of toolchains.
fn toolchains(store: &Store, problems: &mut Vec<String>) -> Result<u64> {
    let dir = store.root().join("toolchains-v1");
    let mut count = 0;
    for name in names(&dir)? {
        let path = dir.join(&name);
        if is_lock(&name) || name.ends_with(zan_toolchain::USED) {
            continue;
        }
        if !path.is_dir() || name.starts_with('.') {
            problems.push(format!("toolchains-v1/{name} is not a toolchain"));
            continue;
        }
        count += 1;
        let Some(receipt) = Receipt::read(&path)? else {
            problems.push(format!("toolchains-v1/{name} has no receipt"));
            continue;
        };
        let tree = match store.tree(&receipt.tree) {
            Ok(tree) => tree,
            Err(e) => {
                problems.push(format!("the tree of toolchains-v1/{name}: {e}"));
                continue;
            }
        };
        files(
            store,
            &tree,
            &path,
            &format!("toolchains-v1/{name}"),
            problems,
        );
    }
    Ok(count)
}

/// Compare the files under `dir` with a tree. Each object of the tree must
/// be in the store too.
fn files(store: &Store, tree: &Tree, dir: &Path, label: &str, problems: &mut Vec<String>) {
    for entry in tree.entries() {
        let Node::File { object, exec } = entry.node else {
            continue;
        };
        let path = join(dir, &entry.path);
        match fs::read(&path) {
            Ok(bytes) if ObjectId::of(&bytes) == object => {}
            Ok(_) => problems.push(format!("{label}/{} has other content", entry.path)),
            Err(e) => problems.push(format!("{label}/{}: {e}", entry.path)),
        }
        if !store.has_object(&object, exec) {
            problems.push(format!(
                "the store has no object {object} for {label}/{}",
                entry.path
            ));
        }
    }
}

/// Check each finished project. Gives the number of projects.
fn projects(dir: &Path, problems: &mut Vec<String>) -> Result<u64> {
    let mut count = 0;
    for name in names(dir)? {
        let Some(project) = name.strip_suffix(".tree") else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        count += 1;
        project_files(dir, project, problems)?;
    }
    Ok(count)
}

/// Compare the files of a finished project with its tree. The store is not
/// needed: a project keeps its files after a prune.
pub(super) fn project_files(
    dir: &Path,
    project: &str,
    problems: &mut Vec<String>,
) -> io::Result<()> {
    let label = format!("projects/{project}");
    let tree = match Tree::decode(&fs::read(dir.join(format!("{project}.tree")))?) {
        Ok(tree) => tree,
        Err(e) => {
            problems.push(format!("{label}.tree is not valid: {e}"));
            return Ok(());
        }
    };
    for entry in tree.entries() {
        let Node::File { object, .. } = entry.node else {
            continue;
        };
        let path = join(&dir.join(project), &entry.path);
        match fs::read(&path) {
            Ok(bytes) if ObjectId::of(&bytes) == object => {}
            Ok(_) => problems.push(format!("{label}/{} has other content", entry.path)),
            Err(e) => problems.push(format!("{label}/{}: {e}", entry.path)),
        }
    }
    Ok(())
}

/// Install each toolchain in the store and in a new store, compare the
/// trees, and check the files in the store. A failed install is a problem.
fn reinstall(root: &Path, store: &Store, port: u16, problems: &mut Vec<String>) -> Result<()> {
    let catalogue = server::catalogue(port);
    let client = client()?;
    let fresh = Store::open(root.join("fresh"))?;
    for version in server::VERSIONS {
        let target = zan_toolchain::resolve(version, root, &catalogue, Platform::Linux)?;
        let tree = |store: &Store| -> Result<(TreeId, std::path::PathBuf)> {
            let path = match zan_toolchain::install(store, &client, &target, &mut |_| {})? {
                Outcome::Installed(installed) => installed.path,
                Outcome::Present(path) | Outcome::Repaired { path, .. } => path,
            };
            let receipt = Receipt::read(&path)?.ok_or("the toolchain has no receipt")?;
            Ok((receipt.tree, path))
        };
        let (expected, (actual, path)) = match (tree(&fresh), tree(store)) {
            (Ok((expected, _)), Ok(actual)) => (expected, actual),
            (Err(e), _) | (_, Err(e)) => {
                problems.push(format!("the install of {version} again failed: {e}"));
                continue;
            }
        };
        if actual != expected {
            problems.push(format!(
                "{version} has tree {actual} in the store and {expected} in a new store"
            ));
        }
        let tree = store.tree(&actual)?;
        files(store, &tree, &path, version, problems);
    }
    Ok(())
}
