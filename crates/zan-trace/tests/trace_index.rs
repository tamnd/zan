//! The trace index must not change a report. Each test changes the files
//! of the fixture workspace as a user or a tool can, and after each change
//! it compares the reports of [`trace_workspace_with`] and of
//! [`trace_workspace`] (with no index), byte for byte.
//!
//! `ZAN_INDEX_STEPS` sets the number of random changes (300 by default),
//! and `ZAN_INDEX_SEED` the seed. A failure names the seed and the step.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use zan_imports::Name;
use zan_trace::{
    Copies, Glob, IndexConfig, IndexStats, LeanOptions, Library, Native, OptionValue, Package,
    Report, Target, Toolchain, TraceFile, Workspace, trace_workspace, trace_workspace_with,
};

const TAG: &str = "v4.36.0";

/// The settle time of the tests: long enough for the clock of the file
/// systems of CI, short enough for many steps.
const SETTLE: Duration = Duration::from_millis(80);

/// Change the mode of a file, and nothing else.
#[cfg(unix)]
fn chmod(file: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = std::fs::metadata(file).unwrap().permissions().mode() & 0o777;
    let new = if mode == 0o600 { 0o644 } else { 0o600 };
    std::fs::set_permissions(file, std::fs::Permissions::from_mode(new)).unwrap();
}

/// Make a file read-only and undo it: the later steps write the file.
#[cfg(windows)]
fn chmod(file: &Path) {
    let old = std::fs::metadata(file).unwrap().permissions();
    let mut new = old.clone();
    new.set_readonly(true);
    std::fs::set_permissions(file, new).unwrap();
    std::fs::set_permissions(file, old).unwrap();
}

/// A link to a file that is not there. On Windows not each user may make
/// one: then `link` is only missing.
fn dangling_link(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    let _ = std::os::windows::fs::symlink_file(target, link);
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/lake")
        .join(TAG)
}

fn lib(dir: &Path, name: &str) -> Library {
    let n = Name::parse(name);
    Library {
        name: n.clone(),
        src_dir: dir.to_path_buf(),
        roots: vec![n.clone()],
        globs: vec![Glob::One(n)],
        options: LeanOptions::new(),
        lean_args: Vec::new(),
        platform_independent: None,
        precompile_imports: false,
        should_precompile: false,
        native_libs: None,
        custom_deps: None,
        known_dep: None,
        needs: Vec::new(),
        unknown: None,
        checkout: None,
        hidden: None,
        requires_module_system: false,
        allow_non_modules: false,
        native: Native::of_name(name),
    }
}

fn package(dir: &Path, name: &str, libs: Vec<Library>) -> Package {
    Package {
        name: Name::parse(name),
        id: Some(name.to_owned()),
        dir: dir.to_path_buf(),
        lib_dir: dir.to_path_buf(),
        ir_dir: dir.to_path_buf(),
        native_dir: dir.to_path_buf(),
        bin_dir: dir.to_path_buf(),
        cache_read: false,
        cache_write: false,
        copies: Copies::Needed,
        libs,
        exes: Vec::new(),
        extern_libs: false,
    }
}

/// The workspace of the fixtures. The library `Pmod` takes its modules
/// from its directory (`Pmod.*`), so that new and deleted files change
/// the modules.
fn workspace(root: &Path) -> Workspace {
    let dep = root.join("dep");
    let pmod = root.join("pmod");
    let lfile = root.join("lfile");
    let pmod_libs = ["Pmod", "Plain", "Plat", "Pre", "UsePre", "Crlf"]
        .into_iter()
        .map(|name| {
            let mut l = lib(&pmod, name);
            l.options
                .insert(Name::parse("autoImplicit"), OptionValue::Bool(false));
            l.lean_args = vec!["-DmaxHeartbeats=400000".to_owned()];
            match name {
                "Pmod" => l.globs = vec![Glob::AndSubmodules(Name::parse("Pmod"))],
                "Plain" => l.platform_independent = Some(true),
                "Pre" => {
                    l.precompile_imports = true;
                    l.should_precompile = true;
                }
                _ => {}
            }
            l
        })
        .collect();
    let lfile_libs = ["Lf", "Lg"]
        .into_iter()
        .map(|name| {
            let mut l = lib(&lfile, name);
            l.custom_deps = Some("the package target pkgstamp".to_owned());
            l
        })
        .collect();
    let githash = std::fs::read_to_string(fixture().join("lean-githash.txt")).unwrap();
    Workspace {
        packages: vec![
            package(&dep, "dep", vec![lib(&dep, "Dep")]),
            package(&pmod, "pmod", pmod_libs),
            package(&lfile, "lfile", lfile_libs),
        ],
        tag: TAG.to_owned(),
        toolchain: Toolchain {
            version_core: "4.36.0".to_owned(),
            githash: githash.trim().to_owned(),
        },
        platform_target: Some("x86_64-unknown-linux-gnu".to_owned()),
        deployment_target: None,
        lake_cache: root.join(".lake").join("cache"),
        targets: None,
    }
}

/// Copy the fixtures to `to`, with an artifact and its `.hash` file for
/// each output of each trace, as a build leaves them.
fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
            if target.extension().is_some_and(|e| e == "trace") {
                write_artifacts(&target);
            }
        }
    }
}

fn write_artifacts(trace: &Path) {
    let file = TraceFile::parse(&std::fs::read(trace).unwrap()).unwrap();
    for (_, a) in file.artifacts().unwrap().unwrap_or_default() {
        let path = trace.with_extension(&a.ext);
        std::fs::write(&path, format!("bytes of {}", path.display())).unwrap();
        let mut hash = path.clone().into_os_string();
        hash.push(".hash");
        std::fs::write(PathBuf::from(hash), a.hash.to_string()).unwrap();
    }
}

/// A project: the files that the steps change, and a copy that stays as
/// it was, as `git checkout` gives it back.
struct Project {
    _dir: tempfile::TempDir,
    root: PathBuf,
    pristine: PathBuf,
}

impl Project {
    fn new() -> Project {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work");
        let pristine = dir.path().join("pristine");
        copy_tree(&fixture(), &pristine);
        copy_tree(&pristine, &root);
        std::fs::create_dir_all(root.join(".lake")).unwrap();
        Project {
            _dir: dir,
            root,
            pristine,
        }
    }

    fn config(&self) -> IndexConfig {
        let mut config = IndexConfig::new(
            self.root.join(".lake").join("zan-trace-index"),
            "salt".to_owned(),
        );
        config.settle = SETTLE;
        config
    }
}

/// Both runs, compared. The stats are those of the run with the index.
/// An index that zan wrote and cannot read back is a failure too: else
/// two runs that compute all would compare the same.
fn compare(ws: &Workspace, config: &IndexConfig, at: &str) -> IndexStats {
    let (with, stats) = trace_workspace_with(ws, config);
    let without = trace_workspace(ws);
    assert_eq!(debug(&with), debug(&without), "{at}: {stats:?}");
    assert!(
        !stats
            .notes
            .iter()
            .any(|n| n.contains("damaged") || n.contains("checksum")),
        "{at}: {stats:?}"
    );
    stats
}

/// A run with no change since the last one, after the settle time: it
/// must take modules from the index, and the kept answer if the run
/// before it kept one. The value says if it took the answer.
fn no_change(ws: &Workspace, config: &IndexConfig, at: &str) -> bool {
    settle();
    let first = compare(ws, config, at);
    let again = compare(ws, config, at);
    assert!(
        again.loaded && again.reused > 0,
        "{at}, no change: {again:?}"
    );
    if first.answered || kept(&first) {
        assert!(again.answered, "{at}, no change: {first:?} {again:?}");
    }
    again.answered
}

/// Undo each change that keeps zan from keeping an answer: the files as
/// at the start, and no package that Lake checks out first.
fn restore(p: &Project, ws: &mut Workspace) {
    checkout(p);
    for pkg in &mut ws.packages {
        let exes = pkg.exes.iter_mut().map(|e| &mut e.lib);
        for lib in pkg.libs.iter_mut().chain(exes) {
            lib.checkout = None;
        }
    }
}

/// A run after [`restore`] and the settle time: zan must keep the answer,
/// and the next run with no change must take it.
fn must_answer(ws: &Workspace, config: &IndexConfig, at: &str) -> bool {
    settle();
    let first = compare(ws, config, at);
    assert!(first.answered || kept(&first), "{at}, restored: {first:?}");
    let again = compare(ws, config, at);
    assert!(again.answered, "{at}, restored: {first:?} {again:?}");
    again.answered
}

/// Whether a run kept its answer.
fn kept(stats: &IndexStats) -> bool {
    stats.notes.iter().any(|n| n.starts_with("kept the answer"))
}

fn debug(reports: &[Report]) -> String {
    format!("{reports:#?}")
}

/// Wait until each fact of the last change may go to the index.
fn settle() {
    std::thread::sleep(SETTLE + Duration::from_millis(30));
}

/// A small random generator, so that a seed gives the same steps.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % u64::try_from(n).unwrap()).unwrap()
    }
}

/// The files and directories of the tree under `dir`, apart from `.lake`.
fn tree(dir: &Path, files: &mut Vec<PathBuf>, dirs: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    // The order of `read_dir` depends on the file system. In the order of
    // the names, a seed gives the same steps on each file system.
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        if entry.file_name() == ".lake" {
            continue;
        }
        if entry.file_type().unwrap().is_dir() {
            dirs.push(path.clone());
            tree(&path, files, dirs);
        } else {
            files.push(path);
        }
    }
}

/// The same bytes with one byte changed: the size stays.
fn same_size(bytes: &mut [u8], rng: &mut Rng) {
    if bytes.is_empty() {
        return;
    }
    let i = rng.below(bytes.len());
    bytes[i] = if bytes[i] == b'x' { b'y' } else { b'x' };
}

fn mtime(path: &Path) -> SystemTime {
    std::fs::metadata(path).unwrap().modified().unwrap()
}

fn set_mtime(path: &Path, t: SystemTime) {
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(t).unwrap();
}

/// Put back each file as the pristine copy has it, and take away what
/// the copy does not have, as `git checkout` and `git clean` do. A file
/// with the same bytes is not written.
fn checkout(p: &Project) {
    let (mut files, mut dirs) = (Vec::new(), Vec::new());
    tree(&p.root, &mut files, &mut dirs);
    for path in files.iter().chain(&dirs) {
        let old = p.pristine.join(path.strip_prefix(&p.root).unwrap());
        if is_link(path) {
            zan_fs::remove_file(path).unwrap();
        } else if path.is_dir() && !old.is_dir() {
            zan_fs::remove_dir_all(path).unwrap();
        } else if !path.is_dir() && !old.is_file() && path.exists() {
            zan_fs::remove_file(path).unwrap();
        }
    }
    let (mut files, mut dirs) = (Vec::new(), Vec::new());
    tree(&p.pristine, &mut files, &mut dirs);
    for old in files {
        let path = p.root.join(old.strip_prefix(&p.pristine).unwrap());
        let bytes = std::fs::read(&old).unwrap();
        if std::fs::read(&path).ok().as_ref() != Some(&bytes) {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, bytes).unwrap();
        }
    }
}

fn is_link(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
}

/// One random change. The value says what it was.
fn step(p: &Project, ws: &mut Workspace, rng: &mut Rng, n: usize) -> String {
    let (mut files, mut dirs) = (Vec::new(), Vec::new());
    tree(&p.root, &mut files, &mut dirs);
    if files.is_empty() {
        checkout(p);
        return "checkout".to_owned();
    }
    let file = files[rng.below(files.len())].clone();
    match rng.below(20) {
        _ if is_link(&file) => {
            checkout(p);
            "checkout".to_owned()
        }
        k @ 0..=11 => change_file(p, &file, k, rng, n),
        12 => {
            checkout(p);
            "checkout".to_owned()
        }
        k @ 13..=15 => change_glob(p, &files, k, rng, n),
        16 => {
            let args = &mut ws.packages[1].libs[0].lean_args;
            if args.len() > 1 {
                args.pop();
            } else {
                args.push("-DmaxRecDepth=700".to_owned());
            }
            "lakefile option".to_owned()
        }
        17 => {
            let githash = &mut ws.toolchain.githash;
            if githash.ends_with('0') {
                githash.pop();
            } else {
                githash.push('0');
            }
            "toolchain".to_owned()
        }
        18 => {
            let checkout = &mut ws.packages[0].libs[0].checkout;
            *checkout = match checkout {
                None => Some("another commit".to_owned()),
                Some(_) => None,
            };
            "commit of the package dep".to_owned()
        }
        _ => "nothing".to_owned(),
    }
}

/// A change of one file, as change `k` says.
fn change_file(p: &Project, file: &Path, k: usize, rng: &mut Rng, n: usize) -> String {
    let shown = file.strip_prefix(&p.root).unwrap().display().to_string();
    match k {
        0 | 1 => {
            let mut bytes = std::fs::read(file).unwrap();
            same_size(&mut bytes, rng);
            std::fs::write(file, bytes).unwrap();
            format!("same size {shown}")
        }
        2 => {
            set_mtime(file, SystemTime::now());
            format!("touch {shown}")
        }
        3 => {
            let old = mtime(file);
            let mut bytes = std::fs::read(file).unwrap();
            same_size(&mut bytes, rng);
            std::fs::write(file, bytes).unwrap();
            set_mtime(file, old);
            format!("same size with the old time {shown}")
        }
        4 => {
            let mut bytes = std::fs::read(file).unwrap();
            same_size(&mut bytes, rng);
            let tmp = file.with_extension("tmp-new");
            std::fs::write(&tmp, bytes).unwrap();
            set_mtime(&tmp, mtime(file));
            zan_fs::rename(&tmp, file).unwrap();
            format!("rename over {shown}")
        }
        5 => {
            zan_fs::remove_file(file).unwrap();
            format!("delete {shown}")
        }
        6 => {
            let link = p.root.join("other-name");
            std::fs::hard_link(file, &link).unwrap();
            let mut bytes = std::fs::read(&link).unwrap();
            same_size(&mut bytes, rng);
            std::fs::write(&link, bytes).unwrap();
            zan_fs::remove_file(&link).unwrap();
            format!("write through a hard link {shown}")
        }
        k => replace_file(p, file, k, n),
    }
}

/// A change of the inode or of the type of one file, as change `k` says.
fn replace_file(p: &Project, file: &Path, k: usize, n: usize) -> String {
    let shown = file.strip_prefix(&p.root).unwrap().display().to_string();
    match k {
        7 => {
            chmod(file);
            format!("chmod {shown}")
        }
        8 => {
            let old = mtime(file);
            let bytes = std::fs::read(file).unwrap();
            zan_fs::remove_file(file).unwrap();
            std::fs::write(file, bytes).unwrap();
            set_mtime(file, old);
            format!("delete and make again {shown}")
        }
        9 => {
            zan_fs::remove_file(file).unwrap();
            std::fs::create_dir(file).unwrap();
            format!("a folder for the file {shown}")
        }
        10 => {
            zan_fs::remove_file(file).unwrap();
            dangling_link(&p.root.join(format!("nowhere{n}")), file);
            format!("a dangling link for the file {shown}")
        }
        _ => {
            let Some(hash) = file
                .extension()
                .filter(|e| *e == "hash")
                .map(|_| file.to_path_buf())
            else {
                return "not a hash file".to_owned();
            };
            other_hash(&hash);
            format!("another hash in {shown}")
        }
    }
}

/// Another hash in a `.hash` file, with the same length.
fn other_hash(path: &Path) {
    let mut text = std::fs::read_to_string(path).unwrap();
    let last = if text.ends_with('0') { '1' } else { '0' };
    text.pop();
    text.push(last);
    std::fs::write(path, text).unwrap();
}

/// A change in the directory of the glob `Pmod.*`, as change `k` says.
fn change_glob(p: &Project, files: &[PathBuf], k: usize, rng: &mut Rng, n: usize) -> String {
    let glob_dir = p.root.join("pmod").join("Pmod");
    std::fs::create_dir_all(&glob_dir).unwrap();
    match k {
        13 => {
            std::fs::write(glob_dir.join(format!("New{n}.lean")), "import Pmod.A\n").unwrap();
            "new module".to_owned()
        }
        14 => {
            let sub = glob_dir.join(format!("Sub{n}"));
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(sub.join("X.lean"), "import Pmod.D\n").unwrap();
            "new subfolder".to_owned()
        }
        _ => {
            let lean: Vec<&PathBuf> = files
                .iter()
                .filter(|f| f.starts_with(&glob_dir) && f.extension().is_some_and(|e| e == "lean"))
                .collect();
            if lean.is_empty() {
                return "no module to replace".to_owned();
            }
            let path = lean[rng.below(lean.len())];
            zan_fs::remove_file(path).unwrap();
            std::fs::create_dir_all(path).unwrap();
            std::fs::write(path.join("Y.lean"), "import Pmod.A\n").unwrap();
            format!("a folder for the file {}", path.display())
        }
    }
}

fn env_number(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

#[test]
fn random_changes_give_the_same_reports() {
    let steps = env_number("ZAN_INDEX_STEPS", 300);
    let seed = env_number(
        "ZAN_INDEX_SEED",
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    ) | 1;
    let p = Project::new();
    let config = p.config();
    let mut ws = workspace(&p.root);
    let mut rng = Rng(seed);
    let (mut reused, mut stored, mut answered, mut samples) = (0, 0, 0, 0);
    compare(&ws, &config, &format!("seed {seed}, first run"));
    for n in 0..usize::try_from(steps).unwrap() {
        let what = step(&p, &mut ws, &mut rng, n);
        // Half the steps run inside the settle time of the change, half
        // after it.
        if rng.below(2) == 0 {
            settle();
        }
        let at = format!("seed {seed}, step {n}: {what}");
        let stats = compare(&ws, &config, &at);
        reused += stats.reused;
        stored += stats.stored;
        answered += usize::from(stats.answered);
        if n % 25 == 24 {
            // A checkout of a package or a module that cannot be kept
            // allows no answer, and such a state can last many steps.
            // Then the sample undoes it, and the answer must come.
            samples += 1;
            if no_change(&ws, &config, &at) {
                answered += 1;
            } else {
                restore(&p, &mut ws);
                answered += usize::from(must_answer(&ws, &config, &at));
            }
        }
    }
    if steps >= 50 {
        assert!(
            stored > 0 && reused > 0 && answered >= samples,
            "seed {seed}: {stored} {reused} {answered} of {samples}"
        );
    }
}

/// Each change of a fact that a report depends on: after it, the run does
/// not take the kept answer. The workspace goes back after each change,
/// and the answer comes back.
#[test]
fn a_kept_answer_is_taken_only_while_nothing_changes() {
    let p = Project::new();
    let config = p.config();
    let mut ws = workspace(&p.root);
    let dep = p.root.join("dep");
    let trace = dep.join("Dep.trace");
    let olean = dep.join("Dep.olean");
    let hash = dep.join("Dep.olean.hash");
    assert!(olean.is_file() && hash.is_file());
    let mut rng = Rng(11);
    let mut write_in_place = |path: &Path| {
        let mut bytes = std::fs::read(path).unwrap();
        same_size(&mut bytes, &mut rng);
        std::fs::write(path, bytes).unwrap();
    };
    assert!(no_change(&ws, &config, "start"));
    let changes: [(&str, &dyn Fn()); 8] = [
        ("touch", &|| set_mtime(&trace, SystemTime::now())),
        ("chmod", &|| chmod(&trace)),
        ("delete and make again", &|| {
            let old = mtime(&olean);
            zan_fs::remove_file(&olean).unwrap();
            std::fs::write(&olean, b"other bytes").unwrap();
            set_mtime(&olean, old);
        }),
        ("an output replaced by a folder", &|| {
            zan_fs::remove_file(&olean).unwrap();
            std::fs::create_dir(&olean).unwrap();
        }),
        ("an output replaced by a dangling link", &|| {
            zan_fs::remove_file(&olean).unwrap();
            dangling_link(&dep.join("nowhere"), &olean);
        }),
        ("write through a hard link", &|| {
            let link = p.root.join("other-name");
            std::fs::hard_link(&trace, &link).unwrap();
            let mut bytes = std::fs::read(&link).unwrap();
            bytes.push(b' ');
            std::fs::write(&link, bytes).unwrap();
            zan_fs::remove_file(&link).unwrap();
        }),
        ("a .hash without its .trace", &|| other_hash(&hash)),
        ("delete", &|| zan_fs::remove_file(&trace).unwrap()),
    ];
    write_in_place(&trace);
    let stats = compare(&ws, &config, "write in place");
    assert!(!stats.answered, "write in place: {stats:?}");
    for (what, change) in changes {
        checkout(&p);
        assert!(no_change(&ws, &config, what), "before {what}");
        change();
        let first = compare(&ws, &config, what);
        assert!(!first.answered, "{what}: {first:?}");
        // A new state that may be kept at once, such as a file that is not
        // there, gives a new answer; the old answer is never taken.
        settle();
        let again = compare(&ws, &config, what);
        assert_eq!(again.answered, kept(&first), "{what}, settled: {again:?}");
    }
    checkout(&p);
    assert!(no_change(&ws, &config, "back"));
    // A clone that Lake moves to another commit first.
    ws.packages[0].libs[0].checkout = Some("another commit".to_owned());
    assert!(!no_change(&ws, &config, "another commit"));
    ws.packages[0].libs[0].checkout = None;
    assert!(no_change(&ws, &config, "the commit back"));
    // A lakefile that zan sees only in part: the answer of the whole
    // lakefile is not taken.
    ws.packages[0].libs[0].hidden = Some("a part".to_owned());
    let hidden = compare(&ws, &config, "a hidden part");
    assert!(!hidden.answered, "a hidden part: {hidden:?}");
    ws.packages[0].libs[0].hidden = None;
    assert!(no_change(&ws, &config, "no hidden part"));
    // A cut answer, as a run that was killed while it wrote would leave if
    // the write were not atomic: the run computes the reports and keeps a
    // new answer.
    let answers = answers(&config);
    assert_eq!(answers.len(), 1, "{answers:?}");
    let bytes = std::fs::read(&answers[0]).unwrap();
    std::fs::write(&answers[0], &bytes[..bytes.len() / 2]).unwrap();
    let (with, stats) = trace_workspace_with(&ws, &config);
    assert_eq!(debug(&with), debug(&trace_workspace(&ws)), "a cut answer");
    assert!(!stats.answered && kept(&stats), "a cut answer: {stats:?}");
    assert!(
        stats
            .notes
            .iter()
            .any(|n| n.starts_with("the kept answer is not used")),
        "a cut answer: {stats:?}"
    );
    assert!(no_change(&ws, &config, "after a cut answer"));
}

/// The answer files beside the index.
fn answers(config: &IndexConfig) -> Vec<PathBuf> {
    let name = config.path.file_name().unwrap().to_string_lossy();
    let prefix = format!("{name}-answer-");
    std::fs::read_dir(config.path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(&prefix))
        })
        .collect()
}

#[test]
fn an_old_enough_project_comes_from_the_index() {
    let p = Project::new();
    let config = p.config();
    let ws = workspace(&p.root);
    // The files are new: nothing may go to the index yet. A long settle
    // time keeps the test true on a slow host.
    let mut fresh = config.clone();
    fresh.settle = Duration::from_secs(3600);
    let first = compare(&ws, &fresh, "first run");
    assert_eq!(first.stored, 0, "{first:?}");
    settle();
    let second = compare(&ws, &config, "second run");
    assert!(second.written && second.stored > 0, "{second:?}");
    let third = compare(&ws, &config, "third run");
    assert!(third.loaded, "{third:?}");
    assert_eq!(third.reused, second.stored, "{third:?}");
    assert!(!third.written, "{third:?}");
    // A new module in the glob directory is seen.
    std::fs::write(p.root.join("pmod/Pmod/F.lean"), "import Pmod.A\n").unwrap();
    let fourth = compare(&ws, &config, "new module");
    assert!(fourth.computed > 0, "{fourth:?}");
}

/// An index of an older format, such as the format 1 of zan 0.0.11, is not
/// read. zan computes each module and writes the index again.
#[test]
fn an_index_of_an_older_format_is_written_again() {
    let p = Project::new();
    let config = p.config();
    let ws = workspace(&p.root);
    settle();
    let first = compare(&ws, &config, "first run");
    assert!(first.written && first.stored > 0, "{first:?}");
    let mut bytes = std::fs::read(&config.path).unwrap();
    // The format follows the 8 bytes of the magic. The seed of the
    // checksum is the one of `index.rs`.
    bytes[8..12].copy_from_slice(&1_u32.to_le_bytes());
    let end = bytes.len() - 8;
    let sum = zan_hash::murmur64a(&bytes[..end], 0x7a61_6e5f_7472_6163);
    bytes[end..].copy_from_slice(&sum.to_le_bytes());
    std::fs::write(&config.path, &bytes).unwrap();
    // While nothing changes, zan takes the kept answer and does not read
    // the index.
    for answer in answers(&config) {
        zan_fs::remove_file(answer).unwrap();
    }
    let old = compare(&ws, &config, "index of format 1");
    assert!(!old.loaded && old.reused == 0 && old.written, "{old:?}");
    assert!(
        old.notes
            .iter()
            .any(|n| n.contains("another format of the index: Some(1)")),
        "{old:?}"
    );
    let again = compare(&ws, &config, "index written again");
    assert!(again.loaded && again.reused > 0, "{again:?}");
}

/// A module that comes in only through the shared library of its library
/// is in the reports with the index too, also when its file is new.
#[test]
fn the_modules_of_a_shared_library_come_from_the_index() {
    let p = Project::new();
    let mut ws = workspace(&p.root);
    let at = |name: &str| {
        let libs = &ws.packages[1].libs;
        libs.iter()
            .position(|l| l.name == Name::parse(name))
            .unwrap()
    };
    let (pre, user) = (at("Pre"), at("UsePre"));
    ws.targets = Some(vec![Target::Library(1, user)]);
    ws.packages[1].libs[pre]
        .globs
        .push(Glob::Submodules(Name::parse("Pre")));
    let config = p.config();
    no_change(&ws, &config, "before");
    let new = p.root.join("pmod").join("Pre").join("New.lean");
    std::fs::create_dir_all(new.parent().unwrap()).unwrap();
    std::fs::write(&new, "import Dep\n").unwrap();
    compare(&ws, &config, "a new module");
    no_change(&ws, &config, "a new module");
    let reports = trace_workspace(&ws);
    let mut modules: Vec<String> = reports.iter().map(|r| r.module.to_string()).collect();
    modules.sort();
    assert_eq!(modules, ["Dep", "Pre", "Pre.New", "UsePre"]);
}

#[cfg(unix)]
#[test]
fn a_frozen_or_read_only_project_writes_no_index() {
    use std::os::unix::fs::PermissionsExt as _;
    let p = Project::new();
    let mut config = p.config();
    config.write = false;
    let ws = workspace(&p.root);
    settle();
    let stats = compare(&ws, &config, "frozen");
    assert!(!config.path.exists(), "{stats:?}");
    assert!(
        stats.notes.iter().any(|n| n.contains("frozen")),
        "{stats:?}"
    );
    config.write = true;
    let lake = p.root.join(".lake");
    std::fs::set_permissions(&lake, std::fs::Permissions::from_mode(0o555)).unwrap();
    // As root, the mode does not stop a write: then there is nothing to
    // test.
    let probe = lake.join("probe");
    let root = std::fs::write(&probe, b"").is_ok();
    let stats = compare(&ws, &config, "read-only");
    std::fs::set_permissions(&lake, std::fs::Permissions::from_mode(0o755)).unwrap();
    if !root {
        assert!(!config.path.exists() && !stats.written, "{stats:?}");
        assert!(
            stats.notes.iter().any(|n| n.contains("not written")),
            "{stats:?}"
        );
    }
}

#[test]
fn a_package_behind_a_symbolic_link_is_followed() {
    #[cfg(unix)]
    use std::fs::remove_file as remove_link;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    #[cfg(windows)]
    use std::{fs::remove_dir as remove_link, os::windows::fs::symlink_dir as symlink};
    let p = Project::new();
    let config = p.config();
    let dep = p.root.join("dep");
    let first = p.root.join("dep-first");
    let second = p.root.join("dep-second");
    zan_fs::rename(&dep, &first).unwrap();
    copy_tree(&first, &second);
    let path = second.join("Dep.lean");
    let mut bytes = std::fs::read(&path).unwrap();
    let mut rng = Rng(7);
    same_size(&mut bytes, &mut rng);
    std::fs::write(&path, bytes).unwrap();
    if cfg!(windows) && symlink(&first, &dep).is_err() {
        // Not each user of Windows may make a link.
        return;
    }
    #[cfg(unix)]
    symlink(&first, &dep).unwrap();
    let ws = workspace(&p.root);
    settle();
    compare(&ws, &config, "first");
    let again = compare(&ws, &config, "again");
    assert!(again.reused > 0, "{again:?}");
    // Point the link at the other copy: same names, other files.
    remove_link(&dep).unwrap();
    symlink(&second, &dep).unwrap();
    settle();
    compare(&ws, &config, "the link points elsewhere");
}

#[cfg(unix)]
#[test]
fn a_file_that_cannot_be_read_is_not_kept() {
    use std::os::unix::fs::PermissionsExt as _;
    let p = Project::new();
    let config = p.config();
    let ws = workspace(&p.root);
    no_change(&ws, &config, "before");
    let trace = p.root.join("dep").join("Dep.trace");
    std::fs::set_permissions(&trace, std::fs::Permissions::from_mode(0o000)).unwrap();
    // As root, the mode does not stop a read: then there is nothing to
    // test.
    let root = std::fs::read(&trace).is_ok();
    if !root {
        settle();
        compare(&ws, &config, "unreadable");
        let again = compare(&ws, &config, "unreadable again");
        assert!(again.computed > 0, "{again:?}");
    }
    std::fs::set_permissions(&trace, std::fs::Permissions::from_mode(0o644)).unwrap();
    compare(&ws, &config, "readable");
    no_change(&ws, &config, "readable");
}

/// The limit of open files of this process.
#[cfg(unix)]
fn nofile() -> libc::rlimit {
    let mut now = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    #[allow(unsafe_code, reason = "libc has no safe wrapper for getrlimit")]
    // SAFETY: `now` is a valid rlimit that getrlimit writes.
    let got = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut now) };
    assert_eq!(got, 0, "getrlimit");
    now
}

#[cfg(unix)]
fn set_nofile(limit: &libc::rlimit) {
    #[allow(unsafe_code, reason = "libc has no safe wrapper for setrlimit")]
    // SAFETY: `limit` is a valid rlimit that setrlimit reads.
    let got = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const *limit) };
    assert_eq!(got, 0, "setrlimit");
}

/// The error of an open that passes: no file handle is left, as when
/// other threads hold many. The stat of each file stays the same, so a
/// kept "cannot read" would come back in each later run.
///
/// The limit is for the whole process, so the test runs alone in a child
/// process of the test binary.
#[cfg(unix)]
#[test]
fn a_passing_error_is_not_kept() {
    const CHILD: &str = "ZAN_INDEX_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "a_passing_error_is_not_kept",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success() && text.contains("1 passed"), "{text}");
        return;
    }
    let p = Project::new();
    let config = p.config();
    let ws = workspace(&p.root);
    settle();
    let old = nofile();
    let low = libc::rlimit {
        rlim_cur: old.rlim_cur.min(256),
        rlim_max: old.rlim_max,
    };
    set_nofile(&low);
    let mut held = Vec::new();
    while let Ok(file) = std::fs::File::open("/dev/null") {
        held.push(file);
    }
    let (_, stats) = trace_workspace_with(&ws, &config);
    drop(held);
    set_nofile(&old);
    assert!(!stats.written, "{stats:?}");
    let first = compare(&ws, &config, "after the error");
    assert!(first.written && first.stored > 0, "{first:?}");
    // Only a module that reads no file, such as one that no package has,
    // may be kept in a run where each open fails.
    assert!(stats.stored < first.stored, "{stats:?} {first:?}");
    let again = compare(&ws, &config, "after the error, again");
    assert!(again.loaded && again.reused > 0, "{again:?}");
}

/// The `.tmp` files of an atomic write in `.lake`.
fn temp_files(lake: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(lake).map_or_default(|dir| {
        dir.filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "tmp"))
            .collect()
    })
}

/// The child of the kill test: it writes the index and the answer again
/// and again until the parent kills it.
fn write_until_killed(root: &Path) -> ! {
    let mut config = IndexConfig::new(
        root.join(".lake").join("zan-trace-index"),
        "salt".to_owned(),
    );
    config.settle = SETTLE;
    let ws = workspace(root);
    let file = root.join("pmod/Pmod/A.lean");
    let mut n = 0_u64;
    loop {
        n += 1;
        if n % 2 == 1 {
            // No index: the next run writes all of it.
            for path in answers(&config).into_iter().chain([config.path.clone()]) {
                let _ = zan_fs::remove_file(&path);
            }
        } else {
            let mut text = std::fs::read_to_string(&file).unwrap();
            writeln!(text, "-- {n}").unwrap();
            std::fs::write(&file, text).unwrap();
        }
        let _ = trace_workspace_with(&ws, &config);
    }
}

/// A run that is killed while it writes the index or the answer leaves
/// the old file or none: the next run reads no damaged file, and its
/// reports are those with no index. The child is this test in a second
/// process of the test binary.
#[test]
fn a_run_killed_while_it_writes_leaves_the_old_files_or_none() {
    use std::process::{Command, Stdio};
    use std::time::Instant;
    const CHILD: &str = "ZAN_KILL_CHILD";
    const NAME: &str = "a_run_killed_while_it_writes_leaves_the_old_files_or_none";
    // The notes of `index::check` and `answer::take` for a file that is
    // cut or damaged: shorter than the frame, a checksum that differs, or
    // a body that cannot be read.
    const BAD: [&str; 3] = ["not an index", "checksum", "damaged"];
    if let Some(root) = std::env::var_os(CHILD) {
        write_until_killed(Path::new(&root));
    }
    let p = Project::new();
    let config = p.config();
    let ws = workspace(&p.root);
    let lake = p.root.join(".lake");
    settle();
    let mut caught = 0;
    for round in 0..8 {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, &p.root)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // Kill the child while a temp file is there: then it is in the
        // middle of a write.
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(20) {
            if !temp_files(&lake).is_empty() {
                caught += 1;
                break;
            }
        }
        child.kill().unwrap();
        child.wait().unwrap();
        // A killed run leaves its temp file; zan does not read it.
        for path in temp_files(&lake) {
            zan_fs::remove_file(&path).unwrap();
        }
        let at = format!("after kill {round}");
        let stats = compare(&ws, &config, &at);
        assert!(
            !stats
                .notes
                .iter()
                .any(|n| BAD.iter().any(|bad| n.contains(bad))),
            "{at}: {stats:?}"
        );
    }
    assert!(caught > 0, "no kill came during a write");
    // The words are the right ones: a cut index gives one of them. The last
    // kill can leave an answer and no index. With no answer, the next run
    // writes the index.
    settle();
    for path in answers(&config) {
        zan_fs::remove_file(&path).unwrap();
    }
    let full = compare(&ws, &config, "after the kills");
    assert!(config.path.is_file(), "{full:?}");
    let bytes = std::fs::read(&config.path).unwrap();
    std::fs::write(&config.path, &bytes[..bytes.len() / 2]).unwrap();
    for path in answers(&config) {
        zan_fs::remove_file(&path).unwrap();
    }
    let (_, cut) = trace_workspace_with(&ws, &config);
    assert!(
        cut.notes
            .iter()
            .any(|n| BAD.iter().any(|bad| n.contains(bad))),
        "a cut index: {cut:?}"
    );
}
