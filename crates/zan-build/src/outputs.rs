//! The files of a module and what Lake does with them: the paths in
//! `Lake/Config/Module.lean`, `Module.clearOutputArtifacts`,
//! `Module.checkArtifactsExist` and `Module.computeArtifacts` in
//! `Lake/Build/Module.lean`, and `fetchFileHash` in
//! `Lake/Build/Common.lean`. These are the same in v4.36.0 and v4.37.1.
//!
//! The engine has no LLVM backend: Lake writes a `.bc` only with it, and
//! release toolchains have no LLVM backend.

use std::io::{self, Write};
use std::path::{MAIN_SEPARATOR as SEP, Path};

use zan_hash::Hash;

/// The paths of the files of one module, as Lake writes them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Paths {
    /// The source file: `<srcDir>/<module path>.lean`.
    pub(crate) source: String,
    /// The `.olean`.
    pub(crate) olean: String,
    /// The `.olean.server`.
    pub(crate) olean_server: String,
    /// The `.olean.private`.
    pub(crate) olean_private: String,
    /// The `.ilean`.
    pub(crate) ilean: String,
    /// The `.ir.sig`.
    pub(crate) ir_sig: String,
    /// The `.ir`.
    pub(crate) ir: String,
    /// The `.c`.
    pub(crate) c: String,
    /// The `.bc`.
    pub(crate) bc: String,
    /// The `.ltar`.
    pub(crate) ltar: String,
    /// The `.setup.json`.
    pub(crate) setup: String,
    /// The `.trace`.
    pub(crate) trace: String,
}

impl Paths {
    /// The paths of the module at `path` (see [`crate::config::module_path`]).
    pub(crate) fn new(src_dir: &str, lib_dir: &str, ir_dir: &str, path: &str) -> Paths {
        let lib = |ext: &str| format!("{lib_dir}{SEP}{path}.{ext}");
        let ir = |ext: &str| format!("{ir_dir}{SEP}{path}.{ext}");
        Paths {
            source: format!("{src_dir}{SEP}{path}.lean"),
            olean: lib("olean"),
            olean_server: lib("olean.server"),
            olean_private: lib("olean.private"),
            ilean: lib("ilean"),
            ir_sig: lib("ir.sig"),
            ir: lib("ir"),
            c: ir("c"),
            bc: ir("bc"),
            ltar: ir("ltar"),
            setup: ir("setup.json"),
            trace: lib("trace"),
        }
    }

    /// The files that `Module.checkArtifactsExist` asks for.
    pub(crate) fn needed(&self, is_module: bool) -> Vec<&str> {
        let mut files = vec![self.olean.as_str(), &self.ilean];
        if is_module {
            files.extend([self.olean_server.as_str(), &self.olean_private]);
        }
        files.push(&self.c);
        if is_module {
            files.extend([self.ir_sig.as_str(), &self.ir]);
        }
        files
    }

    /// The artifacts of `Module.computeArtifacts` with their extensions,
    /// in its order. The `.ltar` is not here: the engine goes to Lake when
    /// a module has one.
    pub(crate) fn computed(&self, is_module: bool) -> Vec<(&str, &'static str)> {
        let mut files = vec![(self.olean.as_str(), "olean")];
        if is_module {
            files.push((&self.olean_server, "olean.server"));
            files.push((&self.olean_private, "olean.private"));
        }
        files.push((&self.ilean, "ilean"));
        if is_module {
            files.push((&self.ir_sig, "ir.sig"));
            files.push((&self.ir, "ir"));
        }
        files.push((&self.c, "c"));
        files
    }

    /// Remove the artifacts, then their `.hash` files.
    pub(crate) fn clear(&self) -> io::Result<()> {
        self.clear_artifacts()?;
        self.clear_hashes()
    }

    /// `Module.clearOutputArtifacts`.
    pub(crate) fn clear_artifacts(&self) -> io::Result<()> {
        for file in self.artifacts() {
            remove_if_exists(Path::new(file))?;
        }
        Ok(())
    }

    /// `Module.clearOutputHashes`.
    pub(crate) fn clear_hashes(&self) -> io::Result<()> {
        for file in self.artifacts() {
            remove_if_exists(Path::new(&hash_path(file)))?;
        }
        Ok(())
    }

    fn artifacts(&self) -> [&str; 9] {
        [
            &self.ltar,
            &self.olean,
            &self.olean_server,
            &self.olean_private,
            &self.ilean,
            &self.ir_sig,
            &self.ir,
            &self.c,
            &self.bc,
        ]
    }
}

/// Remove a file. A file that is not there is not an error
/// (`removeFileIfExists`).
pub(crate) fn remove_if_exists(path: &Path) -> io::Result<()> {
    match zan_fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// The trace of the last build, away from its place while the build runs.
///
/// Before v4.37.0, Lake keeps the old trace until the build is done. When a
/// process stops between the new files and the new trace, the old trace
/// stays with the new files, and it matches again when the user takes the
/// change of the source back. So the engine removes it first with each
/// version of Lake, and writes it again only when Lake keeps it: after a
/// build that failed.
pub(crate) struct OldTrace<'p> {
    path: &'p str,
    bytes: Option<Vec<u8>>,
}

impl<'p> OldTrace<'p> {
    /// Remove the trace. Without `forget`, keep its bytes in memory.
    pub(crate) fn take(path: &'p str, forget: bool) -> Result<OldTrace<'p>, String> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) if !forget => Some(bytes),
            Ok(_) => None,
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("cannot read {path}: {e}")),
        };
        remove_if_exists(Path::new(path)).map_err(|e| format!("cannot remove {path}: {e}"))?;
        Ok(OldTrace { path, bytes })
    }

    /// The build failed: write the trace again, if Lake keeps it.
    pub(crate) fn put_back(self) -> Result<(), String> {
        self.bytes
            .map_or(Ok(()), |bytes| write_quick(Path::new(self.path), &bytes))
    }
}

/// The `.hash` file of a file.
pub(crate) fn hash_path(file: &str) -> String {
    format!("{file}.hash")
}

/// `fetchFileHash` with `text := false`: the hash in the `.hash` file, or
/// else the hash of the bytes, which it then writes to the `.hash` file.
/// Lake writes the `.hash` file in place. The engine writes it to a
/// temporary file and renames it, with no `fsync`.
pub(crate) fn fetch_hash(file: &str) -> Result<Hash, String> {
    let hash_file = hash_path(file);
    match std::fs::read(&hash_file) {
        Ok(bytes) => {
            if let Some(hash) = zan_trace::read_hash_file(&bytes) {
                return Ok(hash);
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("cannot read {hash_file}: {e}")),
    }
    let bytes = std::fs::read(file).map_err(|e| format!("cannot read {file}: {e}"))?;
    let hash = Hash::of_bytes(&bytes);
    write_quick(
        Path::new(&hash_file),
        zan_trace::write_hash_file(hash).as_bytes(),
    )?;
    Ok(hash)
}

/// Write a file through a temporary file and a rename, with no `fsync`.
/// A process that stops in the middle leaves the old file or none, but
/// never a part of the new one.
pub(crate) fn write_quick(path: &Path, data: &[u8]) -> Result<(), String> {
    let text = |e: &dyn std::fmt::Display| format!("cannot write {}: {e}", path.display());
    let mut file = zan_fs::AtomicOptions::new()
        .sync(false)
        .sync_dir(false)
        .create(path)
        .map_err(|e| text(&e))?;
    file.write_all(data).map_err(|e| text(&e))?;
    file.commit().map_err(|e| text(&e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_paths_follow_lake() {
        let p = Paths::new("/w", "/w/.lake/build/lib/lean", "/w/.lake/build/ir", "A/B");
        let is = |path: &str, want: &str| assert_eq!(path.replace(SEP, "/"), want);
        is(&p.source, "/w/A/B.lean");
        is(&p.olean_server, "/w/.lake/build/lib/lean/A/B.olean.server");
        is(&p.setup, "/w/.lake/build/ir/A/B.setup.json");
        is(&p.trace, "/w/.lake/build/lib/lean/A/B.trace");
        assert_eq!(p.needed(false).len(), 3);
        assert_eq!(p.needed(true).len(), 7);
    }

    #[test]
    fn a_hash_file_is_written_once_and_then_read() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("A.olean");
        std::fs::write(&file, b"abc").unwrap();
        let file = file.to_str().unwrap();
        let hash = fetch_hash(file).unwrap();
        assert_eq!(hash, Hash::of_bytes(b"abc"));
        assert_eq!(
            std::fs::read_to_string(hash_path(file)).unwrap(),
            hash.to_string()
        );
        std::fs::write(hash_path(file), "0000000000000001").unwrap();
        assert_eq!(fetch_hash(file).unwrap(), Hash(1));
    }

    #[test]
    fn clear_removes_the_artifacts_and_their_hashes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap();
        let p = Paths::new(root, root, root, "A");
        std::fs::write(&p.olean, b"x").unwrap();
        std::fs::write(hash_path(&p.olean), b"x").unwrap();
        std::fs::write(&p.source, b"x").unwrap();
        p.clear().unwrap();
        assert!(!Path::new(&p.olean).exists());
        assert!(!Path::new(&hash_path(&p.olean)).exists());
        assert!(Path::new(&p.source).exists());
    }
}
