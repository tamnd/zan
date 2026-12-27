//! `zan build --timings`: when each module was built, and what it took.
//!
//! The [`Recorder`] collects one [`Job`] for each module that is built. It
//! gets them from the build engine of zan, or from the output of Lake:
//! when stdout is a pipe, Lake prints one line for each job that it ran,
//! such as `✔ [3/8] Built Demo.Basic (1.2s)`. So the report needs no
//! change in Lake and works with each Lean release that zan supports.
//!
//! The two sources do not know the same things:
//!
//! - The engine knows how long a module waited, its CPU time and the most
//!   memory that its `lean` used.
//! - Lake tells only the time. It prints a line up to 0.1 s after the end
//!   of the job, and rounds the time. A time from 1.95 s to 1.999 s comes
//!   as `1.0s`, because `Lake.Build.Run` loses the carry, and the same for
//!   each other whole second.
//!
//! After the build, zan writes `.lake/zan/timings.html` and
//! `.lake/zan/timings.json` in the workspace. The report also has the
//! reason of the plan for each module, and the longest chain of imports:
//! the chain of built modules whose times have the largest sum. The build
//! cannot take less time than this chain, with any number of CPUs.

mod page;
mod report;

use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use zan_build::{Event, Kind, Usage};
use zan_output::format;

use crate::Output;
use crate::gate::Planned;
use report::{Report, Row};

/// The modules that zan lists after the build.
const SHOWN: usize = 10;

/// Something that the build made: a module, or a file such as an object
/// file or an executable.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Job {
    /// The name as Lake writes it, such as `Demo.Basic` or `demo:exe`.
    name: String,
    failed: bool,
    by: By,
    /// The time from the end of the last import to the start.
    wait: Option<Duration>,
    /// The start, from the start of zan.
    start: Duration,
    wall: Duration,
    usage: Usage,
}

impl Job {
    fn end(&self) -> Duration {
        self.start + self.wall
    }
}

/// The program that did a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum By {
    /// The build engine of zan.
    Zan,
    Lake,
}

/// Collects the jobs of a build.
#[derive(Debug)]
pub(crate) struct Recorder {
    start: Instant,
    started: SystemTime,
    jobs: Mutex<Vec<Job>>,
}

impl Recorder {
    pub(crate) fn new() -> Recorder {
        Recorder {
            start: Instant::now(),
            started: SystemTime::now(),
            jobs: Mutex::new(Vec::new()),
        }
    }

    /// Add a module of the engine, if the engine built it.
    pub(crate) fn event(&self, event: &Event<'_>) {
        if event.kind == Kind::Replayed {
            return;
        }
        let time = &event.time;
        self.add(Job {
            name: format!("{}{}", event.module, event.facet),
            failed: event.kind == Kind::Failed,
            by: By::Zan,
            wait: Some(time.start.duration_since(time.ready)),
            start: time.start.duration_since(self.start),
            wall: time.end.duration_since(time.start),
            usage: time.usage,
        });
    }

    /// Add the job of a line that Lake has just printed, if it is one.
    pub(crate) fn line(&self, line: &str) {
        let Some((name, failed, wall)) = lake_job(line) else {
            return;
        };
        self.add(Job {
            name: name.to_owned(),
            failed,
            by: By::Lake,
            wait: None,
            start: self.start.elapsed().saturating_sub(wall),
            wall,
            usage: Usage::default(),
        });
    }

    fn add(&self, job: Job) {
        self.jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(job);
    }

    /// Write the report of the build into the workspace at `root`, and
    /// list the slowest modules. If nothing was built, the report of the
    /// last build stays. A report that zan cannot write does not change
    /// the result of the build.
    pub(crate) fn finish(self, root: &Path, planned: Option<&Planned>, out: &Output) {
        let wall = self.start.elapsed();
        let jobs = self
            .jobs
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        if jobs.is_empty() {
            out.note("nothing was built, so zan wrote no report of the times");
            return;
        }
        let report = Report::new(jobs, wall, self.started, root, planned);
        let dir = root.join(".lake").join("zan");
        let html = dir.join("timings.html");
        let json = format!("{:#}\n", report.json());
        let written = std::fs::create_dir_all(&dir)
            .map_err(|e| e.to_string())
            .and_then(|()| {
                zan_fs::write_atomic(&html, page::html(&report).as_bytes())
                    .and_then(|()| zan_fs::write_atomic(&dir.join("timings.json"), json.as_bytes()))
                    .map_err(|e| e.to_string())
            });
        list(&report, out);
        match written {
            Ok(()) => out.summary(&format!("Wrote the report to {}", html.display())),
            Err(why) => out.warn(&format!("zan cannot write the report of the times: {why}")),
        }
    }
}

/// List the slowest jobs of the report.
fn list(report: &Report, out: &Output) {
    let rows = report.top(SHOWN, |row| Some(row.job.wall));
    out.summary(&format!("The slowest {}:", report.nouns()));
    for row in rows {
        out.summary(&listed(row));
    }
}

fn listed(row: &Row) -> String {
    let time = format::duration(row.job.wall);
    let name = &row.job.name;
    let failed = if row.job.failed { " (failed)" } else { "" };
    match row.job.usage.peak_memory {
        Some(bytes) => format!("{time:>8}  {:>9}  {name}{failed}", format::bytes(bytes)),
        None => format!("{time:>8}  {name}{failed}"),
    }
}

/// The name, whether it failed, and the time of the job that Lake reports
/// in `line` (`Monitor.reportJob` in `src/lake/Lake/Build/Run.lean`).
fn lake_job(line: &str) -> Option<(&str, bool, Duration)> {
    let (icon, rest) = line.split_once(' ')?;
    let failed = match icon {
        "✖" => true,
        "✔" | "⚠" | "ℹ" => false,
        _ => return None,
    };
    let (_, rest) = rest.strip_prefix('[')?.split_once("] ")?;
    let rest = rest.strip_prefix("(Optional) ").unwrap_or(rest);
    let named = ["Built ", "Building "]
        .iter()
        .find_map(|verb| rest.strip_prefix(verb))?;
    let (name, time) = named.strip_suffix(')')?.rsplit_once(" (")?;
    Some((name, failed, lake_time(time)?))
}

/// The time that Lake writes as `12ms`, `1.2s` or `12s`.
fn lake_time(text: &str) -> Option<Duration> {
    if let Some(ms) = text.strip_suffix("ms") {
        return ms.parse().ok().map(Duration::from_millis);
    }
    let text = text.strip_suffix('s')?;
    let (secs, tenths) = text.split_once('.').unwrap_or((text, "0"));
    let tenths: u64 = tenths.parse().ok().filter(|&t| t < 10)?;
    let ms = secs.parse::<u64>().ok()?.checked_mul(1000)?;
    Some(Duration::from_millis(ms.checked_add(tenths * 100)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lines_of_lake_are_jobs() {
        let ms = Duration::from_millis;
        for (line, job) in [
            (
                "✔ [3/8] Built Demo.Basic (1.2s)",
                ("Demo.Basic", false, 1200),
            ),
            ("⚠ [12/3573] Built Demo (871ms)", ("Demo", false, 871)),
            (
                "✖ [4/8] Building Demo.Bad (25s)",
                ("Demo.Bad", true, 25_000),
            ),
            (
                "ℹ [4/8] (Optional) Built a:exe (2.0s)",
                ("a:exe", false, 2000),
            ),
            (
                "✔ [4/8] Built Demo:c.o (without exports) (31ms)",
                ("Demo:c.o (without exports)", false, 31),
            ),
        ] {
            assert_eq!(lake_job(line), Some((job.0, job.1, ms(job.2))), "{line}");
        }
        for line in [
            "",
            "✔",
            "✔ [3/8] Built Demo.Basic",
            "⚠ [3/8] Replayed Demo.Basic",
            "✔ [3/8] Built Demo.Basic (fast)",
            "✔ [3/8] Built Demo.Basic (1.25s)",
            "✔ [3/8] Built Demo.Basic (99999999999999999999s)",
            "warning: Demo.lean:1:4: unused variable (12ms)",
            "Build completed successfully (8 jobs).",
        ] {
            assert_eq!(lake_job(line), None, "{line}");
        }
    }

    #[test]
    fn a_line_of_lake_starts_its_time_before_it_came() {
        let recorder = Recorder::new();
        recorder.line("✔ [1/1] Built A (0ms)");
        // zan has not run for 10 s, so the start is the start of zan.
        recorder.line("✖ [1/1] Building B (10s)");
        let jobs = recorder.jobs.into_inner().unwrap();
        assert_eq!(jobs[0].by, By::Lake);
        assert!(!jobs[0].failed && jobs[1].failed);
        assert_eq!(jobs[1].start, Duration::ZERO);
    }

    #[test]
    fn the_list_shows_memory_only_when_zan_knows_it() {
        let mut row = report::tests::row("Demo.Basic", 0, 4100);
        assert_eq!(listed(&row), "    4.1s  Demo.Basic");
        row.job.usage.peak_memory = Some(3 << 29);
        row.job.failed = true;
        assert_eq!(listed(&row), "    4.1s    1.5 GiB  Demo.Basic (failed)");
    }
}
