//! The memo of `lake setup-file`.
//!
//! The language server runs `lake setup-file <file> -` each time it opens a
//! file, and writes the header of the file on stdin. Lake loads the
//! workspace, builds the imports and writes a `ModuleSetup` as JSON. This
//! takes seconds on a large project, also when nothing changed.
//!
//! zan does not compute this answer itself yet. When Lake answers with exit
//! code 0, zan records the answer. The next time, zan gives the recorded
//! answer and does not start Lake, if all the inputs of Lake are the same:
//!
//! - the request: the arguments, the header and the environment variables
//!   that Lake can read;
//! - the inputs of `lake env`: the toolchain, the current directory and the
//!   configuration files of the workspace;
//! - for each module that the file imports: the artifacts in the answer,
//!   the `.trace` and `.ilean` files, and the source file;
//! - for each module that these modules import, also through other modules:
//!   the `.olean` and `.trace` files and the source file. The answer of
//!   Lake does not name these modules when the file starts with `module`,
//!   but Lake checks them and builds them again when they changed.
//!
//! zan compares files by size, times and inode, not by contents. A file
//! that changed in the last seconds before Lake finished can change again
//! with the same time, so zan does not record an answer that depends on
//! one. zan also does not record an answer that loads shared libraries,
//! because it does not know their sources.
//!
//! The records are in `.lake/zan/setup-file-v1` in the workspace, one file
//! for each request.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::time::{Duration, SystemTime};

use serde_json::Value;
use zan_errors::Diagnostic;

use crate::lake::{self, Ran};
use crate::proxy::{Prepared, exit, run_error, wait};

/// The name of the directory of the records in `.lake/zan`.
const RECORDS: &str = "setup-file-v1";

/// The first line of a record.
const MAGIC: &[u8] = b"zan setup-file v1";

/// A file whose time is this near to the end of the run of Lake can have
/// changed after Lake read it, with no change to its time.
const RACY: Duration = Duration::from_secs(2);

/// With fewer files than this, zan reads their metadata on one thread.
const PARALLEL_FROM: usize = 256;

/// The options of `lake setup-file` that zan knows.
const OPTIONS: [&str; 2] = ["--no-build", "--no-cache"];

/// A call of `lake setup-file`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Request {
    /// The file that the editor opens.
    file: OsString,
    /// Where the header of the file comes from.
    header: Header,
    /// The options, in the given order.
    options: Vec<OsString>,
}

/// Where Lake gets the header of the file.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Header {
    /// Lake reads the file.
    File,
    /// The header is on stdin (`-`).
    Stdin,
    /// The header is the argument.
    Argument(OsString),
}

/// The request in the arguments after `setup-file`. `None` if an argument
/// is not one that zan knows, so that Lake gets the call.
pub(crate) fn parse(args: &[OsString]) -> Option<Request> {
    let mut positional = Vec::new();
    let mut options = Vec::new();
    for arg in args {
        let bytes = arg.as_bytes();
        if bytes.len() > 1 && bytes.starts_with(b"-") {
            if !OPTIONS.iter().any(|option| arg == option) {
                return None;
            }
            options.push(arg.clone());
        } else {
            positional.push(arg);
        }
    }
    let (file, header) = match positional.as_slice() {
        [file] => (file, Header::File),
        [file, header] if *header == "-" => (file, Header::Stdin),
        [file, header] => (file, Header::Argument((*header).clone())),
        _ => return None,
    };
    if file.is_empty() || *file == "-" {
        return None;
    }
    Some(Request {
        file: (*file).clone(),
        header,
        options,
    })
}

/// Run `lake setup-file` for the arguments `args` of `lake`, from the
/// record if it is valid.
pub(crate) fn run(lake: Prepared, args: &[OsString]) -> Result<Ran, Diagnostic> {
    let request = args.get(2..).and_then(parse);
    let has_config = ["lakefile.lean", "lakefile.toml"]
        .iter()
        .any(|name| lake.cwd.join(name).is_file());
    let Some(request) = request.filter(|_| has_config) else {
        // Without a workspace, Lake stops with exit code 2.
        let mut command = lake.command;
        command.args(args.iter().skip(1));
        return Ok(Ran::Done(exit(wait(command)?)));
    };

    let stdin = if request.header == Header::Stdin {
        let mut bytes = Vec::new();
        io::stdin()
            .lock()
            .read_to_end(&mut bytes)
            .map_err(stdin_error)?;
        Some(bytes)
    } else {
        None
    };
    let given = lake::environment(&lake.command);
    let name = request_name(&lake, &given, &request, stdin.as_deref());
    let file = lake.cwd.join(".lake/zan").join(RECORDS).join(&name);
    let key = full_key(&name, &lake::key(&lake, &given));

    if let Some(stdout) = fs::read(&file)
        .ok()
        .and_then(|bytes| Record::parse(&bytes))
        .filter(|record| record.key == key.as_bytes())
        .filter(|record| record.stats == stats(&record.files).as_bytes())
        .map(|record| record.stdout)
    {
        return Ok(Ran::Done(lake::write_stdout(&stdout)));
    }

    let mut command = lake.command;
    command.args(args.iter().skip(1)).stdout(Stdio::piped());
    if stdin.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command.spawn().map_err(|e| run_error(&command, e))?;
    if let (Some(bytes), Some(mut pipe)) = (&stdin, child.stdin.take()) {
        // Lake reads all of stdin first. An error means that Lake stopped
        // early, and its exit status tells why.
        let _ = pipe.write_all(bytes);
    }
    let output = child
        .wait_with_output()
        .map_err(|e| run_error(&command, e))?;
    let code = lake::write_stdout(&output.stdout);
    if code != ExitCode::SUCCESS {
        return Ok(Ran::Done(code));
    }
    if output.status.success() {
        let lake = Prepared { command, ..lake };
        let ended = SystemTime::now();
        record(&lake, &given, &request, &file, &output.stdout, ended);
    }
    Ok(Ran::Done(exit(output.status)))
}

/// Record the answer `stdout` of Lake in `file`, if zan can know all its
/// inputs.
fn record(
    lake: &Prepared,
    given: &BTreeMap<OsString, OsString>,
    request: &Request,
    file: &Path,
    stdout: &[u8],
    ended: SystemTime,
) {
    let configs = lake::inputs(lake, given);
    let mut packages: Vec<&Path> = configs
        .iter()
        .filter(|config| {
            config
                .file_name()
                .is_some_and(|name| name == "lakefile.lean" || name == "lakefile.toml")
        })
        .filter_map(|config| config.parent())
        .collect();
    packages.sort();
    packages.dedup();
    let core = lake.dir.join("lib/lean");
    let Some(mut files) = serde_json::from_slice::<Value>(stdout)
        .ok()
        .and_then(|answer| answer_files(&answer, &packages, &core))
    else {
        return;
    };
    if let Header::File = request.header {
        files.push(lake.cwd.join(&request.file));
    }
    let sources = files.iter().filter(|file| is_source(file));
    if sources.chain(&configs).any(|file| is_recent(file, ended)) {
        return;
    }
    let name = file
        .file_name()
        .map_or_else(Default::default, OsStr::to_string_lossy);
    let key = full_key(&name, &lake::key(lake, given));
    let record = Record {
        key: key.into_bytes(),
        stats: stats(&files).into_bytes(),
        stdout: stdout.to_vec(),
        files,
    };
    if let Some(bytes) = record.to_bytes() {
        lake::save(file, &bytes);
    }
}

/// The name of the record for `request`: a hash of the request, and of the
/// environment variables that Lake can read.
fn request_name(
    lake: &Prepared,
    given: &BTreeMap<OsString, OsString>,
    request: &Request,
    stdin: Option<&[u8]>,
) -> String {
    let mut hasher = blake3::Hasher::new();
    lake::put(&mut hasher, MAGIC);
    lake::put(&mut hasher, lake.cwd.as_os_str().as_bytes());
    lake::put(&mut hasher, request.file.as_bytes());
    match (&request.header, stdin) {
        (Header::Argument(header), _) => {
            lake::put(&mut hasher, b"argument");
            lake::put(&mut hasher, header.as_bytes());
        }
        (Header::Stdin, Some(stdin)) => {
            lake::put(&mut hasher, b"stdin");
            lake::put(&mut hasher, stdin);
        }
        _ => lake::put(&mut hasher, b"file"),
    }
    for option in &request.options {
        lake::put(&mut hasher, option.as_bytes());
    }
    lake::put(&mut hasher, b"environment");
    for (name, value) in given {
        if lake::is_input(name.as_bytes()) || lake::SEARCH.iter().any(|s| name == *s) {
            lake::put(&mut hasher, name.as_bytes());
            lake::put(&mut hasher, value.as_bytes());
        }
    }
    hasher.finalize().to_hex().to_string()
}

/// The key of a record: the request and the inputs of `lake env`.
fn full_key(name: &str, env: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    lake::put(&mut hasher, name.as_bytes());
    lake::put(&mut hasher, env.as_bytes());
    hasher.finalize().to_hex().to_string()
}

/// The files that the answer of Lake depends on, after the configuration.
/// For each module that the file imports, these are the artifacts in the
/// answer, the `.trace` and `.ilean` files, and the source file. For each
/// module that these modules import, also through other modules, these are
/// the `.olean` and `.trace` files and the source file. zan looks for these
/// modules in the packages `packages` and in the library `core` of the
/// toolchain, and it does not look further into the toolchain.
///
/// `None` if zan cannot find them all, or if the answer loads shared
/// libraries.
fn answer_files(answer: &Value, packages: &[&Path], core: &Path) -> Option<Vec<PathBuf>> {
    let object = answer.as_object()?;
    for libraries in ["dynlibs", "plugins"] {
        if !object.get(libraries)?.as_array()?.is_empty() {
            return None;
        }
    }
    let mut files = Vec::new();
    let mut seen = BTreeSet::new();
    let mut todo = Vec::new();
    for (module, artifacts) in object.get("importArts")?.as_object()? {
        let mut paths = Vec::new();
        strings(artifacts, &mut paths)?;
        let rel = module_path(module)?;
        let olean = format!("/{rel}.olean");
        let lib = paths.iter().find_map(|path| path.strip_suffix(&olean))?;
        let trace = PathBuf::from(format!("{lib}/{rel}.trace"));
        let source = source(&trace, lib, &rel)?;
        files.push(PathBuf::from(format!("{lib}/{rel}.ilean")));
        files.push(trace);
        files.push(source.clone());
        files.extend(paths.into_iter().map(PathBuf::from));
        seen.insert(module.clone());
        todo.push(source);
    }
    while let Some(file) = todo.pop() {
        let text = fs::read_to_string(&file).ok()?;
        for import in zan_imports::parse(&text).ok()?.imports {
            let module = import.module.to_string();
            if !seen.insert(module.clone()) {
                continue;
            }
            let rel = module_path(&module)?;
            let olean = format!("{rel}.olean");
            let found: Vec<PathBuf> = packages
                .iter()
                .map(|package| package.join(".lake/build/lib/lean").join(&olean))
                .filter(|path| path.is_file())
                .collect();
            match found.as_slice() {
                [] if core.join(&olean).is_file() => {}
                [path] => {
                    let lib = path.to_str()?.strip_suffix(&format!("/{olean}"))?;
                    let trace = PathBuf::from(format!("{lib}/{rel}.trace"));
                    let file = source(&trace, lib, &rel)?;
                    files.push(path.clone());
                    files.push(trace);
                    files.push(file.clone());
                    todo.push(file);
                }
                _ => return None,
            }
        }
    }
    Some(files)
}

/// Add each string in `value` to `paths`. `None` if `value` has something
/// that is not a string or an array.
fn strings<'a>(value: &'a Value, paths: &mut Vec<&'a str>) -> Option<()> {
    match value {
        Value::String(path) if path.starts_with('/') && !path.contains('\n') => {
            paths.push(path);
        }
        Value::Array(values) => {
            for value in values {
                strings(value, paths)?;
            }
        }
        _ => return None,
    }
    Some(())
}

/// The path of the module `name` below a source or library directory, as
/// `A/B` for `A.B`. `None` for a name with escaped parts.
fn module_path(name: &str) -> Option<String> {
    let parts: Vec<&str> = name.split('.').collect();
    let plain = |part: &&str| {
        !part.is_empty() && !part.contains(['/', '\\', '«', '»', '\n']) && **part != *".."
    };
    parts.iter().all(plain).then(|| parts.join("/"))
}

/// The source file of the module at `rel` whose artifacts are in `lib`.
///
/// An old trace names the source file that Lake read. A trace of Lake 4.36
/// and later names no files, and a trace from another computer, as in a
/// downloaded cache, names a file that is not here. Then zan looks for the
/// source below the root of the package and below each source directory
/// that the configuration of the package sets. The source must be in one of
/// these directories only. `None` if the configuration sets a source
/// directory that zan cannot read.
fn source(trace: &Path, lib: &str, rel: &str) -> Option<PathBuf> {
    let name = format!("{rel}.lean");
    let recorded = fs::read(trace)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|trace| {
            trace["inputs"].as_array()?.iter().find_map(|input| {
                let path = input.get(0)?.as_str()?;
                path.strip_suffix(&name)?
                    .ends_with('/')
                    .then(|| PathBuf::from(path))
            })
        });
    if let Some(path) = recorded.filter(|path| path.is_file()) {
        return Some(path);
    }
    let package = Path::new(lib.strip_suffix("/.lake/build/lib/lean")?);
    let mut set = Vec::new();
    for config in ["lakefile.lean", "lakefile.toml"] {
        if let Ok(text) = fs::read_to_string(package.join(config)) {
            source_dirs(&text, &mut set)?;
        }
    }
    // A library directory is below the source directory of the package.
    let mut dirs = vec![String::new()];
    for first in &set {
        dirs.push(first.clone());
        dirs.extend(set.iter().map(|second| format!("{first}/{second}")));
    }
    dirs.sort();
    dirs.dedup();
    let mut found = dirs
        .iter()
        .map(|dir| package.join(dir).join(&name))
        .filter(|path| path.is_file());
    let path = found.next()?;
    found.next().is_none().then_some(path)
}

/// Add to `dirs` each source directory that the configuration `text` sets,
/// as in `srcDir := "src"` or `srcDir = "src"`. `None` if `text` has the
/// word `srcDir` in another form, as in `srcDir := root / "src"` or in a
/// comment.
fn source_dirs(text: &str, dirs: &mut Vec<String>) -> Option<()> {
    for (at, _) in text.match_indices("srcDir") {
        let rest = text[at + "srcDir".len()..].trim_start_matches([' ', '\t']);
        let rest = rest
            .strip_prefix(":=")
            .or_else(|| rest.strip_prefix('='))?
            .trim_start_matches([' ', '\t']);
        let quote = rest.chars().next().filter(|c| matches!(c, '"' | '\''))?;
        let (dir, after) = rest[1..].split_once(quote)?;
        if dir.contains(['\\', '\n']) {
            return None;
        }
        let after = after.trim_start_matches([' ', '\t', '\r']);
        let ends =
            after.is_empty() || after.starts_with(['\n', ',', '}', '#']) || after.starts_with("--");
        if !ends {
            return None;
        }
        let dir = dir.trim_start_matches("./").trim_end_matches('/');
        if !dir.is_empty() && dir != "." {
            dirs.push(dir.to_owned());
        }
    }
    Some(())
}

/// `true` for a file that Lake reads but does not write.
fn is_source(file: &Path) -> bool {
    file.extension()
        .is_some_and(|extension| extension == "lean")
}

/// `true` if `file` changed less than [`RACY`] before `ended`.
fn is_recent(file: &Path, ended: SystemTime) -> bool {
    fs::metadata(file)
        .and_then(|meta| meta.modified())
        .is_ok_and(|modified| modified + RACY > ended)
}

/// A hash of the path, size, times and inode of each file, in order.
fn stats(files: &[PathBuf]) -> String {
    let lines: Vec<String> = if files.len() < PARALLEL_FROM {
        files.iter().map(|file| lake::stat(file)).collect()
    } else {
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(8));
        let size = files.len().div_ceil(threads);
        std::thread::scope(|scope| {
            let parts: Vec<_> = files
                .chunks(size)
                .map(|chunk| {
                    scope.spawn(move || chunk.iter().map(|file| lake::stat(file)).collect())
                })
                .collect();
            parts
                .into_iter()
                .flat_map(|part| part.join().unwrap_or_else(|_| vec![String::new()]))
                .collect::<Vec<String>>()
        })
    };
    let mut hasher = blake3::Hasher::new();
    for (file, line) in files.iter().zip(&lines) {
        lake::put(&mut hasher, file.as_os_str().as_bytes());
        lake::put(&mut hasher, line.as_bytes());
    }
    lake::put(&mut hasher, &(lines.len() as u64).to_le_bytes());
    hasher.finalize().to_hex().to_string()
}

/// A recorded answer. On disk, it is the first line [`MAGIC`], a line for
/// the key, a line for the hash of the files, a line with the size of the
/// answer, the answer, and a line for each file.
#[derive(Debug, PartialEq, Eq)]
struct Record {
    key: Vec<u8>,
    stats: Vec<u8>,
    stdout: Vec<u8>,
    files: Vec<PathBuf>,
}

impl Record {
    fn parse(bytes: &[u8]) -> Option<Self> {
        let mut rest = bytes;
        let mut line = || {
            let end = rest.iter().position(|&byte| byte == b'\n')?;
            let (head, tail) = rest.split_at(end);
            rest = &tail[1..];
            Some(head)
        };
        if line()? != MAGIC {
            return None;
        }
        let key = line()?.to_vec();
        let stats = line()?.to_vec();
        let size: usize = std::str::from_utf8(line()?).ok()?.parse().ok()?;
        if rest.len() < size {
            return None;
        }
        let (stdout, files) = rest.split_at(size);
        let files = files.strip_suffix(b"\n").unwrap_or(files);
        let files = if files.is_empty() {
            Vec::new()
        } else {
            files
                .split(|&byte| byte == b'\n')
                .map(|path| PathBuf::from(OsStr::from_bytes(path)))
                .collect()
        };
        Some(Self {
            key,
            stats,
            stdout: stdout.to_vec(),
            files,
        })
    }

    /// The bytes of the record. `None` if a path has a newline.
    fn to_bytes(&self) -> Option<Vec<u8>> {
        let mut bytes = Vec::with_capacity(self.stdout.len() + 64 * self.files.len() + 200);
        for line in [MAGIC, &self.key, &self.stats] {
            bytes.extend_from_slice(line);
            bytes.push(b'\n');
        }
        bytes.extend_from_slice(self.stdout.len().to_string().as_bytes());
        bytes.push(b'\n');
        bytes.extend_from_slice(&self.stdout);
        for file in &self.files {
            let path = file.as_os_str().as_bytes();
            if path.contains(&b'\n') {
                return None;
            }
            bytes.extend_from_slice(path);
            bytes.push(b'\n');
        }
        Some(bytes)
    }
}

/// The error when zan cannot read the header from stdin.
fn stdin_error(source: io::Error) -> Diagnostic {
    zan_toolchain::Error::Io {
        op: "read the header from",
        path: PathBuf::from("stdin"),
        source,
    }
    .to_diagnostic()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn parse_takes_the_calls_of_the_editor() {
        let request = parse(&os(&["A.lean", "-"])).unwrap();
        assert_eq!(request.file, "A.lean");
        assert_eq!(request.header, Header::Stdin);
        assert_eq!(request.options, Vec::<OsString>::new());

        let request = parse(&os(&["A.lean", "-", "--no-build", "--no-cache"])).unwrap();
        assert_eq!(request.options, os(&["--no-build", "--no-cache"]));
        let request = parse(&os(&["--no-build", "A.lean", "{}"])).unwrap();
        assert_eq!(request.header, Header::Argument("{}".into()));
        assert_eq!(parse(&os(&["A.lean"])).unwrap().header, Header::File);
    }

    #[test]
    fn parse_gives_other_calls_to_lake() {
        for args in [
            &[][..],
            &["-"],
            &["A.lean", "-", "x"],
            &["A.lean", "-", "--dir", "x"],
            &["A.lean", "-R"],
            &["", "-"],
        ] {
            assert_eq!(parse(&os(args)), None, "{args:?}");
        }
    }

    #[test]
    fn module_paths() {
        assert_eq!(module_path("A").as_deref(), Some("A"));
        assert_eq!(
            module_path("Mathlib.Data.Nat").as_deref(),
            Some("Mathlib/Data/Nat")
        );
        for name in ["", "A.", ".A", "A..B", "«A.B»", "A/B"] {
            assert_eq!(module_path(name), None, "{name}");
        }
    }

    #[test]
    fn a_record_reads_back() {
        let record = Record {
            key: b"k".to_vec(),
            stats: b"s".to_vec(),
            stdout: b"{\"a\":1}\n\nx".to_vec(),
            files: vec![PathBuf::from("/a/b"), PathBuf::from("/c")],
        };
        let bytes = record.to_bytes().unwrap();
        assert_eq!(Record::parse(&bytes).unwrap(), record);
        for end in 0..bytes.len() - 1 {
            if let Some(cut) = Record::parse(&bytes[..end]) {
                assert_ne!(cut, record, "{end}");
            }
        }
        let none = Record {
            files: Vec::new(),
            ..record
        };
        assert_eq!(Record::parse(&none.to_bytes().unwrap()).unwrap(), none);
        let newline = Record {
            files: vec![PathBuf::from("/a\nb")],
            ..none
        };
        assert_eq!(newline.to_bytes(), None);
    }

    /// The files of `answer` for the package `root`, with a toolchain that
    /// has `Init`.
    fn files_of(answer: &Value, root: &Path) -> Option<Vec<PathBuf>> {
        let core = root.join("toolchain/lib/lean");
        fs::create_dir_all(&core).unwrap();
        fs::write(core.join("Init.olean"), "").unwrap();
        answer_files(answer, &[root], &core)
    }

    /// A built package in `root` with the modules `names`.
    fn package(root: &Path, names: &[&str]) -> Value {
        let lib = root.join(".lake/build/lib/lean");
        let mut arts = serde_json::Map::new();
        for name in names {
            let rel = module_path(name).unwrap();
            let source = root.join(format!("{rel}.lean"));
            fs::create_dir_all(source.parent().unwrap()).unwrap();
            fs::write(&source, "").unwrap();
            let olean = lib.join(format!("{rel}.olean"));
            fs::create_dir_all(olean.parent().unwrap()).unwrap();
            fs::write(&olean, "").unwrap();
            arts.insert(
                (*name).to_owned(),
                serde_json::json!([[olean.to_str().unwrap()]]),
            );
        }
        serde_json::json!({
            "dynlibs": [], "plugins": [], "importArts": arts,
            "isModule": false, "name": "X", "options": {}
        })
    }

    #[test]
    fn the_files_of_an_answer() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let answer = package(&root, &["A.B"]);
        let lib = root.join(".lake/build/lib/lean");
        // A trace from another computer names a file that is not here.
        fs::write(
            lib.join("A/B.trace"),
            r#"{"inputs": [["/ci/work/A/B.lean", "00"]]}"#,
        )
        .unwrap();
        assert_eq!(
            files_of(&answer, &root).unwrap(),
            [
                lib.join("A/B.ilean"),
                lib.join("A/B.trace"),
                root.join("A/B.lean"),
                lib.join("A/B.olean"),
            ]
        );

        // The trace names the source that Lake read.
        let other = root.join("src/A/B.lean");
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        fs::write(&other, "").unwrap();
        let trace = serde_json::json!({"inputs": [["x", "00"], [other.to_str().unwrap(), "00"]]});
        fs::write(lib.join("A/B.trace"), trace.to_string()).unwrap();
        assert_eq!(files_of(&answer, &root).unwrap()[2], other);

        // With no trace and no source directory, the source is below the
        // root.
        fs::remove_file(lib.join("A/B.trace")).unwrap();
        assert_eq!(files_of(&answer, &root).unwrap()[2], root.join("A/B.lean"));
        // The source is in two directories, so zan does not know the source.
        fs::write(root.join("lakefile.toml"), "srcDir = \"src\"\n").unwrap();
        assert_eq!(files_of(&answer, &root), None);
        fs::remove_file(root.join("A/B.lean")).unwrap();
        assert_eq!(files_of(&answer, &root).unwrap()[2], other);
    }

    #[test]
    fn the_source_of_a_package_with_scripts() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let answer = package(&root, &["A.B"]);
        let lib = root.join(".lake/build/lib/lean");
        // The trace of Lake 4.36 names no files.
        let trace = r#"{"schemaVersion":"2025-09-10","depHash":"00","outputs":{"m":true}}"#;
        fs::write(lib.join("A/B.trace"), trace).unwrap();
        fs::create_dir_all(root.join("scripts")).unwrap();
        fs::write(root.join("scripts/lint.lean"), "").unwrap();
        // The configurations of Batteries and of Mathlib.
        fs::write(
            root.join("lakefile.toml"),
            "[[lean_exe]]\nname = \"lint\"\nsrcDir = \"scripts\"\n",
        )
        .unwrap();
        assert_eq!(files_of(&answer, &root).unwrap()[2], root.join("A/B.lean"));
        fs::remove_file(root.join("lakefile.toml")).unwrap();
        let lean = "lean_exe lint where\n  srcDir := \"scripts\"\n  supportInterpreter := true\n";
        fs::write(root.join("lakefile.lean"), lean).unwrap();
        assert_eq!(files_of(&answer, &root).unwrap()[2], root.join("A/B.lean"));

        // A library below the source directory of the package.
        fs::write(
            root.join("lakefile.lean"),
            "package p where\n  srcDir := \"src\"\nlean_lib L where\n  srcDir := \"lib\"\n",
        )
        .unwrap();
        fs::remove_file(root.join("A/B.lean")).unwrap();
        let nested = root.join("src/lib/A/B.lean");
        fs::create_dir_all(nested.parent().unwrap()).unwrap();
        fs::write(&nested, "").unwrap();
        assert_eq!(files_of(&answer, &root).unwrap()[2], nested);

        // A source directory that zan cannot read.
        fs::write(
            root.join("lakefile.lean"),
            "lean_lib L where\n  srcDir := \"src\" / \"lib\"\n",
        )
        .unwrap();
        assert_eq!(files_of(&answer, &root), None);
    }

    #[test]
    fn source_directories() {
        let dirs = |text: &str| {
            let mut dirs = Vec::new();
            source_dirs(text, &mut dirs).map(|()| dirs)
        };
        assert_eq!(dirs("name = \"x\"\n"), Some(vec![]));
        assert_eq!(
            dirs("srcDir = \"a\"\nsrcDir='b/' # comment\r\n"),
            Some(vec!["a".to_owned(), "b".to_owned()])
        );
        assert_eq!(
            dirs("{ srcDir := \"./c\", roots := #[`C] }\nsrcDir := \".\" -- root"),
            Some(vec!["c".to_owned()])
        );
        assert_eq!(dirs("srcDir := \"a\""), Some(vec!["a".to_owned()]));
        for text in [
            "srcDir := dir",
            "srcDir := \"a\" ++ \"b\"",
            "srcDir := \"a\\\\b\"",
            "srcDirs := #[\"a\"]",
            "-- the srcDir of the package",
            "srcDir := \"a",
        ] {
            assert_eq!(dirs(text), None, "{text}");
        }
    }

    #[test]
    fn the_imports_of_the_imports() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let answer = package(&root, &["A"]);
        let lib = root.join(".lake/build/lib/lean");
        // A module file: the answer names only the modules of the header.
        fs::write(root.join("A.lean"), "module\n\npublic import B\n").unwrap();
        fs::write(root.join("B.lean"), "module\n\nimport C\nimport A\n").unwrap();
        fs::write(root.join("C.lean"), "import Std.Data.HashMap\n").unwrap();
        // B is not built.
        fs::write(lib.join("C.olean"), "").unwrap();
        assert_eq!(files_of(&answer, &root), None);
        fs::write(lib.join("B.olean"), "").unwrap();
        // Std.Data.HashMap is not in the toolchain.
        assert_eq!(files_of(&answer, &root), None);
        let std = root.join("toolchain/lib/lean/Std/Data/HashMap.olean");
        fs::create_dir_all(std.parent().unwrap()).unwrap();
        fs::write(&std, "").unwrap();
        assert_eq!(
            files_of(&answer, &root).unwrap()[4..],
            [
                lib.join("B.olean"),
                lib.join("B.trace"),
                root.join("B.lean"),
                lib.join("C.olean"),
                lib.join("C.trace"),
                root.join("C.lean"),
            ]
        );

        // B is in two packages.
        let other = root.join("other");
        let copy = other.join(".lake/build/lib/lean/B.olean");
        fs::create_dir_all(copy.parent().unwrap()).unwrap();
        fs::write(&copy, "").unwrap();
        let core = root.join("toolchain/lib/lean");
        assert_eq!(answer_files(&answer, &[&root, &other], &core), None);
        // A header that Lean cannot read.
        fs::write(root.join("C.lean"), "import\n").unwrap();
        assert_eq!(files_of(&answer, &root), None);
    }

    #[test]
    fn answers_that_zan_does_not_record() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let answer = package(&root, &["A"]);
        assert!(files_of(&answer, &root).is_some());

        let mut libraries = answer.clone();
        libraries["dynlibs"] = serde_json::json!(["/x.so"]);
        assert_eq!(files_of(&libraries, &root), None);
        let mut missing = answer.clone();
        missing.as_object_mut().unwrap().remove("plugins");
        assert_eq!(files_of(&missing, &root), None);
        let mut no_olean = answer.clone();
        no_olean["importArts"]["A"] = serde_json::json!([["/x/A.ilean"]]);
        assert_eq!(files_of(&no_olean, &root), None);
        let mut relative = answer.clone();
        relative["importArts"]["A"] = serde_json::json!([["A.olean"]]);
        assert_eq!(files_of(&relative, &root), None);
        fs::remove_file(root.join("A.lean")).unwrap();
        assert_eq!(files_of(&answer, &root), None);
        assert_eq!(files_of(&serde_json::json!([]), &root), None);
    }

    #[test]
    fn stats_see_each_change() {
        let tmp = tempfile::tempdir().unwrap();
        let files: Vec<PathBuf> = (0..PARALLEL_FROM + 3)
            .map(|n| tmp.path().join(n.to_string()))
            .collect();
        for file in &files {
            fs::write(file, "x").unwrap();
        }
        let first = stats(&files);
        assert_eq!(stats(&files), first);
        assert_eq!(stats(&files[..10]), stats(&files[..10]));
        assert_ne!(stats(&files[..10]), stats(&files[..11]));
        fs::write(&files[PARALLEL_FROM], "xy").unwrap();
        assert_ne!(stats(&files), first);
        fs::remove_file(&files[PARALLEL_FROM]).unwrap();
        assert_ne!(stats(&files), first);
    }
}
