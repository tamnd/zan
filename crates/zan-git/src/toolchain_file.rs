//! Saved `lean-toolchain` files of commits, in
//! `<store>/index-v1/lean-toolchain/`.
//!
//! A commit does not change, so its `lean-toolchain` does not change. zan
//! saves the file after it reads it at a commit of a remote, and the next
//! run reads the saved file, with no fetch. zan also saves that a commit
//! has no such file. It saves nothing when a fetch or a read fails.
//!
//! ```text
//! zan-lean-toolchain 1
//! url https://github.com/o/p
//! commit 1111111111111111111111111111111111111111
//! path lean-toolchain
//! size 25
//! leanprover/lean4:v4.37.0
//! ```
//!
//! For a commit with no file, the line `none` takes the place of the size
//! and the bytes. The file name is the BLAKE3 hash of the URL, the user
//! name of the URL, the commit and the path. The file has no user name and
//! no password. zan writes each file to a temporary name and renames it.
//! A file that does not have this format, or that is for another key,
//! counts as no file. `zan gc` removes the files that nobody read in its
//! keep period.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::rev::Rev;
use crate::url::RemoteUrl;

/// The directory of the saved `lean-toolchain` files in `index-v1/` of
/// the store.
pub const TOOLCHAIN_FILES: &str = "lean-toolchain";

/// The first line of each file.
const FORMAT: &str = "zan-lean-toolchain 1";

/// The largest file that zan saves. A `lean-toolchain` is one short line.
const MAX_BYTES: usize = 1024;

/// zan sets the time of a file again when it reads a file older than this,
/// so that `zan gc` keeps the files that zan still uses.
const TOUCH_AGE: Duration = Duration::from_hours(24);

/// Whether `path` names a `lean-toolchain` file, at the top or in a
/// directory. zan saves only these files.
pub(crate) fn is_toolchain_file(path: &str) -> bool {
    path == "lean-toolchain" || path.ends_with("/lean-toolchain")
}

/// A saved answer for the file at a path of a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SavedFile {
    /// The commit has a file there, with these bytes.
    File(Vec<u8>),
    /// The commit has no file there.
    NoFile,
}

impl SavedFile {
    /// The bytes of the file, or `None` if there is no file, as
    /// [`Repo::read_file`](crate::Repo::read_file) gives them.
    pub fn into_bytes(self) -> Option<Vec<u8>> {
        match self {
            SavedFile::File(bytes) => Some(bytes),
            SavedFile::NoFile => None,
        }
    }
}

/// The file that keeps the answer for one path of one commit.
#[derive(Debug)]
pub(crate) struct Entry {
    path: PathBuf,
    head: String,
}

impl Entry {
    /// The file for `path` at `rev` of `url`, in `dir`.
    pub(crate) fn new(dir: &Path, url: &RemoteUrl, rev: &Rev, path: &str) -> Self {
        let head = format!(
            "{FORMAT}\nurl {}\ncommit {rev}\npath {path}\n",
            url.normalized()
        );
        let mut hash = blake3::Hasher::new();
        hash.update(head.as_bytes());
        hash.update(url.user().unwrap_or("").as_bytes());
        Self {
            path: dir.join(hash.finalize().to_hex().as_str()),
            head,
        }
    }

    /// The saved answer, or `None` if zan saved nothing or cannot read
    /// what it saved.
    pub(crate) fn read(&self) -> Option<SavedFile> {
        let data = fs::read(&self.path).ok()?;
        let answer = parse(&data, &self.head)?;
        self.touch();
        Some(answer)
    }

    /// Saves `bytes`, or that the commit has no such file. The caller has
    /// its answer, so a failure here only costs a fetch in a later run.
    pub(crate) fn write(&self, bytes: Option<&[u8]>) {
        if bytes.is_some_and(|b| b.len() > MAX_BYTES) || self.head.matches('\n').count() != 4 {
            return;
        }
        let mut data = self.head.clone().into_bytes();
        match bytes {
            Some(bytes) => {
                data.extend_from_slice(format!("size {}\n", bytes.len()).as_bytes());
                data.extend_from_slice(bytes);
            }
            None => data.extend_from_slice(b"none\n"),
        }
        if let Some(dir) = self.path.parent()
            && fs::create_dir_all(dir).is_ok()
        {
            let options = zan_fs::AtomicOptions::new().sync(false).sync_dir(false);
            if let Ok(mut file) = options.create(&self.path) {
                use std::io::Write as _;
                if file.write_all(&data).is_ok() {
                    let _ = file.commit();
                }
            }
        }
    }

    /// Sets the time of the file to now, if it is old.
    fn touch(&self) {
        let Ok(file) = File::options().write(true).open(&self.path) else {
            return;
        };
        let old = file
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age >= TOUCH_AGE);
        if old {
            let _ = file.set_modified(SystemTime::now());
        }
    }
}

/// The answer in `data`, if it has the format and the key `head`.
fn parse(data: &[u8], head: &str) -> Option<SavedFile> {
    let rest = data.strip_prefix(head.as_bytes())?;
    if rest == b"none\n" {
        return Some(SavedFile::NoFile);
    }
    let rest = rest.strip_prefix(b"size ")?;
    let end = rest.iter().position(|&b| b == b'\n')?;
    let size: usize = std::str::from_utf8(&rest[..end]).ok()?.parse().ok()?;
    let bytes = &rest[end + 1..];
    (bytes.len() == size).then(|| SavedFile::File(bytes.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::url::Origin;

    fn saved(dir: &Path, commit: char, path: &str) -> Entry {
        let url = RemoteUrl::parse("https://github.com/o/p", Origin::User).unwrap();
        let rev: Rev = commit.to_string().repeat(40).parse().unwrap();
        Entry::new(dir, &url, &rev, path)
    }

    #[test]
    fn a_saved_file_comes_back() {
        let dir = tempfile::tempdir().unwrap();
        let file = saved(dir.path(), '1', "lean-toolchain");
        assert_eq!(file.read(), None);
        file.write(Some(b"leanprover/lean4:v4.37.0\n"));
        assert_eq!(
            file.read(),
            Some(SavedFile::File(b"leanprover/lean4:v4.37.0\n".to_vec()))
        );
        let none = saved(dir.path(), '2', "lean-toolchain");
        none.write(None);
        assert_eq!(none.read(), Some(SavedFile::NoFile));
        // Another path or commit has its own file.
        assert_eq!(saved(dir.path(), '1', "sub/lean-toolchain").read(), None);
        assert_eq!(saved(dir.path(), '3', "lean-toolchain").read(), None);
    }

    #[test]
    fn a_damaged_or_large_file_counts_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let file = saved(dir.path(), '1', "lean-toolchain");
        file.write(Some(b"leanprover/lean4:v4.37.0\n"));
        let data = fs::read(&file.path).unwrap();
        fs::write(&file.path, &data[..data.len() - 3]).unwrap();
        assert_eq!(file.read(), None);
        fs::write(&file.path, b"zan-lean-toolchain 1\nurl x\n").unwrap();
        assert_eq!(file.read(), None);
        let large = saved(dir.path(), '2', "lean-toolchain");
        large.write(Some(&vec![b'x'; MAX_BYTES + 1]));
        assert_eq!(large.read(), None);
    }

    #[test]
    fn only_lean_toolchain_files_count() {
        assert!(is_toolchain_file("lean-toolchain"));
        assert!(is_toolchain_file("sub/lean-toolchain"));
        assert!(!is_toolchain_file("lakefile.toml"));
        assert!(!is_toolchain_file("my-lean-toolchain"));
    }
}
