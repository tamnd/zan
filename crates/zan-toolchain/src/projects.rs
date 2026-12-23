//! The record of the projects that zan uses, in `$ZAN_HOME`.
//!
//! `zan gc` keeps the data that a project needs: its toolchain and its
//! Mathlib archives. So zan records each project that it works in. The
//! record is user state, not cache, so it is in `$ZAN_HOME` and
//! `zan cache clean` does not remove it.
//!
//! - `projects.json` holds one entry for each project: the canonical
//!   path, the toolchain and the time of the last use. Only a process that
//!   holds `projects.lock` writes it, and it writes a new file and renames
//!   it.
//! - `projects.journal` gets one short JSON line for each use. The proxies
//!   append to it, and so do the commands that make or change a project,
//!   such as `zan new` and `zan add`. zan writes at most one line in a day
//!   for each project and toolchain. A stamp file in `projects-used/`
//!   records that it did, so on most runs zan only reads the time of the
//!   stamp.
//!
//! `zan gc` and `zan cache get` fold the journal into `projects.json`
//! under the lock. At that time zan drops a project whose directory has no
//! `lean-toolchain` file and that nobody used in the keep period. A missing
//! directory alone is not enough, because it can be on a disk that is not
//! mounted now.
//!
//! A reader keeps the fields of an entry that it does not know, so a later
//! zan can add fields, for example the trees that a project links.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::{Map, Value, json};
use zan_fs::LockOptions;

use crate::Error;
use crate::active::simplify;

/// The file of the record in `$ZAN_HOME`.
pub const FILE: &str = "projects.json";

/// The file in `$ZAN_HOME` that the proxies append to.
pub const JOURNAL: &str = "projects.journal";

/// The journal while a fold reads it.
const FOLDING: &str = "projects.journal.fold";

/// The lock of [`FILE`].
const LOCK: &str = "projects.lock";

/// The lock of [`JOURNAL`]. A proxy holds it shared while it appends a
/// line, and a fold holds it exclusively while it renames the journal. So
/// no line goes into a journal that a fold has already read.
const JOURNAL_LOCK: &str = "projects.journal.lock";

/// The directory of the stamps that limit the lines in the journal.
const STAMPS: &str = "projects-used";

/// The version of the format of [`FILE`].
const VERSION: u64 = 1;

/// A proxy writes at most one line in this period for each project and
/// toolchain.
const STAMP_PERIOD: Duration = Duration::from_hours(24);

/// A fold removes the stamps that are older than this.
const STAMP_AGE: Duration = Duration::from_hours(48);

/// A project in the record.
#[derive(Debug, Clone, PartialEq)]
pub struct Project {
    /// The canonical path of the project directory.
    pub path: PathBuf,
    /// The canonical name of the toolchain of the last use.
    pub toolchain: String,
    /// The time of the last use.
    pub last_used: SystemTime,
    /// The fields that this zan does not know.
    extra: Map<String, Value>,
}

impl Project {
    /// The directory has a `lean-toolchain` file now.
    pub fn present(&self) -> bool {
        self.path.join("lean-toolchain").is_file()
    }

    /// The project stays in the record at `now`: its directory is present,
    /// or somebody used it in the last `keep`.
    pub fn alive(&self, keep: Duration, now: SystemTime) -> bool {
        self.present() || now.duration_since(self.last_used).unwrap_or_default() < keep
    }
}

/// One use of a project.
#[derive(Debug, Clone, Copy)]
pub struct Use<'a> {
    /// The project directory. zan makes the path canonical.
    pub project: &'a Path,
    /// The canonical name of the toolchain.
    pub toolchain: &'a str,
    /// The time of the use.
    pub now: SystemTime,
}

/// Record a use from a proxy. This is fast when the stamp of the project
/// and the toolchain is less than a day old: then it only reads the time
/// of the stamp. Else it appends one line to the journal.
///
/// Errors are ignored: a missing line only makes a project look older, and
/// a proxy must not fail for it.
pub fn note_use(home: &Path, used: Use<'_>) {
    let stamps = home.join(STAMPS);
    let stamp = stamps.join(stamp_name(used.project, used.toolchain));
    if let Ok(meta) = fs::metadata(&stamp)
        && let Ok(time) = meta.modified()
        && used
            .now
            .duration_since(time)
            .is_ok_and(|age| age < STAMP_PERIOD)
    {
        return;
    }
    if append(home, used).is_err() {
        return;
    }
    let _ = fs::create_dir_all(&stamps);
    if let Ok(file) = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&stamp)
    {
        let _ = file.set_modified(used.now);
    }
}

/// Append the line of a use to the journal. On all systems zan opens the
/// file in append mode and writes the line with one call, so lines from
/// two processes do not mix. The shared lock keeps a fold from renaming
/// the journal between the open and the write.
fn append(home: &Path, used: Use<'_>) -> io::Result<()> {
    let path = simplify(fs::canonicalize(used.project)?);
    let Some(text) = path.to_str() else {
        return Err(io::Error::other("the path is not UTF-8"));
    };
    let mut line = serde_json::to_vec(&json!({
        "path": text,
        "toolchain": used.toolchain,
        "time": seconds(used.now),
    }))?;
    line.push(b'\n');
    fs::create_dir_all(home)?;
    let _lock = LockOptions::shared()
        .lock(&home.join(JOURNAL_LOCK), |_| {})
        .map_err(|e| io::Error::other(e.to_string()))?;
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join(JOURNAL))?
        .write_all(&line)
}

/// The name of the stamp of a project and a toolchain: a hash of the path
/// as the proxy found it, and of the name.
fn stamp_name(project: &Path, toolchain: &str) -> String {
    let mut bytes = project.as_os_str().as_encoded_bytes().to_vec();
    bytes.push(0);
    bytes.extend_from_slice(toolchain.as_bytes());
    format!("{:016x}", zan_hash::bytes_hash(&bytes))
}

/// Read the record and the journal, and give the projects that stay at
/// `now` with the keep period `keep`. This writes nothing and takes no
/// lock, so `zan gc --dry-run` uses it.
///
/// An error means that zan cannot tell which projects exist. A missing
/// file is not an error.
pub fn load(home: &Path, keep: Duration, now: SystemTime) -> Result<Vec<Project>, Error> {
    let mut projects = read(home)?;
    for name in [FOLDING, JOURNAL] {
        fold(&mut projects, &home.join(name))?;
    }
    Ok(alive(projects, keep, now))
}

/// Fold the journal into the record, add `used` if it is set, drop the
/// projects that do not stay (see [`Project::alive`]) and write the
/// record. Gives the projects that stay.
///
/// zan holds `projects.lock` while it does this. An error means that zan
/// cannot tell which projects exist.
pub fn update(
    home: &Path,
    keep: Duration,
    now: SystemTime,
    used: Option<Use<'_>>,
) -> Result<Vec<Project>, Error> {
    fs::create_dir_all(home).map_err(Error::io("create", home))?;
    let _lock = LockOptions::exclusive()
        .lock(&home.join(LOCK), |_| {})
        .map_err(Error::Lock)?;
    let mut projects = read(home)?;
    let folding = home.join(FOLDING);
    let journal = home.join(JOURNAL);
    // A fold that stopped before its end left this file. Fold it again:
    // the newest time of each project wins, so a second fold changes
    // nothing. A rename of the journal now would replace the file before
    // its lines are in the record. So zan only reads the journal this
    // time, and the next update renames it.
    if fold(&mut projects, &folding)? {
        fold(&mut projects, &journal)?;
    } else {
        let renamed = {
            let _lock = LockOptions::exclusive()
                .lock(&home.join(JOURNAL_LOCK), |_| {})
                .map_err(Error::Lock)?;
            zan_fs::rename(&journal, &folding)
        };
        match renamed {
            Ok(()) => {
                fold(&mut projects, &folding)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io("rename", &journal)(e)),
        }
    }
    if let Some(used) = used {
        let path = fs::canonicalize(used.project)
            .map(simplify)
            .map_err(Error::io("read", used.project))?;
        merge(&mut projects, path, used.toolchain, used.now);
    }
    let projects = alive(projects, keep, now);
    let file = home.join(FILE);
    zan_fs::write_atomic(&file, &encode(&projects)).map_err(|e| Error::Io {
        op: "write",
        path: file.clone(),
        source: e.into(),
    })?;
    match zan_fs::remove_file(&folding) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(Error::io("remove", &folding)(e)),
    }
    remove_old_stamps(&home.join(STAMPS), now);
    Ok(projects)
}

/// The projects that stay, sorted by path.
fn alive(projects: BTreeMap<PathBuf, Project>, keep: Duration, now: SystemTime) -> Vec<Project> {
    projects
        .into_values()
        .filter(|p| p.alive(keep, now))
        .collect()
}

/// Read `projects.json`. A missing file is an empty record.
fn read(home: &Path) -> Result<BTreeMap<PathBuf, Project>, Error> {
    let path = home.join(FILE);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => {
            return Err(Error::Projects {
                path,
                message: format!("zan cannot read it: {e}"),
            });
        }
    };
    decode(&bytes).map_err(|message| Error::Projects { path, message })
}

/// Decode the record.
fn decode(bytes: &[u8]) -> Result<BTreeMap<PathBuf, Project>, String> {
    let value: Value =
        serde_json::from_slice(bytes).map_err(|e| format!("it is not valid JSON: {e}"))?;
    let version = value.get("version").and_then(Value::as_u64);
    match version {
        Some(VERSION) => {}
        Some(v) if v > VERSION => {
            return Err(format!(
                "a newer zan wrote it (version {v}), and this zan reads version {VERSION}"
            ));
        }
        _ => return Err("it has no valid `version`".to_owned()),
    }
    let list = value
        .get("projects")
        .and_then(Value::as_array)
        .ok_or("it has no `projects` list")?;
    let mut projects = BTreeMap::new();
    for (i, entry) in list.iter().enumerate() {
        let project = entry_of(entry).ok_or_else(|| format!("project {} is not valid", i + 1))?;
        projects.insert(project.path.clone(), project);
    }
    Ok(projects)
}

/// A project from an entry of `projects.json`.
fn entry_of(entry: &Value) -> Option<Project> {
    let mut extra = entry.as_object()?.clone();
    let path = PathBuf::from(extra.remove("path")?.as_str()?);
    let toolchain = extra.remove("toolchain")?.as_str()?.to_owned();
    let last_used = time(extra.remove("last_used")?.as_u64()?);
    Some(Project {
        path,
        toolchain,
        last_used,
        extra,
    })
}

/// Encode the record.
fn encode(projects: &[Project]) -> Vec<u8> {
    let list: Vec<Value> = projects
        .iter()
        .map(|p| {
            let mut entry = p.extra.clone();
            entry.insert("path".into(), p.path.to_string_lossy().into());
            entry.insert("toolchain".into(), p.toolchain.clone().into());
            entry.insert("last_used".into(), seconds(p.last_used).into());
            Value::Object(entry)
        })
        .collect();
    let mut bytes = serde_json::to_vec_pretty(&json!({
        "version": VERSION,
        "projects": list,
    }))
    .unwrap_or_default();
    bytes.push(b'\n');
    bytes
}

/// Add the lines of a journal file to `projects`. A line that is not
/// valid, for example the end of a line that a crash cut, is skipped. A
/// missing file adds nothing. Gives whether the file exists.
fn fold(projects: &mut BTreeMap<PathBuf, Project>, path: &Path) -> Result<bool, Error> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(Error::Projects {
                path: path.to_path_buf(),
                message: format!("zan cannot read it: {e}"),
            });
        }
    };
    for line in bytes.split(|&b| b == b'\n') {
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let (Some(path), Some(toolchain), Some(at)) = (
            value.get("path").and_then(Value::as_str),
            value.get("toolchain").and_then(Value::as_str),
            value.get("time").and_then(Value::as_u64),
        ) else {
            continue;
        };
        merge(projects, PathBuf::from(path), toolchain, time(at));
    }
    Ok(true)
}

/// Add a use to `projects`. The newest use gives the toolchain.
fn merge(
    projects: &mut BTreeMap<PathBuf, Project>,
    path: PathBuf,
    toolchain: &str,
    at: SystemTime,
) {
    match projects.get_mut(&path) {
        Some(project) if project.last_used > at => {}
        Some(project) => {
            project.last_used = at;
            toolchain.clone_into(&mut project.toolchain);
        }
        None => {
            projects.insert(
                path.clone(),
                Project {
                    path,
                    toolchain: toolchain.to_owned(),
                    last_used: at,
                    extra: Map::new(),
                },
            );
        }
    }
}

/// Remove the stamps that are older than [`STAMP_AGE`]. Errors are
/// ignored, because a stamp only saves a line in the journal.
fn remove_old_stamps(dir: &Path, now: SystemTime) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age > STAMP_AGE));
        if old {
            zan_fs::clean_file(entry.path());
        }
    }
}

/// The seconds since the Unix epoch.
fn seconds(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The time of a number of seconds since the Unix epoch.
fn time(seconds: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: Duration = Duration::from_hours(24);

    fn project(root: &Path, name: &str) -> PathBuf {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("lean-toolchain"), "leanprover/lean4:v4.37.1\n").unwrap();
        simplify(fs::canonicalize(dir).unwrap())
    }

    fn at(days: u64) -> SystemTime {
        time(1_800_000_000) + DAY * u32::try_from(days).unwrap()
    }

    #[test]
    fn the_journal_folds_into_the_record() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let a = project(tmp.path(), "a");
        let use_a = |toolchain, now| Use {
            project: &a,
            toolchain,
            now,
        };
        note_use(&home, use_a("leanprover/lean4:v4.36.0", at(0)));
        // The stamp stops a second line on the same day.
        note_use(
            &home,
            use_a("leanprover/lean4:v4.36.0", at(0) + Duration::from_hours(3)),
        );
        // Another toolchain has its own stamp.
        note_use(
            &home,
            use_a("leanprover/lean4:v4.37.1", at(0) + Duration::from_hours(5)),
        );
        let journal = fs::read_to_string(home.join(JOURNAL)).unwrap();
        assert_eq!(journal.lines().count(), 2, "{journal}");

        let loaded = load(&home, DAY * 30, at(1)).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].path, a);
        assert_eq!(loaded[0].toolchain, "leanprover/lean4:v4.37.1");
        assert_eq!(loaded[0].last_used, at(0) + Duration::from_hours(5));
        // `load` writes nothing.
        assert!(!home.join(FILE).exists());

        let updated = update(&home, DAY * 30, at(1), None).unwrap();
        assert_eq!(updated, loaded);
        assert!(!home.join(JOURNAL).exists());
        assert!(!home.join(FOLDING).exists());
        assert_eq!(load(&home, DAY * 30, at(1)).unwrap(), loaded);
    }

    #[test]
    fn a_left_over_fold_keeps_the_journal_until_the_record_has_it() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let a = project(tmp.path(), "a");
        let b = project(tmp.path(), "b");
        let line = |dir: &Path| {
            let mut line = serde_json::to_vec(&json!({
                "path": dir.to_str().unwrap(),
                "toolchain": "leanprover/lean4:v4.37.1",
                "time": seconds(at(0)),
            }))
            .unwrap();
            line.push(b'\n');
            line
        };
        // A crash stopped a fold after the rename: the old journal is the
        // fold file, and a proxy then wrote a new journal.
        fs::write(home.join(FOLDING), line(&a)).unwrap();
        fs::write(home.join(JOURNAL), line(&b)).unwrap();

        let both = [a.as_path(), b.as_path()];
        let updated = update(&home, DAY * 30, at(1), None).unwrap();
        let paths: Vec<&Path> = updated.iter().map(|p| p.path.as_path()).collect();
        assert_eq!(paths, both);
        // The record has both lines, and the journal stays in place.
        assert!(!home.join(FOLDING).exists());
        assert_eq!(fs::read(home.join(JOURNAL)).unwrap(), line(&b));
        let back = read(&home).unwrap();
        assert_eq!(back.keys().map(PathBuf::as_path).collect::<Vec<_>>(), both);

        // The next update folds the journal as usual.
        assert_eq!(update(&home, DAY * 30, at(1), None).unwrap(), updated);
        assert!(!home.join(JOURNAL).exists());
        assert!(!home.join(FOLDING).exists());
    }

    #[test]
    fn a_missing_project_stays_for_the_keep_period() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let a = project(tmp.path(), "a");
        let b = project(tmp.path(), "b");
        for dir in [&a, &b] {
            let used = Use {
                project: dir,
                toolchain: "leanprover/lean4:v4.37.1",
                now: at(0),
            };
            update(&home, DAY * 30, at(0), Some(used)).unwrap();
        }
        fs::remove_dir_all(&a).unwrap();
        // A present project stays after the keep period.
        let left = update(&home, DAY * 30, at(29), None).unwrap();
        assert_eq!(left.len(), 2);
        let left = update(&home, DAY * 30, at(30), None).unwrap();
        let paths: Vec<&Path> = left.iter().map(|p| p.path.as_path()).collect();
        assert_eq!(paths, [b.as_path()]);
    }

    #[test]
    fn a_damaged_record_is_an_error_and_unknown_fields_stay() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        fs::write(home.join(FILE), "{\"projects\": [").unwrap();
        let err = load(home, DAY, at(0)).unwrap_err();
        assert!(matches!(err, Error::Projects { .. }), "{err:?}");
        assert!(update(home, DAY, at(0), None).is_err());

        fs::write(home.join(FILE), "{\"version\": 2, \"projects\": []}").unwrap();
        let err = load(home, DAY, at(0)).unwrap_err().to_string();
        assert!(err.contains("a newer zan"), "{err}");

        let a = project(tmp.path(), "a");
        let text = json!({
            "version": 1,
            "projects": [{
                "path": a.to_str().unwrap(),
                "toolchain": "leanprover/lean4:v4.37.1",
                "last_used": seconds(at(0)),
                "trees": ["t1"],
            }],
        });
        fs::write(home.join(FILE), text.to_string()).unwrap();
        // A cut line in the journal is skipped.
        fs::write(home.join(JOURNAL), "{\"path\": \"/x\", \"tool").unwrap();
        update(home, DAY, at(1), None).unwrap();
        let back: Value = serde_json::from_slice(&fs::read(home.join(FILE)).unwrap()).unwrap();
        assert_eq!(back["projects"][0]["trees"], json!(["t1"]));
        assert_eq!(back["projects"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_stopped_fold_is_folded_again() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let a = project(tmp.path(), "a");
        fs::create_dir_all(&home).unwrap();
        let line = json!({"path": a.to_str().unwrap(), "toolchain": "x", "time": seconds(at(2))});
        fs::write(home.join(FOLDING), format!("{line}\n")).unwrap();
        let left = update(&home, DAY, at(2), None).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].last_used, at(2));
        assert!(!home.join(FOLDING).exists());
    }
}
