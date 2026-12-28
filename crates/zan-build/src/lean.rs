//! The run of `lean` for one module, as `compileLeanModule` in
//! `src/lake/Lake/Build/Actions.lean` does it (the same in v4.36.0 and
//! v4.37.1), and the log that Lake keeps of the run.
//!
//! - The command line is the `weakLeanArgs`, the `moreLeanArgs`, the source
//!   file, `-o` and the `.olean`, `-i` and the `.ilean`, `-c` and the `.c`,
//!   `--setup` and the setup file, and `--json` ([`args`]).
//! - The environment is the environment of Lake with one change:
//!   `LEAN_PATH` ([`crate::Config::env`]).
//! - Before the run, Lake logs the command at the level `trace`
//!   (`mkCmdLog` in `Lake/Util/Proc.lean`, see [`command_line`]).
//! - After the run, each line of the standard output that is a Lean
//!   message becomes a log entry, and other text becomes an entry
//!   `stdout:` ([`parse_output`]).

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Map, Value};

use crate::admission::Permit;
use crate::children::{Children, Usage};

/// The level of a log entry (`LogLevel`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    /// `trace`: shown with `-v`.
    Trace,
    /// `info`.
    Info,
    /// `warning`.
    Warning,
    /// `error`.
    Error,
}

impl Level {
    /// The name of the level in a trace file.
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Trace => "trace",
            Level::Info => "info",
            Level::Warning => "warning",
            Level::Error => "error",
        }
    }

    fn parse(text: &str) -> Option<Level> {
        match text {
            "trace" => Some(Level::Trace),
            "info" => Some(Level::Info),
            "warning" => Some(Level::Warning),
            "error" => Some(Level::Error),
            _ => None,
        }
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An entry of the log of a module (`LogEntry`). The `log` of a trace file
/// is an array of these.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LogEntry {
    /// The level.
    pub level: Level,
    /// The text.
    pub message: String,
}

impl LogEntry {
    /// An entry at `level`.
    pub fn new(level: Level, message: impl Into<String>) -> LogEntry {
        LogEntry {
            level,
            message: message.into(),
        }
    }

    /// The entry as Lake writes it in a trace: `{"level", "message"}`.
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("level".into(), self.level.as_str().into());
        obj.insert("message".into(), self.message.clone().into());
        Value::Object(obj)
    }

    /// Read an entry of the `log` of a trace, or `None` if Lake cannot
    /// read it.
    pub fn from_json(value: &Value) -> Option<LogEntry> {
        let obj = value.as_object()?;
        Some(LogEntry {
            level: Level::parse(obj.get("level")?.as_str()?)?,
            message: obj.get("message")?.as_str()?.to_owned(),
        })
    }

    /// Read the `log` of a trace, or `None` if an entry cannot be read.
    pub fn read_log(log: &Value) -> Option<Vec<LogEntry>> {
        log.as_array()?.iter().map(LogEntry::from_json).collect()
    }
}

impl fmt::Display for LogEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.level, self.message)
    }
}

/// The files of one run of `lean`.
#[derive(Debug, Clone)]
pub struct Files<'a> {
    /// The source file, as Lake writes it: the package directory, the
    /// source directory, then the module path.
    pub source: &'a str,
    /// The `.olean`.
    pub olean: &'a str,
    /// The `.ilean`.
    pub ilean: &'a str,
    /// The `.c`.
    pub c: &'a str,
    /// The setup file.
    pub setup: &'a str,
}

/// The arguments of `lean`: `weakLeanArgs ++ leanArgs`, then the files.
pub fn args(weak: &[String], more: &[String], files: &Files<'_>) -> Vec<String> {
    let mut args: Vec<String> = weak.iter().chain(more).cloned().collect();
    args.push(files.source.to_owned());
    for (flag, file) in [
        ("-o", files.olean),
        ("-i", files.ilean),
        ("-c", files.c),
        ("--setup", files.setup),
    ] {
        args.push(flag.to_owned());
        args.push(file.to_owned());
    }
    args.push("--json".to_owned());
    args
}

/// The text of the `trace` entry that Lake logs before it runs `lean`:
/// `mkCmdLog` with no working directory, `.> LEAN_PATH=<path> <lean> <args>`.
/// Lake writes the arguments with no quotes.
pub fn command_line(lean_path: &str, lean: &str, args: &[String]) -> String {
    let mut line = format!(".> LEAN_PATH={lean_path} {lean}");
    for arg in args {
        line.push(' ');
        line.push_str(arg);
    }
    line
}

/// `String.trimAscii`: trim spaces, tabs, CR and LF at both ends.
pub(crate) fn trim_ascii(text: &str) -> &str {
    text.trim_matches(|c| matches!(c, ' ' | '\t' | '\r' | '\n'))
}

/// What Lake makes of one line of the output of `lean`.
enum Line {
    /// A message, as a log entry.
    Entry(LogEntry),
    /// A message with `isSilent`, which Lake does not log.
    Silent,
}

/// A message of `lean --json` (`SerialMessage`), as a log entry with the
/// file name `file` (`LogEntry.ofSerialMessage`). `None` if the line is not
/// a message that Lake reads.
fn message(line: &str, file: &str) -> Option<Line> {
    let value: Value = serde_json::from_str(line).ok()?;
    let obj = value.as_object()?;
    let text = |key: &str| obj.get(key).and_then(Value::as_str);
    let flag = |key: &str| obj.get(key).and_then(Value::as_bool);
    text("fileName")?;
    let pos = obj.get("pos")?.as_object()?;
    let line_no = pos.get("line")?.as_u64()?;
    let column = pos.get("column")?.as_u64()?;
    match obj.get("endPos") {
        None | Some(Value::Null) => {}
        Some(Value::Object(end)) => {
            end.get("line")?.as_u64()?;
            end.get("column")?.as_u64()?;
        }
        Some(_) => return None,
    }
    flag("keepFullRange")?;
    let level = match text("severity")? {
        "information" => Level::Info,
        "warning" => Level::Warning,
        "error" => Level::Error,
        _ => return None,
    };
    let silent = flag("isSilent")?;
    let caption = text("caption")?;
    let data = text("data")?;
    if text("kind")?.is_empty() {
        return None;
    }
    if silent {
        return Some(Line::Silent);
    }
    let caption = trim_ascii(caption);
    let data = trim_ascii(data);
    let body = if caption.is_empty() {
        data.to_owned()
    } else {
        format!("{caption}:\n{data}")
    };
    Some(Line::Entry(LogEntry::new(
        level,
        format!("{file}:{line_no}:{column}: {body}"),
    )))
}

/// The log entries of the output of `lean`, as `compileLeanModule` makes
/// them. `file` is the source file relative to the package directory
/// (`relLeanFile`).
///
/// Each line of `stdout` that is a message becomes its entry. Other lines
/// gather in a text, and Lake logs the text as `stdout:` at the level
/// `info` before each later message and at the end. Lake does not clear the
/// text after it logs it, so a text before two messages comes twice.
/// `stderr` comes last, trimmed, as `stderr:`.
pub fn parse_output(stdout: &str, stderr: &str, file: &str) -> Vec<LogEntry> {
    let mut log = Vec::new();
    if !stdout.is_empty() {
        let mut txt = String::new();
        for ln in stdout.split('\n') {
            if let Some(entry) = message(ln, file) {
                if !txt.is_empty() {
                    log.push(LogEntry::new(Level::Info, format!("stdout:\n{txt}")));
                }
                if let Line::Entry(entry) = entry {
                    log.push(entry);
                }
            } else if !(txt.is_empty() && ln.is_empty()) {
                txt.push_str(ln);
                txt.push('\n');
            }
        }
        if !txt.is_empty() {
            log.push(LogEntry::new(Level::Info, format!("stdout:\n{txt}")));
        }
    }
    if !stderr.is_empty() {
        log.push(LogEntry::new(
            Level::Info,
            format!("stderr:\n{}", trim_ascii(stderr)),
        ));
    }
    log
}

/// How a run of `lean` ends for Lake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Exit {
    /// The module is built.
    Success,
    /// The module failed. Lake adds this entry to the log, if any.
    Failure(Option<LogEntry>),
}

/// How a run ends. `output` is the log of the run after the command line.
/// Lake fails a module when `lean` exits with a code that is not 0 or logs
/// an error. With code 1 and an error in the log, it adds nothing. Else it
/// adds `Lean exited with code <code>`.
pub fn exit(code: u32, output: &[LogEntry]) -> Exit {
    let errors = output.iter().any(|e| e.level == Level::Error);
    if code == 1 && errors {
        Exit::Failure(None)
    } else if code != 0 || errors {
        Exit::Failure(Some(LogEntry::new(
            Level::Error,
            format!("Lean exited with code {code}"),
        )))
    } else {
        Exit::Success
    }
}

/// The error of v4.37.1 when the source file changed during the build.
pub fn changed_text(source: &str) -> String {
    format!("module source file:\n   {source}\nchanged since build began; rerun the build")
}

/// What one run of `lean` gave.
#[derive(Debug, Clone)]
pub(crate) struct Run {
    /// The exit code. A signal gives 128 and its number.
    pub(crate) code: u32,
    /// `SIGKILL` ended the process, and the engine did not send it. This
    /// is what the system does when it has no memory left.
    pub(crate) killed: bool,
    /// What `lean` used.
    pub(crate) usage: Usage,
    /// The standard output.
    pub(crate) stdout: Vec<u8>,
    /// The standard error.
    pub(crate) stderr: Vec<u8>,
}

/// Run `lean` with `args` and exactly the environment `env`, in `cwd`.
/// `None` if the build stopped before `lean` ended by itself.
pub(crate) fn run(
    children: &Children,
    permit: &Permit<'_>,
    lean: &Path,
    args: &[String],
    env: &[(OsString, OsString)],
    cwd: &Path,
) -> std::io::Result<Option<Run>> {
    let mut command = Command::new(lean);
    command
        .args(args)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .current_dir(cwd);
    let output = children.run(&mut command, &|pid| permit.set(pid))?;
    Ok(output.map(|output| Run {
        code: exit_code(output.status),
        killed: was_killed(output.status),
        usage: output.usage,
        stdout: output.stdout,
        stderr: output.stderr,
    }))
}

/// The error that Lake logs when the output of `lean` is not UTF-8. Lake
/// then fails the module. `IO.Process.output` of Lean throws the error, and
/// `rawProc` adds the command. `names_stream` is
/// [`crate::Profile::names_output_stream`]. `stdout_is_text` says if the
/// standard output is UTF-8: Lean v4.37 checks it first.
pub fn not_text_error(names_stream: bool, lean: &str, stdout_is_text: bool) -> String {
    let why = if !names_stream {
        "Tried to read from handle containing non UTF-8 data.".to_owned()
    } else if stdout_is_text {
        format!("process '{lean}' wrote non-UTF-8 data to its standard error")
    } else {
        format!("process '{lean}' wrote non-UTF-8 data to its standard output")
    };
    format!("failed to execute '{lean}': {why}")
}

/// The error that Lake logs when it cannot start `lean`.
pub(crate) fn spawn_text(lean: &Path, e: &std::io::Error) -> String {
    format!("failed to execute '{}': {e}", lean.display())
}

/// The code as Lean gives it to Lake, a `UInt32`.
#[cfg(unix)]
fn exit_code(status: std::process::ExitStatus) -> u32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
        .cast_unsigned()
}

#[cfg(unix)]
fn was_killed(status: std::process::ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt;
    status.signal() == Some(rustix::process::Signal::KILL.as_raw())
}

// Windows does not end a process when it has no memory left.
#[cfg(not(unix))]
fn was_killed(_status: std::process::ExitStatus) -> bool {
    false
}

#[cfg(not(unix))]
fn exit_code(status: std::process::ExitStatus) -> u32 {
    status.code().unwrap_or(1).cast_unsigned()
}

/// The path of `lean` that Lake runs: the `bin/lean` of the toolchain of
/// `lake` (`findLakeLeanJointHome?` in `Lake/Config/InstallPath.lean`).
pub fn lean_of_lake(lake: &Path) -> std::io::Result<PathBuf> {
    let app = app_path(lake)?;
    let sysroot = app
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| std::io::Error::other("lake has no toolchain directory"))?;
    Ok(sysroot
        .join("bin")
        .join(format!("lean{}", std::env::consts::EXE_SUFFIX)))
}

/// `IO.appPath` in the process of `lake`: its real path.
#[cfg(not(windows))]
fn app_path(lake: &Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(lake)
}

/// `IO.appPath` in the process of `lake`. On Windows this is the path that
/// started the process, and the letter of the drive becomes lower case.
#[cfg(windows)]
fn app_path(lake: &Path) -> std::io::Result<PathBuf> {
    let absolute = std::path::absolute(lake)?;
    let text = absolute
        .to_str()
        .ok_or_else(|| std::io::Error::other("the path of lake is not UTF-8"))?;
    Ok(match text.split_at_checked(1) {
        Some((drive, rest)) if rest.starts_with(':') => {
            PathBuf::from(drive.to_ascii_lowercase() + rest)
        }
        _ => absolute,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn lean_is_beside_lake_with_a_lower_case_drive() {
        let lean = lean_of_lake(Path::new(r"C:\Lean\bin\lake.exe")).unwrap();
        assert_eq!(lean.to_str(), Some(r"c:\Lean\bin\lean.exe"));
    }

    fn msg(severity: &str, caption: &str, data: &str) -> String {
        serde_json::json!({
            "fileName": "/abs/A.lean", "pos": {"line": 3, "column": 4},
            "endPos": null, "keepFullRange": false, "severity": severity,
            "isSilent": false, "caption": caption, "data": data, "kind": "x"
        })
        .to_string()
    }

    #[test]
    fn output_that_is_not_text_has_the_error_of_each_tag() {
        assert_eq!(
            not_text_error(false, "/t/lean", true),
            "failed to execute '/t/lean': Tried to read from handle containing non UTF-8 data."
        );
        assert_eq!(
            not_text_error(true, "/t/lean", false),
            "failed to execute '/t/lean': process '/t/lean' wrote non-UTF-8 data to its standard output"
        );
        assert!(not_text_error(true, "/t/lean", true).ends_with("its standard error"));
    }

    #[test]
    fn a_message_takes_the_relative_file_name() {
        let out = format!("{}\n", msg("warning", "", " unused \n"));
        let log = parse_output(&out, "", "A.lean");
        assert_eq!(log, [LogEntry::new(Level::Warning, "A.lean:3:4: unused")]);
    }

    #[test]
    fn a_caption_comes_before_the_data() {
        let log = parse_output(&msg("information", "trace ", "x"), "", "A.lean");
        assert_eq!(log, [LogEntry::new(Level::Info, "A.lean:3:4: trace:\nx")]);
    }

    #[test]
    fn other_text_is_logged_before_each_message_and_at_the_end() {
        let out = format!(
            "hello\n{}\n\n{}\nbye",
            msg("error", "", "e1"),
            msg("error", "", "e2")
        );
        let log = parse_output(&out, " oops\n", "A.lean");
        let texts: Vec<String> = log.iter().map(ToString::to_string).collect();
        assert_eq!(
            texts,
            [
                "info: stdout:\nhello\n",
                "error: A.lean:3:4: e1",
                "info: stdout:\nhello\n\n",
                "error: A.lean:3:4: e2",
                "info: stdout:\nhello\n\nbye\n",
                "info: stderr:\noops",
            ]
        );
    }

    #[test]
    fn a_silent_message_is_not_logged() {
        let line = msg("information", "", "x").replace("\"isSilent\":false", "\"isSilent\":true");
        assert_eq!(parse_output(&line, "", "A.lean"), Vec::<LogEntry>::new());
    }

    #[test]
    fn a_line_without_a_field_is_text() {
        let line = msg("warning", "", "x").replace("\"kind\":\"x\"", "\"kind\":\"\"");
        assert_eq!(parse_output(&line, "", "A.lean")[0].level, Level::Info);
    }

    #[test]
    fn exit_codes_fail_as_in_lake() {
        let error = [LogEntry::new(Level::Error, "e")];
        assert_eq!(exit(0, &[]), Exit::Success);
        assert_eq!(exit(1, &error), Exit::Failure(None));
        let exited = |code| {
            Exit::Failure(Some(LogEntry::new(
                Level::Error,
                format!("Lean exited with code {code}"),
            )))
        };
        assert_eq!(exit(1, &[]), exited(1));
        assert_eq!(exit(0, &error), exited(0));
        assert_eq!(exit(137, &error), exited(137));
    }

    #[test]
    fn the_log_reads_back() {
        let entry = LogEntry::new(Level::Warning, "w");
        let log = Value::Array(vec![entry.to_json()]);
        assert_eq!(LogEntry::read_log(&log), Some(vec![entry]));
        assert_eq!(
            LogEntry::read_log(&serde_json::json!([{"level": "x", "message": ""}])),
            None
        );
    }
}
