//! Check unpacked build files against the hashes in their traces.
//!
//! Lake writes the hash of each build file of a module into the `outputs`
//! of its `.trace` file, for example
//! `"o": ["47b9a79f0c14f079.olean", ...]`. The hash is Lake's
//! `Hash.ofByteArray` of the bytes of the file (see
//! [`zan_hash::Hash::of_bytes`], and [`file_hash`] for the older form of
//! Lake v4.28 and before). A `.ltar` file holds the trace and the
//! build files, so after an unpack zan can hash each file and compare. A
//! file that was damaged in the cache, on the way or by the unpack shows
//! here. The header of the `.ltar` file only has the hash of the inputs, so
//! it cannot show this.
//!
//! The functions here know nothing of a project. They take the directory
//! of one package and do not change any file.

use std::io;
use std::path::{Path, PathBuf};

use zan_hash::Hash;
use zan_imports::Name;
use zan_trace::Artifact;

use crate::hash::module_path;
use crate::parallel;
use crate::project::LIB_DIR;

/// The directory of the C files of a package, relative to the package.
pub const IR_DIR: &str = ".lake/build/ir";

/// What [`check`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// The modules whose trace has `outputs`. zan hashed their files.
    pub checked: usize,
    /// The modules whose trace has no `outputs`, as in the traces of older
    /// versions of Lake. zan cannot check them. This is not an error.
    pub unchecked: Vec<String>,
    /// The files that are missing or wrong, in the order of the modules.
    pub bad: Vec<Bad>,
}

/// A file that failed the check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bad {
    /// The module, for example `Mathlib.Algebra.Group.Defs`.
    pub module: String,
    /// The file, relative to the package directory.
    pub path: PathBuf,
    /// What is wrong.
    pub kind: BadKind,
}

/// What is wrong with a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BadKind {
    /// The trace names an output that is not on the disk.
    Missing,
    /// The hash of the file, or the value in its `.hash` file, is not the
    /// hash in the trace. A `.hash` file that Lake cannot read is not an
    /// error, because Lake then hashes the file.
    Differs {
        /// The hash in the trace.
        want: u64,
        /// The hash of the file, or the value of the `.hash` file.
        got: u64,
    },
    /// The trace is missing or zan cannot read it. The text says why.
    Trace(String),
    /// The pack of the `.hash` files of a tree is damaged, or it does not
    /// match a `.hash` file of the tree. The text says why.
    Pack(String),
}

/// Hash the build files of each module in `modules` and compare them with
/// its trace.
///
/// `root` is the directory of the package: the trace of `A.B.C` is
/// `root/.lake/build/lib/lean/A/B/C.trace`. A C file can also be in
/// `root/.lake/build/ir`. `jobs` threads hash the files; with 1, all the
/// work is on the thread of the caller.
///
/// # Errors
///
/// An error that is not about the content of a file, for example a
/// directory that zan may not read. A missing or wrong file goes into
/// [`Report::bad`].
pub fn check(root: &Path, modules: &[&str], jobs: usize) -> io::Result<Report> {
    let traces: Vec<(String, PathBuf)> = modules
        .iter()
        .map(|module| {
            let trace = module_path(&Name::parse(module), "trace");
            ((*module).to_owned(), trace)
        })
        .collect();
    check_traces(root, &traces, jobs)
}

/// [`check`] for each `.trace` file under `root/.lake/build/lib/lean`.
///
/// The name of a module comes from the path of its trace, so
/// `A/B/C.trace` is `A.B.C`.
///
/// # Errors
///
/// As [`check`], and when zan cannot read a directory of the tree. A tree
/// with no `lib/lean` directory gives an empty report.
pub fn check_tree(root: &Path, jobs: usize) -> io::Result<Report> {
    let lib = root.join(LIB_DIR);
    let mut traces = Vec::new();
    match find_traces(&lib, Path::new(""), &mut traces) {
        Err(e) if e.kind() == io::ErrorKind::NotFound && !lib.exists() => {}
        result => result?,
    }
    traces.sort();
    let traces: Vec<(String, PathBuf)> = traces
        .into_iter()
        .map(|trace| {
            let module = trace
                .with_extension("")
                .iter()
                .map(|part| part.to_string_lossy())
                .collect::<Vec<_>>()
                .join(".");
            (module, trace)
        })
        .collect();
    check_traces(root, &traces, jobs)
}

/// Add the path of each `.trace` file in `dir`, relative to the top
/// directory, to `out`.
fn find_traces(dir: &Path, rel: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let path = rel.join(&name);
        if entry.file_type()?.is_dir() {
            find_traces(&entry.path(), &path, out)?;
        } else if Path::new(&name).extension().is_some_and(|e| e == "trace") {
            out.push(path);
        }
    }
    Ok(())
}

/// The result of one module.
enum Outcome {
    Checked(Vec<Bad>),
    Unchecked,
}

/// Check each module, given with the path of its trace relative to the
/// `lib/lean` directory.
fn check_traces(root: &Path, traces: &[(String, PathBuf)], jobs: usize) -> io::Result<Report> {
    let results = parallel::map(traces, jobs, |(module, trace)| {
        check_module(root, module, trace)
    });
    let mut report = Report::default();
    for ((module, _), result) in traces.iter().zip(results) {
        match result? {
            Outcome::Checked(bad) => {
                report.checked += 1;
                report.bad.extend(bad);
            }
            Outcome::Unchecked => report.unchecked.push(module.clone()),
        }
    }
    Ok(report)
}

fn check_module(root: &Path, module: &str, trace: &Path) -> io::Result<Outcome> {
    let lib = Path::new(LIB_DIR);
    let bad = |path: PathBuf, kind: BadKind| Bad {
        module: module.to_owned(),
        path,
        kind,
    };
    let trace_path = lib.join(trace);
    let text = match std::fs::read(root.join(&trace_path)) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let kind = BadKind::Trace("the trace is missing".to_owned());
            return Ok(Outcome::Checked(vec![bad(trace_path, kind)]));
        }
        Err(e) => return Err(with_path(&e, &root.join(&trace_path))),
    };
    let outputs = match outputs(&text) {
        Ok(Some(outputs)) => outputs,
        Ok(None) => return Ok(Outcome::Unchecked),
        Err(why) => return Ok(Outcome::Checked(vec![bad(trace_path, BadKind::Trace(why))])),
    };
    let Some(stem) = trace
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".trace"))
    else {
        let kind = BadKind::Trace("the trace has no `.trace` name".to_owned());
        return Ok(Outcome::Checked(vec![bad(trace_path, kind)]));
    };
    let dir = trace.parent().unwrap_or(Path::new(""));
    let mut found = Vec::new();
    for output in outputs {
        let want = output.hash.0;
        let name = dir.join(format!("{stem}.{}", output.ext));
        // Lake puts C files in `ir` and the other files in `lib/lean`.
        let mut places = [lib.join(&name), Path::new(IR_DIR).join(&name)];
        if output.ext == "c" || output.ext == "bc" {
            places.reverse();
        }
        let mut hashed = None;
        for place in &places {
            match std::fs::read(root.join(place)) {
                Ok(bytes) => {
                    hashed = Some((place.clone(), file_hash(&bytes, want)));
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(with_path(&e, &root.join(place))),
            }
        }
        let Some((path, got)) = hashed else {
            found.push(bad(places[0].clone(), BadKind::Missing));
            continue;
        };
        if got != want {
            let kind = BadKind::Differs { want, got };
            found.push(bad(path.clone(), kind));
        }
        // Lake reads the `.hash` file in place of the file when it is
        // there, so a wrong one is as bad as a wrong file.
        let mut hash_path = path.into_os_string();
        hash_path.push(".hash");
        let hash_path = PathBuf::from(hash_path);
        match std::fs::read(root.join(&hash_path)) {
            Ok(text) => {
                // Lake computes the hash again when it cannot read the
                // file, so only a value that it can read counts.
                if let Some(got) = hash_file(&text)
                    && got != want
                {
                    let kind = BadKind::Differs { want, got };
                    found.push(bad(hash_path, kind));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(with_path(&e, &root.join(&hash_path))),
        }
    }
    Ok(Outcome::Checked(found))
}

/// The hash of the build file `bytes` for a trace that wants `want`.
///
/// Lake v4.29.0 and later use `Hash.ofByteArray` of
/// [`zan_hash::Hash::of_bytes`]. Up to v4.28, `Hash.ofByteArray` was
/// the plain Lean `hash` of the bytes, with no mix with `Hash.nil`, so
/// the traces of these toolchains have that value. zan accepts both
/// forms: a file that has one form by chance and the other in its trace
/// has a probability of 2^-64. Lake also hashes some text files, such as
/// C files, after it changes each CRLF to LF.
fn file_hash(bytes: &[u8], want: u64) -> u64 {
    let plain = zan_hash::bytes_hash(bytes);
    if plain == want {
        return plain;
    }
    let got = Hash::of_hashable(plain).0;
    if got != want && bytes.contains(&b'\r') {
        return Hash::of_text(bytes).0;
    }
    got
}

/// The outputs of a trace, `None` if it has no names of outputs, or why
/// zan cannot read it.
///
/// zan reads only `outputs`, with [`zan_trace::output_artifacts`]. The
/// other fields do not matter for this check. Lake v4.24.0 and older write
/// numbers with no extension, which zan cannot check.
fn outputs(text: &[u8]) -> Result<Option<Vec<Artifact>>, String> {
    let json: serde_json::Value =
        serde_json::from_slice(text).map_err(|e| format!("the trace is not JSON: {e}"))?;
    let Some(outputs) = json.get("outputs") else {
        return Ok(None);
    };
    let found = zan_trace::output_artifacts(outputs)?;
    Ok(found.map(|found| found.into_iter().map(|(_, artifact)| artifact).collect()))
}

/// The value that Lake reads from a `.hash` file, or `None` if Lake cannot
/// read it.
///
/// A Lake that writes the hashes of the outputs into the trace (v4.25.0 and
/// later) reads only 16 lowercase hex digits, with nothing before or after
/// them ([`zan_trace::read_hash_file`]). Older versions read a decimal
/// number, but their traces have no hashes that zan can check. Some `.hash`
/// files in the Mathlib cache have 15 decimal digits, for example
/// `862738888366786` for the hash `0862738888366786`. Lake does not read
/// them, so they are not wrong.
fn hash_file(text: &[u8]) -> Option<u64> {
    zan_trace::read_hash_file(text).map(|hash| hash.0)
}

fn with_path(e: &io::Error, path: &Path) -> io::Error {
    io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Write the files of module `A.B` into `root`, with a trace that has
    /// their hashes, as Lake does.
    fn module(root: &Path, files: &[(&str, &[u8])]) {
        let lib = root.join(LIB_DIR).join("A");
        let ir = root.join(IR_DIR).join("A");
        fs::create_dir_all(&lib).unwrap();
        fs::create_dir_all(&ir).unwrap();
        let mut o = Vec::new();
        let mut rest = serde_json::Map::new();
        for (ext, bytes) in files {
            let hash = Hash::of_bytes(bytes);
            let dir = if *ext == "c" { &ir } else { &lib };
            fs::write(dir.join(format!("B.{ext}")), bytes).unwrap();
            fs::write(dir.join(format!("B.{ext}.hash")), hash.to_string()).unwrap();
            let name = format!("{hash}.{ext}");
            let key = match *ext {
                "olean" | "olean.server" | "olean.private" => {
                    o.push(name);
                    continue;
                }
                "ilean" => "i",
                "ir" => "r",
                other => other,
            };
            rest.insert(key.into(), name.into());
        }
        let mut outputs = serde_json::Map::new();
        outputs.insert("m".into(), true.into());
        outputs.insert("o".into(), o.into());
        outputs.extend(rest);
        let trace = serde_json::json!({
            "schemaVersion": "2025-09-10",
            "depHash": "3e568ce349b4d6bd",
            "outputs": outputs,
        });
        fs::write(lib.join("B.trace"), trace.to_string()).unwrap();
    }

    const FILES: &[(&str, &[u8])] = &[
        ("olean", b"olean bytes"),
        ("olean.server", b"server"),
        ("olean.private", b"private"),
        ("ilean", b"{}"),
        ("ir", b"ir"),
        ("c", b"int main;"),
    ];

    #[test]
    fn good_files_pass() {
        let dir = tempfile::tempdir().unwrap();
        module(dir.path(), FILES);
        let report = check(dir.path(), &["A.B"], 1).unwrap();
        assert_eq!(
            report,
            Report {
                checked: 1,
                ..Report::default()
            }
        );
        assert_eq!(check_tree(dir.path(), 4).unwrap(), report);
    }

    #[test]
    fn one_flipped_byte_differs() {
        let dir = tempfile::tempdir().unwrap();
        module(dir.path(), FILES);
        let olean = dir.path().join(LIB_DIR).join("A/B.olean");
        let mut bytes = fs::read(&olean).unwrap();
        bytes[3] ^= 0x01;
        fs::write(&olean, &bytes).unwrap();
        let report = check_tree(dir.path(), 2).unwrap();
        assert_eq!(report.checked, 1);
        assert_eq!(report.bad.len(), 1, "{report:?}");
        let bad = &report.bad[0];
        assert_eq!(bad.module, "A.B");
        assert_eq!(bad.path, Path::new(LIB_DIR).join("A/B.olean"));
        assert_eq!(
            bad.kind,
            BadKind::Differs {
                want: Hash::of_bytes(b"olean bytes").0,
                got: Hash::of_bytes(&bytes).0,
            }
        );
    }

    #[test]
    fn a_missing_file_and_a_wrong_hash_file() {
        let dir = tempfile::tempdir().unwrap();
        module(dir.path(), FILES);
        let root = dir.path();
        fs::remove_file(root.join(IR_DIR).join("A/B.c")).unwrap();
        fs::write(root.join(LIB_DIR).join("A/B.ir.hash"), "0000000000000001").unwrap();
        // Lake hashes the file when it cannot read the `.hash` file.
        fs::write(root.join(LIB_DIR).join("A/B.ilean.hash"), "nonsense").unwrap();
        // Lake reads only 16 lowercase hex digits. The Mathlib cache has
        // `.hash` files like this one, which Lake ignores.
        fs::write(root.join(LIB_DIR).join("A/B.olean.hash"), "862738888366786").unwrap();
        let server = format!("{}\n", Hash::of_bytes(b"other"));
        fs::write(root.join(LIB_DIR).join("A/B.olean.server.hash"), server).unwrap();
        let private = Hash::of_bytes(b"other").to_string().to_uppercase();
        fs::write(root.join(LIB_DIR).join("A/B.olean.private.hash"), private).unwrap();
        let report = check(root, &["A.B"], 1).unwrap();
        let mut kinds: Vec<_> = report
            .bad
            .iter()
            .map(|b| (b.path.clone(), b.kind.clone()))
            .collect();
        kinds.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            kinds,
            [
                (Path::new(IR_DIR).join("A/B.c"), BadKind::Missing),
                (
                    Path::new(LIB_DIR).join("A/B.ir.hash"),
                    BadKind::Differs {
                        want: Hash::of_bytes(b"ir").0,
                        got: 1
                    }
                ),
            ]
        );
    }

    #[test]
    fn a_c_file_with_crlf_has_the_hash_of_its_text() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        module(root, &[("olean", b"o"), ("c", b"int a;\nint b;\n")]);
        // The trace has the hash with LF; the file on the disk has CRLF.
        fs::write(root.join(IR_DIR).join("A/B.c"), b"int a;\r\nint b;\r\n").unwrap();
        fs::remove_file(root.join(IR_DIR).join("A/B.c.hash")).unwrap();
        let report = check(root, &["A.B"], 1).unwrap();
        assert!(report.bad.is_empty(), "{report:?}");
    }

    #[test]
    fn the_plain_hash_of_lake_before_v4_29_passes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        module(root, &[("olean", b"o"), ("c", b"int main;")]);
        // Lake v4.28 wrote the plain `hash` of the bytes into the trace and
        // into the `.hash` file, with no mix with `Hash.nil`.
        let plain = zan_hash::bytes_hash(b"int main;");
        let mixed = Hash::of_bytes(b"int main;");
        assert_ne!(plain, mixed.0);
        let trace = root.join(LIB_DIR).join("A/B.trace");
        let text = fs::read_to_string(&trace).unwrap();
        let text = text.replace(&mixed.to_string(), &Hash(plain).to_string());
        fs::write(&trace, text).unwrap();
        fs::write(
            root.join(IR_DIR).join("A/B.c.hash"),
            Hash(plain).to_string(),
        )
        .unwrap();
        let report = check(root, &["A.B"], 1).unwrap();
        assert!(report.bad.is_empty(), "{report:?}");
        // A file with other bytes still differs.
        fs::write(root.join(IR_DIR).join("A/B.c"), b"int other;").unwrap();
        let report = check(root, &["A.B"], 1).unwrap();
        assert_eq!(report.bad.len(), 1, "{report:?}");
        assert_eq!(
            report.bad[0].kind,
            BadKind::Differs {
                want: plain,
                got: Hash::of_bytes(b"int other;").0,
            }
        );
    }

    #[test]
    fn traces_that_zan_cannot_check() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let lib = root.join(LIB_DIR);
        fs::create_dir_all(lib.join("A")).unwrap();
        // An old trace with no outputs, and one with numbers.
        fs::write(lib.join("A/Old.trace"), r#"{"depHash": "1"}"#).unwrap();
        fs::write(
            lib.join("A/Older.trace"),
            r#"{"depHash": "1", "outputs": {"o": [123], "i": 456}}"#,
        )
        .unwrap();
        fs::write(lib.join("A/Bad.trace"), "{").unwrap();
        fs::write(
            lib.join("A/Odd.trace"),
            r#"{"outputs": {"o": ["nothex.olean"]}}"#,
        )
        .unwrap();
        let report = check_tree(root, 3).unwrap();
        assert_eq!(report.checked, 2);
        assert_eq!(report.unchecked, ["A.Old", "A.Older"]);
        let modules: Vec<_> = report.bad.iter().map(|b| b.module.as_str()).collect();
        assert_eq!(modules, ["A.Bad", "A.Odd"]);
        assert!(
            report
                .bad
                .iter()
                .all(|b| matches!(b.kind, BadKind::Trace(_))),
            "{report:?}"
        );
        // A module whose trace is not there.
        let report = check(root, &["A.Gone"], 1).unwrap();
        assert_eq!(
            report.bad[0].kind,
            BadKind::Trace("the trace is missing".to_owned())
        );
        assert_eq!(report.bad[0].path, Path::new(LIB_DIR).join("A/Gone.trace"));
    }

    #[test]
    fn no_tree_is_an_empty_report() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(check_tree(dir.path(), 2).unwrap(), Report::default());
    }
}
