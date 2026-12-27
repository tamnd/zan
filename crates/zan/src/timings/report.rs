//! The numbers of the report: the row of each job in the chart, the
//! longest chain of imports, the sums, and the JSON file.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use zan_imports::Name;
use zan_plan::Loaded;

use super::{By, Job};
use crate::gate::Planned;

/// The jobs of a build, in the order of their start.
#[derive(Debug)]
pub(super) struct Report {
    /// The name of the project.
    pub(super) project: String,
    /// The tag of the Lean release, if zan planned the build.
    pub(super) lean: Option<String>,
    /// The start of zan, in milliseconds of Unix time.
    pub(super) started: u64,
    /// The time from the start of zan to the end of the build.
    pub(super) wall: Duration,
    pub(super) rows: Vec<Row>,
    /// The number of lanes that [`Row::lane`] uses.
    pub(super) lanes: u32,
    /// The time of the longest chain of imports, if zan knows the imports.
    pub(super) chain: Option<Duration>,
}

/// A job with what the report adds.
#[derive(Debug, Clone)]
pub(super) struct Row {
    pub(super) job: Job,
    pub(super) package: Option<String>,
    /// Why the plan builds the module.
    pub(super) reason: Option<String>,
    /// The line of the chart. Two jobs of a lane do not overlap.
    pub(super) lane: u32,
    pub(super) on_chain: bool,
}

impl Report {
    pub(super) fn new(
        mut jobs: Vec<Job>,
        wall: Duration,
        started: SystemTime,
        root: &Path,
        planned: Option<&Planned>,
    ) -> Report {
        jobs.sort_by(|a, b| (a.start, &a.name).cmp(&(b.start, &b.name)));
        let (lanes, count) = lanes(&jobs);
        let entries: HashMap<String, &zan_plan::Entry> = planned
            .iter()
            .flat_map(|p| p.plan.may_build.iter().chain(&p.plan.builds))
            .map(|entry| (entry.module.to_string(), entry))
            .collect();
        let mut rows: Vec<Row> = jobs
            .into_iter()
            .zip(lanes)
            .map(|(job, lane)| {
                let entry = entries.get(&job.name);
                Row {
                    package: entry.and_then(|e| e.package.as_ref()).map(Name::to_string),
                    reason: entry.map(|e| e.reason.clone()),
                    job,
                    lane,
                    on_chain: false,
                }
            })
            .collect();
        let loaded = planned.map(|p| &p.project.loaded);
        let chain = loaded.map(|loaded| {
            let walls: Vec<Duration> = rows.iter().map(|row| row.job.wall).collect();
            let chain = longest_chain(&walls, &imports(&rows, loaded));
            for &i in &chain {
                rows[i].on_chain = true;
            }
            chain.into_iter().map(|i| walls[i]).sum()
        });
        Report {
            project: loaded
                .and_then(|loaded| loaded.workspace.packages.first())
                .map(|package| package.name.to_string_unescaped())
                .or_else(|| Some(root.file_name()?.to_string_lossy().into_owned()))
                .unwrap_or_default(),
            lean: loaded.map(|loaded| loaded.workspace.tag.clone()),
            started: started
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, millis),
            wall,
            rows,
            lanes: count,
            chain,
        }
    }

    /// `modules`, or `jobs` if some of them are other files.
    pub(super) fn nouns(&self) -> &'static str {
        if self.rows.iter().any(|row| row.job.name.contains(':')) {
            "jobs"
        } else {
            "modules"
        }
    }

    /// The `n` rows with the largest `key`, largest first. A row with no
    /// key is not in the list.
    pub(super) fn top<K: Ord>(&self, n: usize, key: impl Fn(&Row) -> Option<K>) -> Vec<&Row> {
        let mut rows: Vec<(K, &Row)> = self
            .rows
            .iter()
            .filter_map(|row| Some((key(row)?, row)))
            .collect();
        rows.sort_by(|a, b| b.0.cmp(&a.0));
        rows.into_iter().take(n).map(|(_, row)| row).collect()
    }

    pub(super) fn failed(&self) -> usize {
        self.rows.iter().filter(|row| row.job.failed).count()
    }

    /// The sum of the times of all jobs.
    pub(super) fn work(&self) -> Duration {
        self.rows.iter().map(|row| row.job.wall).sum()
    }

    /// The CPU time of all jobs, if zan knows it for each.
    pub(super) fn cpu(&self) -> Option<Duration> {
        self.rows.iter().map(|row| cpu(&row.job)).sum()
    }

    /// Whether Lake did some of the jobs.
    pub(super) fn has_lake(&self) -> bool {
        self.rows.iter().any(|row| row.job.by == By::Lake)
    }

    /// The average number of jobs that ran at the same time, from the
    /// start of the first to the end of the last.
    pub(super) fn parallelism(&self) -> f64 {
        let start = self.rows.first().map_or(Duration::ZERO, |r| r.job.start);
        let end = self.rows.iter().map(|r| r.job.end()).max();
        let span = end.unwrap_or_default().saturating_sub(start).as_secs_f64();
        if span > 0.0 {
            self.work().as_secs_f64() / span
        } else {
            1.0
        }
    }

    /// The data of the report. The fields stay the same while `zan` is 1.
    pub(super) fn json(&self) -> Value {
        let jobs: Vec<Value> = self
            .rows
            .iter()
            .map(|row| {
                let job = &row.job;
                json!({
                    "name": job.name,
                    "package": row.package,
                    "state": if job.failed { "failed" } else { "built" },
                    "by": match job.by { By::Zan => "zan", By::Lake => "lake" },
                    "reason": row.reason,
                    "queued_ms": job.wait.map(millis),
                    "start_ms": millis(job.start),
                    "elapsed_ms": millis(job.wall),
                    "user_ms": job.usage.user.map(millis),
                    "system_ms": job.usage.system.map(millis),
                    "peak_rss_bytes": job.usage.peak_memory,
                    "on_longest_chain": self.chain.map(|_| row.on_chain),
                })
            })
            .collect();
        json!({
            "zan": 1,
            "version": crate::VERSION,
            "project": self.project,
            "lean": self.lean,
            "started_unix_ms": self.started,
            "elapsed_ms": millis(self.wall),
            "sum_ms": millis(self.work()),
            "cpu_ms": self.cpu().map(millis),
            "longest_chain_ms": self.chain.map(millis),
            "failed": self.failed(),
            "jobs": jobs,
        })
    }
}

/// The CPU time of a job.
pub(super) fn cpu(job: &Job) -> Option<Duration> {
    Some(job.usage.user? + job.usage.system?)
}

fn millis(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

/// The lane of each job, and the number of lanes. `jobs` is in the order
/// of the start. A job gets the first lane that is free.
fn lanes(jobs: &[Job]) -> (Vec<u32>, u32) {
    let mut ends: Vec<Duration> = Vec::new();
    let lanes = jobs
        .iter()
        .map(|job| {
            let free = ends.iter().position(|&end| end <= job.start);
            let lane = free.unwrap_or(ends.len());
            if lane == ends.len() {
                ends.push(Duration::ZERO);
            }
            ends[lane] = job.end();
            u32::try_from(lane).unwrap_or(u32::MAX)
        })
        .collect();
    (lanes, u32::try_from(ends.len()).unwrap_or(u32::MAX))
}

/// For each row, the rows that it imports, from the sources as they are
/// after the build. An import that was not built has no row. A row that is
/// no module, or whose source zan cannot read, has no imports.
fn imports(rows: &[Row], loaded: &Loaded) -> Vec<Vec<usize>> {
    let index: HashMap<&str, usize> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| (row.job.name.as_str(), i))
        .collect();
    rows.iter()
        .map(|row| {
            let header = source(row, loaded).and_then(|text| zan_imports::parse(&text).ok());
            let mut found: Vec<usize> = header
                .iter()
                .flat_map(|header| &header.imports)
                .filter_map(|import| index.get(import.module.to_string().as_str()).copied())
                .collect();
            found.sort_unstable();
            found.dedup();
            found
        })
        .collect()
}

/// The text of the source of the module `row`.
fn source(row: &Row, loaded: &Loaded) -> Option<String> {
    if row.job.name.contains(':') {
        return None;
    }
    let file = zan_cache_mathlib::hash::module_path(&Name::parse(&row.job.name), "lean");
    let of_row = |name: &Name| row.package.as_ref().is_none_or(|p| *p == name.to_string());
    let packages = loaded.workspace.packages.iter();
    packages
        .filter(|package| of_row(&package.name))
        .flat_map(|p| p.libs.iter().chain(p.exes.iter().map(|exe| &exe.lib)))
        .find_map(|lib| std::fs::read_to_string(lib.src_dir.join(&file)).ok())
}

/// The chain of jobs, from the first import to the last module, whose times
/// have the largest sum. `imports` has the imports of each job. Jobs that
/// import each other in a circle are in no chain.
fn longest_chain(walls: &[Duration], imports: &[Vec<usize>]) -> Vec<usize> {
    let mut users: Vec<Vec<usize>> = vec![Vec::new(); walls.len()];
    let mut missing: Vec<usize> = imports.iter().map(Vec::len).collect();
    for (i, list) in imports.iter().enumerate() {
        for &import in list {
            users[import].push(i);
        }
    }
    // The time of the longest chain that ends with each job, and the job
    // before it in this chain.
    let mut best: Vec<(Duration, Option<usize>)> = vec![(Duration::ZERO, None); walls.len()];
    let mut ready: Vec<usize> = (0..walls.len()).filter(|&i| missing[i] == 0).collect();
    let mut last: Option<usize> = None;
    while let Some(i) = ready.pop() {
        best[i].0 += walls[i];
        if last.is_none_or(|l| (best[i].0, Reverse(i)) > (best[l].0, Reverse(l))) {
            last = Some(i);
        }
        for &user in &users[i] {
            if best[i].0 > best[user].0 {
                best[user] = (best[i].0, Some(i));
            }
            missing[user] -= 1;
            if missing[user] == 0 {
                ready.push(user);
            }
        }
    }
    let mut chain = Vec::new();
    while let Some(i) = last {
        chain.push(i);
        last = best[i].1;
    }
    chain.reverse();
    chain
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use zan_build::Usage;

    /// A row of a job of Lake that starts at `start` ms and takes `wall` ms.
    pub(in crate::timings) fn row(name: &str, start: u64, wall: u64) -> Row {
        Row {
            job: Job {
                name: name.to_owned(),
                failed: false,
                by: By::Lake,
                wait: None,
                start: Duration::from_millis(start),
                wall: Duration::from_millis(wall),
                usage: Usage::default(),
            },
            package: None,
            reason: None,
            lane: 0,
            on_chain: false,
        }
    }

    pub(in crate::timings) fn report(rows: Vec<Row>, wall: u64) -> Report {
        let jobs = rows.into_iter().map(|row| row.job).collect();
        let wall = Duration::from_millis(wall);
        let started = SystemTime::UNIX_EPOCH + Duration::from_secs(5);
        Report::new(jobs, wall, started, Path::new("/w/demo"), None)
    }

    #[test]
    fn jobs_of_a_lane_do_not_overlap() {
        let report = report(
            vec![
                row("C", 10, 5),
                row("A", 0, 10),
                row("B", 5, 20),
                row("D", 12, 1),
            ],
            30,
        );
        let lanes: Vec<(&str, u32)> = report
            .rows
            .iter()
            .map(|row| (row.job.name.as_str(), row.lane))
            .collect();
        assert_eq!(lanes, [("A", 0), ("B", 1), ("C", 0), ("D", 2)]);
        assert_eq!(report.lanes, 3);
        // 36 ms of work from 0 to 25 ms.
        assert!((report.parallelism() - 1.44).abs() < 1e-9);
    }

    #[test]
    fn the_longest_chain_is_the_one_with_the_most_time() {
        let walls = |list: &[u64]| -> Vec<Duration> {
            list.iter().copied().map(Duration::from_millis).collect()
        };
        // 3 imports 1 and 2, which import 0. 4 imports nothing.
        let imports = [vec![], vec![0], vec![0], vec![1, 2], vec![]];
        assert_eq!(
            longest_chain(&walls(&[1, 5, 9, 1, 10]), &imports),
            [0, 2, 3]
        );
        assert_eq!(longest_chain(&walls(&[1, 5, 9, 1, 12]), &imports), [4]);
        assert_eq!(longest_chain(&[], &[]), [0usize; 0]);
        // A circle ends too.
        let circle = [vec![1], vec![0], vec![]];
        assert_eq!(longest_chain(&walls(&[9, 9, 1]), &circle), [2]);
    }

    #[test]
    fn the_json_has_null_for_what_zan_does_not_know() {
        let mut known = row("B", 5, 20);
        known.job.by = By::Zan;
        known.job.usage.peak_memory = Some(7);
        let data = report(vec![row("A", 0, 10), known], 30).json();
        assert_eq!(data["zan"], 1);
        assert_eq!(data["project"], "demo");
        assert_eq!(data["started_unix_ms"], 5000);
        assert_eq!(data["elapsed_ms"], 30);
        assert_eq!(data["sum_ms"], 30);
        assert_eq!(data["cpu_ms"], Value::Null);
        assert_eq!(data["longest_chain_ms"], Value::Null);
        assert_eq!(data["jobs"][0]["by"], "lake");
        assert_eq!(data["jobs"][0]["peak_rss_bytes"], Value::Null);
        assert_eq!(data["jobs"][0]["on_longest_chain"], Value::Null);
        assert_eq!(data["jobs"][1]["peak_rss_bytes"], 7);
        assert_eq!(data["jobs"][1]["start_ms"], 5);
    }

    #[test]
    fn the_top_leaves_out_rows_with_no_value() {
        let mut rows = vec![row("A", 0, 10), row("B", 5, 20), row("C", 6, 15)];
        rows[0].job.usage.peak_memory = Some(1);
        let report = report(rows, 30);
        let names = |rows: Vec<&Row>| -> Vec<String> {
            rows.iter().map(|row| row.job.name.clone()).collect()
        };
        assert_eq!(names(report.top(2, |r| Some(r.job.wall))), ["B", "C"]);
        assert_eq!(names(report.top(9, |r| r.job.usage.peak_memory)), ["A"]);
    }
}
