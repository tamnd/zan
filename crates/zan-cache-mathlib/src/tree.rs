//! Build trees that projects share with hard links.
//!
//! With the link mode `hardlink`, a full `get` does not unpack the `.ltar`
//! files into the project. It unpacks them one time into a tree in the
//! store, `mathlib-trees-v1/<id>`, and hard links the build files of each
//! module from there into the project. A second project with the same
//! Mathlib then needs no unpack.
//!
//! The id is a BLAKE3 hash of the toolchain, the Mathlib directory and the
//! package, name and hash of each module. The tree has the layout of the
//! project, for example
//! `<id>/.lake/packages/mathlib/.lake/build/lib/lean/Mathlib/Init.olean`.
//! The store keeps the tree as a [`zan_store::SharedDir`]: zan builds it in
//! `tmp/`, checks each module against its trace, makes the files read-only
//! (0444), renames it into place and writes the marker last.
//!
//! Lake v4.29.0-rc1 and later removes the build files of a module before
//! Lean writes them again, so a build leaves the tree alone. An older Lake
//! writes the `.ilean` and `.c` files in place: as root it changes the
//! tree, and as a user the build fails. zan links only for a toolchain
//! that is v4.29.0-rc1 or later. Lake also writes some files in place:
//! the `.trace` files after each build, and the `.hash` files when the
//! artifact cache is on, with `--rehash`, or when Lake cannot read one.
//! So each project gets its own copy of these files (0644). If a project
//! that links a tree later uses an older toolchain, the `lake` proxy
//! calls [`unshare`] before Lake runs.
//!
//! zan cannot do this for a Lake that does not go through its proxy, for
//! example the `lake` of elan or the `bin/lake` of a toolchain. If root
//! runs such a Lake of a toolchain older than v4.29.0-rc1 in a project
//! that links a tree, Lake can change the tree. The link mode is `copy`
//! by default, so this can occur only after you set `hardlink`.
//!
//! The project keeps the id of its tree in [`RECORD`]. gc keeps the trees
//! that a project names. A project has a lock, [`LOCK`], for its record
//! and its links (see [`ProjectLock`]).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use zan_imports::Name;
use zan_store::{SharedDir, Store};

use crate::error::Error;
use crate::hash::{Hashes, module_path};
use crate::pack::{self, Pack};
use crate::parallel;
use crate::project::{LIB_DIR, Project};
use crate::unchecked::{self, EXTENSIONS};
use crate::unpack::trace_dep_hash;
use crate::verify::{self, IR_DIR};
use crate::{Event, Options};

/// The file in a project that names the tree that it links, relative to
/// the project.
pub const RECORD: &str = ".lake/zan/mathlib-tree-v1";

/// The lock file of [`RECORD`] and of the linked files of a project,
/// relative to the project.
pub const LOCK: &str = ".lake/zan/tree.lock";

/// The file at the root of a tree that has all its `.hash` files. A tree
/// from an older zan does not have it.
pub const HASH_PACK: &str = pack::PACK;

/// The version of the layout of a tree, in its marker.
const FORMAT: u64 = 1;

/// The threads that make the links.
const LINK_THREADS: usize = 8;

/// The file in the bucket that the link probe links.
const PROBE: &str = "link-probe";

/// The settings of the shared build trees. Put them in
/// [`crate::Context::shared`] to link the build files from the store.
#[derive(Debug)]
pub struct Shared<'a> {
    /// The store. The trees are in its `mathlib-trees-v1` bucket.
    pub store: &'a Store,
    /// The name of the toolchain. Its `leantar` writes the files, so it is
    /// part of the id of the tree.
    pub toolchain: String,
    /// Hard links or clones.
    pub kind: TreeKind,
}

/// How a project gets the build files of a tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeKind {
    /// Hard links to a read-only tree in [`zan_store::MATHLIB_TREES`].
    Hardlink,
    /// Copy-on-write clones of a tree in
    /// [`zan_store::MATHLIB_CLONE_TREES`]. The tree is not read-only,
    /// because a clone is a file of its own. A change of the tree never
    /// changes a project, and a change in a project never changes the tree.
    Clone(First),
}

/// How the first project with a given Mathlib fills a tree for clones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum First {
    /// zan unpacks into the project, and right after the check of each
    /// module it clones the files of the module into a new tree.
    Clone,
    /// zan unpacks into the project and only notes that a project wants
    /// the tree. The next project with this Mathlib unpacks into a new
    /// tree and clones its files from there.
    Defer,
}

/// What [`Shared`] gives for one project.
#[derive(Debug)]
pub(crate) struct Plan {
    /// The tree in the store.
    pub(crate) dir: SharedDir,
    /// Hard links or clones.
    pub(crate) kind: TreeKind,
    /// Each module with its package directory, relative to the project.
    modules: Vec<(Name, PathBuf)>,
    /// The text of the marker.
    marker: String,
}

/// What [`link`] did.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Linked {
    /// The modules that zan linked.
    pub(crate) linked: usize,
    /// The modules whose files were in place already.
    pub(crate) up_to_date: usize,
}

/// The tree for `project`, or why zan does not use one. The reason is a
/// note for `-v`.
pub(crate) fn plan(
    project: &Project,
    options: &Options,
    shared: &Shared<'_>,
    hashes: &Hashes,
) -> Result<Plan, String> {
    if !options.unpack {
        return Err("zan only downloads the files, so it uses no build tree".to_owned());
    }
    if !options.items.is_empty() || options.needed {
        return Err(
            "zan links a build tree only for the full cache, so it unpacks these modules into the project"
                .to_owned(),
        );
    }
    if options.force_download || options.force_unpack {
        return Err("`get!` unpacks each file again into the project".to_owned());
    }
    if project.is_mathlib() {
        return Err(
            "the project is Mathlib, and its own build files change often, so zan unpacks into the project"
                .to_owned(),
        );
    }
    if !hashes.missing_sources.is_empty() || !hashes.uncovered.is_empty() {
        return Err("some modules have no cache file, so zan unpacks into the project".to_owned());
    }
    let mut modules = Vec::with_capacity(hashes.modules.len());
    let mut lines = Vec::with_capacity(hashes.modules.len());
    let mut packages = BTreeSet::new();
    for module in &hashes.modules {
        let Some(package) = project.source_dir(&module.name) else {
            return Err(format!(
                "no package has the module `{}`, so zan unpacks into the project",
                module.name
            ));
        };
        lines.push((package.to_path_buf(), module.name.to_string(), module.hash));
        packages.insert(package.to_path_buf());
        modules.push((module.name.clone(), package.to_path_buf()));
    }
    let id = tree_id(&shared.toolchain, project.mathlib_dir(), &lines);
    let marker = serde_json::json!({
        "format": FORMAT,
        "toolchain": shared.toolchain,
        "mathlib": project.mathlib_dir().to_string_lossy(),
        "modules": modules.len(),
        "packages": packages.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>(),
    })
    .to_string();
    let bucket = match shared.kind {
        TreeKind::Hardlink => zan_store::MATHLIB_TREES,
        TreeKind::Clone(_) => zan_store::MATHLIB_CLONE_TREES,
    };
    let dir = shared.store.shared_dir(bucket, &id);
    probe(shared.store, project, bucket, shared.kind)?;
    Ok(Plan {
        dir,
        kind: shared.kind,
        modules,
        marker,
    })
}

/// The id of a tree: a BLAKE3 hash, in hex, of the toolchain, the Mathlib
/// directory and the package, the name and the hash of each module.
pub fn tree_id(toolchain: &str, mathlib_dir: &Path, modules: &[(PathBuf, String, u64)]) -> String {
    let mut lines: Vec<String> = modules
        .iter()
        .map(|(package, name, hash)| format!("{}\t{name}\t{hash:016x}\n", package.display()))
        .collect();
    lines.sort();
    let mut hasher = blake3::Hasher::new();
    hasher.update(format!("zan mathlib tree v{FORMAT}\n").as_bytes());
    hasher.update(format!("{toolchain}\n{}\n", mathlib_dir.display()).as_bytes());
    for line in &lines {
        hasher.update(line.as_bytes());
    }
    hasher.finalize().to_hex().to_string()
}

/// Make a hard link or a clone from the bucket of the trees into the
/// Mathlib package of the project. A failure is the reason not to use a
/// tree.
fn probe(store: &Store, project: &Project, bucket: &str, kind: TreeKind) -> Result<(), String> {
    let bucket = store.root().join(bucket);
    let source = bucket.join(PROBE);
    let target_dir = project.root().join(project.mathlib_dir()).join(".lake");
    let target = target_dir.join(format!("zan-link-probe-{}", std::process::id()));
    let why = if let Err(e) = fs::create_dir_all(&bucket).and_then(|()| {
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&source)
    }) {
        format!("zan cannot write {}: {e}", source.display())
    } else if let Err(e) = fs::create_dir_all(&target_dir) {
        format!("zan cannot write {}: {e}", target_dir.display())
    } else {
        zan_fs::clean_file(&target);
        let linked = match kind {
            TreeKind::Hardlink => fs::hard_link(&source, &target),
            TreeKind::Clone(_) => zan_fs::LinkMode::Clone
                .link(&source, &target)
                .map_err(io::Error::from),
        };
        zan_fs::clean_file(&target);
        match linked {
            Ok(()) => return Ok(()),
            Err(e) => match e.kind() {
                io::ErrorKind::CrossesDevices => {
                    "the store and the project are on different file systems".to_owned()
                }
                io::ErrorKind::Unsupported if kind == TreeKind::Hardlink => {
                    "the file system of the project has no hard links".to_owned()
                }
                io::ErrorKind::Unsupported => {
                    "the file system of the project has no clones".to_owned()
                }
                _ => format!(
                    "a {} from {} to {} failed: {e}",
                    if kind == TreeKind::Hardlink {
                        "hard link"
                    } else {
                        "clone"
                    },
                    source.display(),
                    target.display()
                ),
            },
        }
    };
    Err(format!("{why}, so zan unpacks into the project"))
}

impl Plan {
    /// The tree is complete and has the layout of this version of zan.
    pub(crate) fn complete(&self) -> bool {
        let Some(marker) = self.dir.marker() else {
            return false;
        };
        serde_json::from_slice::<serde_json::Value>(&marker)
            .ok()
            .and_then(|json| json.get("format")?.as_u64())
            == Some(FORMAT)
    }

    /// Each module with its package directory, relative to the project.
    pub(crate) fn modules(&self) -> &[(Name, PathBuf)] {
        &self.modules
    }

    /// The file that says that a project wants this tree for clones
    /// ([`First::Defer`]).
    fn want_path(&self) -> PathBuf {
        let mut path = self.dir.path().as_os_str().to_owned();
        path.push(".want");
        PathBuf::from(path)
    }

    /// An earlier project wanted this tree.
    pub(crate) fn wanted(&self) -> bool {
        self.want_path().is_file()
    }

    /// Note that this project wants the tree. A failure only means that
    /// the next project does not build it either.
    pub(crate) fn want(&self) {
        let _ = fs::write(self.want_path(), b"");
    }

    /// The tree is there, so nobody waits for it.
    pub(crate) fn unwant(&self) {
        zan_fs::clean_file(self.want_path());
    }

    /// The text of the marker, for [`zan_store::SharedBuild::publish`].
    pub(crate) fn marker(&self) -> &[u8] {
        self.marker.as_bytes()
    }

    /// The first module whose trace is not in the staging tree at `root`.
    pub(crate) fn first_missing(&self, root: &Path) -> Option<&Name> {
        self.modules
            .iter()
            .find(|(name, package)| !has_trace(root, package, name))
            .map(|(name, _)| name)
    }
}

/// The module `name` of the package directory `package` has its trace in
/// the root `root`. zan writes the trace last, so the module is complete.
pub(crate) fn has_trace(root: &Path, package: &Path, name: &Name) -> bool {
    root.join(package)
        .join(LIB_DIR)
        .join(module_path(name, "trace"))
        .is_file()
}

/// Take the lock of the tree: shared to link, exclusive to build.
/// `report` gets [`Event::WaitingForTree`] when another process holds it.
pub(crate) fn lock(
    plan: &Plan,
    exclusive: bool,
    report: &(dyn Fn(Event) + Sync),
) -> Result<zan_fs::LockFile, Error> {
    let wait = |pid| report(Event::WaitingForTree { pid });
    let locked = if exclusive {
        plan.dir.lock_exclusive(wait)
    } else {
        plan.dir.lock_shared(wait)
    };
    locked.map_err(Error::Store)
}

/// The lock of [`RECORD`] and of the linked files of one project, in
/// [`LOCK`]. zan holds it while it links a tree into the project, while it
/// replaces the links by copies, and while it removes [`RECORD`]. So a
/// project never has a linked file and no [`RECORD`], and the `lake` proxy
/// sees each project that links a tree.
///
/// The lock order is: first this lock, then the lock of the tree in the
/// store (see [`lock`]). A process takes this lock only when it holds no
/// lock of a tree and not this lock. So the functions that need it get the
/// guard from their caller. zan does not delete the lock file.
#[derive(Debug)]
pub(crate) struct ProjectLock {
    _file: zan_fs::LockFile,
}

impl ProjectLock {
    /// Take the lock of the project at `root`. If another process holds
    /// it, `on_wait` gets its process id, and zan waits.
    pub(crate) fn take(root: &Path, on_wait: impl FnOnce(Option<u32>)) -> Result<Self, Error> {
        let path = root.join(LOCK);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| Error::io("create", parent, e))?;
        }
        let file = zan_fs::LockOptions::exclusive()
            .lock(&path, on_wait)
            .map_err(Error::ProjectLock)?;
        Ok(Self { _file: file })
    }
}

/// The files and the directories of a tree, relative to it.
#[derive(Debug, Default)]
struct Listing {
    files: HashSet<PathBuf>,
    dirs: Vec<PathBuf>,
}

/// List the tree at `root`. Symbolic links are not followed.
fn list(root: &Path) -> io::Result<Listing> {
    let mut listing = Listing::default();
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        for entry in fs::read_dir(root.join(&rel))? {
            let entry = entry?;
            let path = rel.join(entry.file_name());
            let kind = entry.file_type()?;
            if kind.is_dir() {
                listing.dirs.push(path.clone());
                stack.push(path);
            } else if kind.is_file() {
                listing.files.insert(path);
            }
        }
    }
    listing.dirs.sort();
    Ok(listing)
}

/// Link the build files of the tree of `plan` into the project.
///
/// zan first writes [`RECORD`]. A module whose trace has the hash of the
/// tree's trace and whose `.olean` is the file of the tree stays as it is.
/// For each other module, also one that a plain unpack wrote, zan removes
/// the trace and the build files, links the build files, copies the
/// `.hash` files and copies the trace last. If zan stops in between, the
/// module has no trace, and the next `get` links it again. The caller
/// holds the lock of the project.
///
/// A tree for clones needs no [`RECORD`], because the project keeps its
/// clones when the tree goes. zan clones each file, the trace last. On
/// macOS a package with no build directory in the project gets its whole
/// build directory with one clone (see [`clone_packages`]).
pub(crate) fn link(
    project: &Project,
    plan: &Plan,
    threads: usize,
    _lock: &ProjectLock,
) -> Result<Linked, Error> {
    let tree = plan.dir.path();
    let listing = list(tree).map_err(|e| Error::io("read", tree, e))?;
    let root = project.root();
    let clone = plan.kind != TreeKind::Hardlink;
    let cloned = if clone {
        clone_packages(tree, root, &plan.modules)?
    } else {
        write_record(root, plan.dir.name())?;
        HashSet::new()
    };
    for dir in &listing.dirs {
        if cloned.iter().any(|package| dir.starts_with(package)) {
            continue;
        }
        let path = root.join(dir);
        fs::create_dir_all(&path).map_err(|e| Error::io("create", &path, e))?;
    }
    let cx = LinkCx {
        root,
        tree,
        id: plan.dir.name(),
        files: &listing.files,
        pack: OnceLock::new(),
        hard_link: zan_fs::hard_link,
        read_trace: trace_dep_hash,
        clone,
    };
    let jobs = LINK_THREADS.min(threads.max(1));
    let (whole, single): (Vec<_>, Vec<_>) = plan
        .modules
        .iter()
        .partition(|(_, package)| cloned.contains(package));
    let results = parallel::map(&single, jobs, |(name, package)| cx.module(name, package));
    let mut linked = Linked {
        linked: whole.len(),
        up_to_date: 0,
    };
    for result in results {
        if result? {
            linked.linked += 1;
        } else {
            linked.up_to_date += 1;
        }
    }
    plan.dir.touch();
    Ok(linked)
}

/// What the threads of [`link`] share.
struct LinkCx<'a> {
    root: &'a Path,
    tree: &'a Path,
    /// The id of the tree.
    id: &'a str,
    files: &'a HashSet<PathBuf>,
    /// The pack of the `.hash` files of the tree, read when the first
    /// module needs it. `None` inside when the tree has no pack or it is
    /// damaged.
    pack: OnceLock<Option<Pack>>,
    /// Makes a hard link. A test gives one that fails.
    hard_link: fn(&Path, &Path) -> io::Result<()>,
    /// Reads the dependency hash of a trace. A test gives one that keeps
    /// the paths.
    read_trace: fn(&Path) -> Option<u64>,
    /// Clone each file, also the `.hash` files and the trace, in place of
    /// the hard links and the copies.
    clone: bool,
}

impl LinkCx<'_> {
    /// Link one module. The result is `false` if its files were in place.
    fn module(&self, name: &Name, package: &Path) -> Result<bool, Error> {
        let lib = package.join(LIB_DIR);
        let trace = lib.join(module_path(name, "trace"));
        if !self.files.contains(&trace) {
            let path = self.tree.join(&trace);
            return Err(Error::io(
                "read",
                &path,
                io::Error::new(io::ErrorKind::NotFound, "the tree has no trace"),
            ));
        }
        let files = self.module_files(name, package);
        if self.in_place(&trace, &files) {
            return Ok(false);
        }
        unchecked::remove_module(&self.root.join(package), &name.to_string())?;
        if self.clone {
            for (file, _) in &files {
                clone_file(&self.tree.join(file), &self.root.join(file))?;
            }
            clone_file(&self.tree.join(&trace), &self.root.join(&trace))?;
            return Ok(true);
        }
        for (file, is_hash) in &files {
            let (from, to) = (self.tree.join(file), self.root.join(file));
            if *is_hash {
                copy_hash(&from, &to, self.pack().and_then(|pack| pack.get(file)))?;
            } else {
                link_file(&from, &to, self.hard_link)?;
            }
        }
        copy_private(&self.tree.join(&trace), &self.root.join(&trace), false)?;
        Ok(true)
    }

    /// The pack of the tree, if it has one that is not damaged.
    fn pack(&self) -> Option<&Pack> {
        self.pack
            .get_or_init(|| Pack::read(self.tree, self.id))
            .as_ref()
    }

    /// The build files of the module in the tree, except the trace, each
    /// with `true` for a `.hash` file.
    fn module_files(&self, name: &Name, package: &Path) -> Vec<(PathBuf, bool)> {
        let mut files = Vec::new();
        for ext in EXTENSIONS {
            for build in [LIB_DIR, IR_DIR] {
                let file = package.join(build).join(module_path(name, ext));
                let mut hash = file.clone().into_os_string();
                hash.push(".hash");
                for (path, is_hash) in [(file, false), (PathBuf::from(hash), true)] {
                    if self.files.contains(&path) {
                        files.push((path, is_hash));
                    }
                }
            }
        }
        files
    }

    /// The files of the module in the project are those of the tree: the
    /// trace has the hash of the tree's trace, and each file of the tree
    /// is in the project. A build file must be the file of the tree, or a
    /// copy with its size and its time. A `.hash` file only has to be
    /// there, because it can be a copy that Lake wrote again. zan only
    /// reads the metadata of the files, and it reads the trace of the tree
    /// only if the project has a trace.
    fn in_place(&self, trace: &Path, files: &[(PathBuf, bool)]) -> bool {
        let Some(have) = (self.read_trace)(&self.root.join(trace)) else {
            return false;
        };
        if (self.read_trace)(&self.tree.join(trace)) != Some(have) {
            return false;
        }
        files.iter().all(|(file, is_hash)| {
            let Ok(mine) = fs::symlink_metadata(self.root.join(file)) else {
                return false;
            };
            if !mine.is_file() {
                return false;
            }
            if *is_hash {
                return true;
            }
            if self.clone {
                // A clone has a time of its own, and the trace says that
                // the content is the same.
                return fs::metadata(self.tree.join(file))
                    .is_ok_and(|theirs| mine.len() == theirs.len());
            }
            fs::metadata(self.tree.join(file)).is_ok_and(|theirs| {
                same_file(&mine, &theirs)
                    || (mine.len() == theirs.len()
                        && mine.modified().ok().is_some()
                        && mine.modified().ok() == theirs.modified().ok())
            })
        })
    }
}

#[cfg(unix)]
fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(not(unix))]
fn same_file(_: &fs::Metadata, _: &fs::Metadata) -> bool {
    false
}

/// A plain file with one name.
#[cfg(unix)]
fn private(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.is_file() && meta.nlink() == 1
}

#[cfg(not(unix))]
fn private(meta: &fs::Metadata) -> bool {
    meta.is_file()
}

/// Hard link `from` to `to` with `hard_link`. A file with too many
/// links, or a file system that refuses this link, gets a copy of the file
/// that Lake can write (0644), with the time of `from`, so that the next
/// `get` sees that it is in place.
fn link_file(
    from: &Path,
    to: &Path,
    hard_link: fn(&Path, &Path) -> io::Result<()>,
) -> Result<(), Error> {
    let linked = match hard_link(from, to) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let _ = zan_fs::remove_file(to);
            hard_link(from, to)
        }
        result => result,
    };
    match linked {
        Ok(()) => Ok(()),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::TooManyLinks
                    | io::ErrorKind::CrossesDevices
                    | io::ErrorKind::PermissionDenied
                    | io::ErrorKind::Unsupported
            ) =>
        {
            copy_private(from, to, true)
        }
        Err(e) => Err(Error::io("hard link", to, e)),
    }
}

/// Copy `from` to `to` as a file of the project, with mode 0644: first to
/// a new name, then with a rename, so that `to` is never half written.
/// With `keep_time`, the copy gets the modification time of `from`.
fn copy_private(from: &Path, to: &Path, keep_time: bool) -> Result<(), Error> {
    let mut temp = to.as_os_str().to_owned();
    temp.push(format!(".zan-{}", std::process::id()));
    let temp = PathBuf::from(temp);
    zan_fs::clean_file(&temp);
    let copied = fs::copy(from, &temp)
        .and_then(|_| set_writable(&temp))
        .and_then(|()| {
            if keep_time {
                let time = fs::metadata(from)?.modified()?;
                fs::File::options()
                    .write(true)
                    .open(&temp)?
                    .set_modified(time)?;
            }
            Ok(())
        })
        .and_then(|()| zan_fs::rename(&temp, to));
    if let Err(e) = copied {
        zan_fs::clean_file(&temp);
        return Err(Error::io("copy", to, e));
    }
    Ok(())
}

/// Copy the `.hash` file `from` to the new file `to`, with mode 0644.
/// `bytes` are the bytes of `from` from the pack of the tree; with `None`,
/// zan reads `from`. A `.hash` file has about 20 bytes, so zan writes it
/// with no temporary name: [`link`] removed the old file first, and the
/// trace comes last, so a half written file is in a module with no trace,
/// which the next `get` links again.
fn copy_hash(from: &Path, to: &Path, bytes: Option<&[u8]>) -> Result<(), Error> {
    let read;
    let bytes = if let Some(bytes) = bytes {
        bytes
    } else {
        read = fs::read(from).map_err(|e| Error::io("read", from, e))?;
        &read[..]
    };
    let create = || {
        let mut options = fs::File::options();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o644);
        options.open(to)
    };
    let file = match create() {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            zan_fs::remove_file(to).map_err(|e| Error::io("remove", to, e))?;
            create()
        }
        result => result,
    };
    file.and_then(|mut file| io::Write::write_all(&mut file, bytes))
        .map_err(|e| Error::io("write", to, e))
}

/// Clone `from` to `to`, or copy it if the file system refuses this
/// clone. An old `to` is replaced.
fn clone_file(from: &Path, to: &Path) -> Result<(), Error> {
    let cloned = match zan_fs::clone_or_copy(from, to) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            zan_fs::remove_file(to).map_err(|e| Error::io("remove", to, e))?;
            zan_fs::clone_or_copy(from, to)
        }
        result => result,
    };
    cloned
        .map(drop)
        .map_err(|e| Error::io("clone", to, io::Error::from(e)))
}

/// Clone the build files of `module` in the package directory `package`
/// from the root `from` to the root `to`, the trace last. A module with
/// no trace in `from` is not complete, so it gets no files in `to`.
pub(crate) fn clone_module(
    from: &Path,
    to: &Path,
    package: &Path,
    module: &str,
) -> Result<(), Error> {
    let name = Name::parse(module);
    let trace = package.join(LIB_DIR).join(module_path(&name, "trace"));
    if !from.join(&trace).is_file() {
        return Ok(());
    }
    let mut files = Vec::new();
    for ext in EXTENSIONS {
        for build in [LIB_DIR, IR_DIR] {
            let file = package.join(build).join(module_path(&name, ext));
            let mut hash = file.clone().into_os_string();
            hash.push(".hash");
            files.push(file);
            files.push(PathBuf::from(hash));
        }
    }
    files.push(trace);
    for file in files {
        let source = from.join(&file);
        if !source.is_file() {
            continue;
        }
        let target = to.join(&file);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| Error::io("create", parent, e))?;
        }
        clone_file(&source, &target)?;
    }
    Ok(())
}

/// The suffix of the temporary names of [`clone_packages`].
const CLONE_TEMP: &str = ".zan-clone-";

/// On macOS, clone the whole build directory of each package of `modules`
/// from the tree into the project with one `clonefile`, if the project has
/// no build directory for the package yet. The clone goes to a temporary
/// name first and then is renamed into place, so the project never has a
/// half cloned directory. The result is the packages that got a clone. A
/// package with a build directory, or a clone that fails, gets its files
/// one by one.
fn clone_packages(
    tree: &Path,
    root: &Path,
    modules: &[(Name, PathBuf)],
) -> Result<HashSet<PathBuf>, Error> {
    let mut cloned = HashSet::new();
    if !cfg!(target_os = "macos") {
        return Ok(cloned);
    }
    let packages: BTreeSet<&PathBuf> = modules.iter().map(|(_, package)| package).collect();
    for package in packages {
        let from = tree.join(package).join(".lake/build");
        let to = root.join(package).join(".lake/build");
        let Some(parent) = to.parent() else {
            continue;
        };
        if !from.is_dir() || fs::symlink_metadata(&to).is_ok() {
            continue;
        }
        fs::create_dir_all(parent).map_err(|e| Error::io("create", parent, e))?;
        // A clone that stopped leaves its temporary name.
        if let Ok(entries) = fs::read_dir(parent) {
            for entry in entries.flatten() {
                if entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(&format!("build{CLONE_TEMP}"))
                {
                    zan_fs::clean_dir(entry.path());
                }
            }
        }
        let temp = parent.join(format!("build{CLONE_TEMP}{}", std::process::id()));
        match zan_fs::clone_dir(&from, &temp) {
            Ok(()) => {
                zan_fs::rename(&temp, &to).map_err(|e| Error::io("rename", &temp, e))?;
                cloned.insert(package.clone());
            }
            Err(_) => zan_fs::clean_dir(&temp),
        }
    }
    Ok(cloned)
}

#[cfg(unix)]
fn set_writable(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o644))
}

#[cfg(not(unix))]
fn set_writable(path: &Path) -> io::Result<()> {
    let mut permissions = fs::metadata(path)?.permissions();
    #[allow(
        clippy::permissions_set_readonly_false,
        reason = "Windows has no mode bits"
    )]
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions)
}

/// The paths of the `.hash` files in `listing`, in order.
fn hash_files(listing: &Listing) -> Vec<&PathBuf> {
    let mut files: Vec<&PathBuf> = listing
        .files
        .iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "hash"))
        .collect();
    files.sort();
    files
}

/// Read the `.hash` files of `module` in the package directory `package`
/// of the new tree at `root`, while they are in memory after the unpack.
/// The keys are relative to `root`. A file that zan cannot read is not in
/// `into`, and [`write_pack`] reads it again.
pub(crate) fn read_hashes(
    root: &Path,
    package: &Path,
    module: &str,
    into: &mut HashMap<PathBuf, Vec<u8>>,
) {
    let name = Name::parse(module);
    for ext in EXTENSIONS {
        for build in [LIB_DIR, IR_DIR] {
            let mut file = package
                .join(build)
                .join(module_path(&name, ext))
                .into_os_string();
            file.push(".hash");
            let file = PathBuf::from(file);
            if let Ok(bytes) = fs::read(root.join(&file)) {
                into.insert(file, bytes);
            }
        }
    }
}

/// Write [`HASH_PACK`] into the new tree `id` at `root`, with each `.hash`
/// file of the tree. `read` has the bytes of files that the unpack read
/// before, from [`read_hashes`]. `jobs` threads read the other files. A
/// tree with a path that the pack cannot hold gets no pack, and its links
/// read the single files.
///
/// On a runner with 4 cores, a read of all 61,136 `.hash` files of
/// Mathlib after the unpack takes up to 8 s on ext4, because the unpack
/// pushes many of them out of memory.
pub(crate) fn write_pack(
    root: &Path,
    id: &str,
    read: &HashMap<PathBuf, Vec<u8>>,
    jobs: usize,
) -> Result<(), Error> {
    let listing = list(root).map_err(|e| Error::io("read", root, e))?;
    let paths = hash_files(&listing);
    let bytes = parallel::map(&paths, LINK_THREADS.min(jobs.max(1)), |file| {
        if let Some(bytes) = read.get(*file) {
            return Ok(bytes.clone());
        }
        let path = root.join(file);
        fs::read(&path).map_err(|e| Error::io("read", &path, e))
    });
    let mut files = Vec::with_capacity(paths.len());
    for (file, bytes) in paths.into_iter().zip(bytes) {
        files.push((file.clone(), bytes?));
    }
    let Some(bytes) = pack::encode(id, &files) else {
        return Ok(());
    };
    let path = root.join(HASH_PACK);
    fs::write(&path, bytes).map_err(|e| Error::io("write", &path, e))
}

/// Compare the [`HASH_PACK`] of the tree `id` at `root` with the `.hash`
/// files of the tree. The result is what is wrong, or `None` when the
/// pack has each `.hash` file of the tree with its bytes and no other
/// file, or when the tree has no pack.
fn check_pack(root: &Path, id: &str, jobs: usize) -> io::Result<Option<String>> {
    let bytes = match fs::read(root.join(HASH_PACK)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let Some(pack) = Pack::parse(bytes, id) else {
        return Ok(Some("is damaged or is the pack of another tree".to_owned()));
    };
    let listing = list(root)?;
    let files = hash_files(&listing);
    let wrong = parallel::map(&files, jobs, |file| -> io::Result<Option<String>> {
        let Some(bytes) = pack.get(file) else {
            return Ok(Some(format!("has no entry for {}", slashes(file))));
        };
        Ok((fs::read(root.join(file))? != bytes)
            .then(|| format!("does not match {}", slashes(file))))
    });
    for wrong in wrong {
        if let Some(why) = wrong? {
            return Ok(Some(why));
        }
    }
    if pack.len() != files.len() {
        return Ok(Some("has a file that is not in the tree".to_owned()));
    }
    Ok(None)
}

/// Write [`RECORD`] with the id of the tree.
fn write_record(root: &Path, id: &str) -> Result<(), Error> {
    let path = root.join(RECORD);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| Error::io("create", parent, e))?;
    }
    zan_fs::write_atomic(&path, format!("{id}\n").as_bytes()).map_err(|e| Error::fs(&e))
}

/// Remove [`RECORD`] from the project at `root`, after a `get` that
/// unpacked into the project. gc then does not keep the tree for it. A
/// project that still has a file with more than one name keeps the
/// record, so that the `lake` proxy knows that it may link a tree. A
/// project with no record needs no lock and no walk of its files.
pub(crate) fn forget(root: &Path, report: &(dyn Fn(Event) + Sync)) -> Result<(), Error> {
    if !root.join(RECORD).exists() {
        return Ok(());
    }
    let _lock = ProjectLock::take(root, |pid| report(Event::WaitingForProject { pid }))?;
    // Another process can have changed the project during the wait.
    let path = root.join(RECORD);
    if !path.exists() {
        return Ok(());
    }
    if !linked_files(root)
        .map_err(|e| Error::io("read", root, e))?
        .is_empty()
    {
        return Ok(());
    }
    match zan_fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::io("remove", &path, e)),
    }
}

/// The id of the tree that the project at `root` linked last, from
/// [`RECORD`]. `None` if it linked none, or if the file is not valid.
pub fn record(root: &Path) -> Option<String> {
    let text = fs::read_to_string(root.join(RECORD)).ok()?;
    let id = text.lines().next()?.trim();
    is_id(id).then(|| id.to_owned())
}

/// The name is the id of a tree: 64 hex digits in lower case.
pub fn is_id(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Replace each build file of the project at `root` that has more than
/// one name by a copy of its own (0644, with the time of the file), and
/// then remove [`RECORD`]. After this, a Lake that writes its files in
/// place cannot change a tree. The `lake` proxy calls this before it runs
/// a Lake older than v4.29.0-rc1 in a project that has a record, and
/// `zan cache get --link-mode copy` calls it too.
///
/// zan holds the lock of the project (see [`LOCK`]) for this work. If
/// another process holds it, `on_wait` gets its process id, and zan waits.
/// The result is the number of files, or `None` when the project has no
/// record. Then zan takes no lock and reads no directory.
///
/// # Errors
///
/// The lock, or an error of the file system, for example a directory that
/// zan cannot read or a copy that fails for lack of space. Each file is
/// a link or a full copy, and the record stays until all files are
/// copies. So after an error the project still works, and the next call
/// copies the rest.
pub fn unshare(root: &Path, on_wait: impl FnOnce(Option<u32>)) -> Result<Option<usize>, Error> {
    if !root.join(RECORD).exists() {
        return Ok(None);
    }
    let _lock = ProjectLock::take(root, on_wait)?;
    // Another process can have changed the project during the wait.
    let record = root.join(RECORD);
    if !record.exists() {
        return Ok(None);
    }
    let files = linked_files(root).map_err(|e| Error::io("read", root, e))?;
    for path in &files {
        copy_private(path, path, true)?;
    }
    match zan_fs::remove_file(&record) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(Error::io("remove", &record, e)),
        _ => Ok(Some(files.len())),
    }
}

/// Each build file of the project at `root`, in its packages too, that
/// has more than one name.
fn linked_files(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut packages = vec![root.to_path_buf()];
    if let Ok(entries) = fs::read_dir(root.join(crate::project::PACKAGES_DIR)) {
        packages.extend(entries.flatten().map(|entry| entry.path()));
    }
    let mut linked = Vec::new();
    for package in packages {
        for build in [LIB_DIR, IR_DIR] {
            let dir = package.join(build);
            let listing = match list(&dir) {
                Ok(listing) => listing,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            for file in listing.files {
                let path = dir.join(&file);
                if fs::symlink_metadata(&path).is_ok_and(|meta| !private(&meta)) {
                    linked.push(path);
                }
            }
        }
    }
    linked.sort();
    Ok(linked)
}

/// What [`verify_tree`] found in one package of a tree.
#[derive(Debug, Clone)]
pub struct PackageReport {
    /// The package directory, relative to the tree.
    pub package: PathBuf,
    /// The check of its modules.
    pub report: verify::Report,
}

/// Hash the build files of each package of the tree at `path` and compare
/// them with the traces. The packages come from the marker text `marker`.
/// The last part of `path` is the id of the tree. A [`HASH_PACK`] that
/// does not match the `.hash` files of the tree is one more report, with
/// an empty package path and [`verify::BadKind::Pack`].
///
/// # Errors
///
/// A marker that zan cannot read, or an error of [`verify::check_tree`].
pub fn verify_tree(path: &Path, marker: &[u8], jobs: usize) -> io::Result<Vec<PackageReport>> {
    let json: serde_json::Value = serde_json::from_slice(marker)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let packages = json
        .get("packages")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "the marker has no packages"))?;
    let mut reports = Vec::new();
    for package in packages {
        let Some(package) = package.as_str() else {
            continue;
        };
        let package = PathBuf::from(package);
        let report = verify::check_tree(&path.join(&package), jobs)?;
        reports.push(PackageReport { package, report });
    }
    let id = path
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("");
    if let Some(why) = check_pack(path, id, jobs)? {
        let bad = verify::Bad {
            module: String::new(),
            path: PathBuf::from(HASH_PACK),
            kind: verify::BadKind::Pack(why),
        };
        reports.push(PackageReport {
            package: PathBuf::new(),
            report: verify::Report {
                bad: vec![bad],
                ..verify::Report::default()
            },
        });
    }
    Ok(reports)
}

/// A short text of the reports, for a message: the first bad files.
pub fn describe(reports: &[PackageReport]) -> String {
    let mut text = String::new();
    for report in reports {
        for bad in report.report.bad.iter().take(3) {
            let _ = write!(
                text,
                "{}{}",
                if text.is_empty() { "" } else { ", " },
                slashes(&report.package.join(&bad.path))
            );
        }
    }
    text
}

/// The path with `/` between its parts on each platform, so that a message
/// reads the same on Windows.
fn slashes(path: &Path) -> String {
    let parts: Vec<_> = path
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect();
    parts.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_id_depends_on_each_input() {
        let modules = vec![
            (
                PathBuf::from(".lake/packages/mathlib"),
                "Mathlib.A".to_owned(),
                1,
            ),
            (
                PathBuf::from(".lake/packages/batteries"),
                "Batteries.B".to_owned(),
                2,
            ),
        ];
        let dir = Path::new(".lake/packages/mathlib");
        let id = tree_id("v4.9.0", dir, &modules);
        assert!(is_id(&id));
        let mut reversed = modules.clone();
        reversed.reverse();
        assert_eq!(tree_id("v4.9.0", dir, &reversed), id);
        assert_ne!(tree_id("v4.10.0", dir, &modules), id);
        assert_ne!(tree_id("v4.9.0", Path::new("mathlib"), &modules), id);
        let mut changed = modules.clone();
        changed[0].2 = 3;
        assert_ne!(tree_id("v4.9.0", dir, &changed), id);
    }

    #[test]
    fn ids_are_hex() {
        assert!(is_id(&"a".repeat(64)));
        assert!(!is_id(&"A".repeat(64)));
        assert!(!is_id("abc"));
    }

    #[test]
    fn a_message_path_has_slashes() {
        let path = Path::new(".lake").join("build").join("Mathlib/Init.olean");
        assert_eq!(slashes(&path), ".lake/build/Mathlib/Init.olean");
    }

    #[test]
    fn a_record_names_a_tree() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(record(dir.path()), None);
        let id = "b".repeat(64);
        write_record(dir.path(), &id).unwrap();
        assert_eq!(record(dir.path()), Some(id));
        fs::write(dir.path().join(RECORD), "../../etc\n").unwrap();
        assert_eq!(record(dir.path()), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_private_copy_breaks_the_link() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree.hash");
        fs::write(&tree, "0123456789abcdef").unwrap();
        fs::set_permissions(&tree, fs::Permissions::from_mode(0o444)).unwrap();
        let mine = dir.path().join("mine.hash");
        link_file(&tree, &mine, zan_fs::hard_link).unwrap();
        assert_eq!(fs::metadata(&tree).unwrap().nlink(), 2);
        copy_private(&mine, &mine, false).unwrap();
        assert_eq!(fs::metadata(&tree).unwrap().nlink(), 1);
        let meta = fs::metadata(&mine).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o644);
        assert_eq!(fs::read_to_string(&mine).unwrap(), "0123456789abcdef");
    }

    // A plain `get` removes the record only when no file of the project
    // has a second name, so that the `lake` proxy still sees the links.
    #[cfg(unix)]
    #[test]
    fn a_record_stays_while_a_link_stays() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        let lib = root.join(".lake/packages/mathlib").join(LIB_DIR);
        fs::create_dir_all(&lib).unwrap();
        let tree = dir.path().join("tree.olean");
        fs::write(&tree, "olean").unwrap();
        fs::hard_link(&tree, lib.join("A.olean")).unwrap();
        fs::write(lib.join("A.trace"), "{}").unwrap();
        write_record(&root, &"c".repeat(64)).unwrap();
        forget(&root, &|_| {}).unwrap();
        assert!(record(&root).is_some());
        assert_eq!(linked_files(&root).unwrap(), vec![lib.join("A.olean")]);
        fs::remove_file(&tree).unwrap();
        forget(&root, &|_| {}).unwrap();
        assert_eq!(record(&root), None);
        forget(&root, &|_| {}).unwrap();
    }

    /// A project at `dir/project` with one build file that is a link of
    /// `dir/tree.olean`, and a record.
    #[cfg(unix)]
    fn linked_project(dir: &Path) -> (PathBuf, PathBuf) {
        let root = dir.join("project");
        let lib = root.join(".lake/packages/mathlib").join(LIB_DIR);
        fs::create_dir_all(&lib).unwrap();
        let tree = dir.join("tree.olean");
        fs::write(&tree, "olean").unwrap();
        fs::hard_link(&tree, lib.join("A.olean")).unwrap();
        write_record(&root, &"c".repeat(64)).unwrap();
        (root, lib.join("A.olean"))
    }

    // unshare waits for the lock of the project. It reads the record again
    // after the wait, so it does nothing when another process copied the
    // files and removed the record in the meantime.
    #[cfg(unix)]
    #[test]
    fn unshare_waits_for_the_project_and_looks_again() {
        let dir = tempfile::tempdir().unwrap();
        let (root, olean) = linked_project(dir.path());
        let lock = ProjectLock::take(&root, |_| panic!("the lock is free")).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn({
            let root = root.clone();
            move || unshare(&root, |pid| tx.send(pid).unwrap())
        });
        assert_eq!(rx.recv().unwrap(), Some(std::process::id()));
        copy_private(&olean, &olean, true).unwrap();
        zan_fs::remove_file(root.join(RECORD)).unwrap();
        drop(lock);
        assert_eq!(waiter.join().unwrap().unwrap(), None);
        // The lock file stays.
        assert!(root.join(LOCK).is_file());
    }

    // With no record, unshare takes no lock and makes no file.
    #[cfg(unix)]
    #[test]
    fn unshare_of_a_project_with_no_record_does_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (root, olean) = linked_project(dir.path());
        fs::remove_file(root.join(RECORD)).unwrap();
        assert_eq!(unshare(&root, |_| panic!("no wait")).unwrap(), None);
        assert!(!root.join(LOCK).exists());
        assert_eq!(linked_files(&root).unwrap(), vec![olean]);
    }

    // A copy that fails leaves the link and the record, so the project
    // still works, and the next unshare copies the file.
    #[cfg(unix)]
    #[test]
    fn a_failed_copy_keeps_the_link_and_the_record() {
        use std::os::unix::fs::PermissionsExt as _;
        if runs_as_root() {
            #[allow(clippy::print_stderr, reason = "the test says why it does not run")]
            {
                eprintln!("skipped: root can write into a directory with mode 0555");
            }
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (root, olean) = linked_project(dir.path());
        // Make the lock file first, then let nobody write into the
        // directory of the build file.
        drop(ProjectLock::take(&root, |_| {}).unwrap());
        let lib = olean.parent().unwrap().to_path_buf();
        fs::set_permissions(&lib, fs::Permissions::from_mode(0o555)).unwrap();
        let failed = unshare(&root, |_| {});
        fs::set_permissions(&lib, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            matches!(failed, Err(Error::Io { op: "copy", .. })),
            "{failed:?}"
        );
        assert_eq!(linked_files(&root).unwrap(), vec![olean.clone()]);
        assert!(record(&root).is_some());
        assert_eq!(fs::read_dir(&lib).unwrap().count(), 1);
        assert_eq!(unshare(&root, |_| {}).unwrap(), Some(1));
        assert_eq!(linked_files(&root).unwrap(), Vec::<PathBuf>::new());
        assert_eq!(record(&root), None);
        assert_eq!(fs::read(&olean).unwrap(), b"olean");
    }

    /// The test runs as root, who can write where the mode says no. A new
    /// directory belongs to the user of the process.
    #[cfg(unix)]
    fn runs_as_root() -> bool {
        use std::os::unix::fs::MetadataExt as _;
        let dir = tempfile::tempdir().unwrap();
        fs::metadata(dir.path()).unwrap().uid() == 0
    }

    #[cfg(unix)]
    fn refuse(_: &Path, _: &Path) -> io::Result<()> {
        Err(io::ErrorKind::CrossesDevices.into())
    }

    // A link that fails gives a copy that Lake can write. The copy has
    // the time of the tree file, so the next `get` finds it in place.
    #[cfg(unix)]
    #[test]
    fn a_copy_instead_of_a_link_stays_in_place() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let (tree, root) = (dir.path().join("tree"), dir.path().join("project"));
        let package = Path::new(".lake/packages/mathlib");
        let name = Name::parse("Mathlib.A");
        let lib = package.join(LIB_DIR);
        let trace = lib.join(module_path(&name, "trace"));
        let olean = lib.join(module_path(&name, "olean"));
        fs::create_dir_all(tree.join(&lib).join("Mathlib")).unwrap();
        fs::create_dir_all(root.join(&lib).join("Mathlib")).unwrap();
        fs::write(tree.join(&trace), r#"{"depHash": "0000000000000001"}"#).unwrap();
        fs::write(tree.join(&olean), "olean").unwrap();
        fs::set_permissions(tree.join(&olean), fs::Permissions::from_mode(0o444)).unwrap();
        let files: HashSet<PathBuf> = [trace, olean.clone()].into_iter().collect();
        let cx = LinkCx {
            root: &root,
            tree: &tree,
            id: "tree",
            files: &files,
            pack: OnceLock::new(),
            hard_link: refuse,
            read_trace: trace_dep_hash,
            clone: false,
        };
        assert!(cx.module(&name, package).unwrap());
        let meta = fs::metadata(root.join(&olean)).unwrap();
        assert_eq!((meta.nlink(), meta.mode() & 0o777), (1, 0o644));
        assert_eq!(fs::read(root.join(&olean)).unwrap(), b"olean");
        assert!(!cx.module(&name, package).unwrap());
    }

    thread_local! {
        static READ: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    fn read_and_keep(path: &Path) -> Option<u64> {
        READ.with(|read| read.borrow_mut().push(path.to_path_buf()));
        trace_dep_hash(path)
    }

    // The link of a module into a new project does not read the trace of
    // the tree to compare it: the project has no trace.
    #[test]
    fn a_new_project_reads_no_trace_of_the_tree() {
        let dir = tempfile::tempdir().unwrap();
        let (tree, root) = (dir.path().join("tree"), dir.path().join("project"));
        let package = Path::new(".lake/packages/mathlib");
        let name = Name::parse("Mathlib.A");
        let lib = package.join(LIB_DIR);
        let trace = lib.join(module_path(&name, "trace"));
        let olean = lib.join(module_path(&name, "olean"));
        fs::create_dir_all(tree.join(&lib).join("Mathlib")).unwrap();
        fs::create_dir_all(root.join(&lib).join("Mathlib")).unwrap();
        fs::write(tree.join(&trace), r#"{"depHash": "0000000000000001"}"#).unwrap();
        fs::write(tree.join(&olean), "olean").unwrap();
        let files: HashSet<PathBuf> = [trace.clone(), olean].into_iter().collect();
        let cx = LinkCx {
            root: &root,
            tree: &tree,
            id: "tree",
            files: &files,
            pack: OnceLock::new(),
            hard_link: zan_fs::hard_link,
            read_trace: read_and_keep,
            clone: false,
        };
        assert!(cx.module(&name, package).unwrap());
        let read = READ.take();
        assert_eq!(read, vec![root.join(&trace)]);
        // The second time the project has the trace, so zan compares both.
        assert!(!cx.module(&name, package).unwrap());
        let read = READ.take();
        assert_eq!(read, vec![root.join(&trace), tree.join(&trace)]);
    }

    /// A tree at `tree` with one module that has a trace, an `.olean` file
    /// and its `.hash` file with `hash`. The result is the paths of the
    /// three files, relative to the tree.
    fn one_module(tree: &Path, hash: &str) -> [PathBuf; 3] {
        let lib = Path::new(".lake/packages/mathlib").join(LIB_DIR);
        let files = [
            lib.join("Mathlib/A.trace"),
            lib.join("Mathlib/A.olean"),
            lib.join("Mathlib/A.olean.hash"),
        ];
        fs::create_dir_all(tree.join(&lib).join("Mathlib")).unwrap();
        fs::write(tree.join(&files[0]), r#"{"depHash": "0000000000000001"}"#).unwrap();
        fs::write(tree.join(&files[1]), "olean").unwrap();
        fs::write(tree.join(&files[2]), hash).unwrap();
        files
    }

    // A link copies the `.hash` file from the pack of the tree. With a
    // damaged pack, the pack of another tree or no pack, it reads the file.
    #[test]
    fn a_link_takes_the_hash_files_from_the_pack() {
        let dir = tempfile::tempdir().unwrap();
        let (tree, root) = (dir.path().join("tree"), dir.path().join("project"));
        let [trace, olean, hash] = one_module(&tree, "file");
        let package = Path::new(".lake/packages/mathlib");
        let name = Name::parse("Mathlib.A");
        let packed = pack::encode("tree", &[(hash.clone(), b"packed".to_vec())]).unwrap();
        let mut damaged = packed.clone();
        let last = damaged.len() - 1;
        damaged[last] ^= 1;
        let files: HashSet<PathBuf> = [trace.clone(), olean, hash.clone()].into_iter().collect();
        let link = |id: &str| {
            let cx = LinkCx {
                root: &root,
                tree: &tree,
                id,
                files: &files,
                pack: OnceLock::new(),
                hard_link: zan_fs::hard_link,
                read_trace: trace_dep_hash,
                clone: false,
            };
            zan_fs::clean_file(root.join(&trace));
            assert!(cx.module(&name, package).unwrap());
            fs::read(root.join(&hash)).unwrap()
        };
        fs::create_dir_all(root.join(package).join(LIB_DIR).join("Mathlib")).unwrap();
        fs::write(tree.join(HASH_PACK), &packed).unwrap();
        assert_eq!(link("tree"), b"packed");
        assert_eq!(link("other"), b"file");
        fs::write(tree.join(HASH_PACK), &damaged).unwrap();
        assert_eq!(link("tree"), b"file");
        zan_fs::clean_file(tree.join(HASH_PACK));
        assert_eq!(link("tree"), b"file");
    }

    // The pack that a build writes matches the tree. The check finds a
    // changed, a new or a missing `.hash` file, and a pack of another tree.
    #[test]
    fn the_check_of_the_pack_finds_each_change() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("0123abcd");
        let [_, _, hash] = one_module(&tree, "1234");
        assert_eq!(check_pack(&tree, "0123abcd", 2).unwrap(), None);
        write_pack(&tree, "0123abcd", &HashMap::new(), 2).unwrap();
        let pack = Pack::read(&tree, "0123abcd").unwrap();
        assert_eq!(pack.len(), 1);
        assert_eq!(pack.get(&hash), Some(&b"1234"[..]));
        assert_eq!(check_pack(&tree, "0123abcd", 2).unwrap(), None);
        assert_eq!(
            check_pack(&tree, "0123abce", 2).unwrap().as_deref(),
            Some("is damaged or is the pack of another tree")
        );

        fs::write(tree.join(&hash), "1235").unwrap();
        let why = check_pack(&tree, "0123abcd", 2).unwrap().unwrap();
        assert!(why.starts_with("does not match "), "{why}");
        assert!(why.ends_with("Mathlib/A.olean.hash"), "{why}");
        fs::write(tree.join(&hash), "1234").unwrap();

        let ilean = hash.with_file_name("A.ilean.hash");
        fs::write(tree.join(&ilean), "5678").unwrap();
        let why = check_pack(&tree, "0123abcd", 2).unwrap().unwrap();
        assert!(why.starts_with("has no entry for "), "{why}");
        zan_fs::clean_file(tree.join(&ilean));

        zan_fs::clean_file(tree.join(&hash));
        assert_eq!(
            check_pack(&tree, "0123abcd", 2).unwrap().as_deref(),
            Some("has a file that is not in the tree")
        );
    }

    // The unpack reads the `.hash` files of a module, and the pack takes
    // these bytes.
    #[test]
    fn the_pack_takes_the_files_that_the_unpack_read() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("0123abcd");
        let [_, _, hash] = one_module(&tree, "1234");
        let package = Path::new(".lake/packages/mathlib");
        let mut read = HashMap::new();
        read_hashes(&tree, package, "Mathlib.A", &mut read);
        assert_eq!(read, HashMap::from([(hash.clone(), b"1234".to_vec())]));
        read_hashes(&tree, package, "Mathlib.B", &mut read);
        assert_eq!(read.len(), 1);

        // The bytes in `read` win over the file, and zan reads a file that
        // is not in `read`.
        read.insert(hash.clone(), b"read".to_vec());
        write_pack(&tree, "0123abcd", &read, 2).unwrap();
        let pack = Pack::read(&tree, "0123abcd").unwrap();
        assert_eq!(pack.get(&hash), Some(&b"read"[..]));
        write_pack(&tree, "0123abcd", &HashMap::new(), 2).unwrap();
        let pack = Pack::read(&tree, "0123abcd").unwrap();
        assert_eq!(pack.get(&hash), Some(&b"1234"[..]));
    }

    // A file that is in `read` but not in the tree is not in the pack.
    #[test]
    fn the_pack_has_only_the_files_of_the_tree() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("0123abcd");
        let [_, _, hash] = one_module(&tree, "1234");
        let gone = hash.with_file_name("B.olean.hash");
        let read = HashMap::from([(gone.clone(), b"gone".to_vec())]);
        write_pack(&tree, "0123abcd", &read, 2).unwrap();
        let pack = Pack::read(&tree, "0123abcd").unwrap();
        assert_eq!(pack.len(), 1);
        assert_eq!(pack.get(&gone), None);
    }

    // `cache verify` reports a pack that does not match as a bad file of
    // the tree, with an empty package path.
    #[test]
    fn verify_reports_a_pack_that_does_not_match() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("0123abcd");
        let [_, _, hash] = one_module(&tree, "1234");
        write_pack(&tree, "0123abcd", &HashMap::new(), 2).unwrap();
        fs::write(tree.join(&hash), "1235").unwrap();
        let marker = br#"{"packages": []}"#;
        let reports = verify_tree(&tree, marker, 2).unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].package, PathBuf::new());
        assert_eq!(reports[0].report.bad[0].path, PathBuf::from(HASH_PACK));
        assert!(matches!(
            reports[0].report.bad[0].kind,
            verify::BadKind::Pack(_)
        ));
        assert_eq!(describe(&reports), HASH_PACK);
    }
}
