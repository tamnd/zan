//! The memo of `lake setup-file`.
//!
//! The language server runs `lake setup-file <file> -` each time it opens a
//! file, and writes the header of the file on stdin. Lake loads the
//! workspace, builds the imports and writes a `ModuleSetup` as JSON. This
//! takes seconds on a large project, also when nothing changed.
//!
//! zan can compute this answer itself (see [`native`]). By default it does
//! so only for the toolchain tags that the replay checked, and it runs Lake
//! when it declines. zan records its own answer, and an answer of Lake with
//! exit code 0. The next time, zan gives the recorded answer, if all the
//! inputs of Lake are the same:
//!
//! - the request: the arguments, the header and the environment variables
//!   that Lake can read;
//! - the inputs of `lake env`: the toolchain, the current directory, the
//!   configuration files of the workspace and the real path of each
//!   package directory;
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
//! The records are in `.lake/zan/setup-file-v3` in the workspace, one file
//! for each request. A record is binary, with all numbers little-endian:
//!
//! - a header of 160 bytes: [`MAGIC`], [`VERSION`] as a `u32`, a `u32` of
//!   zero, the length of the file as a `u64`, and the offset and the
//!   length of each section as two `u64`;
//! - the sections, in this order with no gap: the key, the slots of the
//!   units, the hashes of the racy files, the offsets of the directory
//!   paths, the names, the slots of the artifacts, the names of the
//!   artifacts, and the answer of Lake.
//!
//! A slot has 80 bytes: the kind, whether a stat follows, two zero bytes,
//! five `u32` (the directory, the start and the length of the name, the
//! first artifact or hash, the count of artifacts), and the stat.
//!
//! A hit reads the header and the first five sections in one read. These
//! are at the start of the file. zan reads the artifacts only when a
//! directory changed, and the answer only when all checks passed. zan
//! checks the header against the length of the file and each slot against
//! its sections before it writes the first byte of the answer. It also
//! compares the stat of the record with the stat before it read the head,
//! so that a record that another program changed in place is a miss. A
//! record that fails a check is a miss, and Lake runs. zan 0.0.6 to 0.0.8
//! read only `setup-file-v2`, so they never read a record of this form.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::ops::Range;
use std::os::fd::AsFd;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::{FileExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;
use zan_errors::Diagnostic;

use crate::lake::{self, Ran};
use crate::proxy::{Prepared, exit, run_error, wait};

pub(crate) mod native;

/// The name of the directory of the records in `.lake/zan`. A record of an
/// older version is in another directory, and zan does not read it.
const RECORDS: &str = "setup-file-v3";

/// The directories of the records of older versions of zan. zan removes
/// them when it writes a record.
const OLD_RECORDS: [&str; 2] = ["setup-file-v1", "setup-file-v2"];

/// The first bytes of a record.
const MAGIC: &[u8; 16] = b"zan setup-file\n\0";

/// The version of the form of a record, after [`MAGIC`].
const VERSION: u32 = 3;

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
    let entered = Instant::now();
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

    let stdin = read_header(&request)?;
    let given = lake::environment(&lake.command);
    let name = request_name(&lake, &given, &request, stdin.as_deref());
    let file = lake.cwd.join(".lake/zan").join(RECORDS).join(&name);
    let key = full_key(
        &name,
        &lake::key(&lake, &given),
        &real_path(&lake, &request),
    );

    let mode = native::Mode::get();
    let ours = || native_answer(&lake, &given, &request, stdin.as_deref(), mode, entered);
    let recorded = || {
        let code = from_record(&file, &key)?;
        debug("from the record");
        Some(Ran::Done(code))
    };
    // The record is faster than a new answer of zan. With `on`, zan
    // computes its answer each time.
    if mode == native::Mode::Default
        && let Some(done) = recorded()
    {
        return Ok(done);
    }
    if mode.answers() {
        let begun = SystemTime::now();
        match ours() {
            (Ok(native::Answer { text, files }), took) => {
                let code = lake::write_stdout(text.as_bytes());
                if mode == native::Mode::Default && code == ExitCode::SUCCESS {
                    let answer = Answer {
                        stdout: text.as_bytes(),
                        files: Some(files),
                    };
                    let run = begun..SystemTime::now();
                    let at = Instant::now();
                    let result = record(&lake, &given, &request, &file, answer, &key, &run);
                    debug(&format!("{} ({:.1} ms)", outcome(result), ms(at.elapsed())));
                }
                debug(&format!("native: answered (zan {:.1} ms)", ms(took)));
                return Ok(Ran::Done(code));
            }
            (Err(why), took) => debug(&format!("native: declined: {why} (zan {:.1} ms)", ms(took))),
        }
    }
    // In `check` mode zan computes its answer before Lake runs, and Lake
    // always runs, also when the record is valid. With no mode, zan looked
    // at the record before.
    let checked = (mode == native::Mode::Check).then(ours);
    if checked.is_none()
        && mode != native::Mode::Default
        && let Some(done) = recorded()
    {
        return Ok(done);
    }

    let mut command = lake.command;
    command.args(args.iter().skip(1)).stdout(Stdio::piped());
    if stdin.is_some() {
        command.stdin(Stdio::piped());
    }
    // A source or configuration file that changes after this time can
    // change after Lake read it.
    let started = SystemTime::now();
    let output = output_of(&mut command, stdin.as_deref())?;
    if let Some((ours, took)) = &checked {
        native::compare(
            &lake.cwd,
            &name,
            ours,
            *took,
            &output.stdout,
            output.status,
            debug,
        );
    }
    let code = lake::write_stdout(&output.stdout);
    if code != ExitCode::SUCCESS {
        return Ok(Ran::Done(code));
    }
    if output.status.success() {
        let lake = Prepared { command, ..lake };
        let run = started..SystemTime::now();
        let answer = Answer {
            stdout: &output.stdout,
            files: None,
        };
        let result = record(&lake, &given, &request, &file, answer, &key, &run);
        debug(&outcome(result));
    }
    Ok(Ran::Done(exit(output.status)))
}

/// The header on stdin, if the request has one.
fn read_header(request: &Request) -> Result<Option<Vec<u8>>, Diagnostic> {
    if request.header != Header::Stdin {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .read_to_end(&mut bytes)
        .map_err(stdin_error)?;
    Ok(Some(bytes))
}

/// Run Lake with the header `stdin`, and wait for its output.
fn output_of(command: &mut Command, stdin: Option<&[u8]>) -> Result<Output, Diagnostic> {
    let mut child = command.spawn().map_err(|e| run_error(command, e))?;
    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        // Lake reads all of stdin first. An error means that Lake stopped
        // early, and its exit status tells why.
        let _ = pipe.write_all(bytes);
    }
    child.wait_with_output().map_err(|e| run_error(command, e))
}

/// With this variable set, the proxy tells on stderr if it recorded the
/// answer of Lake, and if not, why. Lake does not read it, so it is not
/// part of the key.
pub(crate) const DEBUG: &str = "ZAN_DEBUG_SETUP_FILE";

/// The native answer for `request` and the time that zan took for it.
/// When zan has an answer, tell the time of each part with `debug`, after
/// the time from `entered` (the start of [`run`]) to the start of the
/// native answer.
fn native_answer(
    lake: &Prepared,
    given: &BTreeMap<OsString, OsString>,
    request: &Request,
    stdin: Option<&[u8]>,
    mode: native::Mode,
    entered: Instant,
) -> (Result<native::Answer, native::Decline>, Duration) {
    let begun = Instant::now();
    let mut split = native::Split::new();
    let ours = native::answer(lake, given, request, stdin, mode, &mut split);
    let took = begun.elapsed();
    if ours.is_ok() {
        debug(&format!(
            "native: split: before {:.2}, {}",
            ms(begun - entered),
            split.text()
        ));
    }
    (ours, took)
}

/// `took` in milliseconds.
fn ms(took: Duration) -> f64 {
    took.as_secs_f64() * 1000.0
}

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

/// The text of the result of [`record`], for [`debug`].
fn outcome(result: Result<(), Skip>) -> Cow<'static, str> {
    match result {
        Ok(()) => "recorded".into(),
        Err(reason) => format!("not recorded: {}", reason.text()).into(),
    }
}

/// An answer to record.
struct Answer<'a> {
    /// The bytes of the answer.
    stdout: &'a [u8],
    /// The files that the answer of zan depends on. `None` for an answer
    /// of Lake: zan then finds them (see [`answer_files`]).
    files: Option<Vec<PathBuf>>,
}

/// Record the answer `answer` of Lake or of zan in `file`, if zan can know
/// all its inputs. `key` is the key before Lake ran, and `run` is the time
/// from the start to the end of Lake.
///
/// zan does not record the answer if a source or configuration file
/// changed while Lake ran, or less than [`RACY`] before it started (its
/// mtime or its ctime): Lake can have read the file before the change.
fn record(
    lake: &Prepared,
    given: &BTreeMap<OsString, OsString>,
    request: &Request,
    file: &Path,
    answer: Answer<'_>,
    key: &str,
    run: &Range<SystemTime>,
) -> Result<(), Skip> {
    let (start, ended) = (run.start, run.end);
    let workspace = lake::packages(&lake.cwd);
    let configs = lake::inputs(lake, given, &workspace);
    let mut packages: Vec<&Path> = workspace.list.iter().map(PathBuf::as_path).collect();
    packages.sort();
    packages.dedup();
    let core = lake.dir.join("lib/lean");
    let Answer { stdout, files } = answer;
    let files = files.or_else(|| {
        let answer = serde_json::from_slice::<Value>(stdout).ok()?;
        answer_files(&answer, &packages, &core)
    });
    let Some(mut files) = files else {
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
    // The records of an older zan stay on the disk until zan removes them.
    // An older zan then runs Lake once and records the answer again.
    if let Some(records) = file.parent().and_then(Path::parent) {
        for old in OLD_RECORDS {
            zan_fs::clean_dir(records.join(old));
        }
    }
    lake::save(file, &bytes);
    Ok(())
}

/// Write the answer in the record `file` if its key is `key` and no file
/// that it depends on changed. Keep the new stats of the directories that
/// changed with no change to their artifacts. `None` if zan must run Lake.
fn from_record(file: &Path, key: &str) -> Option<ExitCode> {
    let open = fs::File::open(file).ok()?;
    let (head, opened) = Record::head(&open)?;
    let record = Record::new(&head, Rest::File(&open, opened), opened.size)?;
    if record.key()? != key.as_bytes() {
        return None;
    }
    let refresh = record.check(SystemTime::now())?;
    let code = record.copy_stdout(&mut io::stdout().lock())?;
    if !refresh.is_empty()
        && let Some(bytes) = record.refreshed(&refresh)
        && record.is_unchanged()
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
    /// The length of a stat in a record: seven numbers of 8 bytes.
    const LEN: usize = 7 * 8;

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

    /// Add the [`Stat::LEN`] bytes of the stat to `bytes`: the size, the
    /// device, the inode, the mtime and the ctime, each in seconds and
    /// nanoseconds.
    fn put(self, bytes: &mut Vec<u8>) {
        for number in [self.size, self.dev, self.ino] {
            bytes.extend_from_slice(&number.to_le_bytes());
        }
        for number in [self.mtime, self.mtime_nsec, self.ctime, self.ctime_nsec] {
            bytes.extend_from_slice(&number.to_le_bytes());
        }
    }

    /// The stat in `bytes`, which has [`Stat::LEN`] bytes.
    fn get(bytes: &[u8]) -> Option<Self> {
        let word = |n: usize| u64_at(bytes, 8 * n);
        let signed = |n: usize| word(n).map(|word| i64::from_le_bytes(word.to_le_bytes()));
        Some(Self {
            size: word(0)?,
            dev: word(1)?,
            ino: word(2)?,
            mtime: signed(3)?,
            mtime_nsec: signed(4)?,
            ctime: signed(5)?,
            ctime_nsec: signed(6)?,
        })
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

/// Check the unit `slot` of a record, with the path `path`: a file, or a
/// directory and its artifacts, which `artifacts` checks. zan can keep a
/// new stat of the directory when the directory changed and its artifacts
/// did not, and the change was [`RACY`] or more before `now`.
fn check_unit(
    slot: &Slot,
    path: &Path,
    hash: Option<&[u8; HASH_LEN]>,
    artifacts: impl FnOnce() -> bool,
    now: SystemTime,
) -> Seen {
    if slot.kind == kind::RACY_FILE {
        return hash.map_or(Seen::Change, |hash| check_racy(path, slot.stat, hash, now));
    }
    // The stat of the directory comes first, as in the record.
    let stat = Stat::of(path);
    if stat == slot.stat && slot.kind != kind::RECENT_DIR {
        return Seen::Same;
    }
    if slot.kind == kind::FILE || !artifacts() {
        return Seen::Change;
    }
    match stat {
        Some(stat) if !stat.is_recent(now) => Seen::NewDir(stat),
        _ => Seen::Same,
    }
}

/// Check the racy file `path` with the stat `recorded` and the hash
/// `hash` of its bytes: the stat, and then the hash, because a change in
/// the same clock tick as the record can keep the stat. zan reads the file
/// after the first stat, so a change between the two gives another hash or
/// another stat.
fn check_racy(path: &Path, recorded: Option<Stat>, hash: &[u8; HASH_LEN], now: SystemTime) -> Seen {
    if Stat::of(path) != recorded {
        return Seen::Change;
    }
    match hashed(path) {
        Some((stat, bytes)) if Some(stat) == recorded && bytes == *hash => {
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

/// The sections of a record, in their order in the file.
mod section {
    /// The key of the record.
    pub(super) const KEY: usize = 0;
    /// The units: a [`Slot`](super::Slot) for each file that zan stats on
    /// its own, and for each directory.
    pub(super) const UNITS: usize = 1;
    /// The hashes of the racy files.
    pub(super) const HASHES: usize = 2;
    /// The table of the directories: for each one, the start and the
    /// length of its path in [`NAMES`], as two 4-byte numbers.
    pub(super) const DIRS: usize = 3;
    /// The paths of the directories and the names of the files.
    pub(super) const NAMES: usize = 4;
    /// A [`Slot`](super::Slot) for each artifact, after the directories.
    pub(super) const ARTIFACTS: usize = 5;
    /// The names of the artifacts.
    pub(super) const ARTIFACT_NAMES: usize = 6;
    /// The answer of Lake.
    pub(super) const STDOUT: usize = 7;
    /// The number of sections.
    pub(super) const COUNT: usize = 8;
}

/// The length of the header of a record: [`MAGIC`], the version, 4 zero
/// bytes, the length of the file, and the start and the length of each
/// section. All numbers are little-endian.
const HEADER: usize = MAGIC.len() + 4 + 4 + 8 + 16 * section::COUNT;

/// The length of a [`Slot`] in a record.
const SLOT: usize = 24 + Stat::LEN;

/// An entry of a record as it is in the file. A unit is a file that zan
/// stats on its own, or a directory with its artifacts. An artifact is in
/// the directory of its unit.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Slot {
    kind: u8,
    stat: Option<Stat>,
    /// The number of the directory in the table of directories.
    dir: usize,
    /// The name in [`NAMES`](section::NAMES), or for an artifact in
    /// [`ARTIFACT_NAMES`](section::ARTIFACT_NAMES). The path is the
    /// directory, a `/` and the name. A directory has no name.
    name: Range<usize>,
    /// For a directory, its first artifact. For a racy file, the number of
    /// its hash.
    first: usize,
    /// For a directory, the number of its artifacts.
    count: usize,
}

impl Slot {
    /// Add the [`SLOT`] bytes of the slot to `bytes`: the kind, 1 if the
    /// file exists, two zero bytes, five 4-byte numbers (the directory, the
    /// start and the length of the name, `first` and `count`), and the
    /// stat, all zero for a file that does not exist. `None` if a number
    /// is too large.
    fn put(&self, bytes: &mut Vec<u8>) -> Option<()> {
        let before = bytes.len();
        bytes.extend_from_slice(&[self.kind, u8::from(self.stat.is_some()), 0, 0]);
        for number in [
            self.dir,
            self.name.start,
            self.name.len(),
            self.first,
            self.count,
        ] {
            bytes.extend_from_slice(&u32::try_from(number).ok()?.to_le_bytes());
        }
        match self.stat {
            Some(stat) => stat.put(bytes),
            None => bytes.extend_from_slice(&[0; Stat::LEN]),
        }
        debug_assert_eq!(bytes.len(), before + SLOT);
        Some(())
    }

    /// The slot in `bytes`, which has [`SLOT`] bytes. `None` if they are not
    /// a slot.
    fn get(bytes: &[u8]) -> Option<Self> {
        let &[kind, exists, 0, 0] = bytes.get(..4)? else {
            return None;
        };
        let stat_bytes = bytes.get(24..SLOT)?;
        let stat = match exists {
            0 if stat_bytes.iter().all(|&byte| byte == 0) => None,
            1 => Some(Stat::get(stat_bytes)?),
            _ => return None,
        };
        let number = |n: usize| index_at(bytes, 4 + 4 * n);
        let name_at = number(1)?;
        Some(Self {
            kind,
            stat,
            dir: number(0)?,
            name: name_at..name_at.checked_add(number(2)?)?,
            first: number(3)?,
            count: number(4)?,
        })
    }

    /// `true` if a unit of this kind can have this stat. A racy file and a
    /// directory exist, and a recent directory has no stat.
    fn is_valid_unit(&self) -> bool {
        match self.kind {
            kind::FILE => self.first == 0 && self.count == 0,
            kind::RACY_FILE => self.stat.is_some() && self.count == 0,
            kind::DIR | kind::RECENT_DIR => {
                self.stat.is_some() == (self.kind == kind::DIR)
                    && self.name.is_empty()
                    && self.count > 0
            }
            _ => false,
        }
    }

    /// `true` for a directory or a recent directory.
    fn is_dir(&self) -> bool {
        self.kind == kind::DIR || self.kind == kind::RECENT_DIR
    }
}

/// The 4-byte number at `at` in `bytes`.
fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    let word = bytes.get(at..at.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_le_bytes(word))
}

/// The 4-byte number at `at` in `bytes`, as an index.
fn index_at(bytes: &[u8], at: usize) -> Option<usize> {
    usize::try_from(u32_at(bytes, at)?).ok()
}

/// The 8-byte number at `at` in `bytes`.
fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    let word = bytes.get(at..at.checked_add(8)?)?.try_into().ok()?;
    Some(u64::from_le_bytes(word))
}

/// Make `path` the directory `dir`, and for a file a `/` and its `name`.
fn join(path: &mut Vec<u8>, dir: &[u8], name: Option<&[u8]>) {
    path.clear();
    path.extend_from_slice(dir);
    if let Some(name) = name {
        path.push(b'/');
        path.extend_from_slice(name);
    }
}

/// The sections of a record whose [`HEADER`] is `header`, and whose file
/// has `len` bytes. `None` if the header is not one of a record that zan
/// writes: another magic or version, another length of the file, or
/// sections that do not follow each other to the end of the file.
fn sections(header: &[u8], len: u64) -> Option<[Range<usize>; section::COUNT]> {
    if header.get(..MAGIC.len())? != MAGIC
        || u32_at(header, MAGIC.len())? != VERSION
        || u32_at(header, MAGIC.len() + 4)? != 0
        || u64_at(header, MAGIC.len() + 8)? != len
    {
        return None;
    }
    let mut at = u64::try_from(HEADER).ok()?;
    let mut sections: [Range<usize>; section::COUNT] = Default::default();
    for (n, range) in sections.iter_mut().enumerate() {
        let start = u64_at(header, MAGIC.len() + 16 + 16 * n)?;
        let size = u64_at(header, MAGIC.len() + 24 + 16 * n)?;
        if start != at {
            return None;
        }
        at = start.checked_add(size)?;
        *range = usize::try_from(start).ok()?..usize::try_from(at).ok()?;
    }
    let sizes = [
        (section::UNITS, SLOT),
        (section::HASHES, HASH_LEN),
        (section::DIRS, 8),
        (section::ARTIFACTS, SLOT),
    ];
    (at == len
        && sizes
            .iter()
            .all(|&(n, size)| sections[n].len().is_multiple_of(size)))
    .then_some(sections)
}

/// Where zan reads the sections of a record that are not in its head.
#[derive(Debug, Clone, Copy)]
enum Rest<'a> {
    /// All bytes of the record.
    #[cfg(test)]
    Bytes(&'a [u8]),
    /// The file of the record, and its stat when zan opened it.
    File(&'a fs::File, Stat),
}

/// Make the pipe `out` large enough for `len` bytes, if it is a pipe and it
/// is smaller, and give its size. A user that is not root can only ask for
/// up to `/proc/sys/fs/pipe-max-size`, 1 MiB by default, so zan then asks
/// for 1 MiB. When the system says no, the size does not change. `None` if
/// `out` is not a pipe.
#[cfg(target_os = "linux")]
fn grow_pipe(out: impl AsFd, len: usize) -> Option<usize> {
    const DEFAULT_MAX: usize = 1 << 20;
    let size = rustix::pipe::fcntl_getpipe_size(&out).ok()?;
    if size < len && rustix::pipe::fcntl_setpipe_size(&out, len).is_err() && size < DEFAULT_MAX {
        let _ = rustix::pipe::fcntl_setpipe_size(&out, len.min(DEFAULT_MAX));
    }
    rustix::pipe::fcntl_getpipe_size(&out).ok()
}

#[cfg(not(target_os = "linux"))]
fn grow_pipe(_out: impl AsFd, _len: usize) -> Option<usize> {
    None
}

/// Move the bytes `range` of `file` to the pipe `out` with `splice`, and
/// give the number of bytes it moved. It stops early at the end of the
/// file and on an error: at 0 if `out` is not a pipe, and later if the
/// reader closed the pipe.
#[cfg(target_os = "linux")]
fn splice(file: &fs::File, range: Range<usize>, out: impl AsFd) -> usize {
    use rustix::io::Errno;
    use rustix::pipe::SpliceFlags;
    let Ok(mut offset) = u64::try_from(range.start) else {
        return 0;
    };
    let mut moved = 0;
    while moved < range.len() {
        match rustix::pipe::splice(
            file,
            Some(&mut offset),
            &out,
            None,
            range.len() - moved,
            SpliceFlags::empty(),
        ) {
            Ok(0) => break,
            Ok(count) => moved += count,
            Err(Errno::INTR) => {}
            Err(_) => break,
        }
    }
    moved
}

#[cfg(not(target_os = "linux"))]
fn splice(_file: &fs::File, _range: Range<usize>, _out: impl AsFd) -> usize {
    0
}

/// A recorded answer. On disk, it is a [`HEADER`] and the sections in
/// [`section`]. For an answer from the record, zan reads only the head: the
/// header and the sections before the artifacts. It reads the artifacts
/// only when a directory changed, and the answer at the end.
#[derive(Debug)]
struct Record<'a> {
    /// The bytes from the start of the file to the end of the names.
    head: &'a [u8],
    sections: [Range<usize>; section::COUNT],
    rest: Rest<'a>,
    /// The artifacts and their names, when zan has read them.
    artifacts: OnceLock<Option<Cow<'a, [u8]>>>,
}

impl<'a> Record<'a> {
    /// The record in all its `bytes`, as in a file. `None` if it is not a
    /// whole record.
    #[cfg(test)]
    fn parse(bytes: &'a [u8]) -> Option<Self> {
        Self::new(bytes, Rest::Bytes(bytes), u64::try_from(bytes.len()).ok()?)
    }

    /// Read the head of the record in `file`: the bytes up to the end of
    /// the names, and the stat of the file before zan read them. `None` if
    /// zan cannot read it or it is not the head of a record.
    fn head(file: &fs::File) -> Option<(Vec<u8>, Stat)> {
        let opened = Stat::from_meta(&file.metadata().ok()?);
        let mut header = [0; HEADER];
        file.read_exact_at(&mut header, 0).ok()?;
        let sections = sections(&header, opened.size)?;
        let mut head = vec![0; sections[section::NAMES].end];
        file.read_exact_at(&mut head, 0).ok()?;
        Some((head, opened))
    }

    /// The record with the head `head` and the other sections in `rest`, in
    /// a file of `len` bytes. zan checks each number in the head here, so
    /// that a damaged record is a miss: the header, each directory and each
    /// unit.
    fn new(head: &'a [u8], rest: Rest<'a>, len: u64) -> Option<Self> {
        let sections = sections(head.get(..HEADER)?, len)?;
        let head = head.get(..sections[section::NAMES].end)?;
        let record = Self {
            head,
            sections,
            rest,
            artifacts: OnceLock::new(),
        };
        let names = record.section(section::NAMES)?.len();
        for n in 0..record.dir_count() {
            let dir = record.dir(n)?;
            if !dir.is_empty() && !dir.starts_with(b"/") {
                return None;
            }
        }
        let hashes = record.section(section::HASHES)?.len() / HASH_LEN;
        let artifacts = record.sections[section::ARTIFACTS].len() / SLOT;
        for n in 0..record.unit_count() {
            let slot = record.unit(n)?;
            let valid = slot.is_valid_unit()
                && slot.dir < record.dir_count()
                && slot.name.end <= names
                && match slot.kind {
                    kind::RACY_FILE => slot.first < hashes,
                    kind::FILE => true,
                    _ => {
                        !record.dir(slot.dir)?.is_empty()
                            && slot.first.checked_add(slot.count)? <= artifacts
                    }
                };
            if !valid {
                return None;
            }
        }
        Some(record)
    }

    /// The bytes of the section `n` in the head.
    fn section(&self, n: usize) -> Option<&'a [u8]> {
        self.head.get(self.sections[n].clone())
    }

    /// The key of the record.
    fn key(&self) -> Option<&'a [u8]> {
        self.section(section::KEY)
    }

    /// The number of units.
    fn unit_count(&self) -> usize {
        self.sections[section::UNITS].len() / SLOT
    }

    /// The unit `n`.
    fn unit(&self, n: usize) -> Option<Slot> {
        let units = self.section(section::UNITS)?;
        Slot::get(units.get(n.checked_mul(SLOT)?..)?)
    }

    /// The number of directories.
    fn dir_count(&self) -> usize {
        self.sections[section::DIRS].len() / 8
    }

    /// The path of the directory `n`.
    fn dir(&self, n: usize) -> Option<&'a [u8]> {
        let dirs = self.section(section::DIRS)?;
        let start = index_at(dirs, n.checked_mul(8)?)?;
        let len = index_at(dirs, n.checked_mul(8)?.checked_add(4)?)?;
        self.section(section::NAMES)?
            .get(start..start.checked_add(len)?)
    }

    /// The hash `n` of a racy file.
    fn hash(&self, n: usize) -> Option<&'a [u8; HASH_LEN]> {
        let hashes = self.section(section::HASHES)?;
        hashes
            .get(n.checked_mul(HASH_LEN)?..)?
            .first_chunk::<HASH_LEN>()
    }

    /// The path of the unit `slot`, in `path`.
    fn unit_path(&self, slot: &Slot, path: &mut Vec<u8>) -> Option<()> {
        let dir = self.dir(slot.dir)?;
        if slot.is_dir() {
            join(path, dir, None);
        } else {
            let name = self.section(section::NAMES)?.get(slot.name.clone())?;
            join(path, dir, Some(name));
        }
        Some(())
    }

    /// The bytes `range` of the file.
    fn read(&self, range: Range<usize>) -> Option<Cow<'a, [u8]>> {
        match self.rest {
            #[cfg(test)]
            Rest::Bytes(bytes) => bytes.get(range).map(Cow::Borrowed),
            Rest::File(file, _) => {
                let mut bytes = vec![0; range.len()];
                file.read_exact_at(&mut bytes, u64::try_from(range.start).ok()?)
                    .ok()?;
                Some(Cow::Owned(bytes))
            }
        }
    }

    /// The answer of Lake.
    fn stdout(&self) -> Option<Cow<'a, [u8]>> {
        self.read(self.sections[section::STDOUT].clone())
    }

    /// The file of the record, with the bytes that are not in the head.
    #[cfg_attr(
        not(test),
        allow(
            clippy::unnecessary_wraps,
            reason = "a record in the tests can have no file"
        )
    )]
    fn file(&self) -> Option<&'a fs::File> {
        match self.rest {
            #[cfg(test)]
            Rest::Bytes(_) => None,
            Rest::File(file, _) => Some(file),
        }
    }

    /// `true` if the file of the record has the same size, times and inode
    /// as when zan opened it, so that zan read all of it before a change.
    /// A file that another program renamed over or removed has no link and
    /// a new ctime, but it keeps its bytes. So zan does not compare the
    /// ctime of such a file. A change in place in the same tick of the
    /// clock as the last change of the record gives the same stat, and zan
    /// does not see it.
    fn is_unchanged(&self) -> bool {
        match self.rest {
            #[cfg(test)]
            Rest::Bytes(_) => true,
            Rest::File(file, opened) => file.metadata().is_ok_and(|meta| {
                let mut now = Stat::from_meta(&meta);
                if meta.nlink() == 0 {
                    now.ctime = opened.ctime;
                    now.ctime_nsec = opened.ctime_nsec;
                }
                now == opened
            }),
        }
    }

    /// Write the answer of Lake to `out`, which is stdout outside the
    /// tests. The answer must be the one in the record that zan checked, in
    /// full, or zan must give exit code 1 or a miss.
    ///
    /// A pipe that is smaller than the answer is made larger first, so that
    /// zan can write all of the answer while the reader reads it in parts.
    /// On Linux, `splice` then moves the bytes from the file to the pipe,
    /// with no copy in zan, up to the last bytes that fill the pipe. zan
    /// reads and writes these last bytes, and all of the answer to a small
    /// pipe, to another file or on another system.
    ///
    /// `splice` puts the pages of the file in the pipe, not a copy of the
    /// bytes, so a change of the file in place before the reader reads them
    /// shows to the reader. zan never changes a record in place: it writes
    /// a new file and renames it. Against another program, the last write
    /// fills all of the pipe, so it ends only when the reader has read all
    /// the pages before it. Then zan compares the stat of the file again,
    /// and a change is exit code 1.
    fn copy_stdout<W: io::Write + AsFd>(&self, out: &mut W) -> Option<ExitCode> {
        let range = self.sections[section::STDOUT].clone();
        let moved = match (self.file(), grow_pipe(&*out, range.len())) {
            (Some(file), Some(size)) if size < range.len() => {
                splice(file, range.start..range.end - size, &*out)
            }
            _ => 0,
        };
        self.write_rest(out, moved)
    }

    /// Write the answer of Lake to `out` from the byte `moved` on. Before
    /// the write, zan compares the stat of the file with the stat when it
    /// opened it. `None` if zan wrote nothing and cannot read the answer or
    /// the file changed, so Lake can still run. After the first byte, zan
    /// cannot give the request to Lake, so an answer that zan cannot write
    /// in full is exit code 1. After `splice` moved bytes, zan compares the
    /// stat again after the write, and a change is exit code 1.
    fn write_rest(&self, out: &mut impl io::Write, moved: usize) -> Option<ExitCode> {
        let range = self.sections[section::STDOUT].clone();
        let failed = (moved > 0).then_some(ExitCode::FAILURE);
        let Some(rest) = self.read(range.start + moved..range.end) else {
            return failed;
        };
        if !self.is_unchanged() {
            return failed;
        }
        if out.write_all(&rest).and_then(|()| out.flush()).is_err()
            || (moved > 0 && !self.is_unchanged())
        {
            return Some(ExitCode::FAILURE);
        }
        Some(ExitCode::SUCCESS)
    }

    /// The artifacts of the directory `unit`, each with its path. zan reads
    /// the artifacts of all directories the first time, from any thread.
    /// `None` if they are damaged.
    fn artifacts(&self, unit: &Slot) -> Option<Vec<(Slot, Vec<u8>)>> {
        let bytes = self
            .artifacts
            .get_or_init(|| {
                self.read(
                    self.sections[section::ARTIFACTS].start
                        ..self.sections[section::ARTIFACT_NAMES].end,
                )
            })
            .as_deref()?;
        let (slots, names) = bytes.split_at_checked(self.sections[section::ARTIFACTS].len())?;
        let dir = self.dir(unit.dir)?;
        let mut list = Vec::with_capacity(unit.count);
        for n in unit.first..unit.first.checked_add(unit.count)? {
            let slot = Slot::get(slots.get(n.checked_mul(SLOT)?..)?)?;
            let name = names.get(slot.name.clone())?;
            if slot.kind != kind::ARTIFACT
                || slot.dir != unit.dir
                || slot.first != 0
                || slot.count != 0
                || name.is_empty()
            {
                return None;
            }
            let mut path = Vec::new();
            join(&mut path, dir, Some(name));
            list.push((slot, path));
        }
        Some(list)
    }

    /// `true` if no artifact of the directory `unit` changed.
    fn artifacts_are_same(&self, unit: &Slot) -> bool {
        self.artifacts(unit).is_some_and(|artifacts| {
            artifacts
                .iter()
                .all(|(slot, path)| Stat::of(Path::new(OsStr::from_bytes(path))) == slot.stat)
        })
    }

    /// Check all units at the time `now`. `None` if a file changed. Else
    /// the changes that zan can keep, each with the number of its unit.
    fn check(&self, now: SystemTime) -> Option<Vec<(usize, Update)>> {
        let count = self.unit_count();
        let run = |units: Range<usize>| {
            let mut refresh = Vec::new();
            let mut path = Vec::new();
            for n in units {
                let slot = self.unit(n)?;
                self.unit_path(&slot, &mut path)?;
                let hash = (slot.kind == kind::RACY_FILE)
                    .then(|| self.hash(slot.first))
                    .flatten();
                let seen = check_unit(
                    &slot,
                    Path::new(OsStr::from_bytes(&path)),
                    hash,
                    || self.artifacts_are_same(&slot),
                    now,
                );
                match seen {
                    Seen::Change => return None,
                    Seen::Same => {}
                    Seen::NewDir(stat) => refresh.push((n, Update::Dir(stat))),
                    Seen::Settled => refresh.push((n, Update::Settled)),
                }
            }
            Some(refresh)
        };
        let threads = if count < PARALLEL_FROM {
            1
        } else {
            std::thread::available_parallelism().map_or(4, |n| n.get().min(THREADS))
        };
        if threads == 1 {
            return run(0..count);
        }
        let size = count.div_ceil(threads);
        std::thread::scope(|scope| {
            let parts: Vec<_> = (0..count)
                .step_by(size)
                .map(|start| scope.spawn(move || run(start..count.min(start + size))))
                .collect();
            let mut refresh = Vec::new();
            for part in parts {
                refresh.extend(part.join().ok().flatten()?);
            }
            Some(refresh)
        })
    }

    /// The entries of the record, in the order of [`entries`]: each unit,
    /// and after a directory its artifacts. The changes `refresh` from
    /// [`Record::check`] are in the units.
    fn entries(&self, refresh: &[(usize, Update)]) -> Option<Vec<Entry<PathBuf>>> {
        let mut refresh = refresh.to_vec();
        refresh.sort_by_key(|&(n, _)| n);
        let mut updates = refresh.iter().peekable();
        let mut list = Vec::new();
        let mut path = Vec::new();
        for n in 0..self.unit_count() {
            let slot = self.unit(n)?;
            self.unit_path(&slot, &mut path)?;
            let mut entry = Entry {
                kind: slot.kind,
                stat: slot.stat,
                hash: match slot.kind {
                    kind::RACY_FILE => Some(*self.hash(slot.first)?),
                    _ => None,
                },
                path: PathBuf::from(OsStr::from_bytes(&path)),
            };
            while let Some(&&(at, update)) = updates.peek()
                && at == n
            {
                updates.next();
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
            list.push(entry);
            if slot.is_dir() {
                for (artifact, path) in self.artifacts(&slot)? {
                    list.push(Entry {
                        kind: kind::ARTIFACT,
                        stat: artifact.stat,
                        hash: None,
                        path: PathBuf::from(OsString::from_vec(path)),
                    });
                }
            }
        }
        Some(list)
    }

    /// The bytes of the record with the changes `refresh` from
    /// [`Record::check`]. `None` if it cannot be written.
    fn refreshed(&self, refresh: &[(usize, Update)]) -> Option<Vec<u8>> {
        let entries = self.entries(refresh)?;
        Self::to_bytes(self.key()?, &self.stdout()?, &entries)
    }

    /// The bytes of a record with the key `key`, the answer `stdout` and
    /// the entries `entries`, in the order of [`entries`]: an artifact
    /// comes after its directory or after another artifact of it. `None`
    /// if an entry cannot be written: a path that is not absolute, an
    /// artifact that is not in the directory before it, a directory with no
    /// artifacts, a stat that does not fit the kind, a racy file with no
    /// hash, or a section of 4 GiB or more.
    fn to_bytes<P: AsRef<Path>>(
        key: &[u8],
        stdout: &[u8],
        entries: &[Entry<P>],
    ) -> Option<Vec<u8>> {
        let mut writer = Writer::default();
        // The directory whose artifacts come now, and its path.
        let mut open: Option<(Slot, &[u8])> = None;
        for entry in entries {
            let path = entry.path.as_ref().as_os_str().as_bytes();
            if entry.kind == kind::ARTIFACT {
                let (unit, dir) = open.as_mut()?;
                let name = path.strip_prefix(*dir)?.strip_prefix(b"/")?;
                if name.is_empty() {
                    return None;
                }
                let start = writer.artifact_names.len();
                writer.artifact_names.extend_from_slice(name);
                let slot = Slot {
                    kind: kind::ARTIFACT,
                    stat: entry.stat,
                    dir: unit.dir,
                    name: start..start + name.len(),
                    first: 0,
                    count: 0,
                };
                slot.put(&mut writer.artifacts)?;
                unit.count += 1;
                continue;
            }
            if let Some((unit, _)) = open.take() {
                writer.unit(&unit)?;
            }
            if !path.starts_with(b"/") {
                return None;
            }
            let mut slot = Slot {
                kind: entry.kind,
                stat: entry.stat,
                dir: 0,
                name: 0..0,
                first: 0,
                count: 0,
            };
            if slot.is_dir() {
                slot.dir = writer.dir(path)?;
                slot.first = writer.artifacts.len() / SLOT;
                open = Some((slot, path));
                continue;
            }
            let at = path.iter().rposition(|&byte| byte == b'/')?;
            slot.dir = writer.dir(&path[..at])?;
            let start = writer.names.len();
            writer.names.extend_from_slice(&path[at + 1..]);
            slot.name = start..writer.names.len();
            if slot.kind == kind::RACY_FILE {
                slot.first = writer.hashes.len() / HASH_LEN;
                writer.hashes.extend_from_slice(&entry.hash?);
            }
            writer.unit(&slot)?;
        }
        if let Some((unit, _)) = open {
            writer.unit(&unit)?;
        }
        writer.bytes(key, stdout)
    }
}

/// The sections of a record while zan writes it.
#[derive(Debug, Default)]
struct Writer<'p> {
    units: Vec<u8>,
    hashes: Vec<u8>,
    dirs: Vec<u8>,
    names: Vec<u8>,
    artifacts: Vec<u8>,
    artifact_names: Vec<u8>,
    /// The number of each directory in the table.
    numbers: HashMap<&'p [u8], usize>,
}

impl<'p> Writer<'p> {
    /// The number of the directory `dir`, which zan adds to the table the
    /// first time.
    fn dir(&mut self, dir: &'p [u8]) -> Option<usize> {
        if let Some(&n) = self.numbers.get(dir) {
            return Some(n);
        }
        let n = self.numbers.len();
        for number in [self.names.len(), dir.len()] {
            self.dirs
                .extend_from_slice(&u32::try_from(number).ok()?.to_le_bytes());
        }
        self.names.extend_from_slice(dir);
        self.numbers.insert(dir, n);
        Some(n)
    }

    /// Add the unit `slot`. `None` if it is not a valid unit.
    fn unit(&mut self, slot: &Slot) -> Option<()> {
        slot.is_valid_unit().then_some(())?;
        slot.put(&mut self.units)
    }

    /// The bytes of the record with the key `key` and the answer `stdout`.
    fn bytes(&self, key: &[u8], stdout: &[u8]) -> Option<Vec<u8>> {
        let parts: [&[u8]; section::COUNT] = [
            key,
            &self.units,
            &self.hashes,
            &self.dirs,
            &self.names,
            &self.artifacts,
            &self.artifact_names,
            stdout,
        ];
        let len = HEADER + parts.iter().map(|part| part.len()).sum::<usize>();
        // The numbers in a slot have 4 bytes.
        if parts[1..section::STDOUT]
            .iter()
            .any(|part| u32::try_from(part.len()).is_err())
        {
            return None;
        }
        let mut bytes = Vec::with_capacity(len);
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&VERSION.to_le_bytes());
        bytes.extend_from_slice(&[0; 4]);
        bytes.extend_from_slice(&u64::try_from(len).ok()?.to_le_bytes());
        let mut at = HEADER;
        for part in parts {
            for number in [at, part.len()] {
                bytes.extend_from_slice(&u64::try_from(number).ok()?.to_le_bytes());
            }
            at += part.len();
        }
        for part in parts {
            bytes.extend_from_slice(part);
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
        assert_eq!(record.key(), Some(&b"k"[..]));
        assert_eq!(record.stdout().as_deref(), Some(&stdout[..]));
        assert_eq!(record.entries(&[]).unwrap(), entries);
        assert_eq!(
            record.unit_count(),
            6,
            "a directory and its artifacts are one unit"
        );
        // The head ends with the names: the artifacts and the answer come
        // after it.
        let names = record.sections[section::NAMES].end;
        assert_eq!(record.head.len(), names);
        assert_eq!(record.sections[section::ARTIFACTS].start, names);
        assert_eq!(record.sections[section::STDOUT].end, bytes.len());
        // Each directory once in the table: `/a`, `/l`, `/m` and `` for
        // `/x`.
        assert_eq!(record.dir_count(), 4);
        let none = Record::to_bytes::<PathBuf>(b"k", b"", &[]).unwrap();
        assert_eq!(Record::parse(&none).unwrap().entries(&[]).unwrap(), []);
        let mut no_hash = entries.clone();
        no_hash[7].hash = None;
        assert_eq!(Record::to_bytes(b"k", b"", &no_hash), None);
        // Entries that a record cannot have.
        let cases: [(usize, u8, Option<Stat>, &str); 6] = [
            (0, kind::FILE, None, "a/b.lean"),
            (3, kind::ARTIFACT, None, "/m/b.olean"),
            (3, kind::ARTIFACT, None, "/l"),
            (2, kind::DIR, None, "/l"),
            (5, kind::RECENT_DIR, entries[0].stat, "/m"),
            (0, b'x', None, "/a/b.lean"),
        ];
        for (at, kind, stat, path) in cases {
            let mut wrong = entries.clone();
            wrong[at] = Entry {
                kind,
                stat,
                hash: None,
                path: PathBuf::from(path),
            };
            assert_eq!(Record::to_bytes(b"k", b"", &wrong), None, "{path}");
        }
        let mut lone = entries.clone();
        lone.remove(6);
        assert_eq!(
            Record::to_bytes(b"k", b"", &lone),
            None,
            "a directory with no artifacts"
        );
    }

    /// Set the length of the file in the header of the record `bytes` to
    /// its length.
    fn set_len(bytes: &mut [u8]) {
        let len = u64::try_from(bytes.len()).unwrap().to_le_bytes();
        bytes[MAGIC.len() + 8..MAGIC.len() + 16].copy_from_slice(&len);
    }

    /// Check the damaged record `damaged`. It must be a miss, or have the
    /// entries `entries` of the record before the damage. Only the stat of
    /// a directory can be other: zan then compared the artifacts.
    fn check_damaged(damaged: &[u8], entries: &[Entry<PathBuf>], at: SystemTime, what: &str) {
        let Some(record) = Record::parse(damaged) else {
            return;
        };
        let Some(refresh) = record.check(at) else {
            return;
        };
        let without_dirs = |entries: &[Entry<PathBuf>]| -> Vec<Entry<PathBuf>> {
            entries
                .iter()
                .map(|entry| {
                    let mut entry = entry.clone();
                    if entry.kind == kind::RECENT_DIR {
                        entry.kind = kind::DIR;
                    }
                    if entry.kind == kind::DIR {
                        entry.stat = None;
                    }
                    entry
                })
                .collect()
        };
        let damaged = record.entries(&refresh).unwrap();
        assert_eq!(without_dirs(&damaged), without_dirs(entries), "{what}");
    }

    /// The record is cut after zan read its head: at the end of the file,
    /// in the answer, and before the answer. zan sees that the file changed
    /// before it writes the first byte, so a cut is a miss.
    #[test]
    fn an_answer_that_zan_cannot_write_in_full() {
        let now = SystemTime::now();
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (lib, files) = build(&root);
        backdate(&lib);
        let bytes = record_of(&root, &files, now);
        let stdout = Record::parse(&bytes).unwrap().sections[section::STDOUT].clone();
        assert_eq!(&bytes[stdout.clone()], b"{}\n");
        let file = root.join("record");
        let out = root.join("out");
        let all = (Some(ExitCode::SUCCESS), &b"{}\n"[..]);
        let nothing = (None, &b""[..]);
        for (end, to_file, to_pipe) in [
            (stdout.end, all, all),
            (stdout.start + 1, nothing, nothing),
            (stdout.start, nothing, nothing),
        ] {
            let code = with_record(&file, &bytes, end, |record| {
                record.copy_stdout(&mut fs::File::create(&out).unwrap())
            });
            assert_eq!((code, &fs::read(&out).unwrap()[..]), to_file, "file {end}");

            let (mut reader, mut writer) = io::pipe().unwrap();
            let code = with_record(&file, &bytes, end, |record| record.copy_stdout(&mut writer));
            drop(writer);
            let mut read = Vec::new();
            reader.read_to_end(&mut read).unwrap();
            assert_eq!((code, &read[..]), to_pipe, "pipe {end}");
        }
    }

    /// The same large answer to a pipe with a slow reader, a file, a
    /// socket and `/dev/null`.
    #[test]
    fn each_kind_of_stdout_gets_the_whole_answer() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (lib, files) = build(&root);
        backdate(&lib);
        let answer = large_answer();
        let bytes = record_with(&root, &files, &answer);
        let file = root.join("record");
        let hit = |out: &mut dyn FnMut(&Record<'_>) -> Option<ExitCode>| {
            with_record(&file, &bytes, bytes.len(), out)
        };

        let (reader, mut writer) = io::pipe().unwrap();
        let read = read_slowly(reader);
        assert_eq!(
            hit(&mut |record| record.copy_stdout(&mut writer)),
            Some(ExitCode::SUCCESS)
        );
        drop(writer);
        assert!(read.join().unwrap() == answer, "pipe");

        let out = root.join("out");
        let code = hit(&mut |record| record.copy_stdout(&mut fs::File::create(&out).unwrap()));
        assert_eq!(code, Some(ExitCode::SUCCESS));
        assert!(fs::read(&out).unwrap() == answer, "file");

        let (reader, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let read = read_slowly(reader);
        assert_eq!(
            hit(&mut |record| record.copy_stdout(&mut writer)),
            Some(ExitCode::SUCCESS)
        );
        drop(writer);
        assert!(read.join().unwrap() == answer, "socket");

        let mut null = fs::OpenOptions::new()
            .write(true)
            .open("/dev/null")
            .unwrap();
        assert_eq!(
            hit(&mut |record| record.copy_stdout(&mut null)),
            Some(ExitCode::SUCCESS)
        );
    }

    /// A reader that closes the pipe, before the first byte or after a
    /// part of the answer, is exit code 1, as when zan writes the answer.
    #[test]
    fn a_reader_that_closes_the_pipe_early() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (lib, files) = build(&root);
        backdate(&lib);
        let bytes = record_with(&root, &files, &large_answer());
        let file = root.join("record");

        let (reader, mut writer) = io::pipe().unwrap();
        drop(reader);
        let code = with_record(&file, &bytes, bytes.len(), |record| {
            record.copy_stdout(&mut writer)
        });
        assert_eq!(code, Some(ExitCode::FAILURE));
        assert_eq!(lake_write_to(&mut writer, b"{}\n"), ExitCode::FAILURE);

        let (mut reader, mut writer) = io::pipe().unwrap();
        let read = std::thread::spawn(move || {
            let mut part = vec![0; 1024];
            reader.read_exact(&mut part).unwrap();
        });
        let code = with_record(&file, &bytes, bytes.len(), |record| {
            record.copy_stdout(&mut writer)
        });
        read.join().unwrap();
        // Root can make the pipe as large as the answer, and then zan can
        // write all of it before the reader closes the pipe.
        #[cfg(target_os = "linux")]
        if rustix::pipe::fcntl_getpipe_size(&writer).unwrap() >= bytes.len() {
            return;
        }
        assert_eq!(code, Some(ExitCode::FAILURE));
    }

    /// What `write` gives for `bytes` to `out`, as [`lake::write_stdout`]
    /// does to stdout.
    fn lake_write_to(out: &mut impl io::Write, bytes: &[u8]) -> ExitCode {
        match out.write_all(bytes).and_then(|()| out.flush()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        }
    }

    /// After `splice` moved a part, zan writes only the rest. If it cannot
    /// read the rest, the answer is exit code 1, and nothing is a miss.
    #[test]
    fn the_rest_after_a_short_splice() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (lib, files) = build(&root);
        backdate(&lib);
        let answer = large_answer();
        let bytes = record_with(&root, &files, &answer);
        let stdout = Record::parse(&bytes).unwrap().sections[section::STDOUT].clone();
        let file = root.join("record");
        for moved in [0, 1, 70_000, answer.len() - 1, answer.len()] {
            let mut out = Vec::new();
            let code = with_record(&file, &bytes, bytes.len(), |record| {
                record.write_rest(&mut out, moved)
            });
            assert_eq!(code, Some(ExitCode::SUCCESS), "{moved}");
            assert!(out == answer[moved..], "{moved}");
        }
        for (moved, code) in [(0, None), (1, Some(ExitCode::FAILURE))] {
            let mut out = Vec::new();
            let got = with_record(&file, &bytes, stdout.start + 2, |record| {
                record.write_rest(&mut out, moved)
            });
            assert_eq!((got, out.len()), (code, 0), "{moved}");
        }
    }

    /// A pipe that cannot be as large as the answer gets the largest size
    /// that a user can ask for by default.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_pipe_that_cannot_grow_to_the_answer() {
        let max: usize = fs::read_to_string("/proc/sys/fs/pipe-max-size")
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let (_reader, writer) = io::pipe().unwrap();
        // More than the kernel gives to root.
        let size = grow_pipe(&writer, 1 << 40).unwrap();
        assert_eq!(rustix::pipe::fcntl_getpipe_size(&writer).unwrap(), size);
        if max >= 1 << 20 {
            assert_eq!(size, 1 << 20);
        }
        let (_reader, writer) = io::pipe().unwrap();
        assert!(grow_pipe(&writer, 100_000).unwrap() >= 100_000);
        let file = tempfile::tempfile().unwrap();
        assert_eq!(grow_pipe(&file, 100_000), None);
    }

    /// Another program renames a new record over the record, cuts it or
    /// writes it again in place, while zan writes the answer. The answer
    /// is the one that zan checked, in full, or a miss or exit code 1. A
    /// file that has a new name keeps its bytes, so then the answer is in
    /// full.
    #[test]
    fn a_record_that_changes_while_zan_writes_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (lib, files) = build(&root);
        backdate(&lib);
        let file = root.join("record");
        for answer in [b"{}\n".to_vec(), large_answer()] {
            let ended = SystemTime::now();
            let bytes = record_at(&root, &files, &answer, ended);
            let other = record_at(&root, &files, &other_answer(&answer), ended);
            assert_eq!(bytes.len(), other.len());
            for what in ["rename", "cut", "rewrite", "rewrite same"] {
                let change = |file: &Path| match what {
                    "rename" => rename_over(file, &other),
                    "cut" => cut(file, bytes.len() - 1),
                    "rewrite" => rewrite(file, &other),
                    _ => rewrite(file, &bytes),
                };
                let in_full = what == "rename";
                let out = root.join("out");
                let code = with_change(&file, &bytes, change, |record| {
                    record.copy_stdout(&mut fs::File::create(&out).unwrap())
                });
                let read = fs::read(&out).unwrap();
                if in_full {
                    assert_eq!(code, Some(ExitCode::SUCCESS), "file {what}");
                    assert!(read == answer, "file {what}");
                } else {
                    assert_eq!((code, read.len()), (None, 0), "file {what}");
                }
            }
        }
    }

    /// The same with a reader that is slow, so that the pipe is full and
    /// the change comes in the middle of `splice`.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_record_that_changes_in_the_middle_of_the_splice() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (lib, files) = build(&root);
        backdate(&lib);
        let file = root.join("record");
        let answer = large_answer();
        let ended = SystemTime::now();
        let bytes = record_at(&root, &files, &answer, ended);
        let other = record_at(&root, &files, &other_answer(&answer), ended);
        for what in ["rename", "cut", "rewrite"] {
            let (mut reader, mut writer) = io::pipe().unwrap();
            let (changed, other_now, half) = (file.clone(), other.clone(), bytes.len() / 2);
            let read = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                let mut all = vec![0; 1024];
                reader.read_exact(&mut all).unwrap();
                match what {
                    "rename" => rename_over(&changed, &other_now),
                    "cut" => cut(&changed, half),
                    _ => rewrite(&changed, &other_now),
                }
                reader.read_to_end(&mut all).unwrap();
                all
            });
            let mut size = 0;
            let code = with_change(
                &file,
                &bytes,
                |_| {},
                |record| {
                    size = grow_pipe(&writer, answer.len()).unwrap();
                    record.copy_stdout(&mut writer)
                },
            );
            drop(writer);
            let read = read.join().unwrap();
            if what == "rename" {
                assert_eq!(code, Some(ExitCode::SUCCESS), "{what}");
            }
            if code == Some(ExitCode::SUCCESS) {
                assert!(read == answer, "{what}");
            }
            // Root can make the pipe as large as the answer, and then zan
            // writes all of it before the change.
            if size < answer.len() && what != "rename" {
                assert_eq!(code, Some(ExitCode::FAILURE), "{what}");
            }
        }
    }

    #[test]
    fn a_damaged_record_is_a_miss() {
        let now = SystemTime::now();
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (lib, files) = build(&root);
        backdate(&lib);
        let bytes = record_of(&root, &files, now);
        assert_eq!(kinds(&bytes), b"hfdaa");
        assert!(check_at(&bytes, now).is_some(), "a hit");
        let record = Record::parse(&bytes).unwrap();
        let entries = record.entries(&[]).unwrap();
        let sections = record.sections.clone();

        // Each cut record, and a longer one.
        for end in 0..bytes.len() {
            assert!(Record::parse(&bytes[..end]).is_none(), "{end}");
        }
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(Record::parse(&longer).is_none());
        // A record cut at the end of each section, also with the new length
        // of the file in the header.
        for range in &sections[..section::STDOUT] {
            let mut cut = bytes[..range.end].to_vec();
            assert!(Record::parse(&cut).is_none(), "{range:?}");
            set_len(&mut cut);
            assert!(Record::parse(&cut).is_none(), "{range:?}");
        }
        // The same in a file, which zan reads in two parts.
        let file = root.join("record");
        for end in sections.iter().map(|range| range.end).chain([HEADER - 1]) {
            fs::write(&file, &bytes[..end]).unwrap();
            let open = fs::File::open(&file).unwrap();
            let read = Record::head(&open).and_then(|(head, opened)| {
                Record::new(&head, Rest::File(&open, opened), opened.size)
                    .and_then(|record| Some(record.stdout()?.len()))
            });
            if end == bytes.len() {
                assert_eq!(read, Some(3), "the whole record");
            } else {
                assert_eq!(read, None, "{end}");
            }
        }

        // Each changed byte of the header.
        for at in 0..HEADER {
            for change in [0x01, 0x80, 0xff] {
                let mut damaged = bytes.clone();
                damaged[at] ^= change;
                assert!(Record::parse(&damaged).is_none(), "{at} {change}");
            }
        }
        // Each changed byte of the table of directories: a miss, or the
        // same directory in another place of the names.
        for at in sections[section::DIRS].clone() {
            for change in [0x01, 0x80, 0xff] {
                let mut damaged = bytes.clone();
                damaged[at] ^= change;
                check_damaged(&damaged, &entries, now, &format!("{at} {change}"));
            }
        }
        // Each changed byte of the head: none can panic, and none gives
        // other entries with a hit.
        for at in HEADER..sections[section::ARTIFACTS].start {
            for change in [0x01, 0x80, 0xff] {
                let mut damaged = bytes.clone();
                damaged[at] ^= change;
                check_damaged(&damaged, &entries, now, &format!("{at} {change}"));
            }
        }
        // zan reads the artifacts only when their directory changed. Then
        // each changed byte of them is a miss. A change in the answer is
        // not seen.
        fs::write(lib.join("B.olean"), "b").unwrap();
        backdate(&lib);
        assert!(
            check_at(&bytes, now).is_some(),
            "the artifacts are the same"
        );
        for at in sections[section::ARTIFACTS].start..sections[section::STDOUT].start {
            for change in [0x01, 0x80, 0xff] {
                let mut damaged = bytes.clone();
                damaged[at] ^= change;
                let seen = Record::parse(&damaged).and_then(|record| record.check(now));
                assert!(seen.is_none(), "{at} {change}");
            }
        }

        // The records of zan 0.0.4 and of zan 0.0.5 to 0.0.8.
        let old = b"zan setup-file v1\nk\ns\n3\n{}\n/a/b.olean\n";
        assert!(Record::parse(old).is_none());
        let v2 = b"zan setup-file v2\nk\n3\n0\n{}\n";
        assert!(Record::parse(v2).is_none());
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

    /// The record of `files` below the build directory of `root`, for a Lake
    /// that ended at `ended`. A test takes one time before it writes the
    /// files, and uses it for the record and for each check. Then a new
    /// trace stays racy, also when the test takes longer than [`RACY`].
    fn record_of(root: &Path, files: &[PathBuf], ended: SystemTime) -> Vec<u8> {
        record_at(root, files, b"{}\n", ended)
    }

    fn record_with(root: &Path, files: &[PathBuf], stdout: &[u8]) -> Vec<u8> {
        record_at(root, files, stdout, SystemTime::now())
    }

    /// [`record_with`] for a Lake that ended at `ended`. Two records have
    /// the same length only with the same time, because a record has the
    /// hash of each file that is recent at that time.
    fn record_at(root: &Path, files: &[PathBuf], stdout: &[u8], ended: SystemTime) -> Vec<u8> {
        let builds = [root.join(".lake/build")];
        let entries = entries(files, &builds, None, ended).unwrap();
        Record::to_bytes(b"k", stdout, &entries).unwrap()
    }

    /// Run `write` with the record `bytes` in the file `file`, opened as
    /// for a hit. Then cut the file at `end`, before `write`.
    fn with_record<T>(
        file: &Path,
        bytes: &[u8],
        end: usize,
        write: impl FnOnce(&Record<'_>) -> T,
    ) -> T {
        with_change(
            file,
            bytes,
            |file| {
                if end < bytes.len() {
                    cut(file, end);
                }
            },
            write,
        )
    }

    /// Run `write` with the record `bytes` in the file `file`, opened as
    /// for a hit. Then `change` the file, before `write`. The record has a
    /// time of one hour ago, so that a change in place in the same tick of
    /// the clock shows in the mtime.
    fn with_change<T>(
        file: &Path,
        bytes: &[u8],
        change: impl FnOnce(&Path),
        write: impl FnOnce(&Record<'_>) -> T,
    ) -> T {
        fs::write(file, bytes).unwrap();
        backdate(file);
        let open = fs::File::open(file).unwrap();
        let (head, opened) = Record::head(&open).unwrap();
        let record = Record::new(&head, Rest::File(&open, opened), opened.size).unwrap();
        change(file);
        write(&record)
    }

    /// Cut `file` at `end` in place.
    fn cut(file: &Path, end: usize) {
        fs::OpenOptions::new()
            .write(true)
            .open(file)
            .unwrap()
            .set_len(u64::try_from(end).unwrap())
            .unwrap();
    }

    /// Write `bytes` to `file` in place: cut it to zero, then write them
    /// from the start, with the same inode.
    fn rewrite(file: &Path, bytes: &[u8]) {
        let mut open = fs::OpenOptions::new().write(true).open(file).unwrap();
        open.set_len(0).unwrap();
        open.write_all(bytes).unwrap();
    }

    /// Write `bytes` to a new file and rename it over `file`, as zan
    /// writes a record.
    fn rename_over(file: &Path, bytes: &[u8]) {
        let new = file.with_extension("new");
        fs::write(&new, bytes).unwrap();
        fs::rename(&new, file).unwrap();
    }

    /// Another answer of the same length as `answer`.
    fn other_answer(answer: &[u8]) -> Vec<u8> {
        answer.iter().map(|byte| byte ^ 1).collect()
    }

    /// An answer larger than a pipe can be with no root, 1 MiB by default.
    fn large_answer() -> Vec<u8> {
        (0..3 << 20).map(|at: u32| b'a' + (at % 26) as u8).collect()
    }

    /// Read `reader` to the end in parts of 1,024 bytes, as Lean does,
    /// after a wait, so that the pipe is full first.
    fn read_slowly(mut reader: impl io::Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            let mut all = Vec::new();
            let mut part = [0; 1024];
            loop {
                match reader.read(&mut part) {
                    Ok(0) | Err(_) => return all,
                    Ok(count) => all.extend_from_slice(&part[..count]),
                }
            }
        })
    }

    /// Check the record `bytes` at the time `at`. `None` for a miss, else
    /// the record with the changes that zan keeps.
    fn check_at(bytes: &[u8], at: SystemTime) -> Option<Vec<u8>> {
        let record = Record::parse(bytes).unwrap();
        let refresh = record.check(at)?;
        Some(record.refreshed(&refresh).unwrap())
    }

    fn kinds(bytes: &[u8]) -> Vec<u8> {
        let record = Record::parse(bytes).unwrap();
        let entries = record.entries(&[]).unwrap();
        entries.iter().map(|entry| entry.kind).collect()
    }

    #[test]
    fn a_build_of_another_module_keeps_the_record() {
        let now = SystemTime::now();
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (lib, files) = build(&root);
        backdate(&lib);
        let bytes = record_of(&root, &files, now);
        // The trace, which is new, so it is racy, and the source, then the
        // directory with the ilean and the olean.
        assert_eq!(kinds(&bytes), b"hfdaa");
        assert_eq!(check_at(&bytes, now).unwrap(), bytes);

        // Lake builds the module B in the same directory. The directory
        // changed, but the artifacts of A did not, so it is a hit. The
        // directory changed just now, so zan does not keep its stat.
        fs::write(lib.join("B.olean.tmp"), "b").unwrap();
        fs::rename(lib.join("B.olean.tmp"), lib.join("B.olean")).unwrap();
        assert_eq!(check_at(&bytes, now).unwrap(), bytes);
        // When the change is older, zan keeps the new stat of the
        // directory, and the next check does not stat the artifacts.
        backdate(&lib);
        let refreshed = check_at(&bytes, now).unwrap();
        assert_ne!(refreshed, bytes);
        assert_eq!(kinds(&refreshed), b"hfdaa");
        assert_eq!(check_at(&refreshed, now).unwrap(), refreshed);
        let record = Record::parse(&refreshed).unwrap();
        assert_eq!(record.entries(&[]).unwrap()[2].stat, Stat::of(&lib));

        // A removed or replaced artifact changes the directory, and zan
        // sees it.
        fs::rename(lib.join("A.ilean"), lib.join("A.ilean.old")).unwrap();
        backdate(&lib);
        assert_eq!(check_at(&refreshed, now), None);
        fs::rename(lib.join("A.ilean.old"), lib.join("A.ilean")).unwrap();
        backdate(&lib);
        let bytes = record_of(&root, &files, now);
        assert_eq!(kinds(&bytes), b"hfdaa");
        fs::write(lib.join("A.olean.tmp"), "x").unwrap();
        fs::rename(lib.join("A.olean.tmp"), lib.join("A.olean")).unwrap();
        backdate(&lib);
        assert_eq!(check_at(&bytes, now), None, "a new inode");
    }

    /// zan does not see an artifact that changes in place when its
    /// directory, its trace and its source do not change. Lake 4.37 does
    /// not see it either: it gives the same answer and builds nothing.
    #[test]
    fn an_artifact_changed_in_place_is_not_seen() {
        let now = SystemTime::now();
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (lib, files) = build(&root);
        backdate(&lib);
        let bytes = record_of(&root, &files, now);
        append(&lib.join("A.olean"));
        append(&lib.join("A.ilean"));
        assert_eq!(check_at(&bytes, now).unwrap(), bytes, "a hit");

        // A change of the trace or the source in place is a miss.
        let bytes = record_of(&root, &files, now);
        append(&lib.join("A.trace"));
        assert_eq!(check_at(&bytes, now), None);
        let bytes = record_of(&root, &files, now);
        append(&root.join("A.lean"));
        assert_eq!(check_at(&bytes, now), None);

        // In a directory that changed just before the record, zan stats
        // each artifact, and sees the change.
        let bytes = record_of(&root, &files, now);
        fs::write(lib.join("B.olean"), "b").unwrap();
        let recent = record_of(&root, &files, now);
        assert_eq!(kinds(&recent), b"hfraa");
        append(&lib.join("A.olean"));
        assert_eq!(check_at(&recent, now), None);
        // The older record has the old stat of the directory, so zan stats
        // each artifact too.
        assert_eq!(check_at(&bytes, now), None);
    }

    /// A source or a trace that a program writes again in place with the
    /// same size and the same mtime is a miss. This is also true when Lake
    /// built another module in the same directory, so that zan reads the
    /// artifacts of the record.
    #[test]
    fn same_size_edits_in_place_are_seen() {
        let now = SystemTime::now();
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (lib, files) = build(&root);
        let other = lib.join("B.olean");
        for file in [root.join("A.lean"), lib.join("A.trace")] {
            for build_other in [false, true] {
                fs::write(&file, "x").unwrap();
                let _ = fs::remove_file(&other);
                backdate(&lib);
                let bytes = record_of(&root, &files, now);
                assert!(check_at(&bytes, now).is_some(), "{}", file.display());
                if build_other {
                    fs::write(&other, "b").unwrap();
                    backdate(&lib);
                    assert!(check_at(&bytes, now).is_some(), "{}", file.display());
                }
                let modified = fs::metadata(&file).unwrap().modified().unwrap();
                // A source is not racy here, so only its ctime shows the
                // change. A change in the same tick gives the same stat.
                next_tick(&file);
                fs::write(&file, "y").unwrap();
                set_mtime(&file, modified);
                assert_eq!(fs::metadata(&file).unwrap().len(), 1);
                assert_eq!(
                    check_at(&bytes, now),
                    None,
                    "{} {build_other}",
                    file.display()
                );
            }
        }
    }

    #[test]
    fn a_recent_directory_becomes_a_directory() {
        let now = SystemTime::now();
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (lib, files) = build(&root);
        let bytes = record_of(&root, &files, now);
        assert_eq!(kinds(&bytes), b"hfraa");
        // The directory is still recent: zan stats each artifact and does
        // not change the record.
        assert_eq!(check_at(&bytes, now).unwrap(), bytes);
        backdate(&lib);
        let refreshed = check_at(&bytes, now).unwrap();
        assert_eq!(kinds(&refreshed), b"hfdaa");
        assert_eq!(check_at(&refreshed, now).unwrap(), refreshed);
        fs::remove_file(lib.join("A.olean")).unwrap();
        assert_eq!(check_at(&bytes, now), None);
        assert_eq!(check_at(&refreshed, now), None);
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
        let now = SystemTime::now();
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
        let bytes = record_of(&root, &files, now);
        assert_eq!(kinds(&bytes), b"ffda");
        append(&target);
        assert_eq!(check_at(&bytes, now), None, "the target of the link");
        let bytes = record_of(&root, &files, now);
        append(&root.join("A.olean"));
        assert_eq!(check_at(&bytes, now), None, "the other link");
    }

    /// With the artifact cache of Lake, each artifact of a dependency is a
    /// hard link of a file in the cache. zan stats each one on its own, and
    /// sees a change through the link in the cache.
    #[test]
    fn artifacts_with_two_links_keep_their_record() {
        let now = SystemTime::now();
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
        let entries = entries(&files, &builds, None, now).unwrap();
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
        assert_eq!(check_at(&bytes, now).unwrap(), bytes);

        // A change in place through the link in the cache.
        append(&cache.join("A.olean"));
        assert_eq!(check_at(&bytes, now), None, "the content");
        let bytes = record_of(&root, &files, now);
        assert_eq!(check_at(&bytes, now).unwrap(), bytes);
        // The file times of Linux move in steps of a clock tick, so a
        // change just after the stat can keep the same ctime. zan does not
        // read a linked artifact again, as Lake does not (see
        // `unit_entries`), so this test waits for the next tick.
        std::thread::sleep(Duration::from_millis(50));
        let mut perms = fs::metadata(cache.join("A.ilean")).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(cache.join("A.ilean"), perms).unwrap();
        assert_eq!(check_at(&bytes, now), None, "the ctime only");
    }

    /// Wait until a change gives a file another ctime than the ctime of
    /// `file`. The kernel takes the times of files from a clock with ticks
    /// of some milliseconds. The probe is in another directory, so that the
    /// directories of the test do not change.
    fn next_tick(file: &Path) {
        let ctime = |meta: fs::Metadata| (meta.ctime(), meta.ctime_nsec());
        let before = ctime(fs::metadata(file).unwrap());
        let mut probe = tempfile::NamedTempFile::new().unwrap();
        while ctime(probe.as_file().metadata().unwrap()) == before {
            std::thread::sleep(Duration::from_millis(1));
            probe.write_all(b"x").unwrap();
        }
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
        let now = SystemTime::now();
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (lib, files) = build(&root);
        backdate(&lib);
        let trace = lib.join("A.trace");
        let bytes = record_of(&root, &files, now);
        assert_eq!(kinds(&bytes), b"hfdaa");
        assert_eq!(check_at(&bytes, now).unwrap(), bytes, "the same bytes");
        let modified = fs::metadata(&trace).unwrap().modified().unwrap();
        fs::write(&trace, "y").unwrap();
        set_mtime(&trace, modified);
        assert_eq!(check_at(&bytes, now), None);
    }

    #[test]
    fn a_racy_trace_becomes_a_file_when_it_is_old() {
        let now = SystemTime::now();
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (lib, files) = build(&root);
        backdate(&lib);
        let trace = lib.join("A.trace");
        let builds = [root.join(".lake/build")];
        let later = now + Duration::from_secs(3600);
        // A trace that is old at the record is a plain file.
        let entries = entries(&files, &builds, None, later).unwrap();
        let old = Record::to_bytes(b"k", b"{}\n", &entries).unwrap();
        assert_eq!(kinds(&old), b"ffdaa");

        // A racy trace with the same bytes becomes a plain file when it is
        // old, and then zan does not read it again.
        let bytes = record_of(&root, &files, now);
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
        let now = SystemTime::now();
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
        let bytes = record_of(&root, &files, now);
        assert!(Record::parse(&bytes).unwrap().unit_count() >= PARALLEL_FROM);
        assert_eq!(check_at(&bytes, now).unwrap(), bytes);
        fs::write(lib.join("B.olean"), "b").unwrap();
        backdate(&lib);
        let refreshed = check_at(&bytes, now).unwrap();
        assert_ne!(refreshed, bytes);
        assert_eq!(check_at(&refreshed, now).unwrap(), refreshed);
        for file in [&sources[PARALLEL_FROM], &sources[0], &lib.join("A.olean")] {
            backdate(&lib);
            let bytes = record_of(&root, &files, now);
            assert_eq!(check_at(&bytes, now).unwrap(), bytes);
            let old = fs::read(file).unwrap();
            fs::remove_file(file).unwrap();
            assert_eq!(check_at(&bytes, now), None, "{}", file.display());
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
