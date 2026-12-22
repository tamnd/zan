//! Write the manifest and `lean-toolchain` together.
//!
//! A failure or a kill leaves the old files or the new files, never a mix.
//! zan writes each new file to a temporary file next to it and syncs it.
//! Then it writes the plan, `.lake/zan/update.plan`, with a rename. The
//! plan is the commit point. After the plan, zan renames each temporary
//! file into place and removes the plan. If zan stops after the plan, the
//! next `zan update` finds the plan and renames the temporary files that
//! are still there.

use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use zan_resolver::path::check_inside;

use super::Error;

/// The plan, relative to the workspace.
const PLAN: [&str; 3] = [".lake", "zan", "update.plan"];

/// The first line of a plan.
const PLAN_HEADER: &str = "zan update plan v1";

/// A file to write, relative to the workspace, with `/` between parts.
#[derive(Debug)]
pub(crate) struct NewFile<'a> {
    /// The path of the file.
    pub(crate) rel: &'a str,
    /// The new content.
    pub(crate) bytes: &'a [u8],
}

/// Write the files that change. Gives the paths of the files that zan
/// wrote, relative to the workspace.
pub(crate) fn write_files(ws: &Path, files: &[NewFile<'_>]) -> Result<Vec<String>, Error> {
    let mut changed = Vec::new();
    for file in files {
        if check_inside(file.rel, ".", true).is_err() {
            return Err(Error::Unsafe {
                path: PathBuf::from(file.rel),
                reason: "it is not inside the workspace".to_owned(),
            });
        }
        let path = native(ws, file.rel);
        if fs::read(&path).ok().as_deref() != Some(file.bytes) {
            changed.push(file);
        }
    }
    match changed.as_slice() {
        [] => {}
        [one] => {
            let path = native(ws, one.rel);
            zan_fs::write_atomic(&path, one.bytes).map_err(|e| fs_error(&e))?;
        }
        many => write_together(ws, many)?,
    }
    Ok(changed.iter().map(|f| f.rel.to_owned()).collect())
}

/// Write two or more files with a plan.
fn write_together(ws: &Path, files: &[&NewFile<'_>]) -> Result<(), Error> {
    let temps: Vec<PathBuf> = files.iter().map(|f| temp_of(&native(ws, f.rel))).collect();
    let written = files
        .iter()
        .zip(&temps)
        .try_for_each(|(file, tmp)| write_synced(tmp, file.bytes));
    if let Err(e) = written {
        for tmp in &temps {
            let _ = fs::remove_file(tmp);
        }
        return Err(e);
    }
    let mut plan = format!("{PLAN_HEADER}\n");
    for file in files {
        plan.push_str(file.rel);
        plan.push('\n');
    }
    let plan_path = plan_path(ws);
    let committed = match plan_path.parent() {
        Some(dir) => fs::create_dir_all(dir).map_err(io_error("create", dir)),
        None => Ok(()),
    }
    .and_then(|()| zan_fs::write_atomic(&plan_path, plan.as_bytes()).map_err(|e| fs_error(&e)));
    if let Err(e) = committed {
        for tmp in &temps {
            let _ = fs::remove_file(tmp);
        }
        return Err(e);
    }
    roll_forward(ws, files.iter().map(|f| f.rel))?;
    remove_plan(&plan_path)
}

/// Finish a write that a failure or a kill stopped after the commit
/// point. Gives the files that zan renamed into place.
pub(crate) fn recover(ws: &Path) -> Result<Vec<String>, Error> {
    let plan_path = plan_path(ws);
    let text = match fs::read_to_string(&plan_path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io_error("read", &plan_path)(e)),
    };
    let mut lines = text.lines();
    if lines.next() != Some(PLAN_HEADER) {
        return Err(Error::Plan {
            path: plan_path,
            reason: "the first line is not the header of a plan".to_owned(),
        });
    }
    let rels: Vec<&str> = lines.filter(|line| !line.is_empty()).collect();
    if let Some(bad) = rels
        .iter()
        .find(|rel| check_inside(rel, ".", true).is_err())
    {
        return Err(Error::Plan {
            path: plan_path,
            reason: format!("the path `{bad}` is not inside the workspace"),
        });
    }
    let renamed = roll_forward(ws, rels.iter().copied())?;
    remove_plan(&plan_path)?;
    Ok(renamed)
}

/// Rename the temporary file of each path into place, if it is still
/// there. Gives the paths that zan renamed.
fn roll_forward<'a>(ws: &Path, rels: impl Iterator<Item = &'a str>) -> Result<Vec<String>, Error> {
    let mut renamed = Vec::new();
    for rel in rels {
        let path = native(ws, rel);
        let tmp = temp_of(&path);
        match fs::rename(&tmp, &path) {
            Ok(()) => renamed.push(rel.to_owned()),
            // An earlier run renamed it.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_error("rename", &tmp)(e)),
        }
        if let Some(dir) = path.parent() {
            zan_fs::sync_dir(dir).map_err(|e| fs_error(&e))?;
        }
    }
    Ok(renamed)
}

fn remove_plan(plan: &Path) -> Result<(), Error> {
    match fs::remove_file(plan) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_error("remove", plan)(e)),
    }
    if let Some(dir) = plan.parent() {
        zan_fs::sync_dir(dir).map_err(|e| fs_error(&e))?;
    }
    Ok(())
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

fn fs_error(e: &zan_fs::Error) -> Error {
    Error::Io {
        op: e.op(),
        path: e.path().to_path_buf(),
        source: io::Error::new(e.kind(), e.io().to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files<'a>(pairs: &'a [(&'a str, &'a str)]) -> Vec<NewFile<'a>> {
        pairs
            .iter()
            .map(|(rel, text)| NewFile {
                rel,
                bytes: text.as_bytes(),
            })
            .collect()
    }

    #[test]
    fn only_changed_files_are_written() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        fs::write(ws.join("lean-toolchain"), "old").unwrap();
        fs::write(ws.join("lake-manifest.json"), "same").unwrap();
        let written = write_files(
            ws,
            &files(&[("lake-manifest.json", "same"), ("lean-toolchain", "new")]),
        )
        .unwrap();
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
        let written = write_files(
            ws,
            &files(&[("lake-manifest.json", "{}"), ("lean-toolchain", "new")]),
        )
        .unwrap();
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
    fn recover_finishes_a_write_after_the_plan() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        fs::write(ws.join("lean-toolchain"), "old").unwrap();
        fs::write(ws.join("lake-manifest.json"), "old").unwrap();
        // A kill after the plan and after the first rename.
        fs::write(ws.join("lake-manifest.json"), "new").unwrap();
        fs::write(ws.join(".lean-toolchain.zan-update"), "new").unwrap();
        let plan = plan_path(ws);
        fs::create_dir_all(plan.parent().unwrap()).unwrap();
        fs::write(
            &plan,
            format!("{PLAN_HEADER}\nlake-manifest.json\nlean-toolchain\n"),
        )
        .unwrap();
        assert_eq!(recover(ws).unwrap(), ["lean-toolchain"]);
        assert_eq!(
            fs::read_to_string(ws.join("lean-toolchain")).unwrap(),
            "new"
        );
        assert!(!plan.exists());
        assert_eq!(recover(ws).unwrap(), Vec::<String>::new());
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
        let plan = plan_path(ws);
        fs::create_dir_all(plan.parent().unwrap()).unwrap();
        fs::write(&plan, format!("{PLAN_HEADER}\n../outside\n")).unwrap();
        assert!(matches!(recover(ws), Err(Error::Plan { .. })));
        assert!(
            write_files(ws, &files(&[("../x", "a")])).is_err(),
            "a path outside the workspace is refused"
        );
    }
}
