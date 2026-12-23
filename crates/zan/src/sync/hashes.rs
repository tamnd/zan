//! `zan sync --check --hashes`: the files on the disk, with their hashes.
//!
//! The plain check only asks if the machine has each part. With
//! `--hashes`, zan also reads the files:
//!
//! - each file of a clone at its pin, against the commit (git hashes each
//!   file again, see [`zan_git::Git::clone_files`]);
//! - each build file of a package that the Mathlib cache covers, against
//!   the hash in its trace (see [`zan_cache_mathlib::verify`]).
//!
//! A file that differs is an error Z0319. The check writes nothing and
//! uses no network.

use std::fmt::Write as _;
use std::path::Path;

use serde_json::{Value, json};
use zan_cache_mathlib::Project;
use zan_cache_mathlib::verify::{self, BadKind};
use zan_errors::{Code, Diagnostic};
use zan_git::{Git, Rev};
use zan_output::format;

use super::Pin;
use crate::Output;

/// The most files that the text shows for one package. JSON has all.
const SHOWN: usize = 20;

/// What the hash check looked at, for the summary and for JSON.
#[derive(Debug, Default)]
pub(super) struct Hashed {
    /// The clones whose files zan hashed.
    pub(super) clones: usize,
    /// The modules whose build files zan hashed.
    pub(super) modules: usize,
    /// The modules whose trace has no hashes of its files.
    pub(super) unchecked: usize,
    /// For JSON: the changed and untracked files of each clone, and the
    /// bad build files of each package.
    pub(super) json: Vec<Value>,
}

/// Hash the files of each clone in `pins` that is at its pin, and with
/// `builds` the build files of the packages that the Mathlib cache covers.
/// The clones of `away` are not at their pins, so zan skips them.
pub(super) fn check(
    ws: &Path,
    pins: &[Pin],
    away: &[String],
    builds: bool,
    verbose: bool,
    missing: &mut Vec<Diagnostic>,
    out: &Output,
) -> Hashed {
    let mut hashed = Hashed::default();
    match Git::find("git") {
        Ok(git) => {
            for pin in pins.iter().filter(|pin| !away.contains(&pin.name)) {
                clone(ws, &git, pin, verbose, missing, out, &mut hashed);
            }
        }
        Err(e) if !pins.is_empty() => missing.push(e.to_diagnostic()),
        Err(_) => {}
    }
    if builds {
        build_files(ws, missing, &mut hashed);
    }
    hashed
}

/// Hash the files of the clone of `pin`.
fn clone(
    ws: &Path,
    git: &Git,
    pin: &Pin,
    verbose: bool,
    missing: &mut Vec<Diagnostic>,
    out: &Output,
    hashed: &mut Hashed,
) {
    let dir = pin
        .dir
        .split('/')
        .fold(ws.to_path_buf(), |p, part| p.join(part));
    let files = match Rev::parse(&pin.rev).and_then(|rev| git.clone_files(&dir, &rev)) {
        Ok(files) => files,
        Err(e) => {
            missing.push(e.to_diagnostic());
            return;
        }
    };
    hashed.clones += 1;
    if !files.changed.is_empty() {
        missing.push(
            Diagnostic::new(
                Code::HashMismatch,
                format!(
                    "{} of {} {} not as in its pin {}: {}",
                    format::count(files.changed.len() as u64, "file", "files"),
                    pin.name,
                    if files.changed.len() == 1 {
                        "is"
                    } else {
                        "are"
                    },
                    short(&pin.rev),
                    shown(&files.changed)
                ),
            )
            .hint(format!(
                "Save your work in another place, remove `{}`, and run `zan sync` again",
                pin.dir
            )),
        );
    }
    if !files.filters.is_empty() {
        out.note(&format!(
            "zan ran no git filter in {}, so a file of the filter {} can show as changed",
            pin.name,
            super::and_list(&files.filters)
        ));
    }
    if verbose && !files.untracked.is_empty() {
        out.note(&format!(
            "{} has {} that git does not track: {}",
            pin.name,
            format::count(files.untracked.len() as u64, "file", "files"),
            shown(&files.untracked)
        ));
    }
    if !files.changed.is_empty() || !files.untracked.is_empty() || !files.filters.is_empty() {
        hashed.json.push(json!({
            "package": pin.name,
            "changed": files.changed,
            "untracked": files.untracked,
            "filters": files.filters,
        }));
    }
}

/// Hash the build files of each package that the Mathlib cache covers.
///
/// A file that the trace names and that is not there does not count,
/// because a `.ltar` file does not have each output of Lake. Lake builds
/// such a file when it needs it.
fn build_files(ws: &Path, missing: &mut Vec<Diagnostic>, hashed: &mut Hashed) {
    let project = match Project::open(ws) {
        Ok(project) => project,
        Err(e) => {
            missing.push(e.to_diagnostic());
            return;
        }
    };
    let jobs = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
    for dir in project.search_path() {
        // The root package is not in the cache, unless it is Mathlib.
        if dir.as_os_str() == "." && !project.is_mathlib() {
            continue;
        }
        let name = package_name(dir);
        let report = match verify::check_tree(&ws.join(dir), jobs) {
            Ok(report) => report,
            Err(e) => {
                missing.push(Diagnostic::new(
                    Code::HashMismatch,
                    format!("zan cannot read the build files of {name}: {e}"),
                ));
                continue;
            }
        };
        hashed.modules += report.checked;
        hashed.unchecked += report.unchecked.len();
        let bad: Vec<_> = report
            .bad
            .iter()
            .filter(|bad| !matches!(bad.kind, BadKind::Missing))
            .collect();
        if bad.is_empty() {
            continue;
        }
        let paths: Vec<String> = bad
            .iter()
            .map(|bad| bad.path.to_string_lossy().replace('\\', "/"))
            .collect();
        missing.push(
            Diagnostic::new(
                Code::HashMismatch,
                format!(
                    "{} of {name} {} not as in {} trace: {}",
                    format::count(bad.len() as u64, "build file", "build files"),
                    if bad.len() == 1 { "is" } else { "are" },
                    if bad.len() == 1 { "its" } else { "their" },
                    shown(&paths)
                ),
            )
            .hint("Run `zan cache get --force` to download and unpack them again"),
        );
        hashed.json.push(json!({
            "package": name,
            "build_files": bad.iter().map(|bad| json!({
                "module": bad.module,
                "path": bad.path.to_string_lossy().replace('\\', "/"),
                "why": why(&bad.kind),
            })).collect::<Vec<_>>(),
        }));
    }
}

/// The name of the package in `dir`: the last part of its path, or `.`
/// for the root.
fn package_name(dir: &Path) -> String {
    dir.file_name().map_or_else(
        || ".".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// What is wrong with a build file, for JSON.
fn why(kind: &BadKind) -> String {
    match kind {
        BadKind::Missing => "missing".to_owned(),
        BadKind::Differs { want, got } => format!("hash {got:016x}, trace {want:016x}"),
        BadKind::Trace(why) | BadKind::Pack(why) => why.clone(),
    }
}

/// The first [`SHOWN`] paths, and the count of the rest.
fn shown(paths: &[String]) -> String {
    let mut text = paths
        .iter()
        .take(SHOWN)
        .map(|p| format!("`{p}`"))
        .collect::<Vec<_>>()
        .join(", ");
    if paths.len() > SHOWN {
        let _ = write!(text, " and {} more", paths.len() - SHOWN);
    }
    text
}

/// The first 12 characters of a commit.
fn short(rev: &str) -> &str {
    rev.get(..12).unwrap_or(rev)
}

impl Hashed {
    /// The JSON of the result.
    pub(super) fn to_json(&self) -> Value {
        json!({
            "clones": self.clones,
            "modules": self.modules,
            "modules_not_checked": self.unchecked,
            "packages": self.json,
        })
    }

    /// Say what zan hashed, before the last line of the check.
    pub(super) fn show(&self, out: &Output) {
        if self.unchecked > 0 {
            out.note(&format!(
                "zan could not check the build files of {}: their traces have no hashes of the files",
                format::count(self.unchecked as u64, "module", "modules")
            ));
        }
        out.summary(&format!(
            "zan hashed the files of {} and the build files of {}",
            format::count(self.clones as u64, "clone", "clones"),
            format::count(self.modules as u64, "module", "modules")
        ));
    }
}
