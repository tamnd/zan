//! Unpack `.ltar` files with the `leantar` of the toolchain.
//!
//! zan gives `leantar` a JSON list of files on standard input, as
//! `Cache/IO.lean` of Mathlib does. A file of a Mathlib module in a project
//! that is not Mathlib gets `{"file": ..., "base": <Mathlib dir>}`, so that
//! its build files go into the Mathlib package. Every other file is a plain
//! string.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::Receiver;

use crate::error::Error;

/// The magic bytes at the start of each version of the `.ltar` format.
pub const MAGICS: [&[u8; 4]; 3] = [b"LTAR", b"LTR2", b"LTR3"];

/// The bytes start with the magic of an `.ltar` file.
pub fn is_ltar(start: &[u8]) -> bool {
    MAGICS.iter().any(|magic| start.starts_with(*magic))
}

/// The Lake trace hash in the header of an `.ltar` file: the 8 bytes after
/// the magic, little endian.
pub fn ltar_dep_hash(path: &Path) -> Option<u64> {
    let mut header = [0u8; 12];
    File::open(path).ok()?.read_exact(&mut header).ok()?;
    if !is_ltar(&header) {
        return None;
    }
    let mut hash = [0u8; 8];
    hash.copy_from_slice(&header[4..]);
    Some(u64::from_le_bytes(hash))
}

/// The `depHash` of a Lake `.trace` file.
pub fn trace_dep_hash(path: &Path) -> Option<u64> {
    let text = std::fs::read(path).ok()?;
    let json: serde_json::Value = serde_json::from_slice(&text).ok()?;
    let hex = json.get("depHash")?.as_str()?;
    if hex.is_empty() {
        return None;
    }
    u64::from_str_radix(hex, 16).ok()
}

/// One file to unpack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Item {
    /// The `.ltar` file in the cache.
    pub(crate) file: PathBuf,
    /// The module is part of the `Mathlib` library and the project is not
    /// Mathlib, so the file needs the Mathlib directory as its base.
    pub(crate) in_mathlib: bool,
}

/// The `leantar` command for one project.
#[derive(Debug, Clone)]
pub(crate) struct Unpacker {
    /// The `leantar` program.
    pub(crate) leantar: PathBuf,
    /// The directory of the project. `leantar` runs there.
    pub(crate) root: PathBuf,
    /// The Mathlib directory, relative to the project.
    pub(crate) mathlib_dir: PathBuf,
    /// Pass `-f`, so that `leantar` writes over files that are there.
    pub(crate) force: bool,
}

impl Unpacker {
    /// The JSON list that `leantar -j -` reads.
    pub(crate) fn config(&self, items: &[Item]) -> String {
        let list: Vec<serde_json::Value> = items
            .iter()
            .map(|item| {
                let file = item.file.to_string_lossy().into_owned();
                if item.in_mathlib {
                    serde_json::json!({
                        "file": file,
                        "base": self.mathlib_dir.to_string_lossy(),
                    })
                } else {
                    serde_json::Value::String(file)
                }
            })
            .collect();
        serde_json::Value::Array(list).to_string()
    }

    /// Unpack one batch of files with one `leantar` process.
    pub(crate) fn run(&self, items: &[Item]) -> Result<(), Error> {
        if items.is_empty() {
            return Ok(());
        }
        let mut command = Command::new(&self.leantar);
        if self.force {
            command.arg("-f");
        }
        command
            .args(["-x", "--delete-corrupted", "-j", "-"])
            .current_dir(&self.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        let mut child = command
            .spawn()
            .map_err(|e| Error::io("run", &self.leantar, e))?;
        let config = self.config(items);
        let written = child
            .stdin
            .take()
            .map(|mut stdin| stdin.write_all(config.as_bytes()));
        let status = child
            .wait()
            .map_err(|e| Error::io("run", &self.leantar, e))?;
        if !status.success() {
            return Err(Error::Leantar {
                status: status.to_string(),
                files: items.len(),
            });
        }
        if let Some(Err(e)) = written {
            return Err(Error::io("write to", &self.leantar, e));
        }
        Ok(())
    }

    /// Unpack the files that come from `items` until the channel closes.
    ///
    /// While one `leantar` runs, new files wait. When it stops, the next
    /// `leantar` takes all the files that wait. `done` gets the size of
    /// each batch that worked. After the first failure, zan drops the
    /// files that come later and gives the error.
    pub(crate) fn pipeline(
        &self,
        items: &Receiver<Item>,
        done: &dyn Fn(usize),
    ) -> Result<(), Error> {
        let mut failure = None;
        while let Ok(first) = items.recv() {
            let mut batch = vec![first];
            batch.extend(items.try_iter());
            if failure.is_some() {
                continue;
            }
            match self.run(&batch) {
                Ok(()) => done(batch.len()),
                Err(e) => failure = Some(e),
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magic_and_hash() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ltar");
        let mut bytes = b"LTR3".to_vec();
        bytes.extend_from_slice(&0x0123_4567_89ab_cdefu64.to_le_bytes());
        bytes.extend_from_slice(b"rest");
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(ltar_dep_hash(&path), Some(0x0123_4567_89ab_cdef));
        std::fs::write(&path, b"<html>xxxxxxxxx").unwrap();
        assert_eq!(ltar_dep_hash(&path), None);
        assert!(!is_ltar(b"LT"));
    }

    #[test]
    fn trace_hash() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.trace");
        std::fs::write(&path, r#"{"depHash": "00000000000000ff", "inputs": []}"#).unwrap();
        assert_eq!(trace_dep_hash(&path), Some(255));
        std::fs::write(&path, "{}").unwrap();
        assert_eq!(trace_dep_hash(&path), None);
    }

    #[test]
    fn config_uses_a_base_for_mathlib_files() {
        let unpacker = Unpacker {
            leantar: PathBuf::from("leantar"),
            root: PathBuf::from("."),
            mathlib_dir: PathBuf::from(".lake/packages/mathlib"),
            force: false,
        };
        let items = [
            Item {
                file: PathBuf::from("/c/a.ltar"),
                in_mathlib: true,
            },
            Item {
                file: PathBuf::from("/c/b.ltar"),
                in_mathlib: false,
            },
        ];
        assert_eq!(
            unpacker.config(&items),
            r#"[{"file":"/c/a.ltar","base":".lake/packages/mathlib"},"/c/b.ltar"]"#
        );
    }
}
