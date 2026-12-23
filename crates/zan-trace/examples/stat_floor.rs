//! The lower limit of a run with the trace index and no change: the time
//! of only the `stat` calls of all facts of the index, with no module
//! graph, no decode and no entry.
//!
//! ```text
//! cargo run --release -p zan-trace --example stat_floor -- INDEX [RUNS] [THREADS]
//! ```
//!
//! It prints the number of facts and of their directories, then the p50
//! and p95 of RUNS runs (100 if not given) of four ways: one thread or
//! THREADS threads (4 if not given), each with full paths or with
//! `fstatat` in an open directory. The time of the threads and of the
//! open directories is in the times.
#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "a measurement that prints its numbers"
)]

#[cfg(unix)]
fn main() {
    if let Err(why) = floor::main() {
        eprintln!("stat_floor: {why}");
        std::process::exit(1);
    }
}

#[cfg(not(unix))]
fn main() {
    eprintln!("stat_floor: only on Unix");
}

#[cfg(unix)]
mod floor {
    use std::collections::BTreeMap;
    use std::ffi::CString;
    use std::mem::MaybeUninit;
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    /// The files of one directory: the path of the directory and the
    /// names in it.
    type Group = (CString, Vec<CString>);

    pub(super) fn main() -> Result<(), String> {
        let mut args = std::env::args().skip(1);
        let index = args
            .next()
            .ok_or("usage: stat_floor INDEX [RUNS] [THREADS]")?;
        let number = |a: Option<String>, or: usize| {
            a.map_or(Ok(or), |a| a.parse::<usize>().map_err(|e| e.to_string()))
        };
        let runs = number(args.next(), 100)?.max(1);
        let threads = number(args.next(), 4)?.max(1);
        let facts = zan_trace::fact_paths(Path::new(&index))?;
        kinds(&facts);
        let mut paths: Vec<PathBuf> = facts.iter().map(|(p, _)| p.clone()).collect();
        let facts = paths.len();
        paths.sort();
        paths.dedup();
        let groups = groups(&paths)?;
        let cores = std::thread::available_parallelism().map_or(0, std::num::NonZero::get);
        println!(
            "{facts} facts, {} paths, in {} directories; {threads} threads on {cores} cores",
            paths.len(),
            groups.len()
        );
        let full = split(&paths, threads);
        let near = split_groups(&groups, threads);
        let ways: [(&str, &dyn Fn()); 4] = [
            ("one thread, full paths", &|| full_paths(&paths)),
            ("one thread, fstatat", &|| at(&groups)),
            ("threads, full paths", &|| {
                std::thread::scope(|s| {
                    for part in &full {
                        s.spawn(|| full_paths(part));
                    }
                });
            }),
            ("threads, fstatat", &|| {
                std::thread::scope(|s| {
                    for part in &near {
                        s.spawn(|| at(part));
                    }
                });
            }),
        ];
        for (name, way) in ways {
            way();
            let mut times: Vec<Duration> = (0..runs)
                .map(|_| {
                    let begin = Instant::now();
                    way();
                    begin.elapsed()
                })
                .collect();
            times.sort_unstable();
            let p50 = times[runs.div_ceil(2) - 1];
            let p95 = times[(runs * 95).div_ceil(100) - 1];
            println!(
                "{name}: p50 {:.2} ms, p95 {:.2} ms",
                p50.as_secs_f64() * 1000.0,
                p95.as_secs_f64() * 1000.0
            );
        }
        Ok(())
    }

    /// Print the number of facts of each kind, inside and outside the
    /// package checkouts (`.lake/packages`).
    fn kinds(facts: &[(PathBuf, Option<u32>)]) {
        let mut counts: BTreeMap<(&str, &str), usize> = BTreeMap::new();
        for (path, mode) in facts {
            let place = if path
                .components()
                .zip(path.components().skip(1))
                .any(|(a, b)| a.as_os_str() == ".lake" && b.as_os_str() == "packages")
            {
                "in .lake/packages"
            } else {
                "elsewhere"
            };
            // The type bits of a mode, the same on Linux and macOS.
            let kind = match mode.map(|m| m & 0o170_000) {
                None => "absent",
                Some(0o040_000) => "directories",
                Some(0o100_000) => "files",
                Some(_) => "other",
            };
            *counts.entry((place, kind)).or_default() += 1;
        }
        for ((place, kind), n) in counts {
            println!("{place}: {n} {kind}");
        }
    }

    /// The paths by their directory.
    fn groups(paths: &[PathBuf]) -> Result<Vec<Group>, String> {
        let mut by_dir: BTreeMap<&Path, Vec<CString>> = BTreeMap::new();
        for path in paths {
            let (dir, name) = match (path.parent(), path.file_name()) {
                (Some(dir), Some(name)) => (dir, name.as_bytes()),
                _ => (Path::new("/"), path.as_os_str().as_bytes()),
            };
            let name = CString::new(name).map_err(|e| e.to_string())?;
            by_dir.entry(dir).or_default().push(name);
        }
        by_dir
            .into_iter()
            .map(|(dir, names)| {
                let dir = CString::new(dir.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
                Ok((dir, names))
            })
            .collect()
    }

    /// `n` parts of about the same size, in order.
    fn split(paths: &[PathBuf], n: usize) -> Vec<&[PathBuf]> {
        paths.chunks(paths.len().div_ceil(n).max(1)).collect()
    }

    /// `n` parts of the groups with about the same number of names each.
    fn split_groups(groups: &[Group], n: usize) -> Vec<&[Group]> {
        let total: usize = groups.iter().map(|g| g.1.len()).sum();
        let each = total.div_ceil(n).max(1);
        let mut parts = Vec::new();
        let (mut begin, mut count) = (0, 0);
        for (i, g) in groups.iter().enumerate() {
            count += g.1.len();
            if count >= each {
                parts.push(&groups[begin..=i]);
                (begin, count) = (i + 1, 0);
            }
        }
        if begin < groups.len() {
            parts.push(&groups[begin..]);
        }
        parts
    }

    /// A `stat` of each path, as the index does now.
    fn full_paths(paths: &[PathBuf]) {
        for path in paths {
            let _ = std::hint::black_box(std::fs::metadata(path));
        }
    }

    /// Open each directory, and a `stat` of each name in it with
    /// `fstatat`. A path with no directory has its full path as name,
    /// which `fstatat` takes as it is.
    #[allow(
        unsafe_code,
        reason = "libc has no safe wrapper for open, fstatat and close"
    )]
    fn at(groups: &[Group]) {
        let mut st = MaybeUninit::<libc::stat>::uninit();
        for (dir, names) in groups {
            // SAFETY: `dir` is a C string that lives over the call.
            let fd = unsafe {
                libc::open(
                    dir.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            // A directory that is not there: the failed open says that
            // no name in it is there.
            if fd < 0 {
                continue;
            }
            for name in names {
                // SAFETY: `name` is a C string and `st` is room for one
                // `stat` that the call writes. Its value is not read.
                let got = unsafe { libc::fstatat(fd, name.as_ptr(), st.as_mut_ptr(), 0) };
                std::hint::black_box(got);
            }
            // SAFETY: `fd` is a descriptor that this function opened.
            unsafe { libc::close(fd) };
        }
    }
}
