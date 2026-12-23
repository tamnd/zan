//! Temporary: copy the Mathlib build trees of one project into another,
//! with clones or hard links, to measure the time. Not for zan.
//!
//! Usage: clonebench MODE THREADS SRC DST
//!
//! SRC and DST are project roots. The trees are the directories
//! `.lake/packages/*/.lake/build` of SRC. MODE is one of:
//! - `clonedir`: one `clonefile` call for each tree (macOS).
//! - `clonefile`: one `clonefile` call for each file (macOS).
//! - `ficlone`: one `FICLONE` ioctl for each file, and the mtime of the
//!   source (Linux).
//! - `hardlink`: one hard link for each file.
//! - `mtimes`: count the files of DST whose mtime is not the one in SRC.

use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

unsafe extern "C" {
    #[cfg(target_os = "macos")]
    fn clonefile(src: *const std::ffi::c_char, dst: *const std::ffi::c_char, flags: u32) -> i32;
    #[cfg(target_os = "linux")]
    fn ioctl(fd: i32, request: std::ffi::c_ulong, ...) -> i32;
}

fn cstr(p: &Path) -> CString {
    CString::new(p.as_os_str().as_bytes()).unwrap()
}

#[cfg(target_os = "macos")]
fn clone_path(src: &Path, dst: &Path) -> io::Result<()> {
    let (s, d) = (cstr(src), cstr(dst));
    // SAFETY: two valid C strings.
    if unsafe { clonefile(s.as_ptr(), d.as_ptr(), 0) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "macos"))]
fn clone_path(_src: &Path, _dst: &Path) -> io::Result<()> {
    Err(io::Error::other("clonefile is macOS only"))
}

#[cfg(target_os = "linux")]
fn ficlone(src: &Path, dst: &Path) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    const FICLONE: std::ffi::c_ulong = 0x4004_9409;
    let s = fs::File::open(src)?;
    let meta = s.metadata()?;
    let d = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(meta.permissions().mode() & 0o7777)
        .open(dst)?;
    // SAFETY: two open descriptors.
    if unsafe { ioctl(d.as_raw_fd(), FICLONE, s.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    d.set_times(
        fs::FileTimes::new()
            .set_modified(meta.modified()?)
            .set_accessed(meta.accessed()?),
    )
}

#[cfg(not(target_os = "linux"))]
fn ficlone(_src: &Path, _dst: &Path) -> io::Result<()> {
    Err(io::Error::other("FICLONE is Linux only"))
}

/// The trees of a project, relative to it.
fn trees(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let packages = root.join(".lake/packages");
    let mut names: Vec<_> = fs::read_dir(&packages)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    names.sort();
    for name in names {
        let rel = Path::new(".lake/packages").join(name).join(".lake/build");
        if root.join(&rel).is_dir() {
            out.push(rel);
        }
    }
    out
}

/// The directories (parents first), files and symlinks of the trees.
fn walk(root: &Path, trees: &[PathBuf]) -> (Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>) {
    let (mut dirs, mut files, mut links) = (Vec::new(), Vec::new(), Vec::new());
    let mut stack: Vec<PathBuf> = trees.iter().rev().cloned().collect();
    while let Some(rel) = stack.pop() {
        dirs.push(rel.clone());
        for entry in fs::read_dir(root.join(&rel)).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            let child = rel.join(entry.file_name());
            if kind.is_dir() {
                stack.push(child);
            } else if kind.is_symlink() {
                links.push(child);
            } else {
                files.push(child);
            }
        }
    }
    (dirs, files, links)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (mode, threads, src, dst) = (
        args[1].as_str(),
        args[2].parse::<usize>().unwrap(),
        PathBuf::from(&args[3]),
        PathBuf::from(&args[4]),
    );
    let start = Instant::now();
    let trees = trees(&src);
    if mode == "clonedir" {
        for rel in &trees {
            fs::create_dir_all(dst.join(rel).parent().unwrap()).unwrap();
            clone_path(&src.join(rel), &dst.join(rel)).unwrap();
        }
        println!("trees={} secs={:.3}", trees.len(), start.elapsed().as_secs_f64());
        return;
    }
    let (dirs, files, links) = walk(&src, &trees);
    let walked = start.elapsed().as_secs_f64();
    if mode == "mtimes" {
        let (mut differ, mut missing) = (0u64, 0u64);
        for rel in &files {
            let a = fs::symlink_metadata(src.join(rel)).unwrap().modified().unwrap();
            match fs::symlink_metadata(dst.join(rel)) {
                Ok(b) if b.modified().unwrap() == a => {}
                Ok(_) => differ += 1,
                Err(_) => missing += 1,
            }
        }
        println!("files={} mtime_differs={differ} missing={missing}", files.len());
        return;
    }
    for rel in &dirs {
        fs::create_dir_all(dst.join(rel)).unwrap();
    }
    for rel in &links {
        std::os::unix::fs::symlink(fs::read_link(src.join(rel)).unwrap(), dst.join(rel)).unwrap();
    }
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(rel) = files.get(i) else { return };
                    let (s, d) = (src.join(rel), dst.join(rel));
                    let done = match mode {
                        "clonefile" => clone_path(&s, &d),
                        "ficlone" => ficlone(&s, &d),
                        "hardlink" => fs::hard_link(&s, &d),
                        _ => panic!("unknown mode {mode}"),
                    };
                    if let Err(e) = done {
                        panic!("{mode} {}: {e}", s.display());
                    }
                }
            });
        }
    });
    println!(
        "trees={} dirs={} files={} links={} walk={walked:.3} secs={:.3}",
        trees.len(),
        dirs.len(),
        files.len(),
        links.len(),
        start.elapsed().as_secs_f64()
    );
}
