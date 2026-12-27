//! `zan-dev trace-diff --bytes`: write the `.trace` and `.hash` files of
//! each module again and compare the bytes with the files of Lake.
//!
//! The check takes only the modules whose input tree is the one that zan
//! computes ([`Class::SameTree`]). For each of them:
//!
//! - it hashes the artifacts, and each `.hash` file must hold that hash and
//!   nothing else;
//! - it makes the trace from the `depHash` and the inputs, from the hashes
//!   of the artifacts, and from the messages of the build, which only the
//!   file has. The `.trace` file must have the same bytes;
//! - the source file in the inputs must be the file of the module.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use zan_imports::Name;
use zan_trace::{Class, Epoch, Report, TraceFile, Workspace, module_outputs, write_hash_file};

/// What the check found.
#[derive(Debug, Default)]
pub(super) struct Bytes {
    /// The `.trace` files that are the same.
    traces: usize,
    /// The `.hash` files that are the same.
    hashes: usize,
    /// The modules with a file that is not the same, and why.
    pub(super) faults: Vec<(Name, String)>,
}

impl Bytes {
    /// Check the files of the modules of `reports`.
    pub(super) fn of(ws: &Workspace, reports: &[Report]) -> Bytes {
        let ir_sig = Epoch::for_tag(&ws.tag) != Some(Epoch::V4_32);
        let mut found = Bytes::default();
        for report in reports.iter().filter(|r| r.class == Class::SameTree) {
            let result = Files::of(ws, report)
                .ok_or_else(|| "zan does not know its files".to_owned())
                .and_then(|files| found.check(&files, ir_sig));
            if let Err(why) = result {
                found.faults.push((report.module.clone(), why));
            }
        }
        found
    }

    /// Check the files of one module. Lake v4.32 writes no `.ir.sig` file.
    fn check(&mut self, files: &Files, ir_sig: bool) -> Result<(), String> {
        let disk = read(&files.trace)?;
        let old = TraceFile::parse(&disk).map_err(|e| format!("the trace: {e}"))?;
        let source = files.source.to_string_lossy();
        if !old.inputs.iter().any(|i| i.caption == source) {
            return Err(format!("the trace does not name {source}"));
        }
        let is_module = old.inputs.iter().any(|i| i.caption == "isModule: true");
        let mut hashes = Vec::new();
        for (file, ext) in files.artifacts(is_module) {
            if ext == "ir.sig" && !ir_sig {
                continue;
            }
            let hash = zan_hash::Hash::of_bytes(&read(&file)?);
            let hash_file = with_suffix(&file, ".hash");
            if read(&hash_file)? != write_hash_file(hash).as_bytes() {
                return Err(format!("{} is not the hash {hash}", hash_file.display()));
            }
            self.hashes += 1;
            hashes.push((hash, ext));
        }
        let outputs = module_outputs(is_module, &hashes);
        let new = TraceFile::new(old.dep_hash, old.inputs, Some(outputs), old.log).write();
        if let Some(at) = first_change(new.as_bytes(), &disk) {
            return Err(format!(
                "the trace differs at byte {at}: zan {:?}, disk {:?}",
                part(new.as_bytes(), at),
                part(&disk, at)
            ));
        }
        self.traces += 1;
        Ok(())
    }

    pub(super) fn to_json(&self) -> Value {
        let faults: Vec<Value> = self
            .faults
            .iter()
            .map(|(module, why)| json!({"module": module.to_string(), "why": why}))
            .collect();
        json!({"traces": self.traces, "hashes": self.hashes, "faults": faults})
    }

    pub(super) fn print(&self) {
        println!("{:>8}  .trace files with the same bytes", self.traces);
        println!("{:>8}  .hash files with the same bytes", self.hashes);
        println!("{:>8}  modules with other bytes", self.faults.len());
        for (module, why) in &self.faults {
            println!("other bytes: {module}: {why}");
        }
    }
}

/// The files of a module.
#[derive(Debug)]
struct Files {
    source: PathBuf,
    trace: PathBuf,
    /// The path of the module in the directory of the `.c` files.
    ir: PathBuf,
}

impl Files {
    fn of(ws: &Workspace, report: &Report) -> Option<Files> {
        let trace = report.trace.clone()?;
        let package = ws
            .packages
            .iter()
            .find(|p| Some(&p.name) == report.package.as_ref())?;
        let library = package
            .libs
            .iter()
            .find(|l| Some(&l.name) == report.library.as_ref())?;
        let module = trace
            .strip_prefix(&package.lib_dir)
            .ok()?
            .with_extension("");
        Some(Files {
            source: with_suffix(&library.src_dir.join(&module), ".lean"),
            ir: package.ir_dir.join(&module),
            trace,
        })
    }

    /// The artifacts of the module with their extensions.
    fn artifacts(&self, is_module: bool) -> Vec<(PathBuf, &'static str)> {
        let all = [
            ("olean", false),
            ("olean.server", true),
            ("olean.private", true),
            ("ilean", false),
            ("ir.sig", true),
            ("ir", true),
        ];
        let mut files: Vec<_> = all
            .into_iter()
            .filter(|(_, only_module)| is_module || !only_module)
            .map(|(ext, _)| (self.trace.with_extension(ext), ext))
            .collect();
        files.push((with_suffix(&self.ir, ".c"), "c"));
        files
    }
}

/// `path` with `suffix` at its end.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut text = OsString::from(path);
    text.push(suffix);
    text.into()
}

fn read(file: &Path) -> Result<Vec<u8>, String> {
    std::fs::read(file).map_err(|e| format!("cannot read {}: {e}", file.display()))
}

/// The first byte that is not the same, or `None` if all are the same.
fn first_change(a: &[u8], b: &[u8]) -> Option<usize> {
    let same = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    (same < a.len().max(b.len())).then_some(same)
}

/// Some text around the byte `at`.
fn part(bytes: &[u8], at: usize) -> String {
    let from = at.saturating_sub(20).min(bytes.len());
    let to = (at + 40).min(bytes.len());
    String::from_utf8_lossy(&bytes[from..to]).into_owned()
}

#[cfg(test)]
mod tests {
    use zan_hash::Hash;
    use zan_trace::Input;

    use super::*;

    /// The files of a module that is no `module`, as Lake writes them.
    fn write(dir: &Path) -> Files {
        let files = Files {
            source: dir.join("A/B.lean"),
            trace: dir.join("lib/A/B.trace"),
            ir: dir.join("ir/A/B"),
        };
        for sub in ["lib/A", "ir/A"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let mut hashes = Vec::new();
        for (file, ext) in files.artifacts(false) {
            let hash = Hash::of_bytes(ext.as_bytes());
            std::fs::write(&file, ext).unwrap();
            std::fs::write(with_suffix(&file, ".hash"), hash.to_string()).unwrap();
            hashes.push((hash, ext));
        }
        let inputs = vec![
            Input::leaf(files.source.to_string_lossy(), Hash(1)),
            Input::leaf("isModule: false", Hash(2)),
        ];
        let trace = TraceFile::new(
            Hash(3),
            inputs,
            Some(module_outputs(false, &hashes)),
            json!([]),
        );
        std::fs::write(&files.trace, trace.write()).unwrap();
        files
    }

    #[test]
    fn the_files_of_lake_are_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let files = write(dir.path());
        let mut found = Bytes::default();
        assert_eq!(found.check(&files, true), Ok(()));
        assert_eq!((found.traces, found.hashes), (1, 3));
    }

    #[test]
    fn one_more_byte_is_a_fault() {
        let dir = tempfile::tempdir().unwrap();
        let files = write(dir.path());
        let mut text = std::fs::read(&files.trace).unwrap();
        text.push(b'\n');
        std::fs::write(&files.trace, text).unwrap();
        let why = Bytes::default().check(&files, true).unwrap_err();
        assert!(why.contains("differs at byte"), "{why}");

        let files = write(dir.path());
        let hash = files.trace.with_extension("olean.hash");
        let mut text = std::fs::read(&hash).unwrap();
        text.push(b'\n');
        std::fs::write(&hash, text).unwrap();
        let why = Bytes::default().check(&files, true).unwrap_err();
        assert!(why.contains("is not the hash"), "{why}");
    }

    #[test]
    fn a_changed_artifact_is_a_fault() {
        let dir = tempfile::tempdir().unwrap();
        let files = write(dir.path());
        std::fs::write(with_suffix(&files.ir, ".c"), "other").unwrap();
        assert!(Bytes::default().check(&files, true).is_err());
    }
}
