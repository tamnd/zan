//! A worker process of the stress test.
//!
//! A worker runs store operations in a loop until the file `stop` appears
//! in the root. It writes one line for each finished operation to
//! `log/<slot>-<gen>.txt`:
//!
//! ```text
//! <op> ok <ms>
//! <op> skip <ms> <reason>
//! <op> late <ms> <code> <message>
//! <op> fail <ms> <code> <message>
//! ```
//!
//! `skip` is a normal result, for example an uninstall of a toolchain that
//! another worker removed first. `late` is a missing object in an
//! operation that took longer than the grace period of prune, or a missing
//! file in `tmp/` in an operation that took longer than [`tmp_age`]: the
//! store does not promise to keep them then. An install that took longer
//! than [`tmp_age`] is `late` with any error, because a prune can delete
//! its staging directory, and the error then names the object that zan
//! could not copy into it. `fail` is a problem.
//!
//! In an add, an error that names one of its objects counts as a missing
//! object, for example a hard link that fails because a prune is deleting
//! the object. The report checks in `trace/` that no prune removed such
//! an object in its grace period, so `late` does not hide a store bug.
//!
//! A worker that starts in the place of a killed one first checks and
//! deletes the projects that the killed one left (`clean` in the log). So
//! the store stays small in a long run, and a project with a lost file
//! shows up soon.
//!
//! A worker with a crash point mostly runs the operation that gets there.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use zan_catalogue::{Catalogue, Platform};
use zan_fs::{LinkMode, Linker};
use zan_http::{Client, Config};
use zan_store::{Entry, Node, ObjectId, PruneOptions, Store, StoreLock, Tree, TreeId};
use zan_toolchain::{Dirs, InstalledToolchain, Outcome};

use super::{Result, Rng, check, points, server, trace};

/// The number of different files that `add` chooses from. The adds share
/// them, so most adds find objects that are in the store.
const POOL: u64 = 400;

/// The number of projects that a worker keeps. It deletes the oldest.
const KEEP_PROJECTS: usize = 3;

/// One in this many projects of killed workers stays for the check at the
/// end.
const KEEP_KILLED: u64 = 20;

/// The operations and their weights.
const OPS: [(Op, u64); 7] = [
    (Op::Add, 25),
    (Op::Adopt, 5),
    (Op::Read, 20),
    (Op::Install, 15),
    (Op::Uninstall, 10),
    (Op::Prune, 15),
    (Op::Gc, 10),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Op {
    /// Put files, write a tree and check it out into a project.
    Add,
    /// Write files, and take their directory into the store as a project.
    Adopt,
    /// Read the files of an installed toolchain and check their hashes.
    Read,
    /// Install a toolchain.
    Install,
    /// Uninstall a toolchain.
    Uninstall,
    /// `zan cache prune`.
    Prune,
    /// `zan gc`: remove a toolchain, then prune.
    Gc,
}

impl Op {
    fn name(self) -> &'static str {
        match self {
            Op::Add => "add",
            Op::Adopt => "adopt",
            Op::Read => "read",
            Op::Install => "install",
            Op::Uninstall => "uninstall",
            Op::Prune => "prune",
            Op::Gc => "gc",
        }
    }
}

/// The result of an operation that did not fail.
enum Done {
    Ok,
    Skip(&'static str),
}

/// An operation that failed.
struct Failure {
    code: &'static str,
    message: String,
    /// The store had no object that the operation needed.
    missing: bool,
}

impl From<zan_store::Error> for Failure {
    fn from(e: zan_store::Error) -> Self {
        Failure {
            code: e.code().as_str(),
            missing: matches!(e, zan_store::Error::MissingObject { .. }),
            message: chain(&e),
        }
    }
}

impl From<zan_toolchain::Error> for Failure {
    fn from(e: zan_toolchain::Error) -> Self {
        match e {
            zan_toolchain::Error::Store(e) => e.into(),
            e => Failure {
                code: e.code().as_str(),
                message: chain(&e),
                missing: false,
            },
        }
    }
}

impl From<zan_store::TreeError> for Failure {
    fn from(e: zan_store::TreeError) -> Self {
        zan_store::Error::from(e).into()
    }
}

/// The message of an error and of each of its causes, for example the
/// error of the system after "failed to remove `path`".
fn chain(e: &dyn std::error::Error) -> String {
    let mut message = e.to_string();
    let mut source = e.source();
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

/// A problem that the worker found itself, for example a file with the
/// wrong content.
fn problem(message: String) -> Failure {
    Failure {
        code: "-",
        message,
        missing: false,
    }
}

fn io_failure(what: &str, path: &Path, e: &std::io::Error) -> Failure {
    problem(format!("{what} {}: {e}", path.display()))
}

struct Worker {
    root: PathBuf,
    store: Store,
    dirs: Dirs,
    client: Client,
    catalogue: Catalogue,
    rng: Rng,
    slot: u64,
    generation: u64,
    grace: Duration,
    projects: VecDeque<String>,
    count: u64,
    /// The crash point of the worker, and the operation that gets there.
    aim: Option<(&'static str, Op)>,
}

/// The entry point of `zan-dev stress worker`.
pub(super) fn run(args: &[String]) -> Result<()> {
    let mut root = None;
    let (mut port, mut seed, mut slot, mut generation, mut grace_ms) = (0, 0, 0, 0, 0);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("`{arg}` needs a value"));
        match arg.as_str() {
            "--root" => root = Some(PathBuf::from(value()?)),
            "--port" => port = value()?.parse()?,
            "--seed" => seed = value()?.parse()?,
            "--slot" => slot = value()?.parse()?,
            "--gen" => generation = value()?.parse()?,
            "--grace-ms" => grace_ms = value()?.parse()?,
            other => return Err(format!("unknown option `{other}`").into()),
        }
    }
    let root = root.ok_or("--root is missing")?;
    let store_root = root.join("store");
    let mut worker = Worker {
        store: Store::open(&store_root)?,
        dirs: Dirs {
            cache: store_root,
            config: root.join("config"),
            elan_home: None,
        },
        client: client()?,
        catalogue: server::catalogue(port),
        rng: Rng::new(seed).fork(slot, generation),
        slot,
        generation,
        grace: Duration::from_millis(grace_ms),
        projects: VecDeque::new(),
        count: 0,
        aim: std::env::var(points::VARIABLE)
            .ok()
            .and_then(|value| points::aim(&value)),
        root,
    };
    let mut log = OpenOptions::new().create(true).append(true).open(
        worker
            .root
            .join("log")
            .join(format!("{slot}-{generation}.txt")),
    )?;
    let start = Instant::now();
    let line = match worker.clean() {
        Ok(()) => format!("clean ok {}\n", start.elapsed().as_millis()),
        Err(f) => {
            let message = f.message.replace('\n', " ");
            format!(
                "clean fail {} {} {message}\n",
                start.elapsed().as_millis(),
                f.code
            )
        }
    };
    log.write_all(line.as_bytes())?;
    let stop = worker.root.join("stop");
    while !stop.exists() {
        let op = worker.pick();
        let start = Instant::now();
        let result = worker.run_op(op);
        let elapsed = start.elapsed();
        let ms = elapsed.as_millis();
        let line = match result {
            Ok(Done::Ok) => format!("{} ok {ms}\n", op.name()),
            Ok(Done::Skip(why)) => format!("{} skip {ms} {why}\n", op.name()),
            Err(f) => {
                let staged =
                    op == Op::Install || f.message.contains(&*worker.store.tmp().to_string_lossy());
                let kind = if (f.missing && elapsed > worker.grace)
                    || (staged && elapsed > tmp_age(worker.grace))
                {
                    "late"
                } else {
                    "fail"
                };
                let message = f.message.replace('\n', " ");
                format!("{} {kind} {ms} {} {message}\n", op.name(), f.code)
            }
        };
        log.write_all(line.as_bytes())?;
        worker.count += 1;
    }
    Ok(())
}

/// The HTTP client of the workers: short waits between the retries.
///
/// The server gives a fault to one request in ten, by chance. With the five
/// attempts of zan, one download in 100,000 gets only faults, and a long
/// run then fails with no fault in zan.
pub(super) fn client() -> Result<Client> {
    Ok(Client::new(Config {
        allow_http: true,
        attempts: 12,
        backoff_base: Duration::from_millis(5),
        backoff_max: Duration::from_millis(50),
        ..Config::default()
    })?)
}

/// The content of file `index` of the pool, and whether it is executable.
fn pool_file(index: u64) -> (Vec<u8>, bool) {
    let line = format!("pool file {index}\n");
    let repeat = usize::try_from(1 + (index * 53) % 300).unwrap_or(1);
    (line.repeat(repeat).into_bytes(), index.is_multiple_of(7))
}

impl Worker {
    /// Check and delete the projects that the killed worker before this one
    /// left. Some of the finished ones stay for the check at the end.
    fn clean(&mut self) -> std::result::Result<(), Failure> {
        let Some(before) = self.generation.checked_sub(1) else {
            return Ok(());
        };
        let projects = self.root.join("projects");
        let prefix = format!("{}-{before}-", self.slot);
        let list = |e| io_failure("list", &projects, &e);
        let mut names = Vec::new();
        for entry in fs::read_dir(&projects).map_err(list)? {
            names.push(
                entry
                    .map_err(list)?
                    .file_name()
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        for name in names.iter().filter(|name| name.starts_with(&prefix)) {
            // The marker of a project goes with the project.
            if name.strip_suffix(".tree").is_some() {
                continue;
            }
            let marker = projects.join(format!("{name}.tree"));
            if marker.exists() {
                let mut problems = Vec::new();
                check::project_files(&projects, name, &mut problems)
                    .map_err(|e| io_failure("read", &marker, &e))?;
                if let Some(first) = problems.into_iter().next() {
                    return Err(problem(first));
                }
                if self.rng.below(KEEP_KILLED) == 0 {
                    continue;
                }
            }
            self.delete_project(name)?;
        }
        // The rest of a checkout, or of the file that marks a project.
        let rest = [format!(".zan-new-{prefix}"), format!(".{prefix}")];
        for name in names
            .iter()
            .filter(|n| rest.iter().any(|r| n.starts_with(r)))
        {
            let path = projects.join(name);
            zan_store::remove_tree(&path).map_err(|e| io_failure("remove", &path, &e))?;
        }
        Ok(())
    }

    /// The next operation. A worker with a crash point takes the operation
    /// that gets there three times out of four.
    fn pick(&mut self) -> Op {
        if let Some((_, op)) = self.aim
            && self.rng.below(4) != 0
        {
            return op;
        }
        let total: u64 = OPS.iter().map(|(_, w)| w).sum();
        let mut roll = self.rng.below(total);
        for (op, weight) in OPS {
            if roll < weight {
                return op;
            }
            roll -= weight;
        }
        Op::Add
    }

    fn run_op(&mut self, op: Op) -> std::result::Result<Done, Failure> {
        match op {
            Op::Add => self.add(),
            Op::Adopt => self.adopt(),
            Op::Read => self.read(),
            Op::Install => self.install(),
            Op::Uninstall => self.uninstall(),
            Op::Prune => {
                if self.aim.is_some_and(|(point, _)| point == "prune-tmp") {
                    self.leave_tmp()?;
                }
                let lock = self.store.lock(|_| {})?;
                self.prune(&lock)
            }
            Op::Gc => self.gc(),
        }
    }

    fn version(&mut self) -> &'static str {
        let i = usize::try_from(self.rng.below(server::VERSIONS.len() as u64)).unwrap_or(0);
        server::VERSIONS[i]
    }

    /// Put some files of the pool and one new file, write their tree and
    /// check it out into `projects/<slot>-<gen>-<n>`. A file
    /// `projects/<slot>-<gen>-<n>.tree` with the tree marks a finished
    /// project for the check at the end.
    fn add(&mut self) -> std::result::Result<Done, Failure> {
        let start = SystemTime::now();
        let mut puts = HashMap::new();
        let files = 3 + self.rng.below(18);
        let mut entries = vec![Entry::dir("src")];
        for i in 0..files {
            let (bytes, exec) = pool_file(self.rng.below(POOL));
            let put = SystemTime::now();
            let object = self.store.put_bytes(&bytes, exec)?;
            puts.insert((object.id, exec), put);
            entries.push(Entry::file(format!("src/f{i}"), object.id, exec));
        }
        let own = self.own_file();
        let put = SystemTime::now();
        let object = self.store.put_bytes(own.as_bytes(), false)?;
        puts.insert((object.id, false), put);
        entries.push(Entry::file("own", object.id, false));
        let tree = Tree::new(entries)?;
        self.store.flush()?;
        self.store.put_tree(&tree)?;

        let projects = self.root.join("projects");
        let name = format!("{}-{}-{}", self.slot, self.generation, self.count);
        let dest = projects.join(&name);
        if let Err(e) = self
            .store
            .checkout(&tree, &dest, &Linker::new(LinkMode::Hardlink))
        {
            let missing = self.trace_missing(&e, start, &puts);
            let mut failure = Failure::from(e);
            failure.missing |= missing;
            return Err(failure);
        }
        self.finish(name, &tree)
    }

    /// Write some files of the pool and one new file into a staging
    /// directory, make them objects and move the directory to
    /// `projects/<slot>-<gen>-<n>`. An install does the same, but nearly all
    /// of its files are in the store, because the workers install the three
    /// toolchains again and again. Here at least one object is new.
    fn adopt(&mut self) -> std::result::Result<Done, Failure> {
        let staging = self.store.staging("adopt")?;
        let src = staging.path().join("src");
        fs::create_dir(&src).map_err(|e| io_failure("create", &src, &e))?;
        for i in 0..3 + self.rng.below(5) {
            let file = src.join(format!("f{i}"));
            let (bytes, _) = pool_file(self.rng.below(POOL));
            fs::write(&file, bytes).map_err(|e| io_failure("write", &file, &e))?;
        }
        let own = staging.path().join("own");
        fs::write(&own, self.own_file()).map_err(|e| io_failure("write", &own, &e))?;
        let tree = self.store.adopt(staging.path())?.tree;
        let name = format!("{}-{}-{}", self.slot, self.generation, self.count);
        let dest = self.root.join("projects").join(&name);
        self.store.publish_tree(staging, &dest, &tree)?;
        self.finish(name, &tree)
    }

    /// The content of a file that no other project has.
    fn own_file(&self) -> String {
        format!(
            "slot {} generation {} file {}\n",
            self.slot, self.generation, self.count
        )
    }

    /// Mark a project as finished, and delete the oldest one.
    fn finish(&mut self, name: String, tree: &Tree) -> std::result::Result<Done, Failure> {
        let projects = self.root.join("projects");
        let part = projects.join(format!(".{name}.tree.part"));
        let done = projects.join(format!("{name}.tree"));
        fs::write(&part, tree.encode()).map_err(|e| io_failure("write", &part, &e))?;
        fs::rename(&part, &done).map_err(|e| io_failure("rename", &part, &e))?;
        self.projects.push_back(name);
        if self.projects.len() > KEEP_PROJECTS
            && let Some(old) = self.projects.pop_front()
        {
            self.delete_project(&old)?;
        }
        Ok(Done::Ok)
    }

    /// Delete a project: first the file that marks it as finished, if there
    /// is one, then its directory.
    fn delete_project(&self, name: &str) -> std::result::Result<(), Failure> {
        let projects = self.root.join("projects");
        let tree = projects.join(format!("{name}.tree"));
        match fs::remove_file(&tree) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(io_failure("remove", &tree, &e));
            }
            _ => {}
        }
        let dir = projects.join(name);
        zan_store::remove_tree(&dir).map_err(|e| io_failure("remove", &dir, &e))
    }

    /// Write the object of a failed checkout to the trace, with the time
    /// of its put. The object is the missing object of the error, or the
    /// object whose path the error names, for example in a hard link that
    /// failed because a prune was deleting the object. The result is
    /// whether the error names an object. The trace is for the report
    /// only, so an error in it is lost.
    fn trace_missing(
        &self,
        e: &zan_store::Error,
        start: SystemTime,
        puts: &HashMap<(ObjectId, bool), SystemTime>,
    ) -> bool {
        let message = chain(e);
        let found = match e {
            zan_store::Error::MissingObject { object, exec } => Some((*object, *exec)),
            _ => puts.keys().copied().find(|(id, exec)| {
                let path = self.store.object_path(id, *exec);
                message.contains(&*path.to_string_lossy())
            }),
        };
        let Some(object) = found else {
            return false;
        };
        let times = trace::Missing {
            start,
            put: puts.get(&object).copied().unwrap_or(start),
        };
        let _ = trace::missing(
            &self.root,
            self.slot,
            self.generation,
            &self.store,
            object,
            &times,
        );
        true
    }

    /// Read each file of a random toolchain and compare it with its tree.
    /// A toolchain that goes away during the read is not a problem.
    fn read(&mut self) -> std::result::Result<Done, Failure> {
        let list: Vec<_> = zan_toolchain::installed(&self.dirs)?
            .into_iter()
            .filter(|t| t.receipt.is_some())
            .collect();
        if list.is_empty() {
            return Ok(Done::Skip("none-installed"));
        }
        let i = usize::try_from(self.rng.below(list.len() as u64)).unwrap_or(0);
        self.verify(&list[i])
    }

    /// Read each file of the toolchain and compare it with its tree. A
    /// toolchain that goes away during the read is not a problem.
    fn verify(&self, toolchain: &InstalledToolchain) -> std::result::Result<Done, Failure> {
        let gone = || fs::symlink_metadata(&toolchain.path).is_err();
        let Some(receipt) = toolchain.receipt.as_ref() else {
            return Err(problem(format!(
                "{} has no receipt",
                toolchain.path.display()
            )));
        };
        let tree = match self.store.tree(&receipt.tree) {
            Ok(tree) => tree,
            Err(_) if gone() => return Ok(Done::Skip("removed")),
            Err(e) => return Err(e.into()),
        };
        for entry in tree.entries() {
            let Node::File { object, exec } = entry.node else {
                continue;
            };
            let path = join(&toolchain.path, &entry.path);
            match fs::read(&path) {
                Ok(bytes) if ObjectId::of(&bytes) == object => {}
                Ok(_) => {
                    return Err(problem(format!(
                        "{} does not have the content of its tree",
                        path.display()
                    )));
                }
                Err(_) if gone() => return Ok(Done::Skip("removed")),
                Err(e) => return Err(io_failure("read", &path, &e)),
            }
            if !self.store.has_object(&object, exec) && !gone() {
                return Err(problem(format!(
                    "the store has no object {object} of the installed {}",
                    toolchain.name
                )));
            }
        }
        Ok(Done::Ok)
    }

    fn install(&mut self) -> std::result::Result<Done, Failure> {
        let version = self.version();
        let target = zan_toolchain::resolve(version, &self.root, &self.catalogue, Platform::Linux)?;
        match zan_toolchain::install(&self.store, &self.client, &target, &mut |_| {})? {
            Outcome::Installed(_) | Outcome::Repaired { .. } => Ok(Done::Ok),
            Outcome::Present(_) => Ok(Done::Skip("present")),
        }
    }

    fn uninstall(&mut self) -> std::result::Result<Done, Failure> {
        let version = self.version();
        let name = zan_toolchain::canonical(version, &self.root, &self.catalogue)?;
        match zan_toolchain::uninstall(&self.store, &self.dirs, &name) {
            Ok(_) => Ok(Done::Ok),
            Err(zan_toolchain::Error::NotInstalled { .. }) => Ok(Done::Skip("not-installed")),
            // On Windows a reader can hold a file of the toolchain open.
            // Then the uninstall must leave the whole toolchain in place.
            Err(zan_toolchain::Error::Store(zan_store::Error::InUse { .. })) => {
                let dir = name.dir_name();
                let toolchain = zan_toolchain::installed(&self.dirs)?
                    .into_iter()
                    .find(|t| t.path.file_name().is_some_and(|n| *n == *dir));
                match toolchain.map(|t| self.verify(&t)).transpose()? {
                    Some(Done::Ok) => Ok(Done::Skip("in-use")),
                    Some(skip @ Done::Skip(_)) => Ok(skip),
                    None => Ok(Done::Skip("removed")),
                }
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Leave what a kill leaves of a work directory that zan is removing. A
    /// prune removes it at once. All the workers prune, so without this the
    /// worker of the point in `prune_tmp` seldom finds something there.
    fn leave_tmp(&self) -> std::result::Result<(), Failure> {
        let dir = self.store.staging("gone.stress")?.keep();
        let file = dir.join("rest");
        match fs::write(&file, "rest") {
            // The prune of another worker was faster.
            Err(e) if dir.exists() => Err(io_failure("write", &file, &e)),
            _ => Ok(()),
        }
    }

    /// Prune as `zan cache prune` does, with the grace period of the run.
    fn prune(&mut self, lock: &StoreLock) -> std::result::Result<Done, Failure> {
        zan_toolchain::remove_stale_stamps(&self.dirs, lock)?;
        let mut options = PruneOptions::new(installed_trees(&self.dirs)?);
        options.grace = self.grace;
        options.tmp_age = tmp_age(self.grace);
        let pruned = self.store.prune(lock, &options)?;
        trace::pruned(&self.root, self.slot, self.generation, options.now, &pruned)
            .map_err(|e| problem(format!("write the trace: {e}")))?;
        Ok(Done::Ok)
    }

    /// Remove a random toolchain and prune, as `zan gc` does.
    fn gc(&mut self) -> std::result::Result<Done, Failure> {
        let lock = self.store.lock(|_| {})?;
        let list = zan_toolchain::installed(&self.dirs)?;
        if !list.is_empty() {
            let i = usize::try_from(self.rng.below(list.len() as u64)).unwrap_or(0);
            zan_toolchain::remove(&self.store, &lock, &list[i].path)?;
        }
        self.prune(&lock)
    }
}

/// The age of the `tmp/` entries that a prune of the workers removes. A
/// running install keeps its staging directory if it takes less time. On a
/// busy machine an install can take most of a minute.
pub(super) fn tmp_age(grace: Duration) -> Duration {
    (grace * 20).max(Duration::from_mins(1))
}

/// The trees of the installed toolchains: the roots of a prune.
pub(super) fn installed_trees(
    dirs: &Dirs,
) -> std::result::Result<Vec<TreeId>, zan_toolchain::Error> {
    Ok(zan_toolchain::installed(dirs)?
        .into_iter()
        .filter_map(|t| t.receipt.map(|r| r.tree))
        .collect())
}

/// The path of a tree entry under `dir`.
pub(super) fn join(dir: &Path, path: &str) -> PathBuf {
    path.split('/')
        .fold(dir.to_path_buf(), |p, part| p.join(part))
}
