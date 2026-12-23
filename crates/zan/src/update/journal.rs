//! The journal of `zan upgrade` (8.5.6 of the spec).
//!
//! `zan upgrade` writes the new lakefile, manifest and `lean-toolchain`,
//! then runs `lake build`, because Lake reads these files for the build.
//! If the build fails, zan puts the old files back. The journal makes this
//! safe from a kill: before zan writes the new files, it saves a copy of
//! each old file in `.lake/zan/upgrade/` and writes `journal.json` there,
//! each with a sync. zan removes the journal when the upgrade is done.
//!
//! If zan finds a journal, an upgrade stopped before it was done. The next
//! command that writes the project first finishes a write that the kill
//! stopped (see [`super::commit`]), then puts the old files back. So the
//! lakefile, the manifest and `lean-toolchain` are all old or all new.
//!
//! zan puts a file back only if it has its old content or its new
//! content. A file with other content is a change of the user. Then zan
//! changes no file and stops with an error that names it.
//!
//! A project can bring a journal in its repository, so zan does not trust
//! a journal that it finds on the disk. Each path must be inside the
//! workspace, with no part that starts with `.`, and its real path, with
//! all links resolved, must be in the workspace too. zan does nothing if
//! `.lake`, `.lake/zan` or `.lake/zan/upgrade` is a link, and it removes
//! only the files that it writes there.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use zan_resolver::path::check_inside;

use super::Error;
use super::commit::{NewFile, Snapshot, fs_error, io_error, native, real_path, write_files};

/// The directory of the journal, relative to the workspace.
const DIR: [&str; 3] = [".lake", "zan", "upgrade"];

/// The file of the journal in [`DIR`].
const JOURNAL: &str = "journal.json";

/// The version of the journal format.
const VERSION: u64 = 1;

/// The state of an upgrade that has its new files on the disk, and builds.
const BUILDING: &str = "building";

/// The prefix of the name of a copy of an old file.
const COPY_PREFIX: &str = "old-";

/// The files in `.lake/zan` whose temporary files [`clean_temps`] removes.
const TEMP_BASES: [&str; 2] = ["update.plan", "upgrade-report.json"];

/// Who wrote the journal that [`roll_back`] reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Author {
    /// This process, with [`begin`]. zan follows each link, as the write
    /// of the new files did.
    ThisRun,
    /// An earlier run, or the project: zan found the journal on the disk.
    /// zan changes no file whose real path is outside the workspace.
    Found,
}

/// A file of the journal.
struct Entry {
    /// The path, relative to the workspace.
    rel: String,
    /// The hash of the old content. `None` if the file did not exist.
    old: Option<String>,
    /// The hash of the new content.
    new: String,
}

/// The directory of the journal of the workspace `ws`.
fn dir_of(ws: &Path) -> PathBuf {
    DIR.iter()
        .fold(ws.to_path_buf(), |path, part| path.join(part))
}

/// The copy of the old content of the file number `index`.
fn copy_of(dir: &Path, index: usize) -> PathBuf {
    dir.join(format!("{COPY_PREFIX}{index}"))
}

/// The first of `.lake`, `.lake/zan` and `.lake/zan/upgrade` in `ws` that
/// is a symbolic link.
fn linked_dir(ws: &Path) -> Result<Option<PathBuf>, Error> {
    let mut path = ws.to_path_buf();
    for part in DIR {
        path.push(part);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => return Ok(Some(path)),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_error("read", &path)(e)),
        }
    }
    Ok(None)
}

/// Save the old content of each file of `files` and write the journal.
/// Call it before [`write_files`] writes `files`.
///
/// # Errors
///
/// A directory of the journal that is a link, and a failed write. Then
/// there is no journal.
pub(crate) fn begin(ws: &Path, files: &[NewFile<'_>]) -> Result<(), Error> {
    if let Some(path) = linked_dir(ws)? {
        return Err(Error::Unsafe {
            path,
            reason: "it is a symbolic link, and zan keeps the journal of `zan upgrade` only in a real directory".to_owned(),
        });
    }
    let dir = dir_of(ws);
    clear(ws)?;
    fs::create_dir_all(&dir).map_err(io_error("create", &dir))?;
    let mut entries = Vec::new();
    for (index, file) in files.iter().enumerate() {
        if let Some(old) = file.old {
            zan_fs::write_atomic(&copy_of(&dir, index), old).map_err(|e| fs_error(&e))?;
        }
        entries.push(json!({
            "path": file.rel,
            "old": file.old.map(hash),
            "new": hash(file.bytes),
        }));
    }
    let journal = json!({
        "version": VERSION,
        "state": BUILDING,
        "files": entries,
    });
    let text = format!("{journal:#}\n");
    zan_fs::write_atomic(&dir.join(JOURNAL), text.as_bytes()).map_err(|e| fs_error(&e))
}

/// Remove the journal: the upgrade is done, or it changed no file.
///
/// # Errors
///
/// A failed removal.
pub(crate) fn end(ws: &Path) -> Result<(), Error> {
    clear(ws)
}

/// There is a journal, so [`roll_back`] has work.
///
/// # Errors
///
/// A directory of the journal that zan cannot read.
pub(crate) fn pending(ws: &Path) -> Result<bool, Error> {
    Ok(linked_dir(ws)?.is_none() && fs::symlink_metadata(dir_of(ws).join(JOURNAL)).is_ok())
}

/// Put back the old files of the journal, and remove the journal. Gives
/// the files that zan put back. With no journal, or a directory of the
/// journal that is a link, zan does nothing.
///
/// # Errors
///
/// A journal that zan cannot read, a path that is not inside the
/// workspace, a file that is not old and not new, and the failures of the
/// file system.
pub(crate) fn roll_back(ws: &Path, author: Author) -> Result<Vec<String>, Error> {
    if linked_dir(ws)?.is_some() {
        return Ok(Vec::new());
    }
    let dir = dir_of(ws);
    let path = dir.join(JOURNAL);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // A kill after `begin` started can leave the copies alone.
            clear(ws)?;
            return Ok(Vec::new());
        }
        Err(e) => return Err(io_error("read", &path)(e)),
    };
    let bad = |reason: String| Error::Plan {
        path: path.clone(),
        reason,
    };
    let entries = parse(&text).map_err(bad)?;
    if author == Author::Found {
        check_real_paths(ws, &dir, &entries)?;
    }
    // The content now and the content to put back, of each file to change.
    let mut now = Vec::new();
    let mut old = Vec::new();
    let mut remove = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let snapshot = Snapshot::take(ws, &entry.rel)?;
        let have = snapshot.bytes.as_deref().map(hash);
        if have == entry.old {
            continue;
        }
        if have.as_deref() != Some(entry.new.as_str()) {
            return Err(bad(format!(
                "{} has changed since `zan upgrade` wrote it",
                entry.rel
            )));
        }
        match &entry.old {
            None => remove.push(entry.rel.clone()),
            Some(want) => {
                let copy = copy_of(&dir, index);
                let bytes = fs::read(&copy).map_err(io_error("read", &copy))?;
                if hash(&bytes) != *want {
                    return Err(bad(format!("the copy of {} is not complete", entry.rel)));
                }
                old.push(bytes);
                now.push(snapshot);
            }
        }
    }
    let files: Vec<NewFile<'_>> = now
        .iter()
        .zip(&old)
        .map(|(snapshot, bytes)| snapshot.with(bytes))
        .collect();
    let mut done = write_files(ws, &files)?;
    for rel in remove {
        let file = real_path(&native(ws, &rel))?;
        zan_fs::remove_file(&file).map_err(io_error("remove", &file))?;
        done.push(rel);
    }
    clear(ws)?;
    Ok(done)
}

/// Check that the real path of each file of a journal that zan found is
/// in the workspace. zan resolves each link, in the parents too.
fn check_real_paths(ws: &Path, dir: &Path, entries: &[Entry]) -> Result<(), Error> {
    let root = fs::canonicalize(ws).map_err(io_error("read", ws))?;
    for (index, entry) in entries.iter().enumerate() {
        let path = real_path(&native(ws, &entry.rel))?;
        let inside = resolved(&path)?.is_some_and(|real| real.starts_with(&root));
        if !inside {
            return Err(Error::Outside {
                file: entry.rel.clone(),
                real: path,
                copy: entry.old.is_some().then(|| copy_of(dir, index)),
                dir: dir.to_path_buf(),
            });
        }
    }
    Ok(())
}

/// The canonical form of `path`, with each link resolved. The end of the
/// path does not have to exist. `None` if a missing part is a link that
/// points nowhere, because then zan cannot tell where the path goes.
fn resolved(path: &Path) -> Result<Option<PathBuf>, Error> {
    let mut missing = Vec::new();
    let mut at = path.to_path_buf();
    loop {
        match fs::canonicalize(&at) {
            Ok(mut real) => {
                real.extend(missing.iter().rev());
                return Ok(Some(real));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if fs::symlink_metadata(&at).is_ok() {
                    return Ok(None);
                }
                let (Some(parent), Some(name)) = (at.parent(), at.file_name()) else {
                    return Ok(None);
                };
                missing.push(name.to_owned());
                at = parent.to_path_buf();
            }
            Err(e) => return Err(io_error("read", &at)(e)),
        }
    }
}

/// Read the files of a journal.
fn parse(text: &str) -> Result<Vec<Entry>, String> {
    let journal: Value = serde_json::from_str(text).map_err(|e| format!("it is not JSON: {e}"))?;
    let version = journal.get("version").and_then(Value::as_u64);
    if version != Some(VERSION) {
        return Err("zan does not know its version".to_owned());
    }
    let files = journal
        .get("files")
        .and_then(Value::as_array)
        .ok_or("it has no list of files")?;
    files
        .iter()
        .map(|file| {
            let text = |key: &str| file.get(key).and_then(Value::as_str).map(str::to_owned);
            let rel = text("path").ok_or("a file has no path")?;
            let hidden = rel.split('/').any(|part| part.starts_with('.'));
            if hidden || check_inside(&rel, ".", true).is_err() {
                return Err(format!("the path `{rel}` is not a file of the project"));
            }
            let new = text("new").ok_or("a file has no new hash")?;
            Ok(Entry {
                old: text("old"),
                rel,
                new,
            })
        })
        .collect()
}

/// Remove the journal of the workspace `ws`, then the copies, then the
/// directory. The order is important: a kill in the middle must not leave
/// a journal without its copies. zan removes only the files that it
/// writes, so a directory with other files stays. If a directory of the
/// journal is a link, zan does nothing.
fn clear(ws: &Path) -> Result<(), Error> {
    if linked_dir(ws)?.is_some() {
        return Ok(());
    }
    let dir = dir_of(ws);
    let path = dir.join(JOURNAL);
    match zan_fs::remove_file(&path) {
        Ok(()) => zan_fs::sync_dir(&dir).map_err(|e| fs_error(&e))?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_error("remove", &path)(e)),
    }
    let names = match fs::read_dir(&dir) {
        Ok(names) => names,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io_error("read", &dir)(e)),
    };
    for name in names {
        let name = name.map_err(io_error("read", &dir))?;
        let path = name.path();
        let kind = name.file_type().map_err(io_error("read", &path))?;
        if !kind.is_dir() && name.file_name().to_str().is_some_and(is_ours) {
            zan_fs::remove_file(&path).map_err(io_error("remove", &path))?;
        }
    }
    match fs::remove_dir(&dir) {
        Err(e)
            if !matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Err(io_error("remove", &dir)(e))
        }
        _ => Ok(()),
    }
}

/// Whether `name` is the name of a copy: `old-` and a number.
fn is_copy(name: &str) -> bool {
    name.strip_prefix(COPY_PREFIX)
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether zan removes the file `name` of the journal directory: a copy,
/// or the temporary file of a copy or of the journal that a kill left.
/// The journal itself goes first, in [`clear`].
fn is_ours(name: &str) -> bool {
    is_copy(name) || temp_base(name).is_some_and(|base| base == JOURNAL || is_copy(base))
}

/// The name of the file that zan writes with the temporary file `name`,
/// which is `.NAME.PID-N.tmp`. `None` if `name` has another form.
fn temp_base(name: &str) -> Option<&str> {
    if !zan_fs::is_temp_name(name) {
        return None;
    }
    let inner = name.strip_prefix('.')?.strip_suffix(".tmp")?;
    let (base, id) = inner.rsplit_once('.')?;
    let (pid, n) = id.split_once('-')?;
    [pid, n]
        .iter()
        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        .then_some(base)
}

/// Remove the temporary files of the plan and of the report of an upgrade
/// that a kill left in `.lake/zan`. zan writes the two files only with the
/// lock of the workspace, so the caller must hold it: then no other zan
/// uses a temporary file of them. If `.lake` or `.lake/zan` is a link, zan
/// does nothing. A file that zan cannot remove stays, because it does not
/// change the project.
pub(crate) fn clean_temps(ws: &Path) {
    if !matches!(linked_dir(ws), Ok(None)) {
        return;
    }
    let Ok(names) = fs::read_dir(ws.join(DIR[0]).join(DIR[1])) else {
        return;
    };
    for name in names.flatten() {
        let ours = name
            .file_name()
            .to_str()
            .and_then(temp_base)
            .is_some_and(|base| TEMP_BASES.contains(&base));
        if ours {
            zan_fs::clean_file(name.path());
        }
    }
}

/// The hash of a content, as in the plan of [`super::commit`].
fn hash(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(ws: &Path, rel: &str, text: &str) {
        fs::write(ws.join(rel), text).unwrap();
    }

    fn read(ws: &Path, rel: &str) -> Option<String> {
        fs::read_to_string(ws.join(rel)).ok()
    }

    /// Whether the workspace `ws` has a journal.
    fn exists(ws: &Path) -> bool {
        dir_of(ws).join(JOURNAL).exists()
    }

    /// Begin an upgrade that changes `a` and makes `b`, and write the new
    /// files.
    fn upgraded(ws: &Path) {
        write(ws, "a", "old a");
        let a = Snapshot::take(ws, "a").unwrap();
        let b = Snapshot::take(ws, "b").unwrap();
        let files = [a.with(b"new a"), b.with(b"new b")];
        begin(ws, &files).unwrap();
        assert!(exists(ws));
        write_files(ws, &files).unwrap();
    }

    #[test]
    fn a_roll_back_puts_the_old_files_back() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        upgraded(ws);
        assert_eq!(roll_back(ws, Author::Found).unwrap(), ["a", "b"]);
        assert_eq!(read(ws, "a").as_deref(), Some("old a"));
        assert_eq!(read(ws, "b"), None);
        assert!(!exists(ws));
        // A second roll back has nothing to do.
        assert_eq!(roll_back(ws, Author::Found).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn a_file_with_the_old_content_stays() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        upgraded(ws);
        // A kill came before the rename of `b`.
        fs::remove_file(ws.join("b")).unwrap();
        assert_eq!(roll_back(ws, Author::Found).unwrap(), ["a"]);
        assert_eq!(read(ws, "a").as_deref(), Some("old a"));
    }

    #[test]
    fn a_change_of_the_user_stops_the_roll_back() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        upgraded(ws);
        write(ws, "b", "the user");
        let e = roll_back(ws, Author::Found).unwrap_err();
        assert!(e.to_string().contains("b has changed"), "{e}");
        assert_eq!(read(ws, "a").as_deref(), Some("new a"));
        assert!(exists(ws));
    }

    #[test]
    fn end_removes_the_journal() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        upgraded(ws);
        end(ws).unwrap();
        assert!(!exists(ws));
        assert_eq!(roll_back(ws, Author::Found).unwrap(), Vec::<String>::new());
        assert_eq!(read(ws, "a").as_deref(), Some("new a"));
    }

    /// A workspace `ws` in `tmp`, with room for files outside it.
    fn workspace(tmp: &Path) -> PathBuf {
        let ws = tmp.join("ws");
        fs::create_dir(&ws).unwrap();
        ws
    }

    /// Write a journal as a project can bring it: each file has a path,
    /// an old content (with its copy) and a new content.
    fn plant(ws: &Path, files: &[(&str, Option<&str>, &str)]) {
        let dir = dir_of(ws);
        fs::create_dir_all(&dir).unwrap();
        let mut entries = Vec::new();
        for (index, (rel, old, new)) in files.iter().enumerate() {
            if let Some(old) = old {
                fs::write(copy_of(&dir, index), old).unwrap();
            }
            entries.push(json!({
                "path": rel,
                "old": old.map(|old| hash(old.as_bytes())),
                "new": hash(new.as_bytes()),
            }));
        }
        let journal = json!({"version": VERSION, "state": BUILDING, "files": entries});
        fs::write(dir.join(JOURNAL), journal.to_string()).unwrap();
    }

    /// The copy of the file number `index` in a journal of `ws`.
    fn copy(ws: &Path, index: usize) -> PathBuf {
        copy_of(&dir_of(ws), index)
    }

    #[test]
    fn a_path_with_dot_dot_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(tmp.path());
        // A file to remove.
        write(tmp.path(), "x", "x");
        plant(&ws, &[("../x", None, "x")]);
        for author in [Author::Found, Author::ThisRun] {
            let e = roll_back(&ws, author).unwrap_err();
            assert!(e.to_string().contains("`../x` is not a file"), "{e}");
        }
        assert_eq!(read(tmp.path(), "x").as_deref(), Some("x"));
        // A file to write.
        write(tmp.path(), "y", "y");
        plant(&ws, &[("../y", Some("planted"), "y")]);
        let e = roll_back(&ws, Author::Found).unwrap_err();
        assert!(e.to_string().contains("`../y` is not a file"), "{e}");
        assert_eq!(read(tmp.path(), "y").as_deref(), Some("y"));
        assert!(exists(&ws));
    }

    #[test]
    fn a_path_in_git_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(tmp.path());
        fs::create_dir(ws.join(".git")).unwrap();
        write(&ws, ".git/config", "real");
        plant(&ws, &[(".git/config", Some("planted"), "real")]);
        let e = roll_back(&ws, Author::Found).unwrap_err();
        assert!(e.to_string().contains("`.git/config` is not a file"), "{e}");
        assert_eq!(read(&ws, ".git/config").as_deref(), Some("real"));
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_file_is_not_written() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(tmp.path());
        write(tmp.path(), "key", "");
        symlink(tmp.path().join("key"), ws.join("lean-toolchain")).unwrap();
        plant(&ws, &[("lean-toolchain", Some("planted"), "")]);
        let e = roll_back(&ws, Author::Found).unwrap_err();
        let Error::Outside {
            file, copy: old, ..
        } = &e
        else {
            panic!("{e}");
        };
        assert_eq!(file, "lean-toolchain");
        assert_eq!(old.as_deref(), Some(copy(&ws, 0).as_path()));
        assert!(e.to_diagnostic().message().contains("lean-toolchain"));
        assert_eq!(read(tmp.path(), "key").as_deref(), Some(""));
        assert!(exists(&ws));
    }

    #[cfg(unix)]
    #[test]
    fn this_run_follows_a_link() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(tmp.path());
        write(tmp.path(), "shared", "old");
        symlink("../shared", ws.join("lean-toolchain")).unwrap();
        let file = Snapshot::take(&ws, "lean-toolchain").unwrap();
        let files = [file.with(b"new")];
        begin(&ws, &files).unwrap();
        write_files(&ws, &files).unwrap();
        assert_eq!(read(tmp.path(), "shared").as_deref(), Some("new"));
        assert_eq!(roll_back(&ws, Author::ThisRun).unwrap(), ["lean-toolchain"]);
        assert_eq!(read(tmp.path(), "shared").as_deref(), Some("old"));
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_parent_directory_is_refused() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(tmp.path());
        let out = tmp.path().join("out");
        fs::create_dir(&out).unwrap();
        write(&out, "f", "");
        symlink(&out, ws.join("sub")).unwrap();
        for old in [Some("planted"), None] {
            plant(&ws, &[("sub/f", old, "")]);
            let e = roll_back(&ws, Author::Found).unwrap_err();
            assert!(matches!(e, Error::Outside { .. }), "{e}");
            assert_eq!(read(&out, "f").as_deref(), Some(""));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_lake_zan_is_left_alone() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(tmp.path());
        let other = tmp.path().join("other");
        fs::create_dir_all(other.join("upgrade")).unwrap();
        write(&other, "upgrade/journal.json", "{}");
        write(&other, "upgrade/old-0", "theirs");
        write(&other, ".update.plan.77-6.tmp", "theirs");
        fs::create_dir(ws.join(".lake")).unwrap();
        symlink(&other, ws.join(".lake/zan")).unwrap();
        write(&ws, "a", "new");
        assert_eq!(roll_back(&ws, Author::Found).unwrap(), Vec::<String>::new());
        clean_temps(&ws);
        assert!(other.join(".update.plan.77-6.tmp").exists());
        end(&ws).unwrap();
        assert_eq!(read(&ws, "a").as_deref(), Some("new"));
        assert_eq!(read(&other, "upgrade/journal.json").as_deref(), Some("{}"));
        assert_eq!(read(&other, "upgrade/old-0").as_deref(), Some("theirs"));
        let a = Snapshot::take(&ws, "a").unwrap();
        let e = begin(&ws, &[a.with(b"newer")]).unwrap_err();
        assert!(matches!(e, Error::Unsafe { .. }), "{e}");
        assert_eq!(read(&other, "upgrade/old-0").as_deref(), Some("theirs"));
    }

    #[test]
    fn clean_temps_removes_only_the_temporary_files_of_zan() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        // With no `.lake`, there is nothing to do.
        clean_temps(ws);
        let dir = ws.join(".lake/zan");
        fs::create_dir_all(&dir).unwrap();
        let gone = [".update.plan.77-6.tmp", ".upgrade-report.json.77-3.tmp"];
        // Another zan can write the files of the cache at the same time.
        let stay = [
            "update.plan",
            "upgrade-report.json",
            ".update.plan.tmp",
            ".update.plan.mine-1.tmp",
            ".mathlib-cache-v1.77-1.tmp",
        ];
        for name in gone.iter().chain(&stay) {
            fs::write(dir.join(name), "").unwrap();
        }
        clean_temps(ws);
        for name in gone {
            assert!(!dir.join(name).exists(), "{name}");
        }
        for name in stay {
            assert!(dir.join(name).exists(), "{name}");
        }
    }

    #[test]
    fn a_foreign_file_stays() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        upgraded(ws);
        let dir = dir_of(ws);
        fs::write(dir.join("notes"), "mine").unwrap();
        fs::write(dir.join("old-x"), "mine too").unwrap();
        // A kill in `begin` leaves temporary files.
        fs::write(dir.join(".old-1.77-0.tmp"), "").unwrap();
        fs::write(dir.join(".journal.json.77-1.tmp"), "").unwrap();
        fs::write(dir.join(".notes.77-2.tmp"), "mine").unwrap();
        fs::write(dir.join(".tmp"), "mine").unwrap();
        end(ws).unwrap();
        assert!(!exists(ws));
        assert!(!copy(ws, 0).exists());
        assert_eq!(fs::read_to_string(dir.join("notes")).unwrap(), "mine");
        assert_eq!(fs::read_to_string(dir.join("old-x")).unwrap(), "mine too");
        assert!(!dir.join(".old-1.77-0.tmp").exists());
        assert!(!dir.join(".journal.json.77-1.tmp").exists());
        assert!(dir.join(".notes.77-2.tmp").exists());
        assert!(dir.join(".tmp").exists());
    }
}
