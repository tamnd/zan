//! The fast paths of the `lake` proxy: `lake --version`, `lake env`,
//! `lake setup-file` (in [`crate::setup`]), `lake serve` (in
//! [`crate::serve`]) and `lake exe cache get` (in [`crate::cache_get`]).
//!
//! zan does not compute these answers itself yet. The first time, it runs
//! the real Lake and records the answer. After that, it gives the recorded
//! answer and does not start Lake, while the inputs of Lake stay the same.
//!
//! The inputs of `lake env` are the toolchain, the current directory, the
//! size, times and inode of the configuration files of the workspace, the
//! real path of each package directory, and the environment variables that
//! Lake can read. `PATH`, `LEAN_PATH`,
//! `LEAN_SRC_PATH` and the search path for shared libraries are different:
//! Lake only puts its directories before the value that it gets. So zan
//! records these directories, and puts them before the value of each call.
//!
//! The record of `lake env` is `.lake/zan/env-v1.json` in the workspace. It
//! has the answer for `lake env` (the lines that Lake writes) and for
//! `lake env <program>` (the changes that Lake makes to the environment of
//! the program). To record the environment, zan runs
//! `lake env <zan> --zan-record-lake-env <file> <program> <args>`. This zan
//! writes its environment to the file and then replaces itself with the
//! program, so the program runs once, as Lake would run it.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus, Stdio};

use serde_json::{Value, json};
use zan_errors::Diagnostic;
use zan_manifest::OVERRIDES_FILE;

use crate::proxy::{Prepared, exec, exit, run_error, wait};

/// The hidden first argument of zan that records the environment from Lake
/// and then runs a program.
pub(crate) const RECORD: &str = "--zan-record-lake-env";

/// The name of the record of `lake env` in `.lake/zan`.
pub(crate) const ENV_RECORD: &str = "env-v1.json";

/// The variables that Lake makes from its directories and the value that
/// it gets (`augmentedEnvVars`).
pub(crate) const SEARCH: [&str; 4] = ["PATH", "LEAN_PATH", "LEAN_SRC_PATH", SHARED_LIBRARY_PATH];

/// The search path for shared libraries (`sharedLibPathEnvVar` in Lake).
#[cfg(target_os = "macos")]
const SHARED_LIBRARY_PATH: &str = "DYLD_LIBRARY_PATH";
#[cfg(not(target_os = "macos"))]
const SHARED_LIBRARY_PATH: &str = "LD_LIBRARY_PATH";

/// A `lake` command with a fast path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fast {
    /// `lake --version`.
    Version,
    /// `lake env`, which writes the environment.
    Print,
    /// `lake env <program> <args>`, which runs a program.
    Spawn,
    /// `lake setup-file <file> [<header>]`, for the language server.
    SetupFile,
    /// `lake serve [-- <args>]`, which starts the language server.
    Serve,
    /// `lake exe cache get [<modules>]`, also `get!` and `get-`, with no
    /// options.
    CacheGet,
}

/// The result of a fast path.
#[derive(Debug)]
pub(crate) enum Ran {
    /// The command is done, and this is the exit code.
    Done(ExitCode),
    /// Lake ran and stopped with this status. Exit code 4 can mean that
    /// Lake changed the toolchain.
    Lake(ExitStatus),
}

/// The fast path for the arguments of `lake`, if it has one. Lake reads
/// options before and after `env`, so a command with options goes to Lake.
pub(crate) fn fast(args: &[OsString]) -> Option<Fast> {
    let is_option = |arg: &OsStr| arg.len() > 1 && arg.as_bytes().starts_with(b"-");
    match args.get(1..)? {
        [arg] if arg == "--version" => Some(Fast::Version),
        [env] if env == "env" => Some(Fast::Print),
        [env, program, ..] if env == "env" && !program.is_empty() && !is_option(program) => {
            Some(Fast::Spawn)
        }
        [setup, rest @ ..] if setup == "setup-file" && crate::setup::parse(rest).is_some() => {
            Some(Fast::SetupFile)
        }
        [serve] if serve == "serve" => Some(Fast::Serve),
        [serve, dashes, ..] if serve == "serve" && dashes == "--" => Some(Fast::Serve),
        [exe, cache, get, items @ ..]
            if exe == "exe"
                && cache == "cache"
                && (get == "get" || get == "get!" || get == "get-")
                && !items.iter().any(|item| is_option(item)) =>
        {
            Some(Fast::CacheGet)
        }
        _ => None,
    }
}

/// Run the fast path `fast` for the arguments `args` of `lake`.
pub(crate) fn run(fast: Fast, lake: Prepared, args: &[OsString]) -> Result<Ran, Diagnostic> {
    match fast {
        Fast::Version => version(lake),
        Fast::SetupFile => crate::setup::run(lake, args),
        Fast::Serve => crate::serve::run(lake, args),
        Fast::CacheGet => crate::cache_get::from_lake(lake, args),
        Fast::Print | Fast::Spawn => {
            let has_config = ["lakefile.lean", "lakefile.toml"]
                .iter()
                .any(|name| lake.cwd.join(name).is_file());
            if !has_config {
                // Without a workspace, Lake gives its own environment. This
                // is rare, so zan does not record it.
                let mut command = lake.command;
                command.args(args.iter().skip(1));
                return Ok(Ran::Lake(wait(command)?));
            }
            env(fast, lake, args)
        }
    }
}

/// `lake --version`. The answer is the same for each toolchain.
fn version(lake: Prepared) -> Result<Ran, Diagnostic> {
    let mut hasher = blake3::Hasher::new();
    put(&mut hasher, lake.dir.as_os_str().as_bytes());
    put(&mut hasher, stat(&lake.dir.join("bin/lake")).as_bytes());
    let file = lake
        .cache
        .join(zan_store::LAKE_PROXY)
        .join(format!("version-{}", hasher.finalize().to_hex()));
    if let Ok(text) = fs::read(&file) {
        return Ok(Ran::Done(write_stdout(&text)));
    }
    let mut command = lake.command;
    command.arg("--version").stdout(Stdio::piped());
    let output = command.output().map_err(|e| run_error(&command, e))?;
    let code = write_stdout(&output.stdout);
    if output.status.success() && !output.stdout.is_empty() {
        save(&file, &output.stdout);
    }
    if code != ExitCode::SUCCESS {
        return Ok(Ran::Done(code));
    }
    Ok(Ran::Lake(output.status))
}

/// `lake env` and `lake env <program> <args>`.
fn env(fast: Fast, lake: Prepared, args: &[OsString]) -> Result<Ran, Diagnostic> {
    let given = environment(&lake.command);
    let file = lake.cwd.join(".lake/zan").join(ENV_RECORD);
    let record = read_record(&file, &key(&lake, &given));
    let field = if fast == Fast::Print {
        "print"
    } else {
        "spawn"
    };
    if let Some(entries) = record.as_ref().and_then(|r| r[field].as_array())
        && let Some(ran) = replay(fast, &lake, &given, entries, args)?
    {
        return Ok(ran);
    }
    if fast == Fast::Print {
        record_print(lake, &given, &file)
    } else {
        record_spawn(lake, &given, &file, args)
    }
}

/// Give the recorded answer. `None` if the record is not valid.
fn replay(
    fast: Fast,
    lake: &Prepared,
    given: &BTreeMap<OsString, OsString>,
    entries: &[Value],
    args: &[OsString],
) -> Result<Option<Ran>, Diagnostic> {
    let Some(vars) = parse_entries(entries, given) else {
        return Ok(None);
    };

    if fast == Fast::Print {
        let mut text = Vec::new();
        for (name, value) in vars {
            text.extend_from_slice(name.as_bytes());
            text.push(b'=');
            text.extend_from_slice(value.as_deref().unwrap_or_default().as_bytes());
            text.push(b'\n');
        }
        return Ok(Some(Ran::Done(write_stdout(&text))));
    }

    let mut command = Command::new(&args[2]);
    command.args(&args[3..]);
    for (name, value) in lake.command.get_envs() {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    for (name, value) in vars {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    Ok(Some(Ran::Done(exec(command)?)))
}

/// The recorded changes `entries` as names and values, where `None`
/// removes the variable. The directories of a search path go before the
/// value in `given`. `None` if the record is not valid.
fn parse_entries<'a>(
    entries: &'a [Value],
    given: &BTreeMap<OsString, OsString>,
) -> Option<Vec<(&'a str, Option<OsString>)>> {
    let mut vars = Vec::with_capacity(entries.len());
    for entry in entries {
        let (Some(name), Some(value)) = (entry[0].as_str(), entry.get(1)) else {
            return None;
        };
        let value = match value {
            Value::Null => None,
            Value::String(value) if SEARCH.contains(&name) => {
                Some(after(value, given.get(OsStr::new(name))))
            }
            Value::String(value) => Some(OsString::from(value)),
            _ => return None,
        };
        vars.push((name, value));
    }
    Some(vars)
}

/// The environment `given` with the recorded changes `entries`. `None` if
/// the record is not valid.
pub(crate) fn replay_env(
    entries: &[Value],
    given: &BTreeMap<OsString, OsString>,
) -> Option<BTreeMap<OsString, OsString>> {
    let mut env = given.clone();
    for (name, value) in parse_entries(entries, given)? {
        match value {
            Some(value) => env.insert(name.into(), value),
            None => env.remove(OsStr::new(name)),
        };
    }
    Some(env)
}

/// The record in `file`, if its key is `key`.
pub(crate) fn read_record(file: &Path, key: &str) -> Option<Value> {
    fs::read(file)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter(|record| record["key"].as_str() == Some(key))
}

/// Run `lake env`, write its answer, and record it.
fn record_print(
    lake: Prepared,
    given: &BTreeMap<OsString, OsString>,
    file: &Path,
) -> Result<Ran, Diagnostic> {
    let mut command = lake.command;
    command.arg("env").stdout(Stdio::piped());
    let output = command.output().map_err(|e| run_error(&command, e))?;
    let code = write_stdout(&output.stdout);
    if code != ExitCode::SUCCESS {
        return Ok(Ran::Done(code));
    }
    if output.status.success()
        && let Some(entries) = parse_print(&output.stdout, given)
    {
        let lake = Prepared { command, ..lake };
        store(file, &key(&lake, given), "print", entries);
    }
    Ok(Ran::Lake(output.status))
}

/// The lines of `lake env` as `[name, value]` pairs. `None` if a line is
/// not `name=value`.
fn parse_print(stdout: &[u8], given: &BTreeMap<OsString, OsString>) -> Option<Vec<Value>> {
    let text = std::str::from_utf8(stdout).ok()?.strip_suffix('\n')?;
    text.split('\n')
        .map(|line| {
            let (name, value) = line.split_once('=')?;
            let value = if SEARCH.contains(&name) {
                before(OsStr::new(value), given.get(OsStr::new(name)))?
                    .into_string()
                    .ok()?
            } else {
                value.to_owned()
            };
            Some(json!([name, value]))
        })
        .collect()
}

/// Run `lake env <program> <args>` through the recorder, and record the
/// changes that Lake makes to the environment.
fn record_spawn(
    lake: Prepared,
    given: &BTreeMap<OsString, OsString>,
    file: &Path,
    args: &[OsString],
) -> Result<Ran, Diagnostic> {
    let dump = file.with_file_name(format!("env-v1.{}.tmp", std::process::id()));
    let recorder = std::env::current_exe().ok();
    let mut command = lake.command;
    if let (Some(recorder), Some(Ok(()))) = (&recorder, file.parent().map(fs::create_dir_all)) {
        command
            .arg("env")
            .arg(recorder)
            .arg(RECORD)
            .arg(&dump)
            .args(&args[2..]);
    } else {
        command.args(args.iter().skip(1));
        return Ok(Ran::Lake(wait(command)?));
    }
    let status = wait(command)?;
    let dumped = fs::read(&dump);
    zan_fs::clean_file(&dump);
    let Ok(dumped) = dumped else {
        // Lake did not start the program.
        return Ok(Ran::Lake(status));
    };
    if let Some(entries) = changes(given, &parse_dump(&dumped)) {
        let lake = Prepared {
            command: Command::new("lake"),
            ..lake
        };
        store(file, &key(&lake, given), "spawn", entries);
    }
    // The exit status is the status of the program, not of Lake.
    Ok(Ran::Done(exit(status)))
}

/// The changes from `given` to `child`, as `[name, value]` pairs, where a
/// `null` value removes the variable. `None` if a change cannot be replayed.
pub(crate) fn changes(
    given: &BTreeMap<OsString, OsString>,
    child: &BTreeMap<OsString, OsString>,
) -> Option<Vec<Value>> {
    let mut entries = Vec::new();
    for (name, value) in child {
        if given.get(name) == Some(value) {
            continue;
        }
        let name = name.to_str()?;
        let value = if SEARCH.contains(&name) {
            before(value, given.get(OsStr::new(name)))?
        } else {
            value.clone()
        };
        entries.push(json!([name, value.into_string().ok()?]));
    }
    for name in given.keys() {
        if !child.contains_key(name) {
            entries.push(json!([name.to_str()?, null]));
        }
    }
    Some(entries)
}

/// The recorder: write the environment to `args[2]` and run `args[3..]`.
/// Without a program, the recorder only writes the environment.
pub(crate) fn record_and_run(args: &[OsString]) -> ExitCode {
    let [_, _, file, rest @ ..] = args else {
        return ExitCode::from(2);
    };
    let mut dump = Vec::new();
    for (name, value) in std::env::vars_os() {
        dump.extend_from_slice(name.as_bytes());
        dump.push(0);
        dump.extend_from_slice(value.as_bytes());
        dump.push(0);
    }
    let written = fs::write(file, dump);
    let Some((program, rest)) = rest.split_first() else {
        return if written.is_ok() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    };
    let mut command = Command::new(program);
    command.args(rest);
    match exec(command) {
        Ok(code) => code,
        Err(diagnostic) => {
            let global = zan_cli::args::GlobalArgs::default();
            crate::Output::new(&global).finish(Err(diagnostic))
        }
    }
}

/// The environment that the recorder wrote.
pub(crate) fn parse_dump(dump: &[u8]) -> BTreeMap<OsString, OsString> {
    let mut parts = dump.split(|&byte| byte == 0);
    let mut env = BTreeMap::new();
    while let (Some(name), Some(value)) = (parts.next(), parts.next()) {
        if !name.is_empty() {
            env.insert(
                OsString::from_vec(name.to_vec()),
                OsString::from_vec(value.to_vec()),
            );
        }
    }
    env
}

/// The environment that `command` gets.
pub(crate) fn environment(command: &Command) -> BTreeMap<OsString, OsString> {
    let mut env: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
    for (name, value) in command.get_envs() {
        match value {
            Some(value) => env.insert(name.to_owned(), value.to_owned()),
            None => env.remove(name),
        };
    }
    env
}

/// The directories that Lake put before `given` in `value`. `None` if
/// `value` does not end with `given`.
fn before(value: &OsStr, given: Option<&OsString>) -> Option<OsString> {
    let Some(given) = given else {
        return Some(value.to_owned());
    };
    let mut tail = vec![b':'];
    tail.extend_from_slice(given.as_bytes());
    let prefix = value.as_bytes().strip_suffix(tail.as_slice())?;
    Some(OsString::from_vec(prefix.to_vec()))
}

/// The directories `prefix` before `given`, as Lake joins them.
fn after(prefix: &str, given: Option<&OsString>) -> OsString {
    let mut value = OsString::from(prefix);
    if let Some(given) = given {
        value.push(":");
        value.push(given);
    }
    value
}

/// `true` if Lake can read the variable `name`. Only these variables are
/// part of the key, so a change to another variable keeps the record.
pub(crate) fn is_input(name: &[u8]) -> bool {
    const PREFIXES: [&[u8]; 5] = [b"ELAN", b"LAKE", b"LEAN", b"RESERVOIR", b"ZAN"];
    const NAMES: [&[u8]; 5] = [b"HOME", b"XDG_CACHE_HOME", b"XDG_CONFIG_HOME", b"AR", b"CC"];
    name != b"LEAN_RECURSION_COUNT"
        && name != crate::setup::DEBUG.as_bytes()
        && name != crate::setup::native::MODE.as_bytes()
        && (PREFIXES.iter().any(|prefix| name.starts_with(prefix)) || NAMES.contains(&name))
}

/// The key of the inputs of `lake env`.
pub(crate) fn key(lake: &Prepared, given: &BTreeMap<OsString, OsString>) -> String {
    let mut hasher = blake3::Hasher::new();
    put(&mut hasher, b"zan lake env v1");
    put(&mut hasher, lake.name.as_bytes());
    put(&mut hasher, lake.dir.as_os_str().as_bytes());
    put(&mut hasher, lake.cwd.as_os_str().as_bytes());
    let packages = packages(&lake.cwd);
    for file in inputs(lake, given, &packages) {
        put(&mut hasher, file.as_os_str().as_bytes());
        put(&mut hasher, stat(&file).as_bytes());
    }
    // Lake uses the real path of each package directory, in the paths of
    // the answer and to find the package of a file. A package directory
    // that is a symbolic link can point to another directory with the same
    // configuration file (a hard link), so the stats above can stay the
    // same.
    for real in &packages.real {
        put(&mut hasher, real.as_os_str().as_bytes());
    }
    for (name, value) in given {
        let bytes = name.as_bytes();
        if SEARCH.iter().any(|search| search.as_bytes() == bytes) {
            // Only if it is set: Lake puts a separator before the value.
            put(&mut hasher, bytes);
        } else if is_input(bytes) {
            put(&mut hasher, bytes);
            put(&mut hasher, value.as_bytes());
        }
    }
    hasher.finalize().to_hex().to_string()
}

/// The packages of a workspace.
pub(crate) struct Packages {
    /// The directory of the packages, as in the manifest.
    pub(crate) dir: PathBuf,
    /// The directory of each package: the workspace, each directory in
    /// `dir`, and each package of type `path` in the manifest and in the
    /// package overrides.
    pub(crate) list: Vec<PathBuf>,
    /// The real path of each directory in `list`, or an empty path if it
    /// has none. The workspace is the current directory, which is a real
    /// path already.
    pub(crate) real: Vec<PathBuf>,
}

/// The packages of the workspace in `cwd`, from its manifest.
///
/// zan finds the real path of the directory of the packages once. An entry
/// in it that is not a symbolic link is then a real path too, so zan only
/// asks the system for the real path of a link. With the 8 packages of
/// Mathlib, a real path for each directory took 10 times as long as one.
pub(crate) fn packages(cwd: &Path) -> Packages {
    let json_of = |file: &str| {
        fs::read(cwd.join(file))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .unwrap_or_default()
    };
    let (manifest, overrides) = (json_of("lake-manifest.json"), json_of(OVERRIDES_FILE));
    let dir = cwd.join(manifest["packagesDir"].as_str().unwrap_or(".lake/packages"));
    let real_path = |path: &Path| fs::canonicalize(path).unwrap_or_default();
    let mut found = Vec::new();
    if let Ok(entries) = fs::read_dir(&dir) {
        let real_dir = real_path(&dir);
        for entry in entries.flatten() {
            let path = entry.path();
            let real = match entry.file_type() {
                Ok(kind) if !kind.is_symlink() => real_dir.join(entry.file_name()),
                _ => real_path(&path),
            };
            found.push((path, real));
        }
    }
    found.sort();
    let mut list = vec![cwd.to_owned()];
    let mut real = vec![cwd.to_owned()];
    for (path, real_dir) in found {
        list.push(path);
        real.push(real_dir);
    }
    let entries = [&manifest, &overrides].map(|m| m["packages"].as_array());
    for package in entries.into_iter().flatten().flatten() {
        if package["type"] == "path"
            && let Some(path) = package["dir"].as_str()
        {
            let path = cwd.join(path);
            real.push(real_path(&path));
            list.push(path);
        }
    }
    Packages { dir, list, real }
}

/// The files that Lake reads to make the environment: the configuration
/// of the workspace and of each package in `packages`, the manifest, the
/// package overrides, `lean-toolchain`, the configuration of Lake and Lake itself.
pub(crate) fn inputs(
    lake: &Prepared,
    given: &BTreeMap<OsString, OsString>,
    packages: &Packages,
) -> Vec<PathBuf> {
    let cwd = &lake.cwd;
    let mut files = vec![
        lake.dir.join("bin/lake"),
        cwd.join("lean-toolchain"),
        cwd.join("lake-manifest.json"),
        cwd.join(OVERRIDES_FILE),
        match given.get(OsStr::new("LAKE_CONFIG")) {
            Some(config) => PathBuf::from(config),
            None => given
                .get(OsStr::new("HOME"))
                .map_or_else(PathBuf::new, |home| {
                    Path::new(home).join(".lake/config.toml")
                }),
        },
        packages.dir.clone(),
    ];
    for dir in &packages.list {
        files.push(dir.join("lakefile.lean"));
        files.push(dir.join("lakefile.toml"));
    }
    files
}

/// The size, times and inode of a file, or `-` if it does not exist.
pub(crate) fn stat(path: &Path) -> String {
    fs::metadata(path).map_or_else(
        |_| "-".to_owned(),
        |meta| {
            format!(
                "{} {}.{} {}.{} {} {}",
                meta.len(),
                meta.mtime(),
                meta.mtime_nsec(),
                meta.ctime(),
                meta.ctime_nsec(),
                meta.dev(),
                meta.ino()
            )
        },
    )
}

/// Add `bytes` to the hash with its length, so that two inputs cannot run
/// together.
pub(crate) fn put(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// Add `entries` as the answer `field` to the record in `file`. A record
/// with another key is replaced. A record that zan cannot write is lost,
/// and the next call runs Lake again.
pub(crate) fn store(file: &Path, key: &str, field: &str, entries: Vec<Value>) {
    let mut record = read_record(file, key).unwrap_or_else(|| json!({ "key": key }));
    record[field] = Value::Array(entries);
    if let Ok(bytes) = serde_json::to_vec(&record) {
        save(file, &bytes);
    }
}

/// Write `bytes` to `file`, and make its directory. An error only means
/// that the next call runs Lake again.
pub(crate) fn save(file: &Path, bytes: &[u8]) {
    if let Some(dir) = file.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = zan_fs::write_atomic(file, bytes);
}

/// Write `bytes` to stdout. A closed stdout is exit code 1.
pub(crate) fn write_stdout(bytes: &[u8]) -> ExitCode {
    let mut stdout = io::stdout().lock();
    match stdout.write_all(bytes).and_then(|()| stdout.flush()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(text: &str) -> OsString {
        OsString::from(text)
    }

    #[test]
    fn the_fast_paths() {
        let args = |list: &[&str]| list.iter().map(|arg| os(arg)).collect::<Vec<_>>();
        assert_eq!(fast(&args(&["lake", "--version"])), Some(Fast::Version));
        assert_eq!(fast(&args(&["lake", "env"])), Some(Fast::Print));
        assert_eq!(
            fast(&args(&["lake", "env", "lean", "-v"])),
            Some(Fast::Spawn)
        );
        assert_eq!(fast(&args(&["lake", "env", "-"])), Some(Fast::Spawn));
        assert_eq!(fast(&args(&["lake", "env", "-R", "lean"])), None);
        assert_eq!(fast(&args(&["lake", "env", ""])), None);
        assert_eq!(fast(&args(&["lake", "-d", "x", "env"])), None);
        assert_eq!(fast(&args(&["lake", "--version", "x"])), None);
        assert_eq!(fast(&args(&["lake", "build"])), None);
        assert_eq!(fast(&args(&["lake"])), None);
        assert_eq!(fast(&args(&["lake", "serve"])), Some(Fast::Serve));
        assert_eq!(
            fast(&args(&["lake", "serve", "--", "-Dx=1"])),
            Some(Fast::Serve)
        );
        assert_eq!(fast(&args(&["lake", "serve", "-R"])), None);
        assert_eq!(fast(&args(&["lake", "-d", "x", "serve"])), None);
        assert_eq!(
            fast(&args(&["lake", "exe", "cache", "get"])),
            Some(Fast::CacheGet)
        );
        assert_eq!(
            fast(&args(&["lake", "exe", "cache", "get!", "Mathlib.Init"])),
            Some(Fast::CacheGet)
        );
        assert_eq!(
            fast(&args(&["lake", "exe", "cache", "get", "--repo=me/m"])),
            None
        );
        assert_eq!(fast(&args(&["lake", "exe", "cache", "put"])), None);
    }

    #[test]
    fn search_paths_keep_the_given_value() {
        let given = os("/usr/bin:/bin");
        assert_eq!(
            before(OsStr::new("/a:/b:/usr/bin:/bin"), Some(&given)),
            Some(os("/a:/b"))
        );
        assert_eq!(before(OsStr::new("/a:/b"), Some(&given)), None);
        assert_eq!(before(OsStr::new("/a"), None), Some(os("/a")));
        assert_eq!(after("/a:/b", Some(&given)), os("/a:/b:/usr/bin:/bin"));
        assert_eq!(after("/a", Some(&os(""))), os("/a:"));
        assert_eq!(after("/a", None), os("/a"));
    }

    #[test]
    fn the_changes_of_lake() {
        let map = |list: &[(&str, &str)]| {
            list.iter()
                .map(|(name, value)| (os(name), os(value)))
                .collect::<BTreeMap<_, _>>()
        };
        let given = map(&[
            ("PATH", "/bin"),
            ("KEEP", "1"),
            ("GONE", "x"),
            ("LEAN", "a"),
        ]);
        let child = map(&[
            ("PATH", "/t/bin:/bin"),
            ("KEEP", "1"),
            ("LEAN", "/t/bin/lean"),
            ("NEW", ""),
        ]);
        assert_eq!(
            changes(&given, &child),
            Some(vec![
                json!(["LEAN", "/t/bin/lean"]),
                json!(["NEW", ""]),
                json!(["PATH", "/t/bin"]),
                json!(["GONE", null]),
            ])
        );
        let child = map(&[("PATH", "/t/bin")]);
        assert_eq!(changes(&given, &child), None);
    }

    #[test]
    fn a_dump_is_pairs() {
        let env = parse_dump(b"A=x\0=1\0B\0\0");
        assert_eq!(env.get(OsStr::new("A=x")), Some(&os("=1")));
        assert_eq!(env.get(OsStr::new("B")), Some(&os("")));
    }

    #[test]
    fn inputs_are_the_variables_of_lake() {
        for name in [
            "LAKE_CACHE_DIR",
            "ELAN_HOME",
            "LEAN_CC",
            "HOME",
            "CC",
            "ZAN_OFFLINE",
        ] {
            assert!(is_input(name.as_bytes()), "{name}");
        }
        for name in [
            "LEAN_RECURSION_COUNT",
            "ZAN_DEBUG_SETUP_FILE",
            "ZAN_SETUP_FILE_NATIVE",
            "TERM",
            "SSH_CLIENT",
            "CCACHE",
        ] {
            assert!(!is_input(name.as_bytes()), "{name}");
        }
    }

    #[test]
    fn a_package_of_the_overrides_is_a_directory_to_look_at() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        for dir in [".lake/packages/a", "copies/a", "b"] {
            fs::create_dir_all(cwd.join(dir)).unwrap();
        }
        let manifest = json!({"packages": [{"type": "path", "name": "b", "dir": "b"}]});
        fs::write(cwd.join("lake-manifest.json"), manifest.to_string()).unwrap();
        let before = [cwd.clone(), cwd.join(".lake/packages/a"), cwd.join("b")];
        assert_eq!(packages(&cwd).list, before);

        let overrides = json!({"packages": [{"type": "path", "name": "a", "dir": "copies/a"}]});
        fs::write(cwd.join(OVERRIDES_FILE), overrides.to_string()).unwrap();
        let mut after = before.to_vec();
        after.push(cwd.join("copies/a"));
        assert_eq!(packages(&cwd).list, after);
    }
}
