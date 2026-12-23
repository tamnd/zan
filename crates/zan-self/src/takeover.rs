//! `zan self install --as-elan` and `zan elan restore`.
//!
//! The Lean extension of VS Code always puts `~/.elan/bin` first on `PATH`,
//! so it runs zan only if the programs there are zan. In a takeover, zan
//! puts itself at the name of each program of elan in `$ELAN_HOME/bin`. It
//! keeps the files of elan in `$ELAN_HOME/zan-takeover`, and it writes a
//! list of its changes to `$ELAN_HOME/zan-takeover.json`. [`restore`] undoes
//! the changes. A file next to the files of elan tells a user with no zan
//! how to do that by hand.
//!
//! A kill at any point must leave programs that work, and a state that
//! [`take_over`] can finish and that [`restore`] can undo:
//!
//! - zan writes the list before it changes a program.
//! - The kept file is a hard link to the file of elan, so it exists before
//!   the name changes, and it keeps its bytes, mode and time.
//! - Each name changes with one rename. Windows cannot rename over a program
//!   that runs, so there zan first renames the old one. A kill between these
//!   two renames leaves no program at that name until zan runs again.
//! - [`restore`] removes the list last. A name that has its file of elan
//!   again needs no more work.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use zan_fetch::Sha256;

use crate::proxies::is_zan_binary;
use crate::replace::{cleanup_old, put, relink, same_file, temp_path};
use crate::uninstall::{elan_home, remove_file};
use crate::{ELAN_PROXY, Error, Version, lock};

/// The list of the changes, in the home of elan.
pub const TAKEOVER: &str = "zan-takeover.json";

/// The directory with the files of elan, in the home of elan.
const ORIGINALS: &str = "zan-takeover";

/// A file in [`ORIGINALS`] for a user who removed zan before the restore, as
/// `brew uninstall` does.
const README: &str = "README.txt";

const README_TEXT: &str = r#"These are the programs of elan. `zan self install --as-elan` put zan at their
names in ../bin, so that the Lean extension of VS Code uses zan.

To give the names back to elan, run `zan elan restore`. Do this before you
remove zan.

If zan is not on this computer, do it by hand:

1. Move each program in this directory to ../bin, over the file there.
2. ../zan-takeover.json is a list of names. The names with "original": false
   are programs that elan did not have. Delete them from ../bin.
3. Delete ../zan-takeover.json and this directory.
"#;

/// A file in `$ZAN_HOME` with the path of the home of elan. A later zan can
/// run without the `ELAN_HOME` of the takeover.
const POINTER: &str = "elan-takeover";

/// The version of the list that this zan reads and writes.
const SCHEMA: u64 = 1;

const EXE: &str = std::env::consts::EXE_SUFFIX;

/// The names that zan takes. elan 4.5.0 installs the same programs.
const NAMES: [&str; 8] = [
    "lean",
    "lake",
    "leanc",
    "leanmake",
    "leanchecker",
    "lean-beam",
    "lean-beam-mcp",
    ELAN_PROXY,
];

/// The names that zan takes only if elan has them. `leanpkg` is for Lean 3.
const OLD_NAMES: [&str; 1] = ["leanpkg"];

/// One name in `$ELAN_HOME/bin`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    /// The file name, with `.exe` on Windows.
    file: String,
    /// elan had this file, so zan keeps it.
    original: bool,
}

/// The content of [`TAKEOVER`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Manifest {
    /// The zan that did the takeover.
    zan: PathBuf,
    /// The version of `zan` at that time.
    version: String,
    /// The SHA-256 of each zan binary that was at one of the names. A zan
    /// that is too old to have the marker of [`is_zan_binary`] is here too.
    sha256: Vec<String>,
    /// zan made the home of elan.
    made_home: bool,
    /// zan made the `bin` directory.
    made_bin: bool,
    files: Vec<Entry>,
}

impl Manifest {
    fn load(elan: &Path) -> Result<Option<Self>, Error> {
        let path = elan.join(TAKEOVER);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::io("read", path)(e)),
        };
        Self::parse(&text)
            .map(Some)
            .map_err(|message| Error::Takeover { path, message })
    }

    fn parse(text: &str) -> Result<Self, String> {
        let value: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let schema = value.get("schema").and_then(Value::as_u64).unwrap_or(0);
        if schema != SCHEMA {
            return Err(format!(
                "it has schema {schema}, and this zan reads schema {SCHEMA}"
            ));
        }
        let flag = |value: &Value, key: &str| value.get(key).and_then(Value::as_bool) == Some(true);
        let list = |key: &str| {
            value
                .get(key)
                .and_then(Value::as_array)
                .ok_or_else(|| format!("`{key}` is not a list"))
        };
        let files = list("files")?
            .iter()
            .map(|item| match item.get("name").and_then(Value::as_str) {
                Some(name)
                    if !name.is_empty()
                        && !name.contains(['/', '\\'])
                        && name != "."
                        && name != ".." =>
                {
                    Ok(Entry {
                        file: name.to_owned(),
                        original: flag(item, "original"),
                    })
                }
                _ => Err(format!("`files` has {item}, which has no file name")),
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            zan: value
                .get("zan")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .ok_or("`zan` is not a string")?,
            version: value
                .get("version")
                .and_then(Value::as_str)
                .ok_or("`version` is not a string")?
                .to_owned(),
            sha256: list("sha256")?
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            made_home: flag(&value, "made_home"),
            made_bin: flag(&value, "made_bin"),
            files,
        })
    }

    fn save(&self, elan: &Path) -> Result<(), Error> {
        let files: Vec<Value> = self
            .files
            .iter()
            .map(|entry| json!({ "name": entry.file, "original": entry.original }))
            .collect();
        let value = json!({
            "schema": SCHEMA,
            "zan": self.zan.to_string_lossy(),
            "version": self.version,
            "sha256": self.sha256,
            "made_home": self.made_home,
            "made_bin": self.made_bin,
            "files": files,
        });
        let mut text = serde_json::to_string_pretty(&value).expect("a JSON value serializes");
        text.push('\n');
        Ok(zan_fs::write_atomic(&elan.join(TAKEOVER), text.as_bytes())?)
    }

    /// Tell if `path` is a zan: of any version with the marker, or one that
    /// a takeover put there.
    fn is_zan(&self, path: &Path) -> bool {
        is_zan_binary(path)
            || (!self.sha256.is_empty()
                && fs::read(path)
                    .is_ok_and(|data| self.sha256.contains(&Sha256::of(&data).to_string())))
    }
}

/// What [`take_over`] did. The paths are in `$ELAN_HOME/bin`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TakenOver {
    /// The files of elan that zan replaced. zan keeps each original.
    pub replaced: Vec<PathBuf>,
    /// The names that elan did not have, and the links of an older zan.
    pub linked: Vec<PathBuf>,
    /// The names that already were this zan.
    pub unchanged: Vec<PathBuf>,
}

/// What [`restore`] did. The paths are in `$ELAN_HOME/bin`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Restored {
    /// The home of elan.
    pub elan_home: PathBuf,
    /// The names that have their file of elan again.
    pub restored: Vec<PathBuf>,
    /// The files of zan that zan removed, because elan did not have them.
    pub removed: Vec<PathBuf>,
    /// The names that already had a file that is not zan.
    pub kept: Vec<PathBuf>,
    /// The names of `removed` that elan had, but the original is gone.
    pub lost: Vec<PathBuf>,
}

/// A takeover on this machine. The paths are in `$ELAN_HOME/bin`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// The version of the zan that did the takeover.
    pub version: String,
    /// The names that are not zan now. An installer of elan writes its
    /// files again.
    pub changed: Vec<PathBuf>,
    /// The names that are another zan. A package manager updates zan, but
    /// not these names.
    pub outdated: Vec<PathBuf>,
}

/// Called before each change. A test stops the work with an error, as a
/// kill does.
type Step<'a> = &'a mut dyn FnMut() -> Result<(), Error>;

/// Put zan at the names of elan in `elan/bin`, where `elan` is the home of
/// elan, and keep the files of elan.
///
/// `home` is `$ZAN_HOME`, `exe` the zan binary and `version` its version. A
/// second run finishes a takeover that stopped, links the names to a new
/// zan, and takes the names again after an installer of elan changed them.
pub fn take_over(
    home: &Path,
    exe: &Path,
    version: &Version,
    elan: &Path,
) -> Result<TakenOver, Error> {
    let _lock = lock(home)?;
    take_over_with(home, exe, version, elan, &mut || Ok(()))
}

fn take_over_with(
    home: &Path,
    exe: &Path,
    version: &Version,
    elan: &Path,
    step: Step<'_>,
) -> Result<TakenOver, Error> {
    // A package manager can give a symlink. A hard link to it is a symlink
    // too, and a relative one does not work in another directory.
    let exe = &real(exe)?;
    let data = fs::read(exe).map_err(Error::io("read", exe))?;
    let bin = elan.join("bin");
    let mut manifest = Manifest::load(elan)?.unwrap_or_else(|| Manifest {
        made_home: !elan.exists(),
        made_bin: !bin.exists(),
        ..Manifest::default()
    });
    manifest.zan.clone_from(exe);
    manifest.version = version.to_string();

    let mut done = TakenOver::default();
    // The names to change, and whether zan must keep the file there first.
    let mut work = Vec::new();
    for name in NAMES.iter().chain(&OLD_NAMES) {
        let file = format!("{name}{EXE}");
        let path = bin.join(&file);
        let known = manifest.files.iter().position(|e| e.file == file);
        let meta = fs::symlink_metadata(&path).ok();
        if meta.is_none() && known.is_none() && OLD_NAMES.contains(name) {
            continue;
        }
        if meta.as_ref().is_some_and(fs::Metadata::is_dir) {
            continue;
        }
        let of_elan = meta.is_some() && !same_file(&path, exe) && !manifest.is_zan(&path);
        match known {
            Some(at) => manifest.files[at].original |= of_elan,
            None => manifest.files.push(Entry {
                file: file.clone(),
                original: of_elan,
            }),
        }
        if of_elan {
            done.replaced.push(path.clone());
        } else if meta.is_some() && is_current(&path, exe, &data) {
            done.unchanged.push(path);
            continue;
        } else {
            done.linked.push(path.clone());
        }
        work.push((file, path, of_elan));
    }
    let sha256 = Sha256::of(&data).to_string();
    if !manifest.sha256.contains(&sha256) {
        manifest.sha256.push(sha256);
    }

    step()?;
    fs::create_dir_all(&bin).map_err(Error::io("create directory", &bin))?;
    step()?;
    fs::create_dir_all(home).map_err(Error::io("create directory", home))?;
    let pointer = format!("{}\n", elan.to_string_lossy());
    zan_fs::write_atomic(&home.join(POINTER), pointer.as_bytes())?;
    step()?;
    manifest.save(elan)?;

    let originals = elan.join(ORIGINALS);
    if work.iter().any(|(_, _, of_elan)| *of_elan) {
        step()?;
        fs::create_dir_all(&originals).map_err(Error::io("create directory", &originals))?;
        step()?;
        zan_fs::write_atomic(&originals.join(README), README_TEXT.as_bytes())?;
    }
    let temp = temp_path(&bin, "link", &format!("zan{EXE}"));
    for (file, path, of_elan) in work {
        if of_elan {
            step()?;
            keep(&path, &originals.join(&file))?;
        }
        step()?;
        put_zan(exe, &path, &temp)?;
    }
    zan_fs::sync_dir(&bin)?;
    cleanup_old(&bin);
    Ok(done)
}

/// The path of `exe` with no symlinks. Windows has the path of the running
/// program with no symlinks, and a canonical path there has the `\\?\`
/// prefix, which the user does not know.
fn real(exe: &Path) -> Result<PathBuf, Error> {
    if cfg!(windows) {
        return Ok(exe.to_owned());
    }
    fs::canonicalize(exe).map_err(Error::io("read", exe))
}

/// Tell if `path` is `exe` or a copy of it, which has the bytes `data`.
fn is_current(path: &Path, exe: &Path, data: &[u8]) -> bool {
    same_file(path, exe) || crate::replace::has_bytes(path, data)
}

/// Put zan at the name `path`. Windows does not rename over a hard link to a
/// program that runs, and `exe` runs, so a copy is there. A [`restore`] can
/// then replace it with one rename.
fn put_zan(exe: &Path, path: &Path, temp: &Path) -> Result<(), Error> {
    if !cfg!(windows) {
        return relink(exe, path, temp);
    }
    zan_fs::clean_file(temp);
    let result = fs::copy(exe, temp)
        .and_then(|_| fs::File::options().write(true).open(temp)?.sync_all())
        .map_err(Error::io("copy", exe))
        .and_then(|()| put(temp, path));
    zan_fs::clean_file(temp);
    result
}

/// Keep the file of elan at `path` as `original`. The file gets a second
/// name, so `path` exists at all times. A symlink, or a file system with no
/// hard links, needs a rename. [`restore`] then puts the file back also if
/// zan stops before it makes the new `path`.
fn keep(path: &Path, original: &Path) -> Result<(), Error> {
    let link = fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
    let dir = original.parent().unwrap_or(Path::new("."));
    let temp = temp_path(dir, "keep", &format!("zan{EXE}"));
    zan_fs::clean_file(&temp);
    if !link && zan_fs::hard_link(path, &temp).is_ok() {
        let result = put(&temp, original);
        // A rename does nothing if both names are the same file.
        zan_fs::clean_file(&temp);
        return result;
    }
    put(path, original)
}

/// Undo [`take_over`] in the home of elan `elan`. Gives `None` if there is
/// no takeover. A second run finishes a restore that stopped.
pub fn restore(home: &Path, elan: &Path) -> Result<Option<Restored>, Error> {
    // zan does not make `$ZAN_HOME` only to hold the lock.
    let _lock = home.is_dir().then(|| lock(home)).transpose()?;
    restore_with(home, elan, &mut || Ok(()))
}

pub(crate) fn restore_locked(home: &Path, elan: &Path) -> Result<Option<Restored>, Error> {
    restore_with(home, elan, &mut || Ok(()))
}

fn restore_with(home: &Path, elan: &Path, step: Step<'_>) -> Result<Option<Restored>, Error> {
    let bin = elan.join("bin");
    let Some(manifest) = Manifest::load(elan)? else {
        sweep(elan);
        return Ok(None);
    };
    let originals = elan.join(ORIGINALS);
    let mut done = Restored {
        elan_home: elan.to_owned(),
        ..Restored::default()
    };
    for entry in &manifest.files {
        let path = bin.join(&entry.file);
        let original = originals.join(&entry.file);
        let exists = fs::symlink_metadata(&path).is_ok();
        let zan = exists && (same_file(&path, &manifest.zan) || manifest.is_zan(&path));
        let has_original = entry.original && fs::symlink_metadata(&original).is_ok();
        if exists && !zan {
            // zan stopped before it changed the name, or an installer of
            // elan wrote the file again. That file is newer.
            if has_original {
                step()?;
                zan_fs::remove_file(&original).map_err(Error::io("remove", &original))?;
            }
            done.kept.push(path);
        } else if has_original {
            step()?;
            put(&original, &path)?;
            done.restored.push(path);
        } else if exists {
            step()?;
            remove_file(&path)?;
            if entry.original {
                done.lost.push(path.clone());
            }
            done.removed.push(path);
        }
    }
    if bin.is_dir() {
        zan_fs::sync_dir(&bin)?;
        sweep(&bin);
    }
    sweep(elan);
    step()?;
    match zan_fs::remove_dir_all(&originals) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            return Err(Error::io("remove", &originals)(e));
        }
        _ => {}
    }
    step()?;
    let list = elan.join(TAKEOVER);
    zan_fs::remove_file(&list).map_err(Error::io("remove", &list))?;
    // `remove_dir` keeps a directory that holds files of the user.
    if manifest.made_bin {
        let _ = fs::remove_dir(&bin);
    }
    if manifest.made_home {
        let _ = fs::remove_dir(elan);
    }
    if read_pointer(home).as_deref() == Some(elan) {
        zan_fs::clean_file(home.join(POINTER));
    }
    Ok(Some(done))
}

/// Remove the temporary files that a killed zan left in `dir`, and the
/// programs that Windows did not let zan delete while they ran. A program
/// that still runs goes away after zan exits.
fn sweep(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let list = format!(".{TAKEOVER}.");
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.contains(".exe.old-") || name.starts_with(".zan-link-") || name.starts_with(&list) {
            let _ = remove_file(&entry.path());
        }
    }
}

fn read_pointer(home: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(home.join(POINTER)).ok()?;
    let path = PathBuf::from(text.trim_end_matches(['\n', '\r']));
    path.is_absolute().then_some(path)
}

/// The homes of elan that have a takeover: the one that `$ZAN_HOME` names,
/// and the one of the environment. `lookup` reads an environment variable.
pub fn takeovers(home: &Path, lookup: impl Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    for elan in read_pointer(home).into_iter().chain(elan_home(&lookup)) {
        if elan.join(TAKEOVER).is_file() && !found.iter().any(|f| same_file(f, &elan)) {
            found.push(elan);
        }
    }
    found
}

/// [`takeovers`] of the zan `exe`. A takeover of another zan that still
/// exists is not in the list.
pub fn own_takeovers(
    home: &Path,
    exe: &Path,
    lookup: impl Fn(&str) -> Option<OsString>,
) -> Vec<PathBuf> {
    let mut found = takeovers(home, lookup);
    // A list that zan cannot read stays, so that the restore gives the error.
    found.retain(|elan| match Manifest::load(elan) {
        Ok(Some(manifest)) => !manifest.zan.exists() || same_file(&manifest.zan, exe),
        _ => true,
    });
    found
}

/// Tell if zan took over the names in the home of elan `elan`, and if the
/// programs there are up to date. `running` is the zan that runs, and
/// `version` its version.
///
/// The names must be the zan of the list. If that zan is gone, or if the
/// list is from another version, they must be the running zan.
pub fn takeover_status(
    elan: &Path,
    running: &Path,
    version: &Version,
) -> Result<Option<Status>, Error> {
    let Some(manifest) = Manifest::load(elan)? else {
        return Ok(None);
    };
    let of_list = (manifest.version == version.to_string())
        .then(|| fs::read(&manifest.zan).ok())
        .flatten();
    let (zan, data) = match of_list {
        Some(data) => (manifest.zan.as_path(), data),
        None => (
            running,
            fs::read(running).map_err(Error::io("read", running))?,
        ),
    };
    let mut status = Status {
        version: manifest.version.clone(),
        changed: Vec::new(),
        outdated: Vec::new(),
    };
    for entry in &manifest.files {
        let path = elan.join("bin").join(&entry.file);
        if is_current(&path, zan, &data) {
            continue;
        }
        if manifest.is_zan(&path) {
            status.outdated.push(path);
        } else {
            status.changed.push(path);
        }
    }
    Ok(Some(status))
}

/// The `elan` of elan that zan keeps in a takeover. The user can still run it.
pub fn original_elan(elan: &Path) -> Option<PathBuf> {
    let path = elan.join(ORIGINALS).join(format!("{ELAN_PROXY}{EXE}"));
    path.is_file().then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::time::SystemTime;

    const MARKER: &str = "zan-proxy-marker 5c1e: zan self install.";

    /// Files with their bytes, their times and, on Unix, their inodes and modes.
    type Snapshot = BTreeMap<PathBuf, (Vec<u8>, Option<SystemTime>, u64, u32)>;

    fn snapshot(dir: &Path) -> Snapshot {
        let mut found = Snapshot::new();
        let mut dirs = vec![dir.to_owned()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                let meta = fs::symlink_metadata(&path).unwrap();
                if meta.is_dir() {
                    found.insert(path.clone(), (Vec::new(), None, 0, 0));
                    dirs.push(path);
                    continue;
                }
                let data = if meta.is_symlink() {
                    let to = fs::read_link(&path).unwrap();
                    to.to_string_lossy().into_owned().into_bytes()
                } else {
                    fs::read(&path).unwrap()
                };
                #[cfg(unix)]
                let (inode, mode) = {
                    use std::os::unix::fs::MetadataExt;
                    (meta.ino(), meta.mode())
                };
                #[cfg(not(unix))]
                let (inode, mode) = (0, 0);
                found.insert(path, (data, meta.modified().ok(), inode, mode));
            }
        }
        found
    }

    fn version() -> Version {
        "0.0.11".parse().unwrap()
    }

    struct World {
        root: tempfile::TempDir,
        home: PathBuf,
        exe: PathBuf,
        elan: PathBuf,
    }

    impl World {
        /// A zan, and an elan 4 with hard links, a toolchain and settings.
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let path = |name: &str| root.path().join(name);
            let exe = path("zan-bin").join(format!("zan{EXE}"));
            let elan = path("elan");
            let bin = elan.join("bin");
            fs::create_dir_all(exe.parent().unwrap()).unwrap();
            fs::create_dir_all(&bin).unwrap();
            fs::write(&exe, format!("{MARKER} one")).unwrap();
            fs::write(bin.join(format!("elan{EXE}")), "elan 4.5.0").unwrap();
            for name in ["lean", "lake", "leanc", "leanmake", "leanpkg"] {
                fs::hard_link(
                    bin.join(format!("elan{EXE}")),
                    bin.join(format!("{name}{EXE}")),
                )
                .unwrap();
            }
            // A file of the user in the same directory.
            fs::write(bin.join("notes.txt"), "mine").unwrap();
            fs::create_dir_all(elan.join("toolchains/x/bin")).unwrap();
            fs::write(elan.join("toolchains/x/bin/lean"), "lean").unwrap();
            fs::write(elan.join("settings.toml"), "version = \"12\"\n").unwrap();
            Self {
                home: path("zan-home"),
                exe,
                elan,
                root,
            }
        }

        fn bin(&self, name: &str) -> PathBuf {
            self.elan.join("bin").join(format!("{name}{EXE}"))
        }

        fn take(&self) -> TakenOver {
            take_over(&self.home, &self.exe, &version(), &self.elan).unwrap()
        }

        fn restore(&self) -> Restored {
            restore(&self.home, &self.elan).unwrap().unwrap()
        }

        fn status(&self, running: &Path, version: &str) -> Status {
            takeover_status(&self.elan, running, &version.parse().unwrap())
                .unwrap()
                .unwrap()
        }

        fn is_zan(&self, name: &str) -> bool {
            fs::read(self.bin(name)).unwrap() == fs::read(&self.exe).unwrap()
        }
    }

    /// A step that fails at the call number `at`.
    fn stop_at(at: usize) -> impl FnMut() -> Result<(), Error> {
        let mut calls = 0;
        move || {
            calls += 1;
            if calls > at {
                return Err(Error::NoRelease);
            }
            Ok(())
        }
    }

    #[test]
    fn a_restore_gives_every_file_back() {
        let world = World::new();
        let before = snapshot(&world.elan);
        let done = world.take();
        assert_eq!(done.replaced.len(), 6, "{done:?}");
        assert_eq!(done.linked.len(), 3, "{done:?}");
        for name in NAMES.iter().chain(&OLD_NAMES) {
            assert!(world.is_zan(name), "{name}");
        }
        assert_eq!(
            fs::read(original_elan(&world.elan).unwrap()).unwrap(),
            b"elan 4.5.0"
        );
        let status = world.status(&world.exe, "0.0.11");
        assert_eq!((status.changed.len(), status.outdated.len()), (0, 0));
        let readme = fs::read_to_string(world.elan.join(ORIGINALS).join(README)).unwrap();
        assert!(readme.contains("`zan elan restore`"), "{readme}");

        // A second run changes nothing.
        let taken = snapshot(&world.elan);
        let again = world.take();
        assert_eq!((again.replaced.len(), again.linked.len()), (0, 0));
        assert_eq!(again.unchanged.len(), 9);
        let mut now = snapshot(&world.elan);
        let list = world.elan.join(TAKEOVER);
        assert_eq!(now.remove(&list).unwrap().0, taken[&list].0);
        assert!(now.iter().all(|(path, file)| taken[path] == *file));

        let done = world.restore();
        assert_eq!((done.restored.len(), done.removed.len()), (6, 3));
        assert_eq!((done.kept.len(), done.lost.len()), (0, 0));
        assert_eq!(snapshot(&world.elan), before);
        assert!(!world.home.join(POINTER).exists());
        assert_eq!(restore(&world.home, &world.elan).unwrap(), None);
    }

    /// zan stops before each change of the takeover. Each program is elan or
    /// zan, a restore gives every file back, and a second takeover finishes.
    #[test]
    fn a_kill_in_the_takeover_is_no_damage() {
        let mut at = 0;
        loop {
            let world = World::new();
            let before = snapshot(&world.elan);
            fs::create_dir_all(&world.home).unwrap();
            let done = take_over_with(
                &world.home,
                &world.exe,
                &version(),
                &world.elan,
                &mut stop_at(at),
            );
            for name in ["elan", "lean", "lake", "leanc", "leanmake"] {
                let data = fs::read(world.bin(name)).unwrap();
                assert!(data == b"elan 4.5.0" || world.is_zan(name), "{at} {name}");
            }
            if done.is_ok() {
                assert!(at > 16, "{at}");
                break;
            }
            if at % 2 == 0 {
                // A restore undoes the part, also if zan ran again before.
                if at % 4 == 0 {
                    world.take();
                }
                let _ = restore(&world.home, &world.elan).unwrap();
                assert_eq!(snapshot(&world.elan), before, "{at}");
            } else {
                world.take();
                for name in NAMES.iter().chain(&OLD_NAMES) {
                    assert!(world.is_zan(name), "{at} {name}");
                }
                world.restore();
                assert_eq!(snapshot(&world.elan), before, "{at}");
            }
            at += 1;
        }
    }

    #[test]
    fn a_kill_in_the_restore_is_no_damage() {
        let mut at = 0;
        loop {
            let world = World::new();
            let before = snapshot(&world.elan);
            world.take();
            let done = restore_with(&world.home, &world.elan, &mut stop_at(at));
            for name in ["elan", "lean", "lake", "leanc", "leanmake"] {
                let data = fs::read(world.bin(name)).unwrap();
                assert!(data == b"elan 4.5.0" || world.is_zan(name), "{at} {name}");
            }
            if done.is_ok() {
                assert!(at > 9, "{at}");
                break;
            }
            world.restore();
            assert_eq!(snapshot(&world.elan), before, "{at}");
            at += 1;
        }
    }

    /// An update of zan links the names again, and the originals stay.
    #[test]
    fn a_new_zan_links_the_names_again() {
        let world = World::new();
        let before = snapshot(&world.elan);
        world.take();
        // A zan with no marker, as an old release is.
        for text in ["no marker", "zan-proxy-marker 5c1e: zan self install. two"] {
            fs::remove_file(&world.exe).unwrap();
            fs::write(&world.exe, text).unwrap();
            let status = world.status(&world.exe, "0.0.11");
            assert_eq!((status.changed.len(), status.outdated.len()), (0, 9));
            let done = world.take();
            assert_eq!((done.replaced.len(), done.linked.len()), (0, 9), "{text}");
            assert!(world.is_zan("lake"));
        }
        world.restore();
        assert_eq!(snapshot(&world.elan), before);
    }

    /// `brew upgrade` puts the new zan in another directory. Homebrew then
    /// removes the old one, and Scoop keeps it. The names are still the old
    /// zan, so the status compares them with the zan that runs.
    #[test]
    fn a_package_manager_updates_zan() {
        for gone in [false, true] {
            let world = World::new();
            let before = snapshot(&world.elan);
            world.take();
            let new = world.root.path().join("0.0.12").join(format!("zan{EXE}"));
            fs::create_dir_all(new.parent().unwrap()).unwrap();
            fs::write(&new, format!("{MARKER} two")).unwrap();
            if gone {
                fs::remove_dir_all(world.exe.parent().unwrap()).unwrap();
            }

            let status = world.status(&new, "0.0.12");
            assert_eq!(status.version, "0.0.11");
            assert_eq!((status.changed.len(), status.outdated.len()), (0, 9));
            // Another build of the same version is a problem only if the zan
            // of the list is gone.
            let status = world.status(&new, "0.0.11");
            assert_eq!(status.outdated.len(), if gone { 9 } else { 0 });

            let version = "0.0.12".parse().unwrap();
            let done = take_over(&world.home, &new, &version, &world.elan).unwrap();
            assert_eq!((done.replaced.len(), done.linked.len()), (0, 9));
            let status = world.status(&new, "0.0.12");
            assert_eq!(status.version, "0.0.12");
            assert_eq!((status.changed.len(), status.outdated.len()), (0, 0));
            world.restore();
            assert_eq!(snapshot(&world.elan), before);
        }
    }

    /// The installer of elan replaced the files. A restore keeps the new
    /// ones, and a takeover takes them.
    #[test]
    fn a_new_elan_wins() {
        for again in [false, true] {
            let world = World::new();
            world.take();
            for name in ["elan", "lean", "lake", "leanc", "leanmake", "leanpkg"] {
                fs::remove_file(world.bin(name)).unwrap();
                fs::write(world.bin(name), "elan 5").unwrap();
            }
            let status = world.status(&world.exe, "0.0.11");
            assert_eq!((status.changed.len(), status.outdated.len()), (6, 0));
            if again {
                assert_eq!(world.take().replaced.len(), 6);
                assert!(world.is_zan("elan"));
            }
            let done = world.restore();
            assert_eq!(done.removed.len(), 3, "{done:?}");
            for name in ["elan", "lean", "lake", "leanc", "leanmake", "leanpkg"] {
                assert_eq!(fs::read(world.bin(name)).unwrap(), b"elan 5", "{name}");
            }
            assert!(!world.bin("leanchecker").exists());
            assert!(!world.elan.join(ORIGINALS).exists());
        }
    }

    /// Homebrew installs elan in its own directory, so `~/.elan/bin` does
    /// not exist. zan makes it, and a restore removes it.
    #[test]
    fn an_elan_home_without_bin() {
        let world = World::new();
        fs::remove_dir_all(world.elan.join("bin")).unwrap();
        let before = snapshot(&world.elan);
        let done = world.take();
        assert_eq!((done.replaced.len(), done.linked.len()), (0, 8));
        world.restore();
        assert_eq!(snapshot(&world.elan), before);

        fs::remove_dir_all(&world.elan).unwrap();
        world.take();
        assert!(world.is_zan("elan"));
        world.restore();
        assert!(!world.elan.exists());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_come_back() {
        let world = World::new();
        fs::remove_file(world.bin("lake")).unwrap();
        std::os::unix::fs::symlink("elan", world.bin("lake")).unwrap();
        let before = snapshot(&world.elan);
        for at in 0..24 {
            let _ = take_over_with(
                &world.home,
                &world.exe,
                &version(),
                &world.elan,
                &mut stop_at(at),
            );
            let _ = restore(&world.home, &world.elan).unwrap();
            assert_eq!(snapshot(&world.elan), before, "{at}");
        }
        // zan can be a symlink too, as in a package of Homebrew.
        let link = world.root.path().join("zan-link");
        std::os::unix::fs::symlink("zan-bin/zan", &link).unwrap();
        take_over(&world.home, &link, &version(), &world.elan).unwrap();
        assert!(world.is_zan("lake"));
        let meta = fs::symlink_metadata(world.bin("lake")).unwrap();
        assert!(meta.is_file());
    }

    /// `ELAN_HOME` can be different when the user removes zan.
    #[test]
    fn zan_finds_its_takeover_again() {
        let world = World::new();
        world.take();
        assert_eq!(
            takeovers(&world.home, |_| None),
            std::slice::from_ref(&world.elan)
        );
        let same = |name: &str| (name == "ELAN_HOME").then(|| world.elan.clone().into());
        assert_eq!(
            takeovers(&world.home, same),
            std::slice::from_ref(&world.elan)
        );
        let none = |_: &str| None;
        assert_eq!(own_takeovers(&world.home, &world.exe, none).len(), 1);
        // Another zan does not undo it while the first one exists.
        let other = world.root.path().join("other");
        fs::write(&other, format!("{MARKER} other")).unwrap();
        assert_eq!(own_takeovers(&world.home, &other, none).len(), 0);
        fs::remove_file(&world.exe).unwrap();
        assert_eq!(own_takeovers(&world.home, &other, none).len(), 1);
    }

    #[test]
    fn a_bad_list_is_an_error() {
        let world = World::new();
        for text in [
            "{}",
            "{\"schema\":2}",
            "{\"schema\":1,\"zan\":\"/z\",\"version\":\"1.0.0\",\"sha256\":[],\"files\":[{\"name\":\"../x\"}]}",
        ] {
            fs::write(world.elan.join(TAKEOVER), text).unwrap();
            let err = restore(&world.home, &world.elan).unwrap_err();
            assert!(matches!(err, Error::Takeover { .. }), "{err}");
        }
    }
}
