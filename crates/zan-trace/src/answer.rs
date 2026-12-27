//! The kept answer of a whole run: the reports, with each fact that they
//! depend on.
//!
//! The reports of a run depend only on the key of the index, the targets
//! and the facts of the files: the module lists of the globs, the sources,
//! and the facts of the result of each module. A run whose facts are all
//! the same as those of a kept answer gives the same reports, so zan takes
//! them as they are. It looks at each fact once, with `fstatat` from its
//! directory on a few threads, and it reads no entry of the index.
//!
//! zan keeps an answer only for a run in which each module came from the
//! index or went to the new index, and each module list too, so the rules
//! of [`crate::index`] hold for each fact: no fact that is too new, none
//! on another device, no error. zan does not take or keep an answer when
//! Lake checks out the commit of a package first.
//!
//! # The file
//!
//! Beside the index, one file per set of targets: the name of the index,
//! `-answer-` and 16 hex digits of the targets. At most [`KEPT`] stay. The
//! frame is the frame of the index, with `ZANTANS\0` and a key that has
//! the targets too. The body has the facts by directory (each path and
//! name ends in a 0 byte, for `fstatat`), then the reports.

use std::collections::BTreeMap;
use std::ffi::CStr;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use sha2::{Digest as _, Sha256};
use zan_imports::Name;

use crate::codec::{self, In, Out};
use crate::index::{self, IndexConfig};
use crate::probe::{Fact, Seen};
use crate::workspace::{Report, Workspace};

const MAGIC: [u8; 8] = *b"ZANTANS\0";

/// The most answers beside one index.
const KEPT: usize = 8;

/// The most threads that look at the facts.
const THREADS: usize = 4;

/// Each thread looks at this many facts at least.
const PER_THREAD: usize = 1024;

/// The hex digits of the targets in the name of the file.
const DIGITS: usize = 16;

/// Where the answer for the targets of a workspace is, and its key.
#[derive(Debug)]
pub(crate) struct Place {
    path: PathBuf,
    key: [u8; 32],
}

impl Place {
    /// The answer for the targets of `ws`, beside the index of `config`
    /// with the key `index_key`.
    pub(crate) fn new(config: &IndexConfig, ws: &Workspace, index_key: &[u8; 32]) -> Option<Place> {
        let targets = format!("{:?}", ws.targets);
        let mut hex = String::new();
        for b in &Sha256::digest(targets.as_bytes())[..DIGITS / 2] {
            write!(hex, "{b:02x}").ok()?;
        }
        let mut name = OsString::from(config.path.file_name()?);
        name.push(format!("-answer-{hex}"));
        let mut key = Sha256::new();
        key.update(index_key);
        key.update(targets.as_bytes());
        Some(Place {
            path: config.path.with_file_name(name),
            key: key.finalize().into(),
        })
    }
}

/// Whether Lake checks out the commit of a package first: the files then
/// change before the build.
pub(crate) fn checks_out(ws: &Workspace) -> bool {
    ws.packages.iter().any(|p| {
        p.libs
            .iter()
            .chain(p.exes.iter().map(|e| &e.lib))
            .any(|l| l.checkout.is_some())
    })
}

/// The reports of the kept answer, if each of its facts is the same now,
/// with the count of facts. The error says why zan computes them.
pub(crate) fn take(place: &Place, now: SystemTime) -> Result<(Vec<Report>, usize), String> {
    let bytes = index::read_file(&place.path)?;
    let body = index::check(&bytes, MAGIC, &place.key, now)?;
    let damaged = || "the answer is damaged".to_owned();
    let mut r = In::new(&bytes[body]);
    let groups = read_groups(&mut r).ok_or_else(damaged)?;
    let facts = groups.iter().map(|g| g.names.len()).sum();
    if !all_same(&groups, facts) {
        return Err(format!("one of its {facts} facts changed"));
    }
    let reports = read_reports(&mut r).ok_or_else(damaged)?;
    Ok((reports, facts))
}

/// Keep the answer of a run: its reports, and the facts that they depend
/// on. The value is the size of the file; the error says why it was not
/// written.
pub(crate) fn write<'f>(
    place: &Place,
    start: SystemTime,
    facts: impl IntoIterator<Item = &'f Fact>,
    reports: &[Report],
) -> Result<usize, String> {
    let mut body = Out::default();
    put_groups(&mut body, facts)?;
    put_reports(&mut body, reports).ok_or("a report cannot be written")?;
    let size = index::write_file(&place.path, MAGIC, &place.key, start, &body.0)?;
    prune(&place.path);
    Ok(size)
}

/// The facts of one directory.
#[derive(Debug)]
struct Group<'a> {
    dir: &'a CStr,
    names: Vec<(&'a CStr, Seen)>,
}

fn put_groups<'f>(out: &mut Out, facts: impl IntoIterator<Item = &'f Fact>) -> Result<(), String> {
    let mut groups: BTreeMap<&[u8], BTreeMap<&[u8], Seen>> = BTreeMap::new();
    for f in facts {
        let shown = || f.path.display().to_string();
        let (dir, name) = split(&f.path)
            .ok_or_else(|| format!("zan cannot look at {} from its directory", shown()))?;
        if let Some(seen) = groups.entry(dir).or_default().insert(name, f.seen)
            && seen != f.seen
        {
            return Err(format!("{} changed in the run", shown()));
        }
    }
    // The sources first, those of the workspace before those of the
    // packages: a change is most likely there, and the check stops at the
    // first change.
    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_by_key(|(dir, names)| {
        let sources = names.keys().any(|n| n.ends_with(b".lean"));
        let package = dir
            .windows(7)
            .any(|w| is_separator(w[0]) && &w[1..6] == b".lake" && is_separator(w[6]));
        (!sources, package)
    });
    out.len(groups.len());
    for (dir, names) in groups {
        out.bytes(&[dir, b"\0"].concat());
        out.len(names.len());
        for (name, seen) in names {
            out.bytes(&[name, b"\0"].concat());
            index::put_seen(out, &seen);
        }
    }
    Ok(())
}

fn read_groups<'a>(r: &mut In<'a>) -> Option<Vec<Group<'a>>> {
    let n = r.len()?;
    let mut groups = Vec::with_capacity(n);
    for _ in 0..n {
        let dir = CStr::from_bytes_with_nul(r.bytes()?).ok()?;
        let n = r.len()?;
        let mut names = Vec::with_capacity(n);
        for _ in 0..n {
            let name = CStr::from_bytes_with_nul(r.bytes()?).ok()?;
            names.push((name, index::seen_of(r)?));
        }
        groups.push(Group { dir, names });
    }
    Some(groups)
}

fn is_separator(byte: u8) -> bool {
    std::path::is_separator(char::from(byte))
}

/// The directory and the name of an absolute path, if the path is the
/// directory, a separator and the name: then `fstatat` from the directory
/// is `stat` of the path.
fn split(path: &Path) -> Option<(&[u8], &[u8])> {
    let bytes = codec::path_bytes(path)?;
    let at = bytes.iter().rposition(|&b| is_separator(b))?;
    let name = &bytes[at + 1..];
    // The root keeps its separator: `/`, or `C:\` and not `C:`.
    let root = at == 0 || (cfg!(windows) && bytes[at - 1] == b':');
    let dir = &bytes[..at + usize::from(root)];
    let ok = path.is_absolute()
        && !matches!(name, b"" | b"." | b"..")
        && !bytes.contains(&0)
        && is_plain(bytes, name);
    ok.then_some((dir, name))
}

/// Whether each call of the system means the same file by `name`.
#[cfg(unix)]
fn is_plain(_: &[u8], _: &[u8]) -> bool {
    true
}

/// Whether each call of the system means the same file by `name`. In a
/// path with the prefix `\\?\`, a `/` is not a separator.
#[cfg(windows)]
fn is_plain(path: &[u8], name: &[u8]) -> bool {
    !(path.starts_with(br"\\?\") && path.contains(&b'/'))
        && std::str::from_utf8(name).is_ok_and(crate::probe::plain)
}

fn put_reports(out: &mut Out, reports: &[Report]) -> Option<()> {
    out.len(reports.len());
    for r in reports {
        let Report {
            module,
            package,
            library,
            trace,
            class,
            action,
            shows_log,
            warnings,
        } = r;
        out.name(module);
        for name in [package, library] {
            match name {
                None => out.u8(0),
                Some(n) => {
                    out.u8(1);
                    out.name(n);
                }
            }
        }
        match trace {
            None => out.u8(0),
            Some(p) => {
                out.u8(1);
                out.path(p).then_some(())?;
            }
        }
        out.class(class);
        out.bool(*shows_log);
        out.len(warnings.len());
        for w in warnings {
            out.str(w);
        }
        out.action(action).then_some(())?;
    }
    Some(())
}

fn read_reports(r: &mut In<'_>) -> Option<Vec<Report>> {
    let name = |r: &mut In<'_>| match r.u8()? {
        0 => Some(None::<Name>),
        1 => r.name().map(Some),
        _ => None,
    };
    let n = r.len()?;
    let mut reports = Vec::with_capacity(n);
    for _ in 0..n {
        let module = r.name()?;
        let package = name(r)?;
        let library = name(r)?;
        let trace = match r.u8()? {
            0 => None,
            1 => Some(r.path()?),
            _ => return None,
        };
        reports.push(Report {
            module,
            package,
            library,
            trace,
            class: r.class()?,
            shows_log: r.bool()?,
            warnings: {
                let n = r.len()?;
                (0..n).map(|_| r.string()).collect::<Option<_>>()?
            },
            action: r.action()?,
        });
    }
    r.is_done().then_some(reports)
}

/// Whether each fact of `groups` (`facts` in all) is the same now, with up
/// to [`THREADS`] threads, and no more threads than cores.
fn all_same(groups: &[Group<'_>], facts: usize) -> bool {
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let threads = THREADS.min(cores).min(facts.div_ceil(PER_THREAD)).max(1);
    let differs = AtomicBool::new(false);
    let work = |part: &[&Group<'_>]| {
        for g in part {
            if differs.load(Ordering::Relaxed) {
                return;
            }
            if !group_same(g) {
                differs.store(true, Ordering::Relaxed);
                return;
            }
        }
    };
    let parts = parts(groups, threads);
    std::thread::scope(|scope| {
        let mut left = Vec::new();
        for part in &parts[1..] {
            if std::thread::Builder::new()
                .spawn_scoped(scope, || work(part))
                .is_err()
            {
                left.push(part);
            }
        }
        // This thread works too, so all is done even if the system cannot
        // make a thread.
        work(&parts[0]);
        for part in left {
            work(part);
        }
    });
    !differs.load(Ordering::Relaxed)
}

/// `groups` in `n` parts with about the same count of facts. Each part
/// keeps the order of the groups, so that each thread looks at the
/// sources first.
fn parts<'g, 'a>(groups: &'g [Group<'a>], n: usize) -> Vec<Vec<&'g Group<'a>>> {
    let mut parts: Vec<(usize, Vec<&Group<'a>>)> = vec![(0, Vec::new()); n.max(1)];
    for g in groups {
        if let Some(part) = parts.iter_mut().min_by_key(|(facts, _)| *facts) {
            part.0 += g.names.len().max(1);
            part.1.push(g);
        }
    }
    parts.into_iter().map(|(_, part)| part).collect()
}

/// Whether each fact of one directory is the same now. A directory that
/// is not there has no entry; any other error is a change.
#[cfg(unix)]
#[allow(unsafe_code, reason = "std has no openat or fstatat")]
fn group_same(g: &Group<'_>) -> bool {
    use std::os::fd::{FromRawFd as _, OwnedFd};
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
    // SAFETY: `g.dir` ends in a 0 byte, and `open` does not keep it.
    let fd = unsafe { libc::open(g.dir.as_ptr(), flags) };
    if fd < 0 {
        let gone = std::io::Error::last_os_error().kind() == std::io::ErrorKind::NotFound;
        return gone && g.names.iter().all(|(_, seen)| *seen == Seen::Absent);
    }
    // SAFETY: `fd` is a new descriptor that nothing else owns.
    let dir = unsafe { OwnedFd::from_raw_fd(fd) };
    g.names
        .iter()
        .all(|(name, seen)| crate::probe::stat_at(&dir, name) == *seen)
}

/// Whether each fact of one directory is the same now. A directory that
/// is not there has no entry; any other error is a change.
#[cfg(windows)]
fn group_same(g: &Group<'_>) -> bool {
    let Ok(dir) = g.dir.to_str() else {
        return false;
    };
    match crate::probe::OpenDir::open(Path::new(dir)) {
        Ok(dir) => g
            .names
            .iter()
            .all(|(name, seen)| name.to_str().is_ok_and(|name| dir.stat(name) == *seen)),
        Err(e) => {
            e.kind() == std::io::ErrorKind::NotFound
                && g.names.iter().all(|(_, seen)| *seen == Seen::Absent)
        }
    }
}

/// Take away the oldest answers beside the index, so that at most
/// [`KEPT`] stay.
fn prune(path: &Path) {
    let Some(dir) = path.parent() else {
        return;
    };
    let Some(mine) = path
        .file_name()
        .and_then(|n| codec::path_bytes(Path::new(n)))
    else {
        return;
    };
    let prefix = &mine[..mine.len().saturating_sub(DIGITS)];
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut answers: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter(|e| {
            codec::path_bytes(Path::new(&e.file_name()))
                .is_some_and(|n| n.len() == mine.len() && n.starts_with(prefix))
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    if answers.len() <= KEPT {
        return;
    }
    answers.sort();
    for (_, old) in &answers[..answers.len() - KEPT] {
        // An answer that stays costs only room: each fact is checked.
        zan_fs::remove_file(old).ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch::Action;
    use crate::workspace::Class;

    #[cfg(windows)]
    #[test]
    fn a_path_is_split_only_if_the_parts_give_it_back() {
        let ok = |p: &str, d: &str, n: &str| {
            assert_eq!(
                split(Path::new(p)),
                Some((d.as_bytes(), n.as_bytes())),
                "{p}"
            );
        };
        ok(r"C:\a\b/c", r"C:\a\b", "c");
        ok(r"C:\c", r"C:\", "c");
        ok(r"\\?\C:\a\c", r"\\?\C:\a", "c");
        for bad in [
            "c",
            r"a\c",
            r"C:\",
            r"C:c",
            r"C:\a\",
            r"C:\a\..",
            r"C:\a\nul",
            r"\\?\C:\a/c",
        ] {
            assert_eq!(split(Path::new(bad)), None, "{bad}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_path_is_split_only_if_the_parts_give_it_back() {
        let ok = |p: &str, d: &str, n: &str| {
            assert_eq!(
                split(Path::new(p)),
                Some((d.as_bytes(), n.as_bytes())),
                "{p}"
            );
        };
        ok("/a/b/c", "/a/b", "c");
        ok("/c", "/", "c");
        ok("/a/./c", "/a/.", "c");
        for bad in ["c", "a/c", "/", "/a/", "/a/.", "/a/..", "/a//"] {
            assert_eq!(split(Path::new(bad)), None, "{bad}");
        }
    }

    #[test]
    fn the_parts_have_each_group_once() {
        let names = |n: usize| {
            (0..n)
                .map(|_| (c"x", Seen::Absent))
                .collect::<Vec<(&CStr, Seen)>>()
        };
        let groups: Vec<Group<'_>> = [5, 1, 1, 7, 2, 0, 3]
            .into_iter()
            .map(|n| Group {
                dir: c"/d",
                names: names(n),
            })
            .collect();
        for n in 0..10 {
            let parts = parts(&groups, n);
            assert_eq!(parts.len(), n.max(1));
            assert_eq!(parts.iter().map(Vec::len).sum::<usize>(), groups.len());
            let most = parts
                .iter()
                .map(|p| p.iter().map(|g| g.names.len()).sum::<usize>())
                .max();
            assert!(n < 2 || most <= Some(10), "{n}: {most:?}");
        }
    }

    #[test]
    fn an_answer_comes_back_while_its_facts_stay() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let file = dir.path().join("f");
        std::fs::write(&file, b"x").unwrap_or_else(|e| panic!("{e}"));
        let facts = [
            Fact {
                path: file.clone(),
                seen: crate::probe::stat(&file),
            },
            Fact {
                path: dir.path().join("none"),
                seen: Seen::Absent,
            },
            Fact {
                path: dir.path().join("no-dir").join("none"),
                seen: Seen::Absent,
            },
        ];
        let reports = vec![Report {
            module: Name::parse("A.B"),
            package: Some(Name::parse("p")),
            library: None,
            trace: Some(dir.path().join("A").join("B.trace")),
            class: Class::NoTrace,
            action: Action::Builds("no trace".to_owned()),
            shows_log: true,
            warnings: vec!["w".to_owned(), "x `y`".to_owned()],
        }];
        let place = Place {
            path: dir.path().join("index-answer-0123456789abcdef"),
            key: [3; 32],
        };
        let now = SystemTime::now();
        write(&place, now, &facts, &reports).unwrap_or_else(|e| panic!("{e}"));
        let (back, n) = take(&place, now).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((format!("{back:?}"), n), (format!("{reports:?}"), 3));
        let other = Place {
            path: place.path.clone(),
            key: [4; 32],
        };
        assert!(take(&other, now).is_err());
        // A cut or damaged answer is not taken.
        let good = std::fs::read(&place.path).unwrap_or_else(|e| panic!("{e}"));
        let mut flipped = good.clone();
        flipped[good.len() / 2] ^= 1;
        for bad in [
            &good[..good.len() - 1],
            &good[..good.len() / 2],
            &flipped[..],
        ] {
            std::fs::write(&place.path, bad).unwrap_or_else(|e| panic!("{e}"));
            assert!(take(&place, now).is_err());
        }
        std::fs::write(&place.path, &good).unwrap_or_else(|e| panic!("{e}"));
        assert!(take(&place, now).is_ok());
        std::fs::write(dir.path().join("none"), b"").unwrap_or_else(|e| panic!("{e}"));
        assert!(take(&place, now).is_err());
        let twice = [
            facts[0].clone(),
            Fact {
                path: file,
                seen: Seen::Absent,
            },
        ];
        assert!(write(&place, now, &twice, &reports).is_err());
    }

    #[test]
    fn only_the_newest_answers_stay() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let place = |i: usize| Place {
            path: dir.path().join(format!("index-answer-{i:016x}")),
            key: [1; 32],
        };
        let other = dir.path().join("index");
        std::fs::write(&other, b"").unwrap_or_else(|e| panic!("{e}"));
        for i in 0..KEPT + 3 {
            write(&place(i), SystemTime::now(), &[], &[]).unwrap_or_else(|e| panic!("{e}"));
        }
        let left = std::fs::read_dir(dir.path())
            .unwrap_or_else(|e| panic!("{e}"))
            .count();
        assert_eq!(left, KEPT + 1);
        assert!(other.exists() && place(KEPT + 2).path.exists());
    }
}
