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

/// Make the toolchain in `dir` (`bin/lean` must exist) a toolchain for a
/// Mathlib with a `lakefile.lean`, as the real one has. zan reads that
/// lakefile with `lake translate-config toml`, and the `bin/lake` of the
/// toolchain answers with the TOML in `toml`. `leantar` is the script
/// `leantar`: it must read its input to the end, or zan can fail to write
/// it ("Broken pipe"). The header of `lib/lean/Init.olean` gives Lean
/// 4.0.0, which the probe does not know, so zan asks Lake.
#[cfg(unix)]
pub(crate) fn mathlib_toolchain(dir: &Path, toml: &Path, leantar: &str) {
    let lib = dir.join("lib/lean");
    fs::create_dir_all(&lib).unwrap();
    let mut header = [0u8; 88];
    header[..5].copy_from_slice(b"olean");
    header[5] = 2;
    header[7..12].copy_from_slice(b"4.0.0");
    header[40..80].copy_from_slice("1".repeat(40).as_bytes());
    fs::write(lib.join("Init.olean"), header).unwrap();
    write_program(&dir.join("bin/leantar"), leantar);
    write_program(
        &dir.join("bin/lake"),
        &format!(
            "#!/bin/sh\nfor out; do :; done\ncp '{}' \"$out\"\n",
            toml.display()
        ),
    );
}

/// A cache server of Mathlib on this computer. It sends the same `.ltar`
/// file for each request.
#[cfg(unix)]
pub(crate) struct CacheServer {
    /// The URL to give in `MATHLIB_CACHE_GET_URL`.
    pub(crate) url: String,
    requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(unix)]
impl CacheServer {
    pub(crate) fn start() -> Self {
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        // The magic of a `.ltar` file, a trace hash and a little more.
        let mut body = b"LTR3".to_vec();
        body.extend_from_slice(&7u64.to_le_bytes());
        body.extend_from_slice(b"./.lake/build/lib/lean/Mathlib.trace\0");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                }
                count.fetch_add(1, Ordering::SeqCst);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        Self { url, requests }
    }

    /// The number of requests so far.
    pub(crate) fn requests(&self) -> usize {
        self.requests.load(std::sync::atomic::Ordering::SeqCst)
    }
}
