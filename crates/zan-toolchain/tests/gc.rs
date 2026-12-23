//! Garbage collection of toolchains: the roots, the keep period and the
//! removal. No test uses the network.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use zan_fs::LockOptions;
use zan_store::{Store, TreeId};
use zan_toolchain::elan::{Channels, Gc};
use zan_toolchain::projects::{self, Project};
use zan_toolchain::{
    Decision, Dirs, Error, GcRequest, Owner, Plan, RECEIPT, Receipt, Request, RootKind, Settings,
    USED, canonical_dir, mark_used, plan, remove, remove_stale_stamps,
};

const OLD: &str = "leanprover/lean4:v4.35.0";
const NEW: &str = "leanprover/lean4:v4.37.1";

struct Home {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    dirs: Dirs,
    now: SystemTime,
}

impl Home {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical_dir(tmp.path());
        let dirs = Dirs {
            cache: root.join("cache"),
            config: root.join("config"),
            elan_home: Some(root.join("elan")),
        };
        Self {
            _tmp: tmp,
            root,
            dirs,
            now: SystemTime::now(),
        }
    }

    /// Install a fake toolchain that was used `days` days ago, and give its
    /// directory.
    fn toolchain(&self, name: &str, days: u64) -> PathBuf {
        let path = self.dirs.toolchains().join(zan_version::dir_name(name));
        write_file(&path.join("bin").join("lean"), "lean");
        let receipt = Receipt {
            name: name.to_owned(),
            tree: TreeId([3; 32]),
            files: 1,
            bytes: 4,
        };
        write_file(&path.join(RECEIPT), &receipt.encode());
        set_time(&path.join(RECEIPT), self.now - day(days));
        path
    }

    fn request(&self, keep_days: u32) -> GcRequest<'_> {
        GcRequest {
            argument: None,
            zan_toolchain: None,
            elan_toolchain: None,
            cwd: &self.root,
            keep: GcRequest::days(keep_days),
            now: self.now,
            offline: false,
            projects: &[],
        }
    }

    fn plan(&self, request: &GcRequest<'_>) -> Plan {
        let settings = Settings::load(&self.dirs).unwrap();
        plan(&self.dirs, &settings, channels(&mathlib_file), request).unwrap()
    }

    /// The answer of `elan toolchain gc`: the unused names and the users.
    fn elan_gc(&self, request: &GcRequest<'_>) -> (Vec<String>, Vec<(String, String)>) {
        let settings = Settings::load(&self.dirs).unwrap();
        let active = Request {
            argument: None,
            zan_toolchain: request.zan_toolchain,
            elan_toolchain: request.elan_toolchain,
            cwd: request.cwd,
        };
        let channels = channels(&mathlib_file);
        let (dirs, projects) = (&self.dirs, request.projects);
        let gc = Gc::new(
            &active,
            dirs,
            &settings,
            projects,
            channels,
            request.offline,
        )
        .unwrap();
        (gc.unused, gc.used)
    }

    /// Make a project with the text `toolchain` in `lean-toolchain`.
    fn project(&self, name: &str, toolchain: &str) -> PathBuf {
        let project = self.root.join(name);
        write_file(&project.join("lean-toolchain"), &format!("{toolchain}\n"));
        project
    }

    /// The record of zan after each project used its toolchain now.
    fn record(&self, uses: &[(&Path, &str)]) -> Vec<Project> {
        let home = self.root.join("data");
        for (project, toolchain) in uses {
            let (project, toolchain, now) = (*project, *toolchain, self.now);
            let last = projects::Use {
                project,
                toolchain,
                now,
            };
            projects::note_use(&home, last);
        }
        projects::load(&home, day(30), self.now).unwrap()
    }

    /// Write elan's `known-projects`.
    fn known(&self, projects: &[&Path]) {
        let lines: Vec<String> = projects.iter().map(|p| p.display().to_string()).collect();
        write_file(
            &self.root.join("elan").join("known-projects"),
            &lines.join("\n"),
        );
    }

    fn decision(&self, request: &GcRequest<'_>, name: &str) -> Decision {
        self.plan(request)
            .toolchains
            .into_iter()
            .find(|c| c.name == name)
            .unwrap()
            .decision
    }
}

/// `leanprover-community/mathlib4` names `OLD`, and no other repository has
/// a file.
fn mathlib_file(origin: &str) -> Result<String, Error> {
    if origin == "leanprover-community/mathlib4" {
        Ok(format!("{OLD}\n"))
    } else {
        Err(Error::NoHome("the network"))
    }
}

fn channels(read_file: &dyn Fn(&str) -> Result<String, Error>) -> Channels<'_> {
    Channels {
        catalogue: zan_catalogue::embedded(),
        read_file,
    }
}

fn day(days: u64) -> Duration {
    Duration::from_hours(24 * days)
}

fn set_time(path: &Path, time: SystemTime) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(time)
        .unwrap();
}

fn stamp(path: &Path) -> PathBuf {
    let mut stamp = path.as_os_str().to_owned();
    stamp.push(USED);
    PathBuf::from(stamp)
}

#[test]
fn the_keep_period_has_a_boundary() {
    let home = Home::new();
    let path = home.toolchain(OLD, 90);
    let request = home.request(30);
    assert_eq!(home.decision(&request, OLD), Decision::Remove);
    let plan = home.plan(&request);
    assert_eq!(plan.toolchains[0].unused_days, Some(90));

    // A use 29 days ago keeps it, and a use 31 days ago does not.
    write_file(&stamp(&path), "");
    set_time(&stamp(&path), home.now - day(29));
    assert_eq!(home.decision(&request, OLD), Decision::Recent);
    set_time(&stamp(&path), home.now - day(31));
    assert_eq!(home.decision(&request, OLD), Decision::Remove);

    // `--keep-days 0` keeps nothing for its age.
    set_time(&stamp(&path), home.now - Duration::from_mins(1));
    assert_eq!(home.decision(&home.request(0), OLD), Decision::Remove);
}

/// A step that makes a root in a home.
type Setup = Box<dyn Fn(&Home)>;

#[test]
fn each_root_kind_keeps_a_toolchain() {
    let cases: Vec<(&str, Setup, RootKind)> = vec![
        (
            "zan default",
            Box::new(|h: &Home| {
                write_file(
                    &h.dirs.config.join("zan.toml"),
                    &format!("[toolchain]\ndefault = \"{OLD}\"\n"),
                );
            }),
            RootKind::Default(Owner::Zan),
        ),
        (
            "elan default",
            Box::new(|h: &Home| {
                write_file(
                    &h.root.join("elan").join("settings.toml"),
                    &format!("version = \"12\"\ndefault_toolchain = \"{OLD}\"\n"),
                );
            }),
            RootKind::Default(Owner::Elan),
        ),
        (
            "zan override",
            Box::new(|h: &Home| {
                write_file(
                    &h.dirs.config.join("overrides.toml"),
                    &format!("[overrides]\n'{}' = \"{OLD}\"\n", h.root.display()),
                );
            }),
            RootKind::Override {
                dir: PathBuf::new(),
                owner: Owner::Zan,
            },
        ),
        (
            "elan override",
            Box::new(|h: &Home| {
                write_file(
                    &h.root.join("elan").join("settings.toml"),
                    &format!(
                        "version = \"12\"\n[overrides]\n'{}' = \"{OLD}\"\n",
                        h.root.display()
                    ),
                );
            }),
            RootKind::Override {
                dir: PathBuf::new(),
                owner: Owner::Elan,
            },
        ),
        (
            "known project",
            Box::new(|h: &Home| {
                let project = h.root.join("proj");
                write_file(&project.join("lean-toolchain"), &format!("{OLD}\n"));
                write_file(
                    &h.root.join("elan").join("known-projects"),
                    &format!("{}\n", project.display()),
                );
            }),
            RootKind::Project(PathBuf::new()),
        ),
    ];
    for (label, setup, expected) in cases {
        let home = Home::new();
        home.toolchain(OLD, 90);
        home.toolchain(NEW, 90);
        setup(&home);
        let request = home.request(30);
        let Decision::InUse(users) = home.decision(&request, OLD) else {
            panic!("{label}: not in use");
        };
        assert_eq!(users.len(), 1, "{label}");
        let same = match (&users[0], &expected) {
            (RootKind::Override { owner: a, dir }, RootKind::Override { owner: b, .. }) => {
                a == b && *dir == home.root
            }
            (RootKind::Project(dir), RootKind::Project(_)) => *dir == home.root.join("proj"),
            (a, b) => a == b,
        };
        assert!(same, "{label}: {users:?}");
        assert_eq!(home.decision(&request, NEW), Decision::Remove, "{label}");
    }
}

#[test]
fn the_environment_and_the_argument_are_roots() {
    let home = Home::new();
    home.toolchain(OLD, 90);
    home.toolchain(NEW, 90);
    let mut request = home.request(30);
    request.zan_toolchain = Some(OLD);
    request.elan_toolchain = Some("");
    request.argument = Some(NEW);
    assert_eq!(
        home.decision(&request, OLD),
        Decision::InUse(vec![RootKind::Environment("ZAN_TOOLCHAIN")])
    );
    assert_eq!(
        home.decision(&request, NEW),
        Decision::InUse(vec![RootKind::Argument])
    );
    request.zan_toolchain = None;
    request.elan_toolchain = Some(OLD);
    assert_eq!(
        home.decision(&request, OLD),
        Decision::InUse(vec![RootKind::Environment("ELAN_TOOLCHAIN")])
    );
}

#[test]
fn a_deleted_project_or_an_edited_file_releases_the_toolchain() {
    let home = Home::new();
    home.toolchain(OLD, 90);
    let project = home.root.join("proj");
    let gone = home.root.join("gone");
    write_file(&project.join("lean-toolchain"), &format!("{OLD}\n"));
    write_file(
        &home.root.join("elan").join("known-projects"),
        &format!("{}\n{}\n", gone.display(), project.display()),
    );
    let request = home.request(30);
    assert!(matches!(home.decision(&request, OLD), Decision::InUse(_)));
    write_file(&project.join("lean-toolchain"), &format!("{NEW}\n"));
    assert_eq!(home.decision(&request, OLD), Decision::Remove);
    fs::remove_dir_all(&project).unwrap();
    assert_eq!(home.decision(&request, OLD), Decision::Remove);
}

#[test]
fn elan_toolchains_are_external() {
    let home = Home::new();
    let elan = home
        .root
        .join("elan")
        .join("toolchains")
        .join(zan_version::dir_name(OLD));
    write_file(
        &elan
            .join("bin")
            .join(if cfg!(windows) { "lean.exe" } else { "lean" }),
        "lean",
    );
    let plan = home.plan(&home.request(30));
    assert_eq!(plan.toolchains, [] as [zan_toolchain::Candidate; 0]);
    assert_eq!(plan.external.len(), 1);
    assert_eq!(plan.external[0].name, OLD);
}

#[test]
fn remove_skips_a_busy_toolchain() {
    let home = Home::new();
    let store = Store::open(&home.dirs.cache).unwrap();
    let busy = home.toolchain(OLD, 90);
    let free = home.toolchain(NEW, 90);
    write_file(&stamp(&free), "");
    let lock = store.lock(|_| {}).unwrap();
    let held = LockOptions::exclusive()
        .try_lock(
            &home
                .dirs
                .toolchains()
                .join(format!("{}.lock", zan_version::dir_name(OLD))),
        )
        .unwrap();
    assert_eq!(remove(&store, &lock, &busy).unwrap(), None);
    assert!(busy.is_dir());
    // The files are copies, so they go at once.
    assert!(remove(&store, &lock, &free).unwrap().unwrap() > 0);
    assert!(!free.exists() && !stamp(&free).exists());
    // A second removal finds nothing.
    assert_eq!(remove(&store, &lock, &free).unwrap(), None);
    // A path outside `toolchains-v1` is never removed.
    let outside = home.root.join("outside");
    fs::create_dir_all(&outside).unwrap();
    assert_eq!(remove(&store, &lock, &outside).unwrap(), None);
    assert!(outside.is_dir());
    drop(held);
    assert!(remove(&store, &lock, &busy).unwrap().is_some());
    assert!(fs::read_dir(store.tmp()).unwrap().next().is_none());
}

#[test]
fn an_elan_link_into_the_store_is_a_root() {
    let home = Home::new();
    let target = home.toolchain(OLD, 90);
    let link = home.root.join("elan").join("toolchains").join("mybuild");
    if !symlink_dir(&target, &link) {
        return;
    }
    let plan = home.plan(&home.request(30));
    let old = plan.toolchains.iter().find(|c| c.name == OLD).unwrap();
    assert_eq!(
        old.decision,
        Decision::InUse(vec![RootKind::Link(link.clone())])
    );
    assert_eq!(
        zan_toolchain::links_to(&home.dirs, &zan_version::dir_name(OLD)),
        std::slice::from_ref(&link)
    );

    // An uninstall refuses to break the link.
    let store = Store::open(&home.dirs.cache).unwrap();
    let remote = zan_toolchain::canonical(OLD, &home.root, zan_catalogue::embedded()).unwrap();
    let err = zan_toolchain::uninstall(&store, &home.dirs, &remote).unwrap_err();
    assert_eq!(err.code(), zan_errors::Code::ToolchainLinked);
    assert!(target.join("bin").join("lean").is_file());

    // A link to a missing target gives an error that names the target.
    let lock = store.lock(|_| {}).unwrap();
    remove(&store, &lock, &target).unwrap().unwrap();
    let name = zan_version::ToolchainName::Local("mybuild".to_owned());
    let err = zan_toolchain::not_found(&home.dirs, &name);
    assert_eq!(err.code(), zan_errors::Code::LinkTargetMissing);
    let diagnostic = err.to_diagnostic();
    assert!(
        diagnostic.message().contains("does not exist"),
        "{diagnostic:?}"
    );
    assert!(
        diagnostic
            .hints()
            .iter()
            .any(|h| h.contains(&format!("zan toolchain install {OLD}"))),
        "{diagnostic:?}"
    );
    // A name without a link is not a release.
    let other = zan_version::ToolchainName::Local("other".to_owned());
    assert_eq!(
        zan_toolchain::not_found(&home.dirs, &other).code(),
        zan_errors::Code::UnknownToolchain
    );
}

/// Make a directory symlink. Windows needs a privilege for it, so a test
/// skips its checks if the link fails there.
fn symlink_dir(target: &Path, link: &Path) -> bool {
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink(target, link);
    #[cfg(windows)]
    let made = std::os::windows::fs::symlink_dir(target, link);
    match made {
        Ok(()) => true,
        Err(_) if cfg!(windows) => false,
        Err(e) => panic!("symlink: {e}"),
    }
}

#[test]
fn mark_used_writes_at_most_one_time_in_an_hour() {
    let home = Home::new();
    let path = home.toolchain(OLD, 90);
    mark_used(&home.dirs, &path);
    let stamp = stamp(&path);
    assert!(stamp.is_file());

    let recent = home.now - Duration::from_mins(10);
    set_time(&stamp, recent);
    mark_used(&home.dirs, &path);
    assert_eq!(fs::metadata(&stamp).unwrap().modified().unwrap(), recent);

    let old = home.now - Duration::from_hours(2);
    set_time(&stamp, old);
    mark_used(&home.dirs, &path);
    assert!(fs::metadata(&stamp).unwrap().modified().unwrap() > old);
    assert_eq!(home.decision(&home.request(30), OLD), Decision::Recent);

    // A toolchain outside the store gets no stamp.
    let elsewhere = home.root.join("elan").join("toolchains").join("x");
    fs::create_dir_all(&elsewhere).unwrap();
    mark_used(&home.dirs, &elsewhere);
    assert!(!stamp_exists(&elsewhere));
}

fn stamp_exists(path: &Path) -> bool {
    stamp(path).exists()
}

#[test]
fn stale_stamps_are_removed() {
    let home = Home::new();
    let store = Store::open(&home.dirs.cache).unwrap();
    let path = home.toolchain(OLD, 1);
    write_file(&stamp(&path), "");
    let stale = home.dirs.toolchains().join(format!("gone{USED}"));
    write_file(&stale, "");
    let lock = store.lock(|_| {}).unwrap();
    assert_eq!(remove_stale_stamps(&home.dirs, &lock).unwrap(), 1);
    assert!(stamp(&path).is_file() && !stale.exists());
}

/// Write a file and make its parent directories.
fn write_file(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// Open a file and keep it open: no other process may delete it. A
/// virus scanner or an editor holds a file this way.
#[cfg(windows)]
fn hold(path: &Path) -> fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)
        .unwrap()
}

#[cfg(windows)]
#[test]
fn a_busy_stamp_does_not_stop_gc() {
    let home = Home::new();
    let store = Store::open(&home.dirs.cache).unwrap();
    let stale = home.dirs.toolchains().join(format!("gone{USED}"));
    write_file(&stale, "");
    let lock = store.lock(|_| {}).unwrap();

    // Another process has the stamp open: it stays for the next gc.
    let held = hold(&stale);
    assert_eq!(remove_stale_stamps(&home.dirs, &lock).unwrap(), 0);
    assert!(stale.exists());
    drop(held);
    assert_eq!(remove_stale_stamps(&home.dirs, &lock).unwrap(), 1);

    // A delete of a file that another process has open with all sharing
    // is pending until the handle closes. A second delete must not fail.
    write_file(&stale, "");
    let open = fs::File::open(&stale).unwrap();
    fs::remove_file(&stale).unwrap();
    assert_eq!(remove_stale_stamps(&home.dirs, &lock).unwrap(), 0);
    drop(open);
    assert!(!stale.exists());
}

#[cfg(windows)]
#[test]
fn a_toolchain_with_an_open_file_stays_whole() {
    let home = Home::new();
    let store = Store::open(&home.dirs.cache).unwrap();
    let path = home.toolchain(OLD, 90);
    write_file(&stamp(&path), "");
    let lean = path.join("bin").join("lean");
    let held = hold(&lean);

    let remote = zan_toolchain::canonical(OLD, &home.root, zan_catalogue::embedded()).unwrap();
    let err = zan_toolchain::uninstall(&store, &home.dirs, &remote).unwrap_err();
    assert_eq!(err.code(), zan_errors::Code::DirInUse);
    assert!(err.to_string().contains("another process uses a file in"));
    let lock = store.lock(|_| {}).unwrap();
    assert_eq!(remove(&store, &lock, &path).unwrap(), None);
    drop(lock);

    // Nothing is half removed.
    assert_eq!(fs::read_to_string(&lean).unwrap(), "lean");
    assert!(path.join(RECEIPT).is_file() && stamp(&path).is_file());
    assert!(fs::read_dir(store.tmp()).unwrap().next().is_none());

    drop(held);
    zan_toolchain::uninstall(&store, &home.dirs, &remote).unwrap();
    assert!(!path.exists() && !stamp(&path).exists());
}

#[test]
fn the_toolchain_of_the_current_directory_is_a_root() {
    let home = Home::new();
    home.toolchain(OLD, 90);
    let project = home.root.join("proj");
    let file = project.join("lean-toolchain");
    let deep = project.join("Proj");
    fs::create_dir_all(&deep).unwrap();
    write_file(&file, &format!("{OLD}\n"));
    let current = Decision::InUse(vec![RootKind::Current(file.clone())]);

    // The walk goes up, and an argument or a variable does not hide the
    // project.
    let mut request = home.request(0);
    assert_eq!(home.decision(&request, OLD), Decision::Remove);
    request.cwd = &project;
    assert_eq!(home.decision(&request, OLD), current);
    request.cwd = &deep;
    request.argument = Some(NEW);
    request.zan_toolchain = Some(NEW);
    assert_eq!(home.decision(&request, OLD), current);

    // The project is one root, also when elan knows it.
    write_file(
        &home.root.join("elan").join("known-projects"),
        &format!("{}\n", project.display()),
    );
    assert_eq!(home.decision(&request, OLD), current);

    // An override wins over the file, as it does for a proxy.
    write_file(
        &home.dirs.config.join("overrides.toml"),
        &format!("[overrides]\n'{}' = \"{NEW}\"\n", project.display()),
    );
    fs::remove_file(home.root.join("elan").join("known-projects")).unwrap();
    assert_eq!(home.decision(&request, OLD), Decision::Remove);

    // A directory in a toolchain keeps that toolchain.
    let inside = home.toolchain(OLD, 90);
    let bin = inside.join("bin");
    request.cwd = &bin;
    assert_eq!(
        home.decision(&request, OLD),
        Decision::InUse(vec![RootKind::Current(inside.clone())])
    );
}

/// The users that `elan toolchain gc` gives for `toolchain`.
fn users_of<'a>(used: &'a [(String, String)], toolchain: &str) -> Vec<&'a str> {
    used.iter()
        .filter(|(_, t)| t == toolchain)
        .map(|(user, _)| user.as_str())
        .collect()
}

#[test]
fn both_commands_count_the_projects_of_both_records() {
    // With no elan home, only the record of zan has the project.
    let mut home = Home::new();
    home.toolchain(OLD, 90);
    home.toolchain(NEW, 90);
    let project = home.project("proj", OLD);
    let shown = project.display().to_string();
    let projects = home.record(&[(&project, OLD)]);
    let elan_home = home.dirs.elan_home.take();
    let in_use = Decision::InUse(vec![RootKind::Project(project.clone())]);
    {
        let mut request = home.request(30);
        request.projects = &projects;
        assert_eq!(home.decision(&request, OLD), in_use);
        let (unused, used) = home.elan_gc(&request);
        assert_eq!(unused, [NEW]);
        assert_eq!(used, [(shown.clone(), OLD.to_owned())]);
    }

    // An elan home with no `known-projects` changes nothing.
    home.dirs.elan_home = elan_home;
    let mut request = home.request(30);
    request.projects = &projects;
    assert_eq!(home.elan_gc(&request).0, [NEW]);

    // A project in both records is one user, and a project that only elan
    // knows is a user too.
    let other = home.project("other", NEW);
    home.known(&[&project, &other]);
    assert_eq!(home.decision(&request, OLD), in_use);
    let (unused, used) = home.elan_gc(&request);
    assert_eq!(unused, [] as [String; 0]);
    assert_eq!(users_of(&used, OLD), [shown.as_str()]);
    assert_eq!(users_of(&used, NEW), [other.display().to_string()]);
}

#[test]
fn a_project_through_a_link_is_one_user() {
    let home = Home::new();
    home.toolchain(OLD, 90);
    let project = home.project("proj", OLD);
    let link = home.root.join("link");
    if !symlink_dir(&project, &link) {
        return;
    }
    // elan writes the path of the link, and zan the real path.
    home.known(&[&link]);
    let projects = home.record(&[(&project, OLD)]);
    let mut request = home.request(30);
    request.projects = &projects;
    assert_eq!(
        home.decision(&request, OLD),
        Decision::InUse(vec![RootKind::Project(project)])
    );
    let (unused, used) = home.elan_gc(&request);
    assert_eq!(unused, [] as [String; 0]);
    assert_eq!(users_of(&used, OLD), [link.display().to_string()]);
}

#[cfg(windows)]
#[test]
fn the_case_of_a_path_does_not_matter_on_windows() {
    let home = Home::new();
    home.toolchain(OLD, 90);
    let project = home.project("Proj", OLD);
    let lower = PathBuf::from(project.display().to_string().to_lowercase());
    let verbatim = fs::canonicalize(&project).unwrap();
    home.known(&[&lower, &verbatim]);
    let projects = home.record(&[(&project, OLD)]);
    let mut request = home.request(30);
    request.projects = &projects;
    let gone = |request: &GcRequest<'_>| home.elan_gc(request).1.len();
    assert_eq!(gone(&request), 1);
    // The record of zan finds the toolchain of a missing directory too.
    fs::remove_dir_all(&project).unwrap();
    assert_eq!(gone(&request), 1);
}

#[test]
fn the_file_of_a_project_comes_before_the_record() {
    let home = Home::new();
    home.toolchain(OLD, 90);
    home.toolchain(NEW, 90);
    let project = home.project("proj", OLD);
    let projects = home.record(&[(&project, OLD)]);
    let mut request = home.request(30);
    request.projects = &projects;

    // The project changed its toolchain, and nothing ran in it since then.
    home.project("proj", NEW);
    assert_eq!(home.decision(&request, OLD), Decision::Remove);
    assert_eq!(home.elan_gc(&request).0, [OLD]);

    // A file with no valid name uses nothing, as in elan.
    home.project("proj", "");
    assert_eq!(home.elan_gc(&request).0, [OLD, NEW]);

    // The directory is gone: zan keeps the toolchain of the last use, in
    // both commands. elan does not know that toolchain.
    fs::remove_dir_all(&project).unwrap();
    assert_eq!(
        home.decision(&request, OLD),
        Decision::InUse(vec![RootKind::MissingProject(project.clone())])
    );
    let (unused, used) = home.elan_gc(&request);
    assert_eq!(unused, [NEW]);
    assert_eq!(users_of(&used, OLD), [project.display().to_string()]);
    request.projects = &[];
    home.known(&[&project]);
    assert_eq!(home.elan_gc(&request).0, [OLD, NEW]);

    // After the keep period the project is not in the record any more.
    let later = home.now + day(31);
    let left = projects::load(&home.root.join("data"), day(30), later).unwrap();
    assert_eq!(left, []);
}

#[test]
fn a_channel_uses_the_release_that_zan_runs() {
    let home = Home::new();
    home.toolchain(OLD, 90);
    home.toolchain(NEW, 90);
    let mathlib = "leanprover-community/mathlib4:lean-toolchain";
    let project = home.project("proj", mathlib);
    // The project used NEW when the file of Mathlib named it.
    let projects = home.record(&[(&project, NEW)]);
    let mut request = home.request(30);
    request.projects = &projects;
    assert_eq!(home.decision(&request, NEW), Decision::Remove);
    assert_eq!(home.elan_gc(&request).0, [NEW]);

    // zan cannot read the file: the last use counts.
    home.project("proj", "owner/private:lean-toolchain");
    assert_eq!(home.decision(&request, OLD), Decision::Remove);
    assert_eq!(home.elan_gc(&request).0, [OLD]);
    let cwd = request.cwd;
    request.cwd = &project;
    assert!(matches!(home.decision(&request, NEW), Decision::InUse(_)));
    request.cwd = cwd;

    // `stable` is the release of the catalogue, and the newest installed
    // release if zan is offline.
    let stable = zan_toolchain::canonical("stable", &home.root, zan_catalogue::embedded())
        .unwrap()
        .to_string();
    home.project("proj", "stable");
    home.toolchain(&stable, 90);
    let newest = "leanprover/lean4:v4.99.0";
    home.toolchain(newest, 90);
    for (offline, name) in [(false, stable.as_str()), (true, newest)] {
        request.offline = offline;
        let Decision::InUse(_) = home.decision(&request, name) else {
            panic!("{name} is not in use");
        };
        let (unused, used) = home.elan_gc(&request);
        assert_eq!(users_of(&used, name), [project.display().to_string()]);
        assert_eq!(used.len(), 1);
        assert!(!unused.iter().any(|n| n == name));
        assert!(unused.iter().any(|n| n == OLD));
    }
}

#[test]
fn a_record_that_zan_cannot_read_makes_no_toolchain_unused() {
    let home = Home::new();
    home.toolchain(OLD, 90);
    // The bytes are not UTF-8.
    let file = home.root.join("elan").join("known-projects");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, b"/a\xff\n").unwrap();
    let settings = Settings::load(&home.dirs).unwrap();
    let request = home.request(30);
    let error = plan(&home.dirs, &settings, channels(&mathlib_file), &request).unwrap_err();
    assert!(error.to_string().contains("known-projects"), "{error}");
}

#[test]
fn a_link_of_elan_and_an_override_of_zan_are_users() {
    let home = Home::new();
    let target = home.toolchain(OLD, 90);
    home.toolchain(NEW, 90);
    let link = home.root.join("elan").join("toolchains").join("mybuild");
    if !symlink_dir(&target, &link) {
        return;
    }
    write_file(
        &home.dirs.config.join("overrides.toml"),
        "[overrides]\n'/work' = \"v4.37.1\"\n",
    );
    let (unused, used) = home.elan_gc(&home.request(30));
    assert_eq!(unused, [] as [String; 0]);
    assert_eq!(users_of(&used, OLD), [format!("{} (link)", link.display())]);
    assert_eq!(users_of(&used, NEW).len(), 1);
}
