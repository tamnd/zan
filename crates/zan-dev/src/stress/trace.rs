//! A trace of the objects that went away, for a missing object in `add`.
//!
//! An add puts its objects into the store and then links them into a
//! project. The put makes each object young, so a prune must keep it for
//! the grace period. If the link finds no object, the trace tells why.
//!
//! The workers write two kinds of files to `trace/`:
//!
//! ```text
//! prune-<slot>-<gen>.txt:   <object> <now ms> <done ms>
//! missing-<slot>-<gen>.txt: <object> <start ms> <put ms> <fail ms> <state>
//! ```
//!
//! Each `prune` line is an object that a prune removed: `now` is the time
//! from which the prune measured the ages, and `done` is the time when the
//! prune ended. Each `missing` line is an object that an add did not find:
//! `start` is the start of the add, `put` the time just before its last
//! put of the object, and `fail` the time of the failure. `state` gives
//! the times of the object if it is in the store again. The times are
//! milliseconds after the Unix epoch.
//!
//! The put happens after `put`, so a prune with `now` before `put` plus
//! the grace period must keep the object. The trace does not have the
//! time of each delete, only the times of the prune. A prune that started
//! before `put` can have removed the copy of the object from before the
//! put, and then another prune removed the new copy. If that other prune
//! is in the trace, the check finds it too. A prune that failed or was
//! killed writes no lines, so it can be such an other prune. It can only
//! have kept to the grace period if it removed the object at least the
//! grace period after `put`, so before `fail` only in an add that took
//! that long.
//!
//! So a young object that a prune removed is a problem if the prune
//! started after `put`, or if the add failed in the grace period after
//! `put`. Otherwise the report gives it as a note.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use zan_store::{ObjectId, Pruned, Store};

use super::Result;

/// The name of the trace directory in the root of a run.
pub(super) const DIR: &str = "trace";

/// Milliseconds after the Unix epoch.
pub(super) fn ms(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// The name of an object in the trace: its id, with `.x` if executable.
fn key(id: &ObjectId, exec: bool) -> String {
    if exec {
        format!("{id}.x")
    } else {
        id.to_string()
    }
}

/// Add lines to a trace file of this worker.
fn append(root: &Path, kind: &str, slot: u64, generation: u64, text: &str) -> Result<()> {
    let dir = root.join(DIR);
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{kind}-{slot}-{generation}.txt"));
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(text.as_bytes())?;
    Ok(())
}

/// Write the objects that a prune removed.
pub(super) fn pruned(
    root: &Path,
    slot: u64,
    generation: u64,
    now: SystemTime,
    pruned: &Pruned,
) -> Result<()> {
    if pruned.removed.is_empty() {
        return Ok(());
    }
    let (now, done) = (ms(now), ms(SystemTime::now()));
    let lines: Vec<String> = pruned
        .removed
        .keys()
        .map(|(id, exec)| format!("{} {now} {done}\n", key(id, *exec)))
        .collect();
    append(root, "prune", slot, generation, &lines.concat())
}

/// The times of an object, or `gone`.
fn state(store: &Store, id: &ObjectId, exec: bool) -> String {
    let Ok(meta) = fs::symlink_metadata(store.object_path(id, exec)) else {
        return "gone".into();
    };
    let time =
        |t: std::io::Result<SystemTime>| t.map_or_else(|_| "-".into(), |t| ms(t).to_string());
    #[cfg(unix)]
    let changed = {
        use std::os::unix::fs::MetadataExt;
        let secs = u64::try_from(meta.ctime()).unwrap_or(0);
        (secs * 1000 + u64::try_from(meta.ctime_nsec()).unwrap_or(0) / 1_000_000).to_string()
    };
    #[cfg(not(unix))]
    let changed = String::from("-");
    format!(
        "created={} modified={} changed={changed}",
        time(meta.created()),
        time(meta.modified())
    )
}

/// The times of an add that did not find an object.
pub(super) struct Missing {
    /// The start of the add.
    pub(super) start: SystemTime,
    /// The time just before the last put of the object.
    pub(super) put: SystemTime,
}

/// Write an object that an add did not find.
pub(super) fn missing(
    root: &Path,
    slot: u64,
    generation: u64,
    store: &Store,
    (id, exec): (ObjectId, bool),
    times: &Missing,
) -> Result<()> {
    let text = format!(
        "{} {} {} {} {}\n",
        key(&id, exec),
        ms(times.start),
        ms(times.put),
        ms(SystemTime::now()),
        state(store, &id, exec)
    );
    append(root, "missing", slot, generation, &text)
}

/// A prune that removed an object.
struct Removal {
    worker: String,
    now: u64,
    done: u64,
}

/// The worker of a trace file, and its lines.
fn files(dir: &Path, kind: &str) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(out);
    };
    let mut paths: Vec<PathBuf> = entries
        .map(|e| e.map(|e| e.path()))
        .collect::<std::io::Result<_>>()?;
    paths.sort();
    for path in paths {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let Some(worker) = name
            .strip_prefix(kind)
            .and_then(|n| n.strip_prefix('-'))
            .and_then(|n| n.strip_suffix(".txt"))
        else {
            continue;
        };
        let worker = worker.to_owned();
        for line in fs::read_to_string(&path)?.lines() {
            out.push((worker.clone(), line.to_owned()));
        }
    }
    Ok(out)
}

/// The result of [`check`].
#[derive(Default)]
pub(super) struct Found {
    /// Each young object that a prune removed, and the details of each
    /// other missing object of an add that took less than the grace period.
    pub(super) problems: Vec<String>,
    /// Each young object that a prune removed, if the trace cannot show
    /// that it removed the copy from the put (see the module comment).
    pub(super) notes: Vec<String>,
}

/// Check each missing object against the prunes that removed it.
pub(super) fn check(root: &Path, grace_ms: u64) -> Result<Found> {
    let dir = root.join(DIR);
    let mut removals: HashMap<String, Vec<Removal>> = HashMap::new();
    for (worker, line) in files(&dir, "prune")? {
        let mut parts = line.split(' ');
        let (Some(object), Some(now), Some(done)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        removals
            .entry(object.to_owned())
            .or_default()
            .push(Removal {
                worker,
                now: now.parse()?,
                done: done.parse()?,
            });
    }
    let mut found = Found::default();
    for (worker, line) in files(&dir, "missing")? {
        let mut parts = line.splitn(5, ' ');
        let (Some(object), Some(start), Some(put), Some(fail), state) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next().unwrap_or("-"),
        ) else {
            continue;
        };
        let (start, put, fail): (u64, u64, u64) = (start.parse()?, put.parse()?, fail.parse()?);
        let at = |t: u64| format!("put {:+} ms", i128::from(t) - i128::from(put));
        let removed: Vec<&Removal> = removals
            .get(object)
            .into_iter()
            .flatten()
            .filter(|r| r.done >= put && r.now <= fail)
            .collect();
        let head = format!(
            "worker {worker}: add did not find object {object} at {}",
            at(fail)
        );
        let mut early = false;
        for r in removed.iter().filter(|r| r.now < put + grace_ms) {
            early = true;
            let text = format!(
                "{head}. The prune of worker {} with now at {} (done at {}) removed it in its grace period",
                r.worker,
                at(r.now),
                at(r.done)
            );
            if r.now >= put || fail < put + grace_ms {
                found.problems.push(format!("{text}. Now: {state}"));
            } else {
                found.notes.push(format!(
                    "{text}, or it removed the copy from before the put. Now: {state}"
                ));
            }
        }
        if !early && fail.saturating_sub(start) <= grace_ms {
            let seen: Vec<String> = removed
                .iter()
                .map(|r| format!("worker {} with now at {}", r.worker, at(r.now)))
                .collect();
            let seen = if seen.is_empty() {
                "none in the trace".to_owned()
            } else {
                seen.join(", ")
            };
            found.problems.push(format!(
                "{head}. Prunes that removed it after the put: {seen}. Now: {state}"
            ));
        }
    }
    Ok(found)
}
