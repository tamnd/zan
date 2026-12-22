//! The record of projects in `$ZAN_HOME`: the journal of the proxies, the
//! fold and the keep period. No test uses the network.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use zan_toolchain::projects::{self, Project, Use};

const OLD: &str = "leanprover/lean4:v4.35.0";
const NEW: &str = "leanprover/lean4:v4.37.1";
const KEEP: Duration = Duration::from_hours(24 * 30);
const DAY: Duration = Duration::from_hours(24);

/// A temporary `$ZAN_HOME` and a place for projects.
struct Home {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Home {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        // The record has no `\\?\` prefix on Windows.
        let root = match root.to_str().unwrap().strip_prefix(r"\\?\") {
            Some(plain) => PathBuf::from(plain),
            None => root,
        };
        Self { _tmp: tmp, root }
    }

    fn data(&self) -> PathBuf {
        self.root.join("data")
    }

    /// Make a project with a `lean-toolchain` file, and give its path.
    fn project(&self, name: &str, toolchain: &str) -> PathBuf {
        let dir = self.root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("lean-toolchain"), format!("{toolchain}\n")).unwrap();
        dir
    }

    fn note(&self, project: &Path, toolchain: &str, now: SystemTime) {
        projects::note_use(
            &self.data(),
            Use {
                project,
                toolchain,
                now,
            },
        );
    }

    fn update(&self, now: SystemTime) -> Vec<Project> {
        projects::update(&self.data(), KEEP, now, None).unwrap()
    }
}

fn paths(projects: &[Project]) -> Vec<&Path> {
    projects.iter().map(|p| p.path.as_path()).collect()
}

#[test]
fn two_projects_are_recorded_once_a_day() {
    let home = Home::new();
    let now = SystemTime::now();
    let a = home.project("a", OLD);
    let b = home.project("b", NEW);
    for _ in 0..3 {
        home.note(&a, OLD, now);
        home.note(&b, NEW, now);
    }
    let journal = fs::read_to_string(home.data().join(projects::JOURNAL)).unwrap();
    assert_eq!(journal.lines().count(), 2, "{journal}");

    // A read before the fold sees the journal, and writes nothing.
    let loaded = projects::load(&home.data(), KEEP, now).unwrap();
    assert_eq!(paths(&loaded), [a.as_path(), b.as_path()]);
    assert!(!home.data().join(projects::FILE).exists());

    let record = home.update(now);
    assert_eq!(record, loaded);
    assert_eq!(record[1].toolchain, NEW);
    assert!(!home.data().join(projects::JOURNAL).exists());

    // A day later the proxy writes a line again.
    home.note(&a, NEW, now + DAY);
    let record = home.update(now + DAY);
    assert_eq!(record[0].toolchain, NEW);
}

#[test]
fn a_moved_project_keeps_its_old_path_for_the_keep_period() {
    let home = Home::new();
    let now = SystemTime::now();
    let old = home.project("old", OLD);
    home.note(&old, OLD, now);
    home.update(now);

    let new = home.root.join("new");
    fs::rename(&old, &new).unwrap();
    home.note(&new, OLD, now + DAY);
    let record = home.update(now + DAY);
    assert_eq!(paths(&record), [new.as_path(), old.as_path()]);
    assert!(!record[1].present());

    // The old path goes when nobody used it in the keep period. The new
    // path stays, because its directory is present.
    let record = home.update(now + KEEP + DAY);
    assert_eq!(paths(&record), [new.as_path()]);
}

#[test]
fn a_deleted_project_goes_after_the_keep_period() {
    let home = Home::new();
    let now = SystemTime::now();
    let gone = home.project("gone", OLD);
    home.note(&gone, OLD, now);
    home.update(now);
    fs::remove_dir_all(&gone).unwrap();

    let record = home.update(now + KEEP - DAY);
    assert_eq!(paths(&record), [gone.as_path()]);
    assert_eq!(record[0].toolchain, OLD);
    assert_eq!(home.update(now + KEEP), Vec::new());
}

#[test]
fn a_newer_record_is_an_error_and_stays() {
    let home = Home::new();
    fs::create_dir_all(home.data()).unwrap();
    let file = home.data().join(projects::FILE);
    fs::write(&file, r#"{"version": 2, "projects": []}"#).unwrap();
    let error = projects::update(&home.data(), KEEP, SystemTime::now(), None).unwrap_err();
    assert_eq!(error.code(), zan_errors::Code::ProjectsUnreadable);
    assert!(
        error.to_string().contains("a newer zan wrote it"),
        "{error}"
    );
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        r#"{"version": 2, "projects": []}"#
    );
}

// Many proxies write to the journal while folds run. Each use reaches the
// record.
#[test]
fn no_use_is_lost_while_folds_run() {
    let home = Home::new();
    let now = SystemTime::now();
    let dirs: Vec<PathBuf> = (0..64)
        .map(|i| home.project(&format!("p{i}"), OLD))
        .collect();
    std::thread::scope(|scope| {
        for chunk in dirs.chunks(8) {
            let home = &home;
            scope.spawn(move || {
                for dir in chunk {
                    home.note(dir, OLD, now);
                }
            });
        }
        scope.spawn(|| {
            for _ in 0..20 {
                home.update(now);
            }
        });
    });
    let record = home.update(now);
    assert_eq!(record.len(), dirs.len());
}
