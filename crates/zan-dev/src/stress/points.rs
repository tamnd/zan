//! The crash points of the stress test.
//!
//! A random kill seldom comes between two steps that follow each other at
//! once, such as a rename and the sync after it. So the code of the store
//! has named crash points ([`zan_fs::crash_point`]). The driver gives some
//! workers one of these points. Such a worker mostly runs the operation that
//! gets there. It stops at the point, and the driver kills it and counts the
//! point.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::Rng;
use super::worker::Op;

/// The variable that gives a worker its point.
pub(super) const VARIABLE: &str = "ZAN_TEST_CRASH_POINT";

/// The name of the directory in the root of a run with the files of the
/// workers that stopped at their point.
pub(super) const DIR: &str = "crash";

/// The points, each with the highest count for a worker and the operation
/// that gets there. With the count 40, the worker stops the first to the
/// 40th time that it gets there. A point that an operation reaches only once
/// has a low number, because a worker does not live long.
const POINTS: [(&str, u64, Op); 19] = [
    ("adopt-linked", 1, Op::Adopt),
    ("checkout-linked", 20, Op::Add),
    ("checkout-renamed", 2, Op::Add),
    ("checkout-synced", 2, Op::Add),
    ("install-adopted", 1, Op::Install),
    ("install-receipt", 1, Op::Install),
    ("install-unpacked", 1, Op::Install),
    ("object-named", 20, Op::Add),
    ("object-written", 20, Op::Add),
    ("prune-object", 10, Op::Prune),
    ("prune-tmp", 1, Op::Prune),
    ("prune-trash", 1, Op::Gc),
    ("prune-tree", 2, Op::Prune),
    ("publish-renamed", 1, Op::Adopt),
    ("publish-renewed", 1, Op::Adopt),
    ("publish-synced", 1, Op::Adopt),
    ("release-renamed", 1, Op::Gc),
    ("tree-named", 2, Op::Add),
    ("tree-written", 2, Op::Add),
];

/// The operation that gets to the point in the value of [`VARIABLE`], and
/// the name of the point.
pub(super) fn aim(value: &str) -> Option<(&'static str, Op)> {
    let name = value.split(':').next()?;
    POINTS
        .iter()
        .find(|(point, _, _)| *point == name)
        .map(|&(point, _, op)| (point, op))
}

/// The points of the running workers, and the kills at each point.
pub(super) struct Points {
    dir: PathBuf,
    rng: Rng,
    /// How many workers have a point at the same time.
    workers: u64,
    /// The slots of the workers with a point: the index of the point.
    armed: BTreeMap<u64, usize>,
    kills: [u64; POINTS.len()],
}

impl Points {
    pub(super) fn new(root: &Path, workers: u64, rng: Rng) -> Self {
        Self {
            dir: root.join(DIR),
            rng,
            workers,
            armed: BTreeMap::new(),
            kills: [0; POINTS.len()],
        }
    }

    fn file(&self, slot: u64, generation: u64) -> PathBuf {
        self.dir.join(format!("{slot}-{generation}"))
    }

    /// The value of [`VARIABLE`] for the next worker of `slot`, or `None` if
    /// enough other workers have a point. The point is one with the fewest
    /// kills, so that a rare point gets its share. No other worker has it,
    /// so that a rare point does not keep all the workers.
    pub(super) fn arm(&mut self, slot: u64, generation: u64) -> Option<OsString> {
        self.armed.remove(&slot);
        if self.armed.len() as u64 >= self.workers {
            return None;
        }
        let mut free: Vec<usize> = (0..POINTS.len()).collect();
        free.retain(|point| !self.armed.values().any(|armed| armed == point));
        let fewest = free.iter().map(|&point| self.kills[point]).min()?;
        let choice: Vec<usize> = free
            .into_iter()
            .filter(|&point| self.kills[point] == fewest)
            .collect();
        let pick = self.rng.below(choice.len() as u64);
        let point = choice[usize::try_from(pick).unwrap_or(0)];
        let (name, highest, _) = POINTS[point];
        let count = 1 + self.rng.below(highest);
        self.armed.insert(slot, point);
        let mut value = OsString::from(format!("{name}:{count}:"));
        value.push(self.file(slot, generation));
        Some(value)
    }

    /// Whether the worker waits at its point for the kill.
    pub(super) fn is_reached(&self, slot: u64, generation: u64) -> bool {
        self.armed.contains_key(&slot) && self.file(slot, generation).exists()
    }

    /// Count the kill of a worker at its point.
    pub(super) fn count(&mut self, slot: u64) {
        if let Some(point) = self.armed.remove(&slot) {
            self.kills[point] += 1;
        }
    }

    /// The kills at each point.
    pub(super) fn kills(&self) -> impl Iterator<Item = (&'static str, u64)> {
        POINTS.iter().map(|(name, _, _)| *name).zip(self.kills)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;

    use super::*;

    /// Add the names in each `crash_point("<name>")` under `dir`.
    fn names(dir: &Path, found: &mut Vec<String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                names(&path, found);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let text = fs::read_to_string(&path).unwrap();
                for call in text.split("crash_point(\"").skip(1) {
                    found.push(call.split('"').next().unwrap().to_owned());
                }
            }
        }
    }

    #[test]
    fn the_list_has_each_point_of_the_code_once() {
        let mut found = Vec::new();
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        for entry in fs::read_dir(crates).unwrap() {
            let dir = entry.unwrap().path();
            // The stress test has no Git packages. The tests of zan-git kill
            // a process at each of its points.
            let own = !dir.ends_with("zan-dev") && !dir.ends_with("zan-git");
            if dir.join("src").is_dir() && own {
                names(&dir.join("src"), &mut found);
            }
        }
        found.sort();
        let list: Vec<&str> = POINTS.iter().map(|(name, _, _)| *name).collect();
        assert_eq!(found, list);
    }

    #[test]
    fn each_point_gets_its_share() {
        let mut points = Points::new(Path::new("root"), 4, Rng::new(1));
        let mut seen = BTreeSet::new();
        for generation in 0..POINTS.len() as u64 {
            let value = points.arm(0, generation).unwrap().into_string().unwrap();
            seen.insert(value.split(':').next().unwrap().to_owned());
            points.count(0);
        }
        assert_eq!(seen.len(), POINTS.len());
        assert!(points.kills().all(|(_, kills)| kills == 1));
    }

    #[test]
    fn a_worker_reads_its_aim_from_the_variable() {
        let mut points = Points::new(Path::new("root"), 1, Rng::new(1));
        let value = points.arm(0, 0).unwrap().into_string().unwrap();
        let (name, _) = aim(&value).unwrap();
        assert!(value.starts_with(&format!("{name}:")));
        assert_eq!(aim("prune-tmp:1:/x"), Some(("prune-tmp", Op::Prune)));
        assert_eq!(aim("no-point:1:/x"), None);
    }

    #[test]
    fn only_some_workers_have_a_point() {
        let mut points = Points::new(Path::new("root"), 2, Rng::new(1));
        assert!(points.arm(0, 0).is_some());
        assert!(points.arm(1, 0).is_some());
        assert_eq!(points.arm(2, 0), None);
        // A worker that a random kill ended gives its place back.
        assert!(points.arm(1, 1).is_some());
        let mut none = Points::new(Path::new("root"), 0, Rng::new(1));
        assert_eq!(none.arm(0, 0), None);
    }
}
