//! Write the manifest and `lean-toolchain` together.
//!
//! A failure or a kill leaves the old files or the new files, never a mix.
//! zan writes each new file to a temporary file next to it and syncs it.
//! Then it writes the plan, `.lake/zan/update.plan`, with a rename. The
//! plan is the commit point. After the plan, zan renames each temporary
//! file into place and removes the plan. If zan stops after the plan, the
//! next `zan update` finds the plan and renames the temporary files that
//! are still there. If zan stops before the plan, the project is old, and
//! the next run removes the temporary files.
//!
//! The plan holds the hash of the old content and of the new content of
//! each file. zan writes a file only if the disk still has one of the two.
//! So a change that the user made after a kill, for example with
//! `git checkout`, stays.
//!
//! A file can be a symbolic link, for example `lean-toolchain` of a test
//! project that links to `../lean-toolchain`. Lake writes through the
//! link, and so does zan: the temporary file goes next to the real file,
//! and the rename replaces the real file. The link is the user's, so the
//! real file can be outside the workspace.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use zan_resolver::path::check_inside;

use super::Error;

/// The plan, relative to the workspace.
const PLAN: [&str; 3] = [".lake", "zan", "update.plan"];

/// The first line of a plan.
const PLAN_HEADER: &str = "zan update plan v2";

/// The files whose temporary files zan removes if there is no plan.
const WRITTEN: [&str; 3] = [
    "lakefile.toml",
    zan_manifest::DEFAULT_MANIFEST_FILE,
    super::TOOLCHAIN_FILE,
];

/// The hash in a plan of a file that does not exist.
const NO_FILE: &str = "-";

/// The most links that zan follows for one file, as Linux does.
const MAX_LINKS: usize = 40;

/// The content of a file at the start of the run.
#[derive(Debug, Clone)]
pub(crate) struct Snapshot {
    /// The path of the file, relative to the workspace, with `/` between
    /// parts.
    pub(crate) rel: String,
    /// The content. `None` if the file did not exist.
    pub(crate) bytes: Option<Vec<u8>>,
}

impl Snapshot {
    /// Read the file `rel` of the workspace `ws`. A link is followed.
    pub(crate) fn take(ws: &Path, rel: &str) -> Result<Snapshot, Error> {
        let path = real_path(&native(ws, rel))?;
        Ok(Snapshot {
            rel: rel.to_owned(),
            bytes: read_optional(&path)?,
        })
    }

    /// The file with the new content `bytes`.
    pub(crate) fn with<'a>(&'a self, bytes: &'a [u8]) -> NewFile<'a> {
        NewFile {
            rel: &self.rel,
            bytes,
            old: self.bytes.as_deref(),
        }
    }
}

/// A file to write, relative to the workspace, with `/` between parts.
#[derive(Debug, Clone, Copy)]
pub(crate) struct NewFile<'a> {
    /// The path of the file.
    pub(crate) rel: &'a str,
    /// The new content.
    pub(crate) bytes: &'a [u8],
    /// The content at the start of the run. `None` if the file did not
    /// exist. zan writes nothing if the disk has other content now.
    pub(crate) old: Option<&'a [u8]>,
}

/// A file that changes, with its real path on the disk.
struct Change<'f, 'a> {
    file: &'f NewFile<'a>,
    path: PathBuf,
}

/// Write the files that change. Gives the paths of the files that zan
/// wrote, relative to the workspace.
///
/// If a file on the disk is not as at the start of the run, zan writes no
/// file.
pub(crate) fn write_files(ws: &Path, files: &[NewFile<'_>]) -> Result<Vec<String>, Error> {
    let mut changed = Vec::new();
    for file in files {
        if check_inside(file.rel, ".", true).is_err() {
            return Err(Error::Unsafe {
                path: PathBuf::from(file.rel),
                reason: "it is not inside the workspace".to_owned(),
            });
        }
        let path = real_path(&native(ws, file.rel))?;
        let now = read_optional(&path)?;
        if now.as_deref() != file.old {
            return Err(Error::Changed { path });
        }
        if now.as_deref() != Some(file.bytes) {
            changed.push(Change { file, path });
        }
    }
    match changed.as_slice() {
        [] => {}
        [one] => {
            zan_fs::write_atomic(&one.path, one.file.bytes).map_err(|e| fs_error(&e))?;
        }
        many => write_together(ws, many)?,
    }
    Ok(changed.iter().map(|c| c.file.rel.to_owned()).collect())
}

/// Write two or more files with a plan.
fn write_together(ws: &Path, files: &[Change<'_, '_>]) -> Result<(), Error> {
    let temps: Vec<PathBuf> = files.iter().map(|c| temp_of(&c.path)).collect();
    let written = files
        .iter()
        .zip(&temps)
        .try_for_each(|(change, tmp)| write_synced(tmp, change.file.bytes));
    if let Err(e) = written {
        for tmp in &temps {
            zan_fs::clean_file(tmp);
        }
        return Err(e);
    }
    let mut plan = format!("{PLAN_HEADER}\n");
    for change in files {
        let file = change.file;
        let old = file.old.map_or_else(|| NO_FILE.to_owned(), hash);
        let _ = writeln!(plan, "{old} {} {}", hash(file.bytes), file.rel);
    }
    let plan_path = plan_path(ws);
    let committed = match plan_path.parent() {
        Some(dir) => fs::create_dir_all(dir).map_err(io_error("create", dir)),
        None => Ok(()),
    }
    .and_then(|()| zan_fs::write_atomic(&plan_path, plan.as_bytes()).map_err(|e| fs_error(&e)));
    if let Err(e) = committed {
        for tmp in &temps {
            zan_fs::clean_file(tmp);
        }
        return Err(e);
    }
    for change in files {
        rename_into_place(&change.path)?;
    }
    remove_plan(&plan_path)
}

/// One line of a plan.
struct PlanLine<'t> {
    /// The hash of the old content. `None` if the file did not exist.
    old: Option<&'t str>,
    /// The hash of the new content.
    new: &'t str,
    /// The path of the file, relative to the workspace.
    rel: &'t str,
}

/// There is a write that a failure or a kill stopped after the commit
/// point, so [`recover`] has work.
pub(crate) fn pending(ws: &Path) -> bool {
    fs::symlink_metadata(plan_path(ws)).is_ok()
}

/// Finish a write that a failure or a kill stopped after the commit
/// point. Gives the files that zan renamed into place. If there is no
/// plan, the write stopped before the commit point, and zan removes its
/// temporary files. The caller holds the lock of the workspace.
///
/// zan first checks each file of the plan. Each file must have its old
/// content with a complete temporary file, or its new content. Else zan
/// renames nothing and stops with [`Error::Plan`].
pub(crate) fn recover(ws: &Path) -> Result<Vec<String>, Error> {
    let plan_path = plan_path(ws);
    let text = match fs::read_to_string(&plan_path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // zan does not follow a link here, because a project can bring
            // a link to a file outside the workspace.
            for rel in WRITTEN {
                zan_fs::clean_file(temp_of(&ws.join(rel)));
            }
            return Ok(Vec::new());
        }
        Err(e) => return Err(io_error("read", &plan_path)(e)),
    };
    let bad = |reason: String| Error::Plan {
        path: plan_path.clone(),
        reason,
    };
    let lines = parse_plan(&text).map_err(bad)?;
    let mut todo = Vec::new();
    for line in &lines {
        let path = real_path(&native(ws, line.rel))?;
        let tmp = temp_of(&path);
        let now = read_optional(&path)?;
        let now = now.as_deref().map(hash);
        if now.as_deref() == Some(line.new) {
            // An earlier run renamed it.
            zan_fs::clean_file(&tmp);
            continue;
        }
        if now.as_deref() != line.old {
            return Err(bad(format!(
                "`{}` changed after the earlier `zan update` stopped, so zan does not write it",
                line.rel
            )));
        }
        let staged = read_optional(&tmp)?;
        if staged.as_deref().map(hash).as_deref() != Some(line.new) {
            return Err(bad(format!(
                "the new content of `{}` is missing or not complete",
                line.rel
            )));
        }
        todo.push((line.rel, path));
    }
    let mut renamed = Vec::new();
    for (rel, path) in todo {
        rename_into_place(&path)?;
        renamed.push(rel.to_owned());
    }
    remove_plan(&plan_path)?;
    Ok(renamed)
}

/// The lines of a plan, or what is wrong with it.
fn parse_plan(text: &str) -> Result<Vec<PlanLine<'_>>, String> {
    let mut lines = text.lines();
    if lines.next() != Some(PLAN_HEADER) {
        return Err("the first line is not the header of a plan".to_owned());
    }
    let mut parsed = Vec::new();
    for line in lines.filter(|line| !line.is_empty()) {
        let mut parts = line.splitn(3, ' ');
        let (Some(old), Some(new), Some(rel)) = (parts.next(), parts.next(), parts.next()) else {
            return Err(format!("the line `{line}` has fewer than three parts"));
        };
        if check_inside(rel, ".", true).is_err() {
            return Err(format!("the path `{rel}` is not inside the workspace"));
        }
        parsed.push(PlanLine {
            old: (old != NO_FILE).then_some(old),
            new,
            rel,
        });
    }
    Ok(parsed)
}

/// Rename the temporary file of `path` into place.
fn rename_into_place(path: &Path) -> Result<(), Error> {
    let tmp = temp_of(path);
    zan_fs::rename(&tmp, path).map_err(io_error("rename", &tmp))?;
    if let Some(dir) = path.parent() {
        zan_fs::sync_dir(dir).map_err(|e| fs_error(&e))?;
    }
    Ok(())
}

fn remove_plan(plan: &Path) -> Result<(), Error> {
    match zan_fs::remove_file(plan) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_error("remove", plan)(e)),
    }
    if let Some(dir) = plan.parent() {
        zan_fs::sync_dir(dir).map_err(|e| fs_error(&e))?;
    }
    Ok(())
}

/// The path that a write to `path` changes: zan follows each symbolic
/// link, as `open` does. The target of the last link does not have to
/// exist: a write makes it, as Lake's write does.
pub(crate) fn real_path(path: &Path) -> Result<PathBuf, Error> {
    let mut path = path.to_path_buf();
    for _ in 0..MAX_LINKS {
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = fs::read_link(&path).map_err(io_error("read", &path))?;
                // `join` gives `target` if it is absolute.
                path = match path.parent() {
                    Some(dir) => dir.join(target),
                    None => target,
                };
            }
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(path),
            Err(e) => return Err(io_error("read", &path)(e)),
        }
    }
    Err(Error::Unsafe {
        path,
        reason: format!("it is a chain of more than {MAX_LINKS} symbolic links"),
    })
}

/// The content of `path`, or `None` if it does not exist.
fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, Error> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_error("read", path)(e)),
    }
}

/// The hash of a content in a plan.
fn hash(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Write `bytes` to `path` and sync the file.
fn write_synced(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    let mut file = File::create(path).map_err(io_error("write", path))?;
    file.write_all(bytes).map_err(io_error("write", path))?;
    file.sync_all().map_err(io_error("sync", path))
}

/// The temporary file of `path`: `.NAME.zan-update` in the same directory.
fn temp_of(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    path.with_file_name(format!(".{name}.zan-update"))
}

fn plan_path(ws: &Path) -> PathBuf {
    PLAN.iter()
        .fold(ws.to_path_buf(), |path, part| path.join(part))
}

/// The native path of `rel`, a path with `/` between parts.
pub(crate) fn native(base: &Path, rel: &str) -> PathBuf {
    rel.split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .fold(base.to_path_buf(), |path, part| path.join(part))
}

/// The error of an operation of `std::fs` on `path`.
pub(crate) fn io_error(op: &'static str, path: &Path) -> impl FnOnce(io::Error) -> Error {
    let path = path.to_path_buf();
    move |source| Error::Io { op, path, source }
}

pub(crate) fn fs_error(e: &zan_fs::Error) -> Error {
    Error::Io {
        op: e.op(),
        path: e.path().to_path_buf(),
        source: match e.io().raw_os_error() {
            Some(raw) => io::Error::from_raw_os_error(raw),
            None => io::Error::new(e.kind(), e.io().to_string()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The files with their new content, and the old content from the
    /// disk.
    fn snapshots(ws: &Path, pairs: &[(&str, &str)]) -> Vec<(Snapshot, String)> {
        pairs
            .iter()
            .map(|(rel, text)| (Snapshot::take(ws, rel).unwrap(), (*text).to_owned()))
            .collect()
    }

    fn files(snaps: &[(Snapshot, String)]) -> Vec<NewFile<'_>> {
        snaps
            .iter()
            .map(|(snap, text)| snap.with(text.as_bytes()))
            .collect()
    }

    fn write_plan(ws: &Path, lines: &[(Option<&str>, &str, &str)]) -> PathBuf {
        let plan = plan_path(ws);
        fs::create_dir_all(plan.parent().unwrap()).unwrap();
        let mut text = format!("{PLAN_HEADER}\n");
        for (old, new, rel) in lines {
            let old = old.map_or_else(|| NO_FILE.to_owned(), |o| hash(o.as_bytes()));
            let _ = writeln!(text, "{old} {} {rel}", hash(new.as_bytes()));
        }
        fs::write(&plan, text).unwrap();
        plan
    }

    #[test]
    fn only_changed_files_are_written() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        fs::write(ws.join("lean-toolchain"), "old").unwrap();
        fs::write(ws.join("lake-manifest.json"), "same").unwrap();
        let snaps = snapshots(
            ws,
            &[("lake-manifest.json", "same"), ("lean-toolchain", "new")],
        );
        let written = write_files(ws, &files(&snaps)).unwrap();
        assert_eq!(written, ["lean-toolchain"]);
        assert_eq!(
            fs::read_to_string(ws.join("lean-toolchain")).unwrap(),
            "new"
        );
        assert!(!plan_path(ws).exists());
    }

    #[test]
    fn two_files_are_written_with_a_plan() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        fs::write(ws.join("lean-toolchain"), "old").unwrap();
        let snaps = snapshots(
            ws,
            &[("lake-manifest.json", "{}"), ("lean-toolchain", "new")],
        );
        let written = write_files(ws, &files(&snaps)).unwrap();
        assert_eq!(written, ["lake-manifest.json", "lean-toolchain"]);
        assert_eq!(
            fs::read_to_string(ws.join("lake-manifest.json")).unwrap(),
            "{}"
        );
        assert_eq!(
            fs::read_to_string(ws.join("lean-toolchain")).unwrap(),
            "new"
        );
        assert!(!plan_path(ws).exists());
        assert!(!ws.join(".lean-toolchain.zan-update").exists());
    }

    #[test]
    fn a_file_that_changed_during_the_run_stops_the_write() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        fs::write(ws.join("lean-toolchain"), "old").unwrap();
        fs::write(ws.join("lake-manifest.json"), "old").unwrap();
        let snaps = snapshots(
            ws,
            &[("lake-manifest.json", "new"), ("lean-toolchain", "new")],
        );
        // The user edits a file while zan runs.
        fs::write(ws.join("lean-toolchain"), "edit").unwrap();
        let err = write_files(ws, &files(&snaps)).unwrap_err();
        assert!(matches!(err, Error::Changed { .. }), "{err:?}");
        assert_eq!(
            fs::read_to_string(ws.join("lake-manifest.json")).unwrap(),
            "old"
        );
        assert_eq!(
            fs::read_to_string(ws.join("lean-toolchain")).unwrap(),
            "edit"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_written_through() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("docs");
        fs::create_dir_all(&ws).unwrap();
        fs::write(dir.path().join("lean-toolchain"), "old").unwrap();
        std::os::unix::fs::symlink("../lean-toolchain", ws.join("lean-toolchain")).unwrap();
        // A broken link: the write makes its target.
        std::os::unix::fs::symlink("real-manifest.json", ws.join("lake-manifest.json")).unwrap();
        let snaps = snapshots(
            &ws,
            &[("lake-manifest.json", "{}"), ("lean-toolchain", "new")],
        );
        let written = write_files(&ws, &files(&snaps)).unwrap();
        assert_eq!(written, ["lake-manifest.json", "lean-toolchain"]);
        let link = fs::symlink_metadata(ws.join("lean-toolchain")).unwrap();
        assert!(link.file_type().is_symlink());
        assert_eq!(
            fs::read_to_string(dir.path().join("lean-toolchain")).unwrap(),
            "new"
        );
        assert!(
            fs::symlink_metadata(ws.join("lake-manifest.json"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(ws.join("real-manifest.json")).unwrap(),
            "{}"
        );
        assert!(!dir.path().join(".lean-toolchain.zan-update").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_loop_of_links_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        std::os::unix::fs::symlink("b", ws.join("a")).unwrap();
        std::os::unix::fs::symlink("a", ws.join("b")).unwrap();
        assert!(matches!(
            real_path(&ws.join("a")),
            Err(Error::Unsafe { .. })
        ));
    }

    #[test]
    fn recover_finishes_a_write_after_the_plan() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        // A kill after the plan and after the first rename.
        fs::write(ws.join("lake-manifest.json"), "new").unwrap();
        fs::write(ws.join("lean-toolchain"), "old").unwrap();
        fs::write(ws.join(".lean-toolchain.zan-update"), "new").unwrap();
        let plan = write_plan(
            ws,
            &[
                (Some("old"), "new", "lake-manifest.json"),
                (Some("old"), "new", "lean-toolchain"),
            ],
        );
        assert_eq!(recover(ws).unwrap(), ["lean-toolchain"]);
        assert_eq!(
            fs::read_to_string(ws.join("lean-toolchain")).unwrap(),
            "new"
        );
        assert!(!plan.exists());
        assert_eq!(recover(ws).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn recover_removes_the_temporary_files_of_a_write_before_the_plan() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let temps = WRITTEN.map(|rel| ws.join(format!(".{rel}.zan-update")));
        for (rel, tmp) in WRITTEN.iter().zip(&temps) {
            fs::write(ws.join(rel), "old").unwrap();
            fs::write(tmp, "new").unwrap();
        }
        fs::write(ws.join(".notes.zan-update"), "mine").unwrap();
        assert_eq!(recover(ws).unwrap(), Vec::<String>::new());
        for (rel, tmp) in WRITTEN.iter().zip(&temps) {
            assert_eq!(fs::read_to_string(ws.join(rel)).unwrap(), "old");
            assert!(!tmp.exists(), "{}", tmp.display());
        }
        assert!(ws.join(".notes.zan-update").exists());
    }

    #[test]
    fn recover_makes_a_file_that_was_missing() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        fs::write(ws.join(".lake-manifest.json.zan-update"), "new").unwrap();
        write_plan(ws, &[(None, "new", "lake-manifest.json")]);
        assert_eq!(recover(ws).unwrap(), ["lake-manifest.json"]);
        assert_eq!(
            fs::read_to_string(ws.join("lake-manifest.json")).unwrap(),
            "new"
        );
    }

    #[test]
    fn recover_keeps_a_later_edit() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        // A kill after the plan. Then the user changes `lean-toolchain`
        // by hand.
        fs::write(ws.join("lake-manifest.json"), "old").unwrap();
        fs::write(ws.join(".lake-manifest.json.zan-update"), "new").unwrap();
        fs::write(ws.join("lean-toolchain"), "edit").unwrap();
        fs::write(ws.join(".lean-toolchain.zan-update"), "new").unwrap();
        let plan = write_plan(
            ws,
            &[
                (Some("old"), "new", "lake-manifest.json"),
                (Some("old"), "new", "lean-toolchain"),
            ],
        );
        assert!(matches!(recover(ws), Err(Error::Plan { .. })));
        // zan wrote nothing, and the plan stays for the user to check.
        assert_eq!(
            fs::read_to_string(ws.join("lake-manifest.json")).unwrap(),
            "old"
        );
        assert_eq!(
            fs::read_to_string(ws.join("lean-toolchain")).unwrap(),
            "edit"
        );
        assert!(plan.exists());
    }

    #[test]
    fn recover_refuses_a_missing_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        fs::write(ws.join("lean-toolchain"), "old").unwrap();
        write_plan(ws, &[(Some("old"), "new", "lean-toolchain")]);
        assert!(matches!(recover(ws), Err(Error::Plan { .. })));
        assert_eq!(
            fs::read_to_string(ws.join("lean-toolchain")).unwrap(),
            "old"
        );
    }

    #[test]
    fn a_write_before_the_plan_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        fs::write(ws.join("lean-toolchain"), "old").unwrap();
        // A kill before the plan leaves only a temporary file.
        fs::write(ws.join(".lean-toolchain.zan-update"), "new").unwrap();
        assert_eq!(recover(ws).unwrap(), Vec::<String>::new());
        assert_eq!(
            fs::read_to_string(ws.join("lean-toolchain")).unwrap(),
            "old"
        );
    }

    #[test]
    fn a_plan_with_a_path_outside_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        write_plan(ws, &[(None, "a", "../outside")]);
        assert!(matches!(recover(ws), Err(Error::Plan { .. })));
        let outside = NewFile {
            rel: "../x",
            bytes: b"a",
            old: None,
        };
        assert!(
            write_files(ws, &[outside]).is_err(),
            "a path outside the workspace is refused"
        );
    }

    #[test]
    fn an_old_plan_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let plan = plan_path(ws);
        fs::create_dir_all(plan.parent().unwrap()).unwrap();
        fs::write(&plan, "zan update plan v1\nlean-toolchain\n").unwrap();
        assert!(matches!(recover(ws), Err(Error::Plan { .. })));
    }
}
