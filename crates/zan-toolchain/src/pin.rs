//! Write the `lean-toolchain` file of a project.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::Error;
use crate::active::canonical_dir;

/// The result of [`pin`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pinned {
    /// The `lean-toolchain` file.
    pub path: PathBuf,
    /// The first line of the file before the change, trimmed, if the file
    /// existed.
    pub old: Option<String>,
    /// False if the file had the same content already.
    pub changed: bool,
}

/// Find the root of the project: the first directory from `start` to the
/// root of the file system that has `lakefile.lean` or `lakefile.toml`.
pub fn project_root(start: &Path) -> Result<PathBuf, Error> {
    let start = canonical_dir(start);
    start
        .ancestors()
        .find(|d| d.join("lakefile.lean").is_file() || d.join("lakefile.toml").is_file())
        .map(Path::to_path_buf)
        .ok_or(Error::NoProject(start))
}

/// Write `name` on one line to `root/lean-toolchain`.
///
/// An existing file keeps its line ending: `\n`, `\r\n` or none. A new file
/// gets `\n`. elan and Lake accept all three.
pub fn pin(root: &Path, name: &str) -> Result<Pinned, Error> {
    let (pinned, text) = plan(root, name)?;
    if pinned.changed {
        zan_fs::write_atomic(&pinned.path, text.as_bytes())?;
    }
    Ok(pinned)
}

/// Tell what [`pin`] would do, and write nothing.
pub fn check_pin(root: &Path, name: &str) -> Result<Pinned, Error> {
    plan(root, name).map(|(pinned, _)| pinned)
}

/// The result of [`pin`] and the new content of the file.
fn plan(root: &Path, name: &str) -> Result<(Pinned, String), Error> {
    let path = root.join("lean-toolchain");
    let old = match fs::read(&path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(Error::io("read", &path)(e)),
    };
    let ending = match &old {
        None => "\n",
        Some(bytes) if bytes.ends_with(b"\r\n") => "\r\n",
        Some(bytes) if bytes.ends_with(b"\n") => "\n",
        Some(_) => "",
    };
    let text = format!("{name}{ending}");
    let changed = old.as_deref() != Some(text.as_bytes());
    let old = old.map(|bytes| {
        String::from_utf8_lossy(&bytes)
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned()
    });
    Ok((Pinned { path, old, changed }, text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_line_ending() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let file = root.join("lean-toolchain");

        let pinned = pin(root, "leanprover/lean4:v4.1.0").unwrap();
        assert_eq!(pinned.old, None);
        assert!(pinned.changed);
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "leanprover/lean4:v4.1.0\n"
        );

        let pinned = pin(root, "leanprover/lean4:v4.1.0").unwrap();
        assert_eq!(pinned.old.as_deref(), Some("leanprover/lean4:v4.1.0"));
        assert!(!pinned.changed);

        for (before, after) in [
            ("v4.0.0", "leanprover/lean4:v4.2.0"),
            ("v4.0.0\r\n", "leanprover/lean4:v4.2.0\r\n"),
            ("v4.0.0\n\n# a comment\n", "leanprover/lean4:v4.2.0\n"),
        ] {
            fs::write(&file, before).unwrap();
            let check = check_pin(root, "leanprover/lean4:v4.2.0").unwrap();
            assert_eq!(fs::read_to_string(&file).unwrap(), before);
            let pinned = pin(root, "leanprover/lean4:v4.2.0").unwrap();
            assert_eq!(pinned, check);
            assert_eq!(pinned.old.as_deref(), Some("v4.0.0"));
            assert_eq!(fs::read_to_string(&file).unwrap(), after);
        }
    }

    #[test]
    fn finds_the_project() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical_dir(tmp.path());
        let deep = root.join("Foo").join("Bar");
        fs::create_dir_all(&deep).unwrap();
        assert!(matches!(project_root(&deep), Err(Error::NoProject(d)) if d == deep));
        fs::write(root.join("lakefile.toml"), "name = \"foo\"\n").unwrap();
        assert_eq!(project_root(&deep).unwrap(), root);
        fs::write(root.join("Foo").join("lakefile.lean"), "").unwrap();
        assert_eq!(project_root(&deep).unwrap(), root.join("Foo"));
    }
}
