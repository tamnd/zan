//! The file system as the trace index sees it: fingerprints, and the
//! facts that the result of one module depends on.
//!
//! # The rule
//!
//! - A file whose bytes zan reads gets the fingerprint of the file, from
//!   the handle that reads it, before the read.
//! - A path that zan only looks for gets the fingerprint of its parent
//!   directory, taken before the look. A new, deleted or renamed entry
//!   changes the time of the directory. A parent that is not there is a
//!   fact too ("not there").
//! - A fingerprint follows symbolic links (`stat`, not `lstat`), as the
//!   reader does. A path that is a symbolic link also gets its own fact,
//!   so that a link that points elsewhere changes a fact.
//!
//! - An error that is not "not found" (no handle left, no right, a
//!   fault of the disk) can pass. It is not a fact: it spoils the result
//!   of the current module, so that the index does not keep it.
//!
//! A fingerprint taken before the read is safe: a change after it changes
//! the fingerprint. A change in the same tick of the clock of the file
//! system can keep the fingerprint, so the index does not keep a fact
//! that is too new (see `index`).
//!
//! The facts are kept per thread, only while [`Recording`] is alive. The
//! evaluation runs on one thread, and the threads that read ahead record
//! nothing.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{DirEntry, File, FileType, Metadata, ReadDir};
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf};

/// The fingerprint of a file or a directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Fp {
    /// The device.
    pub(crate) dev: u64,
    /// The inode.
    pub(crate) ino: u64,
    /// The type and the permissions.
    pub(crate) mode: u32,
    /// The size in bytes.
    pub(crate) size: u64,
    /// The time of the last change of the bytes, in seconds and
    /// nanoseconds.
    pub(crate) mtime: (i64, i64),
    /// The time of the last change of the inode, in seconds and
    /// nanoseconds.
    pub(crate) ctime: (i64, i64),
}

impl Fp {
    /// The fingerprint in a `stat` result. On a system with no inodes it
    /// has the size and the time only; the index is off there.
    #[cfg(unix)]
    pub(crate) fn of(meta: &Metadata) -> Fp {
        use std::os::unix::fs::MetadataExt;
        Fp {
            dev: meta.dev(),
            ino: meta.ino(),
            mode: meta.mode(),
            size: meta.size(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
            ctime: (meta.ctime(), meta.ctime_nsec()),
        }
    }

    /// The fingerprint in a `stat` result. On a system with no inodes it
    /// has the size and the time only; the index is off there.
    #[cfg(not(unix))]
    pub(crate) fn of(meta: &Metadata) -> Fp {
        let since = |t: io::Result<std::time::SystemTime>| {
            t.ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or((0, 0), |d| {
                    (
                        i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
                        i64::from(d.subsec_nanos()),
                    )
                })
        };
        Fp {
            dev: 0,
            ino: 0,
            mode: u32::from(meta.is_dir()),
            size: meta.len(),
            mtime: since(meta.modified()),
            ctime: since(meta.modified()),
        }
    }

    /// The fingerprint in a `stat` of libc, with the casts of
    /// `std::os::unix::fs::MetadataExt`, so that it is [`Fp::of`] of the
    /// same file.
    #[cfg(unix)]
    #[allow(
        clippy::cast_sign_loss,
        clippy::cast_possible_wrap,
        clippy::cast_lossless,
        clippy::unnecessary_cast,
        reason = "the types of a stat differ by system; std casts them so"
    )]
    pub(crate) fn of_stat(st: &libc::stat) -> Fp {
        Fp {
            dev: st.st_dev as u64,
            ino: st.st_ino as u64,
            mode: st.st_mode as u32,
            size: st.st_size as u64,
            mtime: (st.st_mtime as i64, st.st_mtime_nsec as i64),
            ctime: (st.st_ctime as i64, st.st_ctime_nsec as i64),
        }
    }

    /// The later of the two times, in nanoseconds since 1970.
    pub(crate) fn newest_ns(&self) -> i128 {
        let ns = |(s, n): (i64, i64)| i128::from(s) * 1_000_000_000 + i128::from(n);
        ns(self.mtime).max(ns(self.ctime))
    }
}

/// What a `stat` of a path gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Seen {
    /// The path is not there.
    Absent,
    /// The path is there.
    Here(Fp),
    /// Another error, with the code of the system, or 0 if it has none.
    Error(i32),
}

impl Seen {
    /// The result of a `stat` call.
    fn of(result: &io::Result<Metadata>) -> Seen {
        match result {
            Ok(meta) => Seen::Here(Fp::of(meta)),
            Err(e) if e.kind() == ErrorKind::NotFound => Seen::Absent,
            Err(e) => Seen::Error(e.raw_os_error().unwrap_or(0)),
        }
    }
}

/// `stat` of a path, following symbolic links.
pub(crate) fn stat(path: &Path) -> Seen {
    Seen::of(&std::fs::metadata(path))
}

/// `stat` of the entry `name` of the directory `dir`, following symbolic
/// links: [`stat`] of the path of the entry, with no path to build.
#[cfg(unix)]
#[allow(unsafe_code, reason = "std has no fstatat")]
pub(crate) fn stat_at(dir: &std::os::fd::OwnedFd, name: &std::ffi::CStr) -> Seen {
    use std::os::fd::AsRawFd as _;
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `name` ends in a 0 byte, `st` has room for a stat, and
    // `dir` is an open descriptor.
    let got = unsafe { libc::fstatat(dir.as_raw_fd(), name.as_ptr(), st.as_mut_ptr(), 0) };
    if got != 0 {
        return Seen::of(&Err(io::Error::last_os_error()));
    }
    // SAFETY: fstatat filled `st`.
    let st = unsafe { st.assume_init() };
    Seen::Here(Fp::of_stat(&st))
}

/// One fact: what a `stat` of the path gave before zan used it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Fact {
    pub(crate) path: PathBuf,
    pub(crate) seen: Seen,
}

/// The facts of this thread while a recording runs.
#[derive(Debug, Default)]
struct State {
    /// The facts of the current module.
    facts: Vec<Fact>,
    /// Set when the result must not be kept.
    spoiled: bool,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    /// The parent directories that this run looked at, while a [`Run`]
    /// lives. A fact that is older than the use is safe: a change after
    /// it changes the fact.
    static DIRS: RefCell<Option<Dirs>> = const { RefCell::new(None) };
}

/// The facts of the parent directories of a run, with a fast hash: the
/// map is only in memory.
type Dirs = HashMap<PathBuf, Seen, foldhash::fast::FixedState>;

/// One run on this thread: the facts of the parent directories are taken
/// once while this lives.
#[derive(Debug)]
pub(crate) struct Run(());

impl Run {
    /// Start a run on this thread.
    pub(crate) fn start() -> Run {
        DIRS.with(|d| *d.borrow_mut() = Some(Dirs::default()));
        Run(())
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        DIRS.with(|d| *d.borrow_mut() = None);
    }
}

/// The facts of this thread are recorded while this lives.
#[derive(Debug)]
pub(crate) struct Recording(());

impl Recording {
    /// Start to record on this thread.
    pub(crate) fn start() -> Recording {
        STATE.with(|s| *s.borrow_mut() = Some(State::default()));
        Recording(())
    }

    /// The facts since the last call, and whether the result must not be
    /// kept.
    #[allow(
        clippy::unused_self,
        reason = "only a live recording has facts to take"
    )]
    pub(crate) fn take(&self) -> (Vec<Fact>, bool) {
        with(|s| (std::mem::take(&mut s.facts), std::mem::take(&mut s.spoiled))).unwrap_or_default()
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        STATE.with(|s| *s.borrow_mut() = None);
    }
}

/// Run `f` on the state, if a recording runs.
fn with<T>(f: impl FnOnce(&mut State) -> T) -> Option<T> {
    STATE.with(|s| s.borrow_mut().as_mut().map(f))
}

fn recording() -> bool {
    STATE.with(|s| s.borrow().is_some())
}

/// Record a fact. An error that is not "not found" spoils the result.
fn push(path: &Path, seen: Seen) {
    with(|s| {
        s.spoiled |= matches!(seen, Seen::Error(_));
        // A module looks at the same directory for each of its files in
        // it: its fact is kept once. A later check compares each fact with
        // a new `stat` of its path, one by one, so a second copy of a fact
        // gives the same answer as the first, wherever it stands. If the
        // path changed between two looks, the facts differ and both stay.
        let mut near = s.facts.iter().rev().take(8);
        if near.any(|f| f.seen == seen && f.path == path) {
            return;
        }
        s.facts.push(Fact {
            path: path.to_path_buf(),
            seen,
        });
    });
}

/// The result of the current module must not be kept, for example
/// because Lake decides by the times of the files.
pub(crate) fn spoil() {
    with(|s| s.spoiled = true);
}

/// A value that many modules share, such as the job of a custom target,
/// with the facts that it needs. Each module that uses it gets them.
#[derive(Debug)]
pub(crate) struct Kept<T> {
    value: T,
    facts: Vec<Fact>,
    spoiled: bool,
}

impl<T> Kept<T> {
    /// Run `f` with its facts apart from those of the current module.
    pub(crate) fn of(f: impl FnOnce() -> T) -> Kept<T> {
        let before = with(|s| (std::mem::take(&mut s.facts), std::mem::take(&mut s.spoiled)));
        let value = f();
        let (before_facts, before_spoiled) = before.unwrap_or_default();
        let (facts, spoiled) = with(|s| {
            (
                std::mem::replace(&mut s.facts, before_facts),
                std::mem::replace(&mut s.spoiled, before_spoiled),
            )
        })
        .unwrap_or_default();
        Kept {
            value,
            facts,
            spoiled,
        }
    }

    /// The value. Its facts go to the current module.
    pub(crate) fn get(&self) -> &T {
        with(|s| {
            s.facts.extend_from_slice(&self.facts);
            s.spoiled |= self.spoiled;
        });
        &self.value
    }
}

/// The fact that `path` is there or not: the fact of its parent
/// directory, taken once while a [`Run`] lives, or else each time.
fn parent_fact(path: &Path) {
    if !recording() {
        return;
    }
    let Some(parent) = path.parent() else {
        spoil();
        return;
    };
    let known = DIRS.with(|d| d.borrow().as_ref().and_then(|d| d.get(parent).copied()));
    let seen = known.unwrap_or_else(|| {
        let seen = stat(parent);
        DIRS.with(|d| {
            if let Some(d) = d.borrow_mut().as_mut() {
                d.insert(parent.to_path_buf(), seen);
            }
        });
        seen
    });
    push(parent, seen);
}

/// A failed open or `stat` of `path`: "not found" is the fact of the
/// parent directory, and any other error spoils the result.
fn failed(path: &Path, e: &io::Error) {
    if e.kind() == ErrorKind::NotFound {
        parent_fact(path);
    } else {
        spoil();
    }
}

/// `std::fs::read`, with the fact of the file.
pub(crate) fn read(path: &Path) -> io::Result<Vec<u8>> {
    if !recording() {
        return std::fs::read(path);
    }
    read_with_fp(path).0
}

/// Read a file, and give what zan saw of it: the fingerprint from the
/// handle, taken before the read. A file that is not there is
/// [`Seen::Absent`], from the error of the open itself, so that a file
/// that comes later does not give a wrong fact. Any other error is
/// [`Seen::Error`], which the index does not keep.
///
/// With a recording, the fact goes to the current module, and an error
/// that is not "not found" spoils its result.
pub(crate) fn read_with_fp(path: &Path) -> (io::Result<Vec<u8>>, Seen) {
    let code = |e: &io::Error| Seen::Error(e.raw_os_error().unwrap_or(0));
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(e) => {
            failed(path, &e);
            let seen = if e.kind() == ErrorKind::NotFound {
                Seen::Absent
            } else {
                code(&e)
            };
            return (Err(e), seen);
        }
    };
    let seen = Seen::of(&file.metadata());
    push(path, seen);
    let mut bytes = Vec::new();
    if let Seen::Here(fp) = seen {
        bytes.reserve(usize::try_from(fp.size).unwrap_or(0));
    }
    match file.read_to_end(&mut bytes) {
        Ok(_) => (Ok(bytes), seen),
        Err(e) => {
            spoil();
            let seen = code(&e);
            (Err(e), seen)
        }
    }
}

/// `std::fs::metadata(path).map(drop)`, with the fact that the path is
/// there or not.
pub(crate) fn look(path: &Path) -> io::Result<()> {
    if !recording() {
        return std::fs::metadata(path).map(drop);
    }
    parent_fact(path);
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let result = std::fs::metadata(path);
            push(path, Seen::of(&result));
            result.map(drop)
        }
        Ok(_) => Ok(()),
        Err(e) => {
            if e.kind() != ErrorKind::NotFound {
                spoil();
            }
            Err(e)
        }
    }
}

/// `Path::exists`, with the fact that the path is there or not.
pub(crate) fn exists(path: &Path) -> bool {
    look(path).is_ok()
}

/// `std::fs::read_dir`, with the fact of the directory. The names and the
/// types of the entries change the time of the directory. The caller
/// records each entry that is a symbolic link and that it follows.
pub(crate) fn read_dir(dir: &Path) -> io::Result<Dir> {
    if recording() {
        push(dir, stat(dir));
    }
    match std::fs::read_dir(dir) {
        Ok(d) => Ok(Dir(d)),
        Err(e) => {
            if e.kind() != ErrorKind::NotFound {
                spoil();
            }
            Err(e)
        }
    }
}

/// The entries of a directory, from [`read_dir`]. An entry that cannot be
/// read spoils the result.
#[derive(Debug)]
pub(crate) struct Dir(ReadDir);

impl Iterator for Dir {
    type Item = io::Result<DirEntry>;

    fn next(&mut self) -> Option<io::Result<DirEntry>> {
        let next = self.0.next();
        if matches!(next, Some(Err(_))) {
            spoil();
        }
        next
    }
}

/// The type of an entry from [`Dir`]. An error spoils the result.
pub(crate) fn file_type(entry: &DirEntry) -> io::Result<FileType> {
    let kind = entry.file_type();
    if kind.is_err() {
        spoil();
    }
    kind
}

/// `stat` of a path that the caller follows, with its fact.
pub(crate) fn follow(path: &Path) -> io::Result<Metadata> {
    let result = std::fs::metadata(path);
    if recording() {
        push(path, Seen::of(&result));
    }
    result
}

/// The kind of file system of `dir` if it is on the network or in user
/// space (NFS, SMB, FUSE, 9p, the shared folders of a virtual machine).
/// Such a file system can keep the time of a directory when an entry
/// changes, and its clock is not the clock of zan, so the index is off
/// there. `None` for a local file system, or if zan cannot tell.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[allow(unsafe_code, reason = "std has no statfs")]
pub(crate) fn remote(dir: &Path) -> Option<String> {
    use std::os::unix::ffi::OsStrExt as _;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut st = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `path` ends in a 0 byte, and `st` has room for a statfs.
    if unsafe { libc::statfs(path.as_ptr(), st.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: statfs filled `st`.
    let st = unsafe { st.assume_init() };
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::unnecessary_cast,
        reason = "the type differs by system, and the magic numbers have 32 bits"
    )]
    let magic = st.f_type as u32;
    let kind = match magic {
        0x6969 => "nfs",
        0x517b => "smb",
        0xff53_4d42 => "cifs",
        0xfe53_4d42 => "smb2",
        0x6573_5546 => "fuse",
        0x0102_1997 => "9p",
        0x00c3_6400 => "ceph",
        0x5346_414f => "afs",
        0x7375_7245 => "coda",
        0x564c => "ncp",
        0x0bd0_0bd0 => "lustre",
        0x4750_4653 => "gpfs",
        0x786f_4256 => "vboxsf",
        0x7c7c_6673 => "prl_fs",
        _ => return None,
    };
    Some(kind.to_owned())
}

/// The kind of file system of `dir` if it is on the network or in user
/// space: it is not local, or it is FUSE. Such a file system can keep the
/// time of a directory when an entry changes, and its clock is not the
/// clock of zan, so the index is off there. `None` for a local file
/// system, or if zan cannot tell.
#[cfg(target_vendor = "apple")]
#[allow(unsafe_code, reason = "std has no statfs")]
pub(crate) fn remote(dir: &Path) -> Option<String> {
    use std::os::unix::ffi::OsStrExt as _;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut st = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `path` ends in a 0 byte, and `st` has room for a statfs.
    if unsafe { libc::statfs(path.as_ptr(), st.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: statfs filled `st`.
    let st = unsafe { st.assume_init() };
    let kind: String = st
        .f_fstypename
        .iter()
        .map(|c| c.to_ne_bytes()[0])
        .take_while(|&b| b != 0)
        .map(char::from)
        .collect();
    let local = i64::from(st.f_flags) & i64::from(libc::MNT_LOCAL) != 0;
    (!local || kind.contains("fuse")).then_some(kind)
}

/// The kind of file system of `dir` if it is on the network: zan cannot
/// tell on this system.
#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
pub(crate) fn remote(_: &Path) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_stat_from_the_directory_is_the_stat_of_the_path() {
        use std::os::unix::ffi::OsStrExt as _;
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let file = dir.path().join("f");
        std::fs::write(&file, b"x").unwrap_or_else(|e| panic!("{e}"));
        std::fs::create_dir(dir.path().join("d")).unwrap_or_else(|e| panic!("{e}"));
        std::os::unix::fs::symlink(&file, dir.path().join("l")).unwrap_or_else(|e| panic!("{e}"));
        std::os::unix::fs::symlink(dir.path().join("none"), dir.path().join("dangling"))
            .unwrap_or_else(|e| panic!("{e}"));
        let open = std::fs::File::open(dir.path()).unwrap_or_else(|e| panic!("{e}"));
        let fd = std::os::fd::OwnedFd::from(open);
        for name in ["f", "d", "l", "dangling", "none"] {
            let path = dir.path().join(name);
            let c = std::ffi::CString::new(Path::new(name).as_os_str().as_bytes())
                .unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(stat_at(&fd, &c), stat(&path), "{name}");
        }
        assert_eq!(stat(&dir.path().join("dangling")), Seen::Absent);
        assert!(matches!(stat(&dir.path().join("d")), Seen::Here(_)));
    }

    #[test]
    fn a_temporary_directory_is_local() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(remote(dir.path()), None);
    }

    #[test]
    fn facts_are_recorded_only_while_a_recording_lives() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let file = dir.path().join("a");
        std::fs::write(&file, b"x").unwrap_or_else(|e| panic!("{e}"));
        assert!(read(&file).is_ok());
        let rec = Recording::start();
        assert_eq!(read(&file).ok(), Some(b"x".to_vec()));
        assert!(!exists(&dir.path().join("b")));
        assert!(exists(&file));
        let (facts, spoiled) = rec.take();
        assert!(!spoiled);
        let paths: Vec<&Path> = facts.iter().map(|f| f.path.as_path()).collect();
        // The fact of the directory comes once for its two entries.
        assert_eq!(paths, [file.as_path(), dir.path()]);
        assert!(matches!(facts[0].seen, Seen::Here(fp) if fp.size == 1));
        drop(rec);
        assert!(exists(&file));
        assert!(with(|_| ()).is_none());
    }

    /// A directory that changes between two looks gives two facts: the
    /// skip of the same fact keeps both.
    #[test]
    fn a_directory_that_changes_between_two_looks_gives_two_facts() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let rec = Recording::start();
        assert!(!exists(&dir.path().join("a")));
        // Past the tick of the clock of the file system.
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(dir.path().join("b"), b"x").unwrap_or_else(|e| panic!("{e}"));
        assert!(!exists(&dir.path().join("c")));
        let (facts, _) = rec.take();
        let paths: Vec<&Path> = facts.iter().map(|f| f.path.as_path()).collect();
        assert_eq!(paths, [dir.path(), dir.path()]);
        assert_ne!(facts[0].seen, facts[1].seen);
    }

    #[test]
    fn a_missing_parent_is_a_fact_and_kept_facts_come_with_the_value() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let rec = Recording::start();
        let deep = dir.path().join("x").join("y");
        assert!(read(&deep).is_err());
        let kept = Kept::of(|| {
            let _ = exists(dir.path());
            spoil();
        });
        let (facts, spoiled) = rec.take();
        assert!(!spoiled);
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].path, dir.path().join("x"));
        assert_eq!(facts[0].seen, Seen::Absent);
        assert_eq!(kept.facts.len(), 1);
        kept.get();
        let (facts, spoiled) = rec.take();
        assert!(spoiled);
        assert_eq!(facts.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_file_is_absent_and_another_error_spoils() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let file = dir.path().join("a");
        std::fs::write(&file, b"x").unwrap_or_else(|e| panic!("{e}"));
        let rec = Recording::start();
        let (bytes, seen) = read_with_fp(&dir.path().join("none"));
        assert!(bytes.is_err());
        assert_eq!(seen, Seen::Absent);
        assert!(!rec.take().1);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000))
            .unwrap_or_else(|e| panic!("{e}"));
        // As root, the mode does not stop a read.
        if std::fs::read(&file).is_err() {
            let (bytes, seen) = read_with_fp(&file);
            assert!(bytes.is_err());
            assert!(matches!(seen, Seen::Error(_)), "{seen:?}");
            assert!(rec.take().1);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symbolic_link_has_its_own_fact() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let target = dir.path().join("t");
        std::fs::write(&target, b"x").unwrap_or_else(|e| panic!("{e}"));
        let link = dir.path().join("l");
        std::os::unix::fs::symlink(&target, &link).unwrap_or_else(|e| panic!("{e}"));
        let rec = Recording::start();
        assert!(exists(&link));
        let (facts, _) = rec.take();
        assert_eq!(facts.len(), 2);
        assert_eq!(facts[1].path, link);
        assert_eq!(facts[1].seen, stat(&target));
    }
}
