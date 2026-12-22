//! Helpers that the test files of zan share: programs to run, and the record
//! of projects.
//!
//! A test that writes a program and then runs it can fail on Linux with
//! ETXTBSY, "Text file busy". The tests of one file run on threads of one
//! process. While a thread holds a file open for writing, another thread
//! can fork. The child gets a copy of the file descriptor and keeps it
//! until it runs its own program. Linux does not run a file that is open
//! for writing, so a run of the new program in that time fails. On a host
//! with a high load this time is long enough to hit.
//!
//! These helpers never open a program for writing in the test process. A
//! hard link writes no data. When a copy or a write is necessary, a child
//! process does it. The child does not fork while it holds the file, and
//! the test waits until the child exits, so no process holds the file open
//! for writing when the test runs it.

#![allow(dead_code, reason = "each test file uses only some of the helpers")]

use std::fs;
use std::path::{Path, PathBuf};

/// Put the program `from` at `to`, as a hard link if it can.
pub(crate) fn place(from: &Path, to: &Path) {
    if fs::hard_link(from, to).is_err() {
        copy_program(from, to);
    }
}

/// Put the program `from` at `to`, so that the test can remove `to` while
/// other tests run `from`. On Unix a hard link does that. On Windows no
/// link of a running program can be removed, so this makes a real copy.
pub(crate) fn place_copy(from: &Path, to: &Path) {
    if cfg!(windows) {
        copy_program(from, to);
    } else {
        place(from, to);
    }
}

/// Copy the program `from` to `to` in a child process.
#[cfg(unix)]
fn copy_program(from: &Path, to: &Path) {
    let status = std::process::Command::new("cp")
        .arg(from)
        .arg(to)
        .status()
        .unwrap();
    assert!(status.success(), "cp {} {}", from.display(), to.display());
}

/// Copy the program `from` to `to`. Windows has no ETXTBSY. A child process
/// there gets only the handles that allow it, and Rust makes no such
/// handle for a file.
#[cfg(not(unix))]
fn copy_program(from: &Path, to: &Path) {
    fs::copy(from, to).unwrap();
}

/// Write `text` to `path` with mode 0755, in a child process. The parent
/// directory must exist.
#[cfg(unix)]
pub(crate) fn write_program(path: &Path, text: &str) {
    let status = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "printf '%s' \"$2\" > \"$1\" && chmod 755 \"$1\"",
            "sh",
        ])
        .arg(path)
        .arg(text)
        .status()
        .unwrap();
    assert!(status.success(), "could not write {}", path.display());
}

/// The lines of the journal of projects in the `$ZAN_HOME` directory
/// `data`, as the path of the project and its toolchain.
pub(crate) fn recorded(data: &Path) -> Vec<(PathBuf, String)> {
    let text = fs::read_to_string(data.join("projects.journal")).unwrap_or_default();
    text.lines()
        .map(|line| {
            let used: serde_json::Value = serde_json::from_str(line).unwrap();
            let field = |name: &str| used[name].as_str().unwrap().to_owned();
            (PathBuf::from(field("path")), field("toolchain"))
        })
        .collect()
}
