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
//! - the real path of the file, or that it does not exist: Lake finds the
//!   module of the file from it, also when the header is on stdin;
//! - for each module that the file imports: the artifacts in the answer,
//!   the `.trace` and `.ilean` files, and the source file;
//! - for each module that these modules import, also through other modules:
//!   the `.olean` and `.trace` files and the source file. The answer of
//!   Lake does not name these modules when the file starts with `module`,
//!   but Lake checks them and builds them again when they changed.
//!
//! zan compares files by size, times and inode, not by contents. A source
//! or configuration file that changed while Lake ran can have changed after
//! Lake read it, and a file that changed in the last seconds before Lake
//! started can change again with the same size and times. So zan does not
//! record an answer that depends on a source or configuration file whose
//! mtime or ctime is after the start of Lake, or less than [`RACY`] before
//! it. A program can put back the mtime of a file, but not its ctime. zan
//! also does not record an answer when a file in the record changed after
//! the end of Lake (its ctime), as by another build. A `.trace` file that
//! changed in the [`RACY`] seconds before Lake finished (its mtime or its
//! ctime) is racy, as in the index of Git: zan keeps a hash of its bytes in
//! the record, and on the next answers it reads the file again and
//! compares the hash. When the file is old enough and has the same bytes,
//! zan keeps it as a plain file in the record. Lake writes a `.trace` file
//! each time it builds a module, so this keeps the record of most answers
//! that come after a build. zan also does not record an answer that loads
//! shared libraries, because it does not know their sources.
//!
//! A file that imports Mathlib depends on about 6,700 such files, and a
//! stat of each one took most of the time of an answer from the record.
//! So zan stats each source and each `.trace` file, but for the other
//! artifacts in the build directory of a package (`.lake/build`) it first
//! stats their directory. A file that is added, removed or renamed in a
//! directory changes the time of the directory. When the directory is the
//! same, zan does not stat its artifacts. When it changed, zan stats each
//! of its artifacts, because a build of another module in the same
//! directory also changes it. If they are all the same, zan gives the
//! recorded answer and keeps the new stat of the directory in the record.
//! zan stats each artifact on its own when it is outside the build
//! directories (as in the artifact cache of Lake, which all projects
//! share), when it is a symbolic link or has more than one link, and when
//! its directory changed less than [`RACY`] before the record.
//!
//! So zan does not see an artifact that a program changes in place, with no
//! change to its directory, its `.trace` file or its source. Lake does not
//! see this either: it checks that the artifacts exist and that the trace
//! matches the sources, and it does not read the artifacts again. A test
//! with Lake 4.37 showed this: after a byte was added to an `.olean` file,
//! `lake setup-file` gave the same answer and exit code and built nothing.
//! The test `an_artifact_changed_in_place_is_not_seen` shows the behaviour
//! of zan.
//!
//! The records are in `.lake/zan/setup-file-v2` in the workspace, one file
//! for each request.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::ops::Range;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::time::{Duration, SystemTime};

use serde_json::Value;
use zan_errors::Diagnostic;

use crate::lake::{self, Ran};
use crate::proxy::{Prepared, exit, run_error, wait};

/// The name of the directory of the records in `.lake/zan`. A record of an
/// older version is in another directory, and zan does not read it.
const RECORDS: &str = "setup-file-v2";

/// The first line of a record.
const MAGIC: &[u8] = b"zan setup-file v2";

/// A file whose time is this near to the end of the run of Lake can have
/// changed after Lake read it, with no change to its time.
const RACY: Duration = Duration::from_secs(2);

/// With fewer stats than this, zan reads the metadata on one thread.
const PARALLEL_FROM: usize = 256;

/// The most threads for the stats.
const THREADS: usize = 8;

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
    let key = full_key(
        &name,
        &lake::key(&lake, &given),
        &real_path(&lake, &request),
    );

    if let Some(code) = from_record(&file, &key) {
        debug("from the record");
        return Ok(Ran::Done(code));
    }

    let mut command = lake.command;
    command.args(args.iter().skip(1)).stdout(Stdio::piped());
    if stdin.is_some() {
        command.stdin(Stdio::piped());
    }
    // A source or configuration file that changes after this time can
    // change after Lake read it.
    let started = SystemTime::now();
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
        let run = started..SystemTime::now();
        match record(&lake, &given, &request, &file, &output.stdout, &key, &run) {
            Ok(()) => debug("recorded"),
            Err(reason) => debug(&format!("not recorded: {}", reason.text())),
        }
    }
    Ok(Ran::Done(exit(output.status)))
}

/// With this variable set, the proxy tells on stderr if it recorded the
/// answer of Lake, and if not, why. Lake does not read it, so it is not
/// part of the key.
pub(crate) const DEBUG: &str = "ZAN_DEBUG_SETUP_FILE";

/// Write `text` on stderr after `zan: setup-file: `, if [`DEBUG`] is set.
fn debug(text: &str) {
    if std::env::var_os(DEBUG).is_some() {
        let _ = writeln!(io::stderr().lock(), "zan: setup-file: {text}");
    }
}

/// Why zan did not record an answer of Lake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Skip {
    /// zan cannot find all the files of the answer, or the answer loads
    /// shared libraries.
    Answer,
    /// A configuration file changed while Lake ran.
    Config,
    /// The key after Lake ran is not the key before.
    Key,
    /// A source changed while Lake ran.
    Source,
    /// A file changed after Lake ended, before zan took its stat.
    Ctime,
    /// zan cannot write the record.
    Bytes,
}

impl Skip {
    fn text(self) -> &'static str {
        match self {
            Skip::Answer => "answer (a file not found or shared libraries)",
            Skip::Config => "config (a configuration file changed while Lake ran)",
            Skip::Key => "key (the key changed while Lake ran)",
            Skip::Source => "source (a source changed while Lake ran)",
            Skip::Ctime => "ctime (a file changed after Lake ended)",
            Skip::Bytes => "bytes (the record cannot be written)",
        }
    }
}

/// Record the answer `stdout` of Lake in `file`, if zan can know all its
/// inputs. `key` is the key before Lake ran, and `run` is the time from
/// the start to the end of Lake.
///
/// zan does not record the answer if a source or configuration file
/// changed while Lake ran, or less than [`RACY`] before it started (its
/// mtime or its ctime): Lake can have read the file before the change.
fn record(
    lake: &Prepared,
    given: &BTreeMap<OsString, OsString>,
    request: &Request,
    file: &Path,
    stdout: &[u8],
    key: &str,
    run: &Range<SystemTime>,
) -> Result<(), Skip> {
    let (start, ended) = (run.start, run.end);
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
        return Err(Skip::Answer);
    };
    if let Header::File = request.header {
        files.push(lake.cwd.join(&request.file));
    }
    let changed = |path: &Path| Stat::of(path).is_some_and(|stat| stat.is_racy(start));
    if configs.iter().any(|path| changed(path)) {
        return Err(Skip::Config);
    }
    // A configuration file that Lake wrote or removed changes the key.
    let name = file
        .file_name()
        .map_or_else(Default::default, OsStr::to_string_lossy);
    if full_key(&name, &lake::key(lake, given), &real_path(lake, request)) != key {
        return Err(Skip::Key);
    }
    let builds: Vec<PathBuf> = packages
        .iter()
        .map(|package| package.join(".lake/build"))
        .collect();
    let cache = given
        .get(OsStr::new("LAKE_CACHE_DIR"))
        .map(|dir| lake.cwd.join(dir));
    let Some(entries) = entries(&files, &builds, cache.as_deref(), ended) else {
        return Err(Skip::Answer);
    };
    // The sources come from the same stats as the record. A file whose
    // ctime is after the end of Lake changed after Lake used it.
    for entry in &entries {
        let Some(now) = entry.stat else { continue };
        if is_source(&entry.path) && now.is_racy(start) {
            return Err(Skip::Source);
        }
        if is_before_racy(now.ctime, now.ctime_nsec, ended + RACY) {
            return Err(Skip::Ctime);
        }
    }
    let bytes = Record::to_bytes(key.as_bytes(), stdout, &entries).ok_or(Skip::Bytes)?;
    lake::save(file, &bytes);
    Ok(())
}

/// Write the answer in the record `file` if its key is `key` and no file
/// that it depends on changed. Keep the new stats of the directories that
/// changed with no change to their artifacts. `None` if zan must run Lake.
fn from_record(file: &Path, key: &str) -> Option<ExitCode> {
    let bytes = fs::read(file).ok()?;
    let record = Record::parse(&bytes).filter(|record| record.key == key.as_bytes())?;
    let refresh = record.check(SystemTime::now())?;
    let code = lake::write_stdout(record.stdout);
    if !refresh.is_empty()
        && let Some(bytes) = record.refreshed(&refresh)
    {
        lake::save(file, &bytes);
    }
    Some(code)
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

/// The key of a record: the request, the inputs of `lake env` and the
/// [`real_path`] of the file.
fn full_key(name: &str, env: &str, real: &[u8]) -> String {
    let mut hasher = blake3::Hasher::new();
    lake::put(&mut hasher, name.as_bytes());
    lake::put(&mut hasher, env.as_bytes());
    lake::put(&mut hasher, real);
    hasher.finalize().to_hex().to_string()
}

/// The real path of the file of `request`, with no symbolic links, or no
/// bytes if the file does not exist. Lake finds the module of the file
/// from this path, also when the header is not in the file. Without the
/// file, or when its real path is not in a library, Lake gives the answer
/// for a file outside the workspace.
fn real_path(lake: &Prepared, request: &Request) -> Vec<u8> {
    fs::canonicalize(lake.cwd.join(&request.file))
        .map_or_else(|_| Vec::new(), |path| path.into_os_string().into_vec())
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

/// The size, times and inode of a file, after symbolic links. If two stats
/// are equal, zan sees no change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stat {
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
    dev: u64,
    ino: u64,
}

impl Stat {
    /// The length of a stat in a record: a byte that tells if the file
    /// exists, and seven numbers.
    const LEN: usize = 1 + 7 * 8;

    /// The stat of `path`. `None` if the file does not exist or zan cannot
    /// read its metadata.
    fn of(path: &Path) -> Option<Self> {
        fs::metadata(path).ok().map(|meta| Self::from_meta(&meta))
    }

    /// The stat in the metadata `meta`.
    fn from_meta(meta: &fs::Metadata) -> Self {
        Self {
            size: meta.len(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
            dev: meta.dev(),
            ino: meta.ino(),
        }
    }

    /// `true` if the file changed less than [`RACY`] before `at`, or after
    /// it.
    fn is_recent(&self, at: SystemTime) -> bool {
        is_before_racy(self.mtime, self.mtime_nsec, at)
    }

    /// `true` if the file or its inode changed less than [`RACY`] before
    /// `at`, or after it: its mtime or its ctime is recent. A program can
    /// put back the mtime of a file, but not its ctime.
    fn is_racy(&self, at: SystemTime) -> bool {
        self.is_recent(at) || is_before_racy(self.ctime, self.ctime_nsec, at)
    }

    /// Add the bytes of `stat` to `bytes`: [`Stat::LEN`] bytes, all zero for
    /// a file that does not exist.
    fn encode(stat: Option<Self>, bytes: &mut Vec<u8>) {
        let Some(stat) = stat else {
            bytes.extend_from_slice(&[0; Self::LEN]);
            return;
        };
        bytes.push(1);
        for number in [stat.size, stat.dev, stat.ino] {
            bytes.extend_from_slice(&number.to_le_bytes());
        }
        for number in [stat.mtime, stat.mtime_nsec, stat.ctime, stat.ctime_nsec] {
            bytes.extend_from_slice(&number.to_le_bytes());
        }
    }

    /// The stat in `bytes`, which has [`Stat::LEN`] bytes. `Ok(None)` for a
    /// file that did not exist.
    fn decode(bytes: &[u8]) -> Result<Option<Self>, Damaged> {
        let (&exists, numbers) = bytes.split_first().ok_or(Damaged)?;
        let words: Vec<[u8; 8]> = numbers
            .chunks(8)
            .map(<[u8; 8]>::try_from)
            .collect::<Result<_, _>>()
            .map_err(|_| Damaged)?;
        let &[size, dev, ino, mtime, mtime_nsec, ctime, ctime_nsec] = words.as_slice() else {
            return Err(Damaged);
        };
        match exists {
            0 if numbers.iter().all(|&byte| byte == 0) => Ok(None),
            1 => Ok(Some(Self {
                size: u64::from_le_bytes(size),
                mtime: i64::from_le_bytes(mtime),
                mtime_nsec: i64::from_le_bytes(mtime_nsec),
                ctime: i64::from_le_bytes(ctime),
                ctime_nsec: i64::from_le_bytes(ctime_nsec),
                dev: u64::from_le_bytes(dev),
                ino: u64::from_le_bytes(ino),
            })),
            _ => Err(Damaged),
        }
    }
}

/// `true` if the time `secs` and `nsecs` is less than [`RACY`] before
/// `at`, or after it.
fn is_before_racy(secs: i64, nsecs: i64, at: SystemTime) -> bool {
    let nanos = |duration: Duration| i128::try_from(duration.as_nanos()).unwrap_or(i128::MAX);
    let at = at.duration_since(SystemTime::UNIX_EPOCH).map_or(0, nanos);
    let time = i128::from(secs) * 1_000_000_000 + i128::from(nsecs);
    time.saturating_add(nanos(RACY)) > at
}

/// The length of the hash of a racy file in a record.
const HASH_LEN: usize = 32;

/// The stat and a hash of the bytes of `path`, both from one open file, so
/// that the stat is of the file that zan read. A change after the stat
/// changes the ctime or the bytes, and zan sees it. `None` if zan cannot
/// read the file.
fn hashed(path: &Path) -> Option<(Stat, [u8; HASH_LEN])> {
    let mut file = fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let stat = Stat::from_meta(&file.metadata().ok()?);
    Some((stat, *blake3::hash(&bytes).as_bytes()))
}

/// `true` if `file` is the `.trace` file of a module.
fn is_trace(file: &Path) -> bool {
    file.extension()
        .is_some_and(|extension| extension == "trace")
}

/// The bytes of a record are not a record.
#[derive(Debug)]
struct Damaged;

/// What zan sees when it checks a unit of a record.
#[derive(Debug, PartialEq, Eq)]
enum Seen {
    /// A file changed.
    Change,
    /// No file changed.
    Same,
    /// No file changed, and zan can keep this new stat of the directory.
    NewDir(Stat),
    /// No file changed, and the racy file is now old enough to be a
    /// [`FILE`](kind::FILE).
    Settled,
}

/// The kinds of entries in a record.
mod kind {
    /// A file that zan stats each time.
    pub(super) const FILE: u8 = b'f';
    /// A directory, and its artifacts after it. If the directory is the
    /// same, zan does not stat its artifacts.
    pub(super) const DIR: u8 = b'd';
    /// A directory that changed less than [`RACY`](super::RACY) before the
    /// record, and its artifacts after it. zan stats the artifacts each
    /// time, until the directory is old enough to be a [`DIR`].
    pub(super) const RECENT_DIR: u8 = b'r';
    /// An artifact in the directory before it.
    pub(super) const ARTIFACT: u8 = b'a';
    /// A `.trace` file that changed less than [`RACY`](super::RACY) before
    /// the record, with a hash of its bytes. zan stats it and compares the
    /// hash each time, until the file is old enough to be a [`FILE`].
    pub(super) const RACY_FILE: u8 = b'h';
}

/// An entry of a record: a kind, a stat, a hash of the bytes for a
/// [`RACY_FILE`](kind::RACY_FILE), and a path.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry<P> {
    kind: u8,
    stat: Option<Stat>,
    hash: Option<[u8; HASH_LEN]>,
    path: P,
}

/// The entries of a record for the files `files` of an answer, with their
/// stats now. The artifacts below a build directory in `builds` are grouped
/// by directory, if they are plain files and not in the artifact cache
/// `cache` of Lake. A directory that changed less than [`RACY`] before
/// `ended` is recent. `None` if a thread of the stats failed.
fn entries(
    files: &[PathBuf],
    builds: &[PathBuf],
    cache: Option<&Path>,
    ended: SystemTime,
) -> Option<Vec<Entry<PathBuf>>> {
    // zan compares the bytes of the paths here, not their components,
    // because there are many files. A path that has the same file in
    // another spelling only becomes one more entry.
    let grouping = Grouping::new(builds, cache);
    let mut units = Vec::new();
    let mut dirs: Vec<(&Path, Vec<&Path>)> = Vec::new();
    let mut index: HashMap<&[u8], Option<usize>> = HashMap::new();
    // The files of one module come together, so most files have the
    // directory of the file before them.
    let mut previous: Option<(&[u8], Option<usize>)> = None;
    let mut seen = HashSet::new();
    for file in files {
        let bytes = file.as_os_str().as_bytes();
        if !seen.insert(bytes) {
            continue;
        }
        let group = split(bytes)
            .filter(|&(_, name)| Grouping::may_group_name(name))
            .and_then(|(dir, _)| match previous {
                Some((previous_dir, group)) if previous_dir == dir => group,
                _ => {
                    let group = *index.entry(dir).or_insert_with(|| {
                        grouping.may_group_dir(dir).then(|| {
                            dirs.push((Path::new(OsStr::from_bytes(dir)), Vec::new()));
                            dirs.len() - 1
                        })
                    });
                    previous = Some((dir, group));
                    group
                }
            });
        match group {
            Some(at) => dirs[at].1.push(file),
            None => units.push((file.as_path(), Vec::new())),
        }
    }
    // The directories in the order of their paths, so that the record does
    // not depend on the order of the answer.
    dirs.sort_by_key(|(dir, _)| *dir);
    units.extend(dirs);
    let run = |units: &[(&Path, Vec<&Path>)]| {
        let mut list = Vec::new();
        for (path, artifacts) in units {
            unit_entries(path, artifacts, ended, &mut list);
        }
        list
    };
    // A file is one stat, a directory is one stat and one for each
    // artifact.
    let stats: usize = units.iter().map(|(_, artifacts)| 1 + artifacts.len()).sum();
    let threads = if stats < PARALLEL_FROM {
        1
    } else {
        std::thread::available_parallelism().map_or(4, |n| n.get().min(THREADS))
    };
    if threads == 1 {
        return Some(run(&units));
    }
    // Parts with about the same number of stats, in the order of the units.
    let mut parts = Vec::new();
    let (mut start, mut count) = (0, 0);
    for (at, (_, artifacts)) in units.iter().enumerate() {
        count += 1 + artifacts.len();
        if count * threads >= stats * (parts.len() + 1) {
            parts.push(&units[start..=at]);
            start = at + 1;
        }
    }
    if start < units.len() {
        parts.push(&units[start..]);
    }
    std::thread::scope(|scope| {
        let handles: Vec<_> = parts
            .into_iter()
            .map(|part| scope.spawn(move || run(part)))
            .collect();
        let mut list = Vec::new();
        for handle in handles {
            list.extend(handle.join().ok()?);
        }
        Some(list)
    })
}

/// Add to `list` the entries of a file `path` with no `artifacts`, or of a
/// directory `path` and its `artifacts`, with their stats now. An artifact
/// that is not a plain file with one link becomes a file of its own.
fn unit_entries(
    path: &Path,
    artifacts: &[&Path],
    ended: SystemTime,
    list: &mut Vec<Entry<PathBuf>>,
) {
    if artifacts.is_empty() {
        list.push(file_entry(path, ended));
        return;
    }
    // The stat of the directory comes before the stats of its artifacts, so
    // that a later change of an artifact also changes the directory after
    // its stat.
    let stat = Stat::of(path).filter(|stat| !stat.is_recent(ended));
    let mut group = vec![Entry {
        kind: if stat.is_some() {
            kind::DIR
        } else {
            kind::RECENT_DIR
        },
        stat,
        hash: None,
        path: path.to_owned(),
    }];
    for &artifact in artifacts {
        // One stat for each artifact. For a regular file, the stat without
        // symbolic links is the stat after them: both come from the same
        // inode. Only a symbolic link needs a second stat, of its target.
        match fs::symlink_metadata(artifact) {
            Ok(meta) if is_plain(&meta) => group.push(Entry {
                kind: kind::ARTIFACT,
                stat: Some(Stat::from_meta(&meta)),
                hash: None,
                path: artifact.to_owned(),
            }),
            // A file with more than one link, for example from the artifact
            // cache of Lake, can change through another link, which changes
            // its ctime and not its directory. zan stats it on its own.
            // A recent artifact needs no hash: Lake does not read it again,
            // and a change in place that keeps its trace and its source
            // does not change the answer of Lake either.
            Ok(meta) if meta.is_file() => list.push(Entry {
                kind: kind::FILE,
                stat: Some(Stat::from_meta(&meta)),
                hash: None,
                path: artifact.to_owned(),
            }),
            _ => list.push(Entry {
                kind: kind::FILE,
                stat: Stat::of(artifact),
                hash: None,
                path: artifact.to_owned(),
            }),
        }
    }
    if group.len() > 1 {
        list.extend(group);
    }
}

/// The entry of the file `path`, with its stat now. A `.trace` file that
/// changed less than [`RACY`] before `ended` is a
/// [`RACY_FILE`](kind::RACY_FILE), with a hash of its bytes. If zan cannot
/// read it, the entry has no stat, so the record is a miss while the file
/// exists.
fn file_entry(path: &Path, ended: SystemTime) -> Entry<PathBuf> {
    let stat = Stat::of(path);
    let racy = is_trace(path) && stat.is_some_and(|stat| stat.is_racy(ended));
    if !racy {
        return Entry {
            kind: kind::FILE,
            stat,
            hash: None,
            path: path.to_owned(),
        };
    }
    let hashed = hashed(path);
    Entry {
        kind: if hashed.is_some() {
            kind::RACY_FILE
        } else {
            kind::FILE
        },
        stat: hashed.map(|(stat, _)| stat),
        hash: hashed.map(|(_, hash)| hash),
        path: path.to_owned(),
    }
}

/// The files that zan can stat by their directory, when they are plain
/// files (see [`is_plain`]): artifacts below a build directory and not in
/// the artifact cache of Lake. zan tests the bytes of the paths.
struct Grouping {
    /// Each build directory, with one `/` at the end.
    builds: Vec<Vec<u8>>,
    /// The artifact cache, with one `/` at the end.
    cache: Option<Vec<u8>>,
    /// `false` when zan cannot test a path for the cache by its bytes.
    on: bool,
}

impl Grouping {
    /// The grouping for the build directories `builds` and the artifact
    /// cache `cache` of Lake.
    fn new(builds: &[PathBuf], cache: Option<&Path>) -> Self {
        let builds = builds.iter().filter_map(|build| prefix(build)).collect();
        match cache.map(prefix) {
            None => Self {
                builds,
                cache: None,
                on: true,
            },
            Some(cache) => Self {
                builds,
                on: cache.is_some(),
                cache,
            },
        }
    }

    /// `true` if zan can stat the file `name` by its directory: an
    /// artifact that is not a source or a trace.
    fn may_group_name(name: &[u8]) -> bool {
        let extension = match name.iter().rposition(|&byte| byte == b'.') {
            Some(0) | None => return false,
            Some(dot) => &name[dot + 1..],
        };
        extension != b"lean" && extension != b"trace"
    }

    /// `true` if zan can stat the files in the directory `dir` by `dir`:
    /// `dir` is below a build directory and not in the artifact cache.
    fn may_group_dir(&self, dir: &[u8]) -> bool {
        let below = |prefix: &[u8]| {
            dir.len() + 1 >= prefix.len()
                && dir.starts_with(&prefix[..prefix.len() - 1])
                && (dir.len() + 1 == prefix.len() || dir[prefix.len() - 1] == b'/')
        };
        self.on
            && self.builds.iter().any(|build| below(build))
            && !self.cache.as_deref().is_some_and(below)
    }

    /// `true` if zan can stat `file` by its directory, when `file` is a
    /// plain file.
    #[cfg(test)]
    fn may_group(&self, file: &Path) -> bool {
        split(file.as_os_str().as_bytes())
            .is_some_and(|(dir, name)| Self::may_group_name(name) && self.may_group_dir(dir))
    }
}

/// The bytes of the absolute path `dir` with one `/` at the end, so that a
/// byte prefix tests if a path is below `dir`. `.` parts and repeated `/`
/// are removed. `None` for a path with a `..` part or that is not absolute.
fn prefix(dir: &Path) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    for part in dir.components() {
        match part {
            std::path::Component::RootDir => {}
            std::path::Component::Normal(name) => {
                bytes.push(b'/');
                bytes.extend_from_slice(name.as_bytes());
            }
            _ => return None,
        }
    }
    (dir.has_root() && !bytes.is_empty()).then(|| {
        bytes.push(b'/');
        bytes
    })
}

/// The directory and the name of the absolute path `file`, from its bytes.
/// `None` for a path with an empty, `.` or `..` part, so that the bytes of
/// the directory are the only spelling of it.
fn split(file: &[u8]) -> Option<(&[u8], &[u8])> {
    let rest = file.strip_prefix(b"/")?;
    if rest
        .split(|&byte| byte == b'/')
        .any(|part| part.is_empty() || part == b"." || part == b"..")
    {
        return None;
    }
    let at = file.iter().rposition(|&byte| byte == b'/')?;
    (at > 0).then(|| (&file[..at], &file[at + 1..]))
}

/// `true` for the metadata `meta` of a plain file with one link: not a
/// symbolic link, and no other path can change it.
fn is_plain(meta: &fs::Metadata) -> bool {
    meta.is_file() && meta.nlink() == 1
}

/// Check the entries `unit`: a file, or a directory and its artifacts.
/// zan can keep a new stat of the directory when the directory changed and
/// its artifacts did not, and the change was [`RACY`] or more before `now`.
fn check_unit(unit: &[Entry<&Path>], now: SystemTime) -> Seen {
    let Some((first, artifacts)) = unit.split_first() else {
        return Seen::Same;
    };
    if first.kind == kind::RACY_FILE {
        return check_racy(first, now);
    }
    // The stat of the directory comes first, as in the record.
    let stat = Stat::of(first.path);
    if stat == first.stat && first.kind != kind::RECENT_DIR {
        return Seen::Same;
    }
    if first.kind == kind::FILE
        || !artifacts
            .iter()
            .all(|artifact| Stat::of(artifact.path) == artifact.stat)
    {
        return Seen::Change;
    }
    match stat {
        Some(stat) if !stat.is_recent(now) => Seen::NewDir(stat),
        _ => Seen::Same,
    }
}

/// Check the racy file `entry`: the stat, and then the hash of its bytes,
/// because a change in the same clock tick as the record can keep the
/// stat. zan reads the file after the first stat, so a change between the
/// two gives another hash or another stat.
fn check_racy(entry: &Entry<&Path>, now: SystemTime) -> Seen {
    if Stat::of(entry.path) != entry.stat {
        return Seen::Change;
    }
    match hashed(entry.path) {
        Some((stat, hash)) if Some(stat) == entry.stat && Some(hash) == entry.hash => {
            // A later change gives the file a ctime after now, which is
            // not its stat in the record.
            if stat.is_racy(now) {
                Seen::Same
            } else {
                Seen::Settled
            }
        }
        _ => Seen::Change,
    }
}

/// A change that zan keeps in a record after a hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Update {
    /// The new stat of a directory.
    Dir(Stat),
    /// A racy file that is now a [`FILE`](kind::FILE).
    Settled,
}

/// A recorded answer. On disk, it is the line [`MAGIC`], a line with the
/// key, a line with the size of the answer, a line with the number of
/// entries, the answer, and the entries. An entry is its kind (one byte),
/// its stat ([`Stat::LEN`] bytes), for a racy file the hash of its bytes
/// ([`HASH_LEN`] bytes), the length of its path (4 bytes) and the path.
#[derive(Debug, PartialEq, Eq)]
struct Record<'a> {
    key: &'a [u8],
    stdout: &'a [u8],
    entries: Vec<Entry<&'a Path>>,
}

impl<'a> Record<'a> {
    /// The record in `bytes`. `None` if it is not a whole record.
    fn parse(bytes: &'a [u8]) -> Option<Self> {
        let mut cursor = Cursor { rest: bytes };
        if cursor.line()? != MAGIC {
            return None;
        }
        let key = cursor.line()?;
        let size: usize = std::str::from_utf8(cursor.line()?).ok()?.parse().ok()?;
        let count: usize = std::str::from_utf8(cursor.line()?).ok()?.parse().ok()?;
        let stdout = cursor.take(size)?;
        let mut entries = Vec::new();
        let mut in_dir = false;
        while !cursor.rest.is_empty() {
            let &[kind] = cursor.take(1)? else {
                return None;
            };
            let stat = Stat::decode(cursor.take(Stat::LEN)?).ok()?;
            let hash = match kind {
                kind::RACY_FILE => Some(cursor.take(HASH_LEN)?.try_into().ok()?),
                _ => None,
            };
            let len = u32::from_le_bytes(cursor.take(4)?.try_into().ok()?);
            let path = Path::new(OsStr::from_bytes(cursor.take(usize::try_from(len).ok()?)?));
            let valid = match kind {
                kind::FILE => {
                    in_dir = false;
                    true
                }
                kind::RACY_FILE => {
                    in_dir = false;
                    stat.is_some()
                }
                kind::DIR => {
                    in_dir = true;
                    stat.is_some()
                }
                kind::RECENT_DIR => {
                    in_dir = true;
                    stat.is_none()
                }
                kind::ARTIFACT => in_dir,
                _ => false,
            };
            if !valid || !path.is_absolute() {
                return None;
            }
            entries.push(Entry {
                kind,
                stat,
                hash,
                path,
            });
        }
        // A record that was cut after an entry has fewer entries.
        if entries.len() != count {
            return None;
        }
        Some(Self {
            key,
            stdout,
            entries,
        })
    }

    /// The bytes of a record. `None` if the key has a newline, a path is
    /// too long, or a racy file has no hash.
    fn to_bytes<P: AsRef<Path>>(
        key: &[u8],
        stdout: &[u8],
        entries: &[Entry<P>],
    ) -> Option<Vec<u8>> {
        if key.contains(&b'\n') {
            return None;
        }
        let mut bytes = Vec::with_capacity(stdout.len() + 160 * entries.len() + 200);
        let size = stdout.len().to_string();
        let count = entries.len().to_string();
        for line in [MAGIC, key, size.as_bytes(), count.as_bytes()] {
            bytes.extend_from_slice(line);
            bytes.push(b'\n');
        }
        bytes.extend_from_slice(stdout);
        for entry in entries {
            let path = entry.path.as_ref().as_os_str().as_bytes();
            bytes.push(entry.kind);
            Stat::encode(entry.stat, &mut bytes);
            if entry.kind == kind::RACY_FILE {
                bytes.extend_from_slice(&entry.hash?);
            }
            bytes.extend_from_slice(&u32::try_from(path.len()).ok()?.to_le_bytes());
            bytes.extend_from_slice(path);
        }
        Some(bytes)
    }

    /// The entries in units: each file on its own, and each directory with
    /// its artifacts.
    fn units(&self) -> Vec<Range<usize>> {
        let mut units: Vec<Range<usize>> = Vec::new();
        for (n, entry) in self.entries.iter().enumerate() {
            match units.last_mut() {
                Some(unit) if entry.kind == kind::ARTIFACT => unit.end = n + 1,
                _ => units.push(n..n + 1),
            }
        }
        units
    }

    /// Check all entries at the time `now`. `None` if a file changed. Else
    /// the changes that zan can keep, each with the number of its entry.
    fn check(&self, now: SystemTime) -> Option<Vec<(usize, Update)>> {
        let units = self.units();
        let run = |units: &[Range<usize>]| {
            let mut refresh = Vec::new();
            for unit in units {
                match check_unit(&self.entries[unit.clone()], now) {
                    Seen::Change => return None,
                    Seen::Same => {}
                    Seen::NewDir(stat) => refresh.push((unit.start, Update::Dir(stat))),
                    Seen::Settled => refresh.push((unit.start, Update::Settled)),
                }
            }
            Some(refresh)
        };
        let threads = if units.len() < PARALLEL_FROM {
            1
        } else {
            std::thread::available_parallelism().map_or(4, |n| n.get().min(THREADS))
        };
        if threads == 1 {
            return run(&units);
        }
        let size = units.len().div_ceil(threads);
        std::thread::scope(|scope| {
            let parts: Vec<_> = units
                .chunks(size)
                .map(|chunk| scope.spawn(move || run(chunk)))
                .collect();
            let mut refresh = Vec::new();
            for part in parts {
                refresh.extend(part.join().ok().flatten()?);
            }
            Some(refresh)
        })
    }

    /// The bytes of the record with the changes `refresh` from
    /// [`Record::check`]. `None` if it cannot be written.
    fn refreshed(&self, refresh: &[(usize, Update)]) -> Option<Vec<u8>> {
        let mut entries = self.entries.clone();
        for &(at, update) in refresh {
            let entry = entries.get_mut(at)?;
            match update {
                Update::Dir(stat) => {
                    entry.kind = kind::DIR;
                    entry.stat = Some(stat);
                }
                Update::Settled => {
                    entry.kind = kind::FILE;
                    entry.hash = None;
                }
            }
        }
        Self::to_bytes(self.key, self.stdout, &entries)
    }
}

/// A reader of the bytes of a record, which checks each length.
#[derive(Debug)]
struct Cursor<'a> {
    rest: &'a [u8],
}

impl<'a> Cursor<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.rest.split_at_checked(len)?;
        self.rest = tail;
        Some(head)
    }

    fn line(&mut self) -> Option<&'a [u8]> {
        let end = self.rest.iter().position(|&byte| byte == b'\n')?;
        let line = self.take(end)?;
        self.take(1)?;
        Some(line)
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

    /// Some entries of each kind.
    fn some_entries() -> Vec<Entry<PathBuf>> {
        let stat = Stat {
            size: 5,
            mtime: 1_700_000_000,
            mtime_nsec: 7,
            ctime: -1,
            ctime_nsec: 999_999_999,
            dev: u64::MAX,
            ino: 42,
        };
        [
            (kind::FILE, Some(stat), "/a/b.lean"),
            (kind::FILE, None, "/a/c\nd"),
            (kind::DIR, Some(stat), "/l"),
            (kind::ARTIFACT, Some(stat), "/l/b.olean"),
            (kind::ARTIFACT, None, "/l/b.ilean"),
            (kind::RECENT_DIR, None, "/m"),
            (kind::ARTIFACT, Some(stat), "/m/c.olean"),
            (kind::RACY_FILE, Some(stat), "/m/c.trace"),
            (kind::FILE, Some(stat), "/x"),
        ]
        .into_iter()
        .map(|(kind, stat, path)| Entry {
            kind,
            stat,
            hash: (kind == kind::RACY_FILE).then_some([7; HASH_LEN]),
            path: PathBuf::from(path),
        })
        .collect()
    }

    #[test]
    fn a_record_reads_back() {
        let entries = some_entries();
        let stdout = b"{\"a\":1}\n\nx";
        let bytes = Record::to_bytes(b"k", stdout, &entries).unwrap();
        let record = Record::parse(&bytes).unwrap();
        assert_eq!(record.key, b"k");
        assert_eq!(record.stdout, stdout);
        let read: Vec<Entry<PathBuf>> = record
            .entries
            .iter()
            .map(|entry| Entry {
                kind: entry.kind,
                stat: entry.stat,
                hash: entry.hash,
                path: entry.path.to_owned(),
            })
            .collect();
        assert_eq!(read, entries);
        assert_eq!(
            record.units(),
            [0..1, 1..2, 2..5, 5..7, 7..8, 8..9],
            "a directory and its artifacts are one unit"
        );
        let none = Record::to_bytes::<PathBuf>(b"k", b"", &[]).unwrap();
        assert_eq!(Record::parse(&none).unwrap().entries, []);
        assert_eq!(Record::to_bytes(b"k\n", b"", &entries), None);
        let mut no_hash = entries.clone();
        no_hash[7].hash = None;
        assert_eq!(Record::to_bytes(b"k", b"", &no_hash), None);
    }

    #[test]
    fn a_damaged_record_is_a_miss() {
        let entries = some_entries();
        let bytes = Record::to_bytes(b"k", b"{}\n", &entries).unwrap();
        // Each cut record, also one that is cut after an entry.
        for end in 0..bytes.len() {
            assert_eq!(Record::parse(&bytes[..end]), None, "{end}");
        }
        let mut longer = bytes.clone();
        longer.push(b'f');
        assert_eq!(Record::parse(&longer), None);
        // Each changed byte. Some changes give a record with other stats or
        // paths, which do not match the files, but none can panic.
        for at in 0..bytes.len() {
            for change in [0x01, 0x80, 0xff] {
                let mut damaged = bytes.clone();
                damaged[at] ^= change;
                let _ = Record::parse(&damaged).map(|record| record.check(SystemTime::now()));
            }
        }
        // A huge length, an artifact with no directory, a directory with no
        // stat, and a relative path.
        for (from, to) in [
            (&b"\n3\n"[..], &b"\n99999999999999999999999\n"[..]),
            (b"\n9\n", b"\n18446744073709551616\n"),
            (b"\x02\x00\x00\x00/x", b"\xff\xff\xff\xff/x"),
            (b"d\x01", b"a\x01"),
            (b"r\x00", b"d\x00"),
            (b"/m/c.olean", b"m/c.olean/"),
        ] {
            let at = bytes
                .windows(from.len())
                .position(|window| window == from)
                .unwrap();
            let mut damaged = bytes[..at].to_vec();
            damaged.extend_from_slice(to);
            damaged.extend_from_slice(&bytes[at + from.len()..]);
            assert_eq!(Record::parse(&damaged), None, "{to:?}");
        }
        // A record of zan 0.0.4.
        let old = b"zan setup-file v1\nk\ns\n3\n{}\n/a/b.olean\n";
        assert_eq!(Record::parse(old), None);
    }

    /// Give `path`, a file or a directory, a time of one hour ago.
    fn backdate(path: &Path) {
        let hour_ago = SystemTime::now() - Duration::from_secs(3600);
        fs::File::open(path)
            .unwrap()
            .set_modified(hour_ago)
            .unwrap();
    }

    /// Add a byte to `file` in place: the same inode, and no change to its
    /// directory.
    fn append(file: &Path) {
        fs::OpenOptions::new()
            .append(true)
            .open(file)
            .unwrap()
            .write_all(b" ")
            .unwrap();
    }

    /// A build directory in `root` with the module `A`, and the files of an
    /// answer that imports it.
    fn build(root: &Path) -> (PathBuf, Vec<PathBuf>) {
        let lib = root.join(".lake/build/lib/lean");
        fs::create_dir_all(&lib).unwrap();
        let files = vec![
            lib.join("A.ilean"),
            lib.join("A.trace"),
            root.join("A.lean"),
            lib.join("A.olean"),
        ];
        for file in &files {
            fs::write(file, "x").unwrap();
        }
        (lib, files)
    }

    /// The record of `files` below the build directory of `root`, made
    /// now.
    fn record_of(root: &Path, files: &[PathBuf]) -> Vec<u8> {
        let builds = [root.join(".lake/build")];
        let entries = entries(files, &builds, None, SystemTime::now()).unwrap();
        Record::to_bytes(b"k", b"{}\n", &entries).unwrap()
    }

    /// Check the record `bytes` at the time `at`. `None` for a miss, else
    /// the record with the changes that zan keeps.
    fn check_at(bytes: &[u8], at: SystemTime) -> Option<Vec<u8>> {
        let record = Record::parse(bytes).unwrap();
        let refresh = record.check(at)?;
        Some(record.refreshed(&refresh).unwrap())
    }

    /// Check the record `bytes` now.
    fn check_now(bytes: &[u8]) -> Option<Vec<u8>> {
        check_at(bytes, SystemTime::now())
    }

    fn kinds(bytes: &[u8]) -> Vec<u8> {
        let record = Record::parse(bytes).unwrap();
        record.entries.iter().map(|entry| entry.kind).collect()
    }

    #[test]
    fn a_build_of_another_module_keeps_the_record() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (lib, files) = build(&root);
        backdate(&lib);
        let bytes = record_of(&root, &files);
        // The trace, which is new, so it is racy, and the source, then the
        // directory with the ilean and the olean.
        assert_eq!(kinds(&bytes), b"hfdaa");
        assert_eq!(check_now(&bytes).unwrap(), bytes);

        // Lake builds the module B in the same directory. The directory
        // changed, but the artifacts of A did not, so it is a hit. The
        // directory changed just now, so zan does not keep its stat.
        fs::write(lib.join("B.olean.tmp"), "b").unwrap();
        fs::rename(lib.join("B.olean.tmp"), lib.join("B.olean")).unwrap();
        assert_eq!(check_now(&bytes).unwrap(), bytes);
        // When the change is older, zan keeps the new stat of the
        // directory, and the next check does not stat the artifacts.
        backdate(&lib);
        let refreshed = check_now(&bytes).unwrap();
        assert_ne!(refreshed, bytes);
        assert_eq!(kinds(&refreshed), b"hfdaa");
        assert_eq!(check_now(&refreshed).unwrap(), refreshed);
        let record = Record::parse(&refreshed).unwrap();
        assert_eq!(record.entries[2].stat, Stat::of(&lib));

        // A removed or replaced artifact changes the directory, and zan
        // sees it.
        fs::rename(lib.join("A.ilean"), lib.join("A.ilean.old")).unwrap();
        backdate(&lib);
        assert_eq!(check_now(&refreshed), None);
        fs::rename(lib.join("A.ilean.old"), lib.join("A.ilean")).unwrap();
        backdate(&lib);
        let bytes = record_of(&root, &files);
        assert_eq!(kinds(&bytes), b"hfdaa");
        fs::write(lib.join("A.olean.tmp"), "x").unwrap();
        fs::rename(lib.join("A.olean.tmp"), lib.join("A.olean")).unwrap();
        backdate(&lib);
        assert_eq!(check_now(&bytes), None, "a new inode");
    }

    /// zan does not see an artifact that changes in place when its
    /// directory, its trace and its source do not change. Lake 4.37 does
    /// not see it either: it gives the same answer and builds nothing.
    #[test]
    fn an_artifact_changed_in_place_is_not_seen() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (lib, files) = build(&root);
        backdate(&lib);
        let bytes = record_of(&root, &files);
        append(&lib.join("A.olean"));
        append(&lib.join("A.ilean"));
        assert_eq!(check_now(&bytes).unwrap(), bytes, "a hit");

        // A change of the trace or the source in place is a miss.
        let bytes = record_of(&root, &files);
        append(&lib.join("A.trace"));
        assert_eq!(check_now(&bytes), None);
        let bytes = record_of(&root, &files);
        append(&root.join("A.lean"));
        assert_eq!(check_now(&bytes), None);

        // In a directory that changed just before the record, zan stats
        // each artifact, and sees the change.
        let bytes = record_of(&root, &files);
        fs::write(lib.join("B.olean"), "b").unwrap();
        let recent = record_of(&root, &files);
        assert_eq!(kinds(&recent), b"hfraa");
        append(&lib.join("A.olean"));
        assert_eq!(check_now(&recent), None);
        // The older record has the old stat of the directory, so zan stats
        // each artifact too.
        assert_eq!(check_now(&bytes), None);
    }

    #[test]
    fn a_recent_directory_becomes_a_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (lib, files) = build(&root);
        let bytes = record_of(&root, &files);
        assert_eq!(kinds(&bytes), b"hfraa");
        // The directory is still recent: zan stats each artifact and does
        // not change the record.
        assert_eq!(check_now(&bytes).unwrap(), bytes);
        backdate(&lib);
        let refreshed = check_now(&bytes).unwrap();
        assert_eq!(kinds(&refreshed), b"hfdaa");
        assert_eq!(check_now(&refreshed).unwrap(), refreshed);
        fs::remove_file(lib.join("A.olean")).unwrap();
        assert_eq!(check_now(&bytes), None);
        assert_eq!(check_now(&refreshed), None);
    }

    /// `true` if a record groups `file` by its directory.
    fn is_grouped(file: &Path, builds: &[PathBuf], cache: Option<&Path>) -> bool {
        Grouping::new(builds, cache).may_group(file)
            && fs::symlink_metadata(file).is_ok_and(|meta| is_plain(&meta))
    }

    #[test]
    fn grouping_tests_the_bytes_of_the_paths() {
        let grouping = Grouping::new(&[PathBuf::from("/p/.lake/build")], None);
        let group = |file: &str| grouping.may_group(Path::new(file));
        assert!(group("/p/.lake/build/lib/lean/A.olean"));
        assert!(group("/p/.lake/build/A.olean.server"));
        assert!(!group("/p/.lake/build/lib/lean/A.trace"));
        assert!(!group("/p/.lake/build/lib/lean/A.lean"));
        assert!(!group("/p/.lake/build/lib/lean/.olean"));
        assert!(!group("/p/.lake/build/lib/lean/olean"));
        assert!(!group("/p/.lake/build2/lib/A.olean"));
        assert!(!group("/p/.lake/A.olean"));
        // Another spelling of a directory: the file gets its own stat.
        assert!(!group("/p/.lake/build//lib/A.olean"));
        assert!(!group("/p/.lake/build/./lib/A.olean"));
        assert!(!group("/p/.lake/build/lib/../lib/A.olean"));
        assert!(!group("p/.lake/build/lib/A.olean"));

        // The build directory and the cache in another spelling.
        let grouping = Grouping::new(
            &[PathBuf::from("/p//.lake/./build/")],
            Some(Path::new("/p/.lake/build/cache/")),
        );
        assert!(grouping.may_group(Path::new("/p/.lake/build/lib/A.olean")));
        assert!(!grouping.may_group(Path::new("/p/.lake/build/cache/A.olean")));
        assert!(!grouping.may_group(Path::new("/p/.lake/build/cache/x/A.olean")));
        assert!(grouping.may_group(Path::new("/p/.lake/build/cache2/A.olean")));
        // A cache with `..` cannot be tested by bytes, so zan groups no
        // file.
        let grouping = Grouping::new(
            &[PathBuf::from("/p/.lake/build")],
            Some(Path::new("/p/x/../.lake/build/cache")),
        );
        assert!(!grouping.may_group(Path::new("/p/.lake/build/lib/A.olean")));
    }

    #[test]
    fn files_of_one_directory_in_two_places_make_one_group() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let builds = [root.join(".lake/build")];
        let [a, b] = ["B", "A"].map(|name| builds[0].join("lib/lean").join(name));
        let mut files = Vec::new();
        for n in 0..2 {
            for dir in [&a, &b] {
                fs::create_dir_all(dir).unwrap();
                let olean = dir.join(format!("M{n}.olean"));
                fs::write(&olean, "x").unwrap();
                files.push(olean);
            }
        }
        files.push(files[0].clone());
        backdate(&a);
        backdate(&b);
        let entries = entries(&files, &builds, None, SystemTime::now()).unwrap();
        let got: Vec<(u8, PathBuf)> = entries
            .iter()
            .map(|entry| (entry.kind, entry.path.clone()))
            .collect();
        let want = vec![
            (kind::DIR, b.clone()),
            (kind::ARTIFACT, b.join("M0.olean")),
            (kind::ARTIFACT, b.join("M1.olean")),
            (kind::DIR, a.clone()),
            (kind::ARTIFACT, a.join("M0.olean")),
            (kind::ARTIFACT, a.join("M1.olean")),
        ];
        assert_eq!(got, want);
    }

    #[test]
    fn artifacts_that_zan_stats_one_by_one() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (lib, _) = build(&root);
        let builds = [root.join(".lake/build")];
        let olean = lib.join("A.olean");
        assert!(is_grouped(&olean, &builds, None));
        assert!(!is_grouped(&lib.join("A.trace"), &builds, None));
        assert!(!is_grouped(&root.join("A.lean"), &builds, None));
        assert!(!is_grouped(&olean, &[root.join("other")], None));
        assert!(!is_grouped(&lib.join("Z.olean"), &builds, None));
        // The artifact cache of Lake, which all projects share.
        assert!(!is_grouped(&olean, &builds, Some(&lib)));
        assert!(is_grouped(&olean, &builds, Some(&root.join("cache"))));
        // A symbolic link: zan stats its target.
        let target = root.join("B.olean");
        fs::write(&target, "b").unwrap();
        std::os::unix::fs::symlink(&target, lib.join("B.olean")).unwrap();
        assert!(!is_grouped(&lib.join("B.olean"), &builds, None));
        // A file with two links can change through the other link.
        fs::hard_link(&olean, root.join("A.olean")).unwrap();
        assert!(!is_grouped(&olean, &builds, None));

        backdate(&lib);
        let files = [olean.clone(), lib.join("B.olean"), lib.join("A.ilean")];
        let bytes = record_of(&root, &files);
        assert_eq!(kinds(&bytes), b"ffda");
        append(&target);
        assert_eq!(check_now(&bytes), None, "the target of the link");
        let bytes = record_of(&root, &files);
        append(&root.join("A.olean"));
        assert_eq!(check_now(&bytes), None, "the other link");
    }

    /// With the artifact cache of Lake, each artifact of a dependency is a
    /// hard link of a file in the cache. zan stats each one on its own, and
    /// sees a change through the link in the cache.
    #[test]
    fn artifacts_with_two_links_keep_their_record() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (lib, files) = build(&root);
        let cache = root.join("cache");
        fs::create_dir(&cache).unwrap();
        for name in ["A.olean", "A.ilean"] {
            fs::hard_link(lib.join(name), cache.join(name)).unwrap();
        }
        backdate(&lib);
        let builds = [root.join(".lake/build")];
        let entries = entries(&files, &builds, None, SystemTime::now()).unwrap();
        // The same record as with a stat that follows symbolic links.
        let want: Vec<Entry<PathBuf>> = entries
            .iter()
            .map(|entry| Entry {
                stat: Stat::of(&entry.path),
                ..entry.clone()
            })
            .collect();
        let bytes = Record::to_bytes(b"k", b"{}\n", &entries).unwrap();
        assert_eq!(bytes, Record::to_bytes(b"k", b"{}\n", &want).unwrap());
        assert_eq!(kinds(&bytes), b"hfff");
        assert_eq!(check_now(&bytes).unwrap(), bytes);

        // A change in place through the link in the cache.
        append(&cache.join("A.olean"));
        assert_eq!(check_now(&bytes), None, "the content");
        let bytes = record_of(&root, &files);
        assert_eq!(check_now(&bytes).unwrap(), bytes);
        // The file times of Linux move in steps of a clock tick, so a
        // change just after the stat can keep the same ctime. zan does not
        // read a linked artifact again, as Lake does not (see
        // `unit_entries`), so this test waits for the next tick.
        std::thread::sleep(Duration::from_millis(50));
        let mut perms = fs::metadata(cache.join("A.ilean")).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(cache.join("A.ilean"), perms).unwrap();
        assert_eq!(check_now(&bytes), None, "the ctime only");
    }

    /// Set the mtime of `file` to `time`.
    fn set_mtime(file: &Path, time: SystemTime) {
        fs::File::options()
            .write(true)
            .open(file)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }

    /// Lake writes a trace again in place with the same size, and its mtime
    /// is put back, in the same clock tick as the record. The stat can be
    /// the same, but the hash of the bytes is not. No sleep.
    #[test]
    fn a_trace_rewritten_with_the_same_stat_is_seen() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (lib, files) = build(&root);
        backdate(&lib);
        let trace = lib.join("A.trace");
        let bytes = record_of(&root, &files);
        assert_eq!(kinds(&bytes), b"hfdaa");
        assert_eq!(check_now(&bytes).unwrap(), bytes, "the same bytes");
        let modified = fs::metadata(&trace).unwrap().modified().unwrap();
        fs::write(&trace, "y").unwrap();
        set_mtime(&trace, modified);
        assert_eq!(check_now(&bytes), None);
    }

    #[test]
    fn a_racy_trace_becomes_a_file_when_it_is_old() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (lib, files) = build(&root);
        backdate(&lib);
        let trace = lib.join("A.trace");
        let builds = [root.join(".lake/build")];
        let later = SystemTime::now() + RACY + Duration::from_secs(1);
        // A trace that is old at the record is a plain file.
        let entries = entries(&files, &builds, None, later).unwrap();
        let old = Record::to_bytes(b"k", b"{}\n", &entries).unwrap();
        assert_eq!(kinds(&old), b"ffdaa");

        // A racy trace with the same bytes becomes a plain file when it is
        // old, and then zan does not read it again.
        let bytes = record_of(&root, &files);
        assert_eq!(kinds(&bytes), b"hfdaa");
        let settled = check_at(&bytes, later).unwrap();
        assert_eq!(kinds(&settled), b"ffdaa");
        assert_eq!(check_at(&settled, later).unwrap(), settled);
        assert_eq!(settled, old);

        // Other bytes with the same stat are a miss, also when the trace is
        // old.
        let modified = fs::metadata(&trace).unwrap().modified().unwrap();
        fs::write(&trace, "y").unwrap();
        set_mtime(&trace, modified);
        assert_eq!(check_at(&bytes, later), None);
    }

    #[test]
    fn many_stats_see_each_change() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (lib, mut files) = build(&root);
        let sources: Vec<PathBuf> = (0..PARALLEL_FROM + 3)
            .map(|n| root.join(format!("{n}.lean")))
            .collect();
        for file in &sources {
            fs::write(file, "x").unwrap();
        }
        files.extend(sources.iter().cloned());
        backdate(&lib);
        let bytes = record_of(&root, &files);
        assert!(Record::parse(&bytes).unwrap().units().len() >= PARALLEL_FROM);
        assert_eq!(check_now(&bytes).unwrap(), bytes);
        fs::write(lib.join("B.olean"), "b").unwrap();
        backdate(&lib);
        let refreshed = check_now(&bytes).unwrap();
        assert_ne!(refreshed, bytes);
        assert_eq!(check_now(&refreshed).unwrap(), refreshed);
        for file in [&sources[PARALLEL_FROM], &sources[0], &lib.join("A.olean")] {
            backdate(&lib);
            let bytes = record_of(&root, &files);
            assert_eq!(check_now(&bytes).unwrap(), bytes);
            let old = fs::read(file).unwrap();
            fs::remove_file(file).unwrap();
            assert_eq!(check_now(&bytes), None, "{}", file.display());
            fs::write(file, old).unwrap();
        }
    }

    /// With many stats, zan stats on more threads. The record is the same
    /// as on one thread: the files in their order, then each directory and
    /// its artifacts, with an artifact that is a link or has two links as
    /// a file of its own before its directory.
    #[test]
    fn many_stats_keep_the_order_of_the_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let builds = [root.join(".lake/build")];
        let mut files = Vec::new();
        for n in 0..50 {
            let source = root.join(format!("S{n}.lean"));
            fs::write(&source, "x").unwrap();
            files.push(source);
        }
        let dirs: Vec<PathBuf> = ["C", "A", "B"]
            .iter()
            .map(|name| builds[0].join("lib/lean").join(name))
            .collect();
        for dir in &dirs {
            fs::create_dir_all(dir).unwrap();
            for n in 0..PARALLEL_FROM / 2 {
                let olean = dir.join(format!("M{n}.olean"));
                fs::write(&olean, "x").unwrap();
                files.push(olean);
            }
            backdate(dir);
        }
        let target = root.join("T.olean");
        fs::write(&target, "t").unwrap();
        let link = dirs[2].join("L.olean");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        backdate(&dirs[2]);
        files.push(link.clone());
        // A second link changes the ctime of the file. zan takes the stat
        // of a file with two links after it saw the links.
        let linked = dirs[0].join("M0.olean");
        fs::hard_link(&linked, root.join("H.olean")).unwrap();
        files.push(files[0].clone());

        let entries = entries(&files, &builds, None, SystemTime::now()).unwrap();
        let mut want: Vec<(u8, PathBuf)> = files[..50]
            .iter()
            .map(|file| (kind::FILE, file.clone()))
            .collect();
        let mut sorted = dirs.clone();
        sorted.sort();
        for dir in &sorted {
            if *dir == dirs[2] {
                want.push((kind::FILE, link.clone()));
            }
            if *dir == dirs[0] {
                want.push((kind::FILE, linked.clone()));
            }
            want.push((kind::DIR, dir.clone()));
            let first = usize::from(*dir == dirs[0]);
            for n in first..PARALLEL_FROM / 2 {
                want.push((kind::ARTIFACT, dir.join(format!("M{n}.olean"))));
            }
        }
        let got: Vec<(u8, PathBuf)> = entries
            .iter()
            .map(|entry| (entry.kind, entry.path.clone()))
            .collect();
        assert_eq!(got, want);
        for entry in &entries {
            assert_eq!(
                entry.stat,
                Stat::of(&entry.path),
                "{}",
                entry.path.display()
            );
        }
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
}
