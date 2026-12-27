//! The report as one HTML file that needs no other file and no network.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use zan_output::format;

use super::report::{Report, Row, cpu};

const CSS: &str = include_str!("page.css");
const JS: &str = include_str!("page.js");

/// The width of the charts in the units of the SVG.
const WIDTH: f64 = 1072.0;

/// The height of the time axis above a chart.
const AXIS: f64 = 24.0;

/// The rows of a table.
const TOP: usize = 10;

/// The parts of the memory chart. The chart has the largest value of each
/// part, so that a large build does not make a large page.
const PARTS: u32 = 400;

/// The page of the report.
pub(super) fn html(report: &Report) -> String {
    let project = escape(&report.project);
    let mut page = format!(
        "<!doctype html>\n<html lang=\"en\">\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>Build times of {project}</title>\n<style>\n{CSS}</style>\n\
         <h1>Build times of {project}</h1>\n"
    );
    let lean = report.lean.as_ref().map(|tag| format!(", Lean {tag}"));
    let _ = writeln!(
        page,
        "<p>zan {}{}<time data-ms=\"{}\"></time></p>",
        crate::VERSION,
        escape(&lean.unwrap_or_default()),
        report.started
    );
    totals(&mut page, report);
    gantt(&mut page, report);
    chain(&mut page, report);
    memory(&mut page, report);
    slowest(&mut page, report);
    let _ = write!(
        page,
        "<div id=\"tip\" hidden></div>\n<script>\n{JS}</script>\n</html>\n"
    );
    page
}

fn totals(page: &mut String, report: &Report) {
    let nouns = report.nouns();
    let built = number(report.rows.len() - report.failed());
    let failed = number(report.failed());
    let mut list = vec![
        ("Whole build".to_owned(), format::duration(report.wall)),
        (format!("Built {nouns}"), format::thousands(built)),
    ];
    if failed > 0 {
        list.push((format!("Failed {nouns}"), format::thousands(failed)));
    }
    if let Some(chain) = chain_time(report) {
        list.push(("Longest chain".to_owned(), format::duration(chain)));
    }
    list.push((
        format!("Sum of all {nouns}"),
        format::duration(report.work()),
    ));
    if let Some(cpu) = report.cpu() {
        list.push(("CPU time".to_owned(), format::duration(cpu)));
    }
    list.push((
        "At the same time".to_owned(),
        format!("{:.1}", report.parallelism()),
    ));
    page.push_str("<dl class=\"totals\">\n");
    for (name, value) in list {
        let _ = writeln!(page, "<div><dt>{name}</dt><dd>{value}</dd></div>");
    }
    page.push_str("</dl>\n");
}

/// The chart with one bar for each job.
fn gantt(page: &mut String, report: &Report) {
    let nouns = report.nouns();
    let _ = write!(
        page,
        "<h2>When the {nouns} were built</h2>\n<p>Each bar is one of the {nouns}. \
         Bars above each other ran at the same time."
    );
    if report.has_lake() {
        page.push_str(
            " The times come from the output of Lake. They are rounded, \
             and some are up to 1 second too short.",
        );
    }
    page.push_str("</p>\n");
    let failed = report.failed() > 0;
    let has_chain = chain_time(report).is_some();
    if has_chain || failed {
        page.push_str("<ul class=\"legend\">\n");
        if has_chain {
            page.push_str("<li><i class=\"key chain\"></i>On the longest chain</li>\n");
        }
        if failed {
            page.push_str("<li><i class=\"key failed\"></i>Failed</li>\n");
        }
        page.push_str("<li><i class=\"key\"></i>Other</li>\n</ul>\n");
    }
    // Many lanes get thin bars with no names.
    let (step, bar) = if report.lanes > 48 {
        (8.0, 6.0)
    } else {
        (22.0, 20.0)
    };
    let height = AXIS + f64::from(report.lanes) * step;
    open_chart(page, report.wall, height, "The time of each bar");
    for row in &report.rows {
        let x = at(row.job.start, report.wall);
        let width = (at(row.job.end(), report.wall) - x).max(1.0);
        let y = AXIS + f64::from(row.lane) * step;
        let class = match (row.job.failed, has_chain && row.on_chain) {
            (true, _) => " failed",
            (false, true) => " chain",
            (false, false) => "",
        };
        // A gap of 1 between the bars of a lane, if there is room for it.
        let shown = if width > 3.0 { width - 1.0 } else { width };
        let _ = writeln!(
            page,
            "<rect class=\"job{class}\" x=\"{x:.1}\" y=\"{y:.0}\" width=\"{shown:.1}\" \
             height=\"{bar:.0}\" rx=\"{:.1}\" data-t=\"{}\"/>",
            (shown / 2.0).min(3.0),
            escape(&tip(row))
        );
        if bar > 12.0
            && let Some(name) = fitting(&row.job.name, shown - 12.0)
        {
            let on = if class.is_empty() { "" } else { " on" };
            let _ = writeln!(
                page,
                "<text class=\"name{on}\" x=\"{:.1}\" y=\"{:.1}\">{}</text>",
                x + 6.0,
                y + 14.5,
                escape(name)
            );
        }
    }
    page.push_str("</svg></div>\n");
}

/// The name, or its last part, if it fits in `width`. The last part of
/// `Demo.Basic:c.o` is `Basic:c.o`.
fn fitting(name: &str, width: f64) -> Option<&str> {
    let module = name.split(':').next().unwrap_or(name);
    let last = &name[module.rfind('.').map_or(0, |dot| dot + 1)..];
    [name, last].into_iter().find(|text| {
        // The average letter of the font is less wide than 7.
        let letters = u32::try_from(text.chars().count()).unwrap_or(u32::MAX);
        !text.is_empty() && f64::from(letters) * 7.0 <= width
    })
}

/// The text for a pointer on the bar of a job.
fn tip(row: &Row) -> String {
    let job = &row.job;
    let mut text = format!(
        "{}\n{}{}, from {} to {}",
        job.name,
        if job.failed { "Failed after " } else { "" },
        format::duration(job.wall),
        format::duration(job.start),
        format::duration(job.end())
    );
    if let Some(wait) = job.wait {
        let _ = write!(text, "\nWaited {}", format::duration(wait));
    }
    if let Some(cpu) = cpu(job) {
        let _ = write!(text, "\nCPU time {}", format::duration(cpu));
    }
    if let Some(bytes) = job.usage.peak_memory {
        let _ = write!(text, "\nMemory {}", format::bytes(bytes));
    }
    if let Some(reason) = &row.reason {
        let _ = write!(text, "\n{}", plain(reason));
    }
    text
}

/// The reason of the plan with no hashes and no word of Lake. The JSON
/// report has the reason as it is.
fn plain(reason: &str) -> Cow<'_, str> {
    if reason == "it has no trace" {
        return "it was not built before".into();
    }
    // Such as `its trace differs: /demo/Demo.lean: zan 12, disk 34`.
    let input = reason
        .strip_prefix("its trace differs: ")
        .and_then(|rest| rest.rsplit_once(": zan "))
        .and_then(|(inputs, _)| inputs.rsplit(" > ").next());
    match input {
        Some(input) if Path::new(input).extension().is_some_and(|e| e == "lean") => {
            "its source changed".into()
        }
        Some(input) if input != "(top)" => format!("an input changed: {input}").into(),
        _ => reason.into(),
    }
}

/// The time of the longest chain, if it has two modules or more.
fn chain_time(report: &Report) -> Option<Duration> {
    let count = report.rows.iter().filter(|row| row.on_chain).count();
    report.chain.filter(|_| count > 1)
}

fn chain(page: &mut String, report: &Report) {
    let Some(time) = chain_time(report) else {
        return;
    };
    let rows: Vec<&Row> = report.rows.iter().filter(|row| row.on_chain).collect();
    let _ = writeln!(
        page,
        "<h2>The longest chain</h2>\n<p>A module waits for the modules that it imports. \
         The longest chain of such modules took {}, and more CPUs do not make the build \
         faster than that. To make it faster, make a module of this chain faster or \
         remove an import.</p>",
        format::duration(time)
    );
    let table = |page: &mut String, rows: &[&Row]| {
        page.push_str(
            "<div class=\"wide\"><table>\n<tr><th>Module</th><th class=\"n\">Time</th></tr>\n",
        );
        for row in rows {
            let _ = writeln!(
                page,
                "<tr><td><code>{}</code></td><td class=\"n\">{}</td></tr>",
                escape(&row.job.name),
                format::duration(row.job.wall)
            );
        }
        page.push_str("</table></div>\n");
    };
    if rows.len() <= TOP {
        table(page, &rows);
    } else {
        let _ = writeln!(
            page,
            "<details><summary>Show the {} modules of the chain</summary>",
            format::thousands(number(rows.len()))
        );
        table(page, &rows);
        page.push_str("</details>\n");
    }
}

/// The chart of the memory, and the jobs that used most, if zan knows it.
fn memory(page: &mut String, report: &Report) {
    let steps = steps(&report.rows);
    let most = steps.iter().map(|step| step.1).max().unwrap_or(0);
    if most == 0 {
        return;
    }
    let _ = writeln!(
        page,
        "<h2>Memory</h2>\n<p>For each moment, the sum of the most memory that each running \
         module used at any time, so the build used less than this. Memory that two modules \
         share counts for both. The largest sum is {}.</p>",
        format::bytes(most)
    );
    let unit = memory_unit(most);
    let top = 160.0;
    let scale = |bytes: u64| AXIS + top - mib(bytes) / mib(most) * top;
    open_chart(
        page,
        report.wall,
        AXIS + top + 2.0,
        "The memory of the build",
    );
    let mut line = unit;
    while line <= most {
        let y = scale(line);
        let _ = writeln!(
            page,
            "<line class=\"grid\" x1=\"0\" x2=\"{WIDTH}\" y1=\"{y:.1}\" y2=\"{y:.1}\"/>\
             <text x=\"4\" y=\"{:.1}\">{}</text>",
            y - 4.0,
            format::bytes(line)
        );
        line += unit;
    }
    let mut path = format!("M0 {:.1}", scale(0));
    let mut hits = String::new();
    let width = WIDTH / f64::from(PARTS);
    for (part, bytes, count) in parts(&steps, report.wall) {
        let x = f64::from(part) * width;
        let _ = write!(path, "V{:.1}H{:.1}", scale(bytes), x + width);
        let _ = writeln!(
            hits,
            "<rect class=\"hit\" x=\"{x:.1}\" y=\"{AXIS}\" width=\"{width:.1}\" \
             height=\"{top}\" data-t=\"{}&#10;{}\"/>",
            format::bytes(bytes),
            format::count(count, "module", "modules")
        );
    }
    let _ = write!(
        page,
        "<path class=\"memory\" d=\"{path}V{:.1}Z\"/>\n<path class=\"memory-line\" d=\"{path}\"/>\n\
         {hits}</svg></div>\n",
        scale(0)
    );
    table(
        page,
        "Most memory",
        &report.top(TOP, |row| row.job.usage.peak_memory),
    );
}

/// The bytes and the number of the running jobs after each start and end,
/// in the order of time.
fn steps(rows: &[Row]) -> Vec<(Duration, u64, u64)> {
    let mut changes: Vec<(Duration, bool, u64)> = Vec::new();
    for job in rows.iter().map(|row| &row.job) {
        if let Some(bytes) = job.usage.peak_memory {
            changes.push((job.start, true, bytes));
            changes.push((job.end(), false, bytes));
        }
    }
    // At the same moment, the ends come before the starts.
    changes.sort_unstable();
    let (mut bytes, mut count) = (0u64, 0u64);
    changes
        .into_iter()
        .map(|(time, start, change)| {
            if start {
                bytes += change;
                count += 1;
            } else {
                bytes = bytes.saturating_sub(change);
                count = count.saturating_sub(1);
            }
            (time, bytes, count)
        })
        .collect()
}

/// The largest step in each of the [`PARTS`] parts of `wall`, as the
/// number of the part, the bytes and the count.
fn parts(steps: &[(Duration, u64, u64)], wall: Duration) -> Vec<(u32, u64, u64)> {
    let mut rest = steps.iter().peekable();
    let mut now = (0, 0);
    (0..PARTS)
        .map(|part| {
            let end = wall * (part + 1) / PARTS;
            let mut most = now;
            while let Some(step) = rest.next_if(|step| step.0 < end) {
                now = (step.1, step.2);
                most = most.max(now);
            }
            (part, most.0, most.1)
        })
        .collect()
}

fn slowest(page: &mut String, report: &Report) {
    let title = format!("Slowest {}", report.nouns());
    table(page, &title, &report.top(TOP, |row| Some(row.job.wall)));
}

/// A table of jobs. A column that zan knows for no row is not there.
fn table(page: &mut String, title: &str, rows: &[&Row]) {
    let has_cpu = rows.iter().any(|row| cpu(&row.job).is_some());
    let has_memory = rows.iter().any(|row| row.job.usage.peak_memory.is_some());
    let has_reason = rows.iter().any(|row| row.reason.is_some());
    let _ = write!(
        page,
        "<h2>{title}</h2>\n<div class=\"wide\"><table>\n\
         <tr><th>Name</th><th class=\"n\">Time</th>"
    );
    for (has, name) in [(has_cpu, "CPU time"), (has_memory, "Memory")] {
        if has {
            let _ = write!(page, "<th class=\"n\">{name}</th>");
        }
    }
    if has_reason {
        page.push_str("<th>Why it was built</th>");
    }
    page.push_str("</tr>\n");
    for row in rows {
        let job = &row.job;
        let failed = if job.failed { " (failed)" } else { "" };
        let _ = write!(
            page,
            "<tr><td><code>{}</code>{failed}</td><td class=\"n\">{}</td>",
            escape(&job.name),
            format::duration(job.wall)
        );
        let cells = [
            (has_cpu, cpu(job).map(format::duration)),
            (has_memory, job.usage.peak_memory.map(format::bytes)),
        ];
        for (_, value) in cells.into_iter().filter(|(has, _)| *has) {
            let _ = write!(page, "<td class=\"n\">{}</td>", value.unwrap_or_default());
        }
        if has_reason {
            let reason = row.reason.as_deref().unwrap_or_default();
            let _ = write!(page, "<td>{}</td>", escape(&plain(reason)));
        }
        page.push_str("</tr>\n");
    }
    page.push_str("</table></div>\n");
}

/// Start the SVG of a chart over the time of the build, with its axis.
fn open_chart(page: &mut String, wall: Duration, height: f64, label: &str) {
    let _ = writeln!(
        page,
        "<div class=\"chart\"><svg viewBox=\"0 0 {WIDTH} {height:.0}\" role=\"img\" \
         aria-label=\"{label}\">"
    );
    let step = time_step(wall);
    let mut time = Duration::ZERO;
    while time <= wall {
        let x = at(time, wall);
        // A label at the right end would be cut.
        if x < WIDTH - 40.0 {
            let _ = writeln!(
                page,
                "<line class=\"grid\" x1=\"{x:.1}\" x2=\"{x:.1}\" y1=\"0\" y2=\"{height:.0}\"/>\
                 <text x=\"{:.1}\" y=\"12\">{}</text>",
                x + 4.0,
                axis_label(time)
            );
        }
        time += step;
    }
}

/// The time between two lines of the axis: at most 10 lines.
fn time_step(wall: Duration) -> Duration {
    const STEPS: [u64; 21] = [
        1, 2, 5, 10, 20, 50, 100, 200, 500, 1000, 2000, 5000, 10_000, 15_000, 30_000, 60_000,
        120_000, 300_000, 600_000, 1_800_000, 3_600_000,
    ];
    let found = STEPS
        .into_iter()
        .map(Duration::from_millis)
        .find(|step| *step * 10 >= wall);
    found.unwrap_or(wall / 10)
}

/// A time of the axis, such as `0`, `500ms`, `1.5s`, `15s` or `2m 30s`.
fn axis_label(time: Duration) -> String {
    let ms = time.as_millis();
    match ms {
        0 => "0".to_owned(),
        1000..60_000 if ms.is_multiple_of(1000) => format!("{}s", ms / 1000),
        60_000.. if ms.is_multiple_of(60_000) && ms < 3_600_000 => format!("{}m", ms / 60_000),
        _ => format::duration(time),
    }
}

/// The bytes between two lines of the memory chart: a power of two, with
/// at most 4 lines.
fn memory_unit(most: u64) -> u64 {
    (most / 4).max(1).next_power_of_two()
}

/// The place of `time` in a chart.
fn at(time: Duration, wall: Duration) -> f64 {
    let wall = wall.as_secs_f64();
    if wall > 0.0 {
        (time.as_secs_f64() / wall * WIDTH).min(WIDTH)
    } else {
        0.0
    }
}

/// `bytes` in MiB, for the scale of a chart.
fn mib(bytes: u64) -> f64 {
    f64::from(u32::try_from(bytes >> 10).unwrap_or(u32::MAX)) / 1024.0
}

fn number(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

/// `text` for HTML, as text or in an attribute with `"`.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\n' => out.push_str("&#10;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::report::tests::{report, row};
    use super::*;

    const MIB: u64 = 1 << 20;

    #[test]
    fn names_cannot_change_the_page() {
        let mut bad = row("«<script>\"&»", 0, 4000);
        bad.job.failed = true;
        let page = html(&report(vec![bad], 5000));
        assert!(!page.contains("«<script>"), "{page}");
        assert!(page.contains("«&lt;script&gt;&quot;&amp;»"), "{page}");
        assert!(page.contains("Failed after 4.0s"), "{page}");
        // Only the style and the script of zan, and no other files.
        assert_eq!(page.matches("<script").count(), 1);
        assert!(!page.contains("src=") && !page.contains("http"), "{page}");
    }

    #[test]
    fn the_page_leaves_out_what_zan_does_not_know() {
        let mut rows = vec![row("A", 0, 1000), row("B", 1000, 2000)];
        let page = html(&report(rows.clone(), 3000));
        for text in ["Memory", "CPU time", "longest chain", "Failed"] {
            assert!(!page.contains(text), "{text}: {page}");
        }
        assert!(page.contains("output of Lake"));
        for row in &mut rows {
            row.job.usage.peak_memory = Some(300 * MIB);
        }
        let page = html(&report(rows, 3000));
        assert!(page.contains("The largest sum is 300 MiB"), "{page}");
        assert!(page.contains("256 MiB"), "{page}");
    }

    #[test]
    fn the_memory_is_the_sum_of_the_running_jobs() {
        let mut rows = vec![row("A", 0, 10), row("B", 5, 10), row("C", 10, 10)];
        for (row, bytes) in rows.iter_mut().zip([1, 2, 4]) {
            row.job.usage.peak_memory = Some(bytes);
        }
        let ms = Duration::from_millis;
        let steps = steps(&rows);
        assert_eq!(
            steps,
            [
                (ms(0), 1, 1),
                (ms(5), 3, 2),
                (ms(10), 2, 1),
                (ms(10), 6, 2),
                (ms(15), 4, 1),
                (ms(20), 0, 0)
            ]
        );
        let parts = parts(&steps, ms(20));
        assert_eq!(parts.len(), 400);
        assert_eq!(parts[0], (0, 1, 1));
        assert_eq!(parts[99], (99, 1, 1));
        assert_eq!(parts[100], (100, 3, 2));
        assert_eq!(parts[200], (200, 6, 2));
        assert_eq!(parts[399], (399, 4, 1));
    }

    #[test]
    fn the_axes_have_few_round_steps() {
        let secs = Duration::from_secs;
        assert_eq!(time_step(Duration::from_millis(900)).as_millis(), 100);
        assert_eq!(time_step(secs(12)), secs(2));
        assert_eq!(time_step(secs(100)), secs(10));
        assert_eq!(time_step(secs(7200)), secs(1800));
        assert_eq!(time_step(secs(360_000)), secs(36_000));
        let labels = [0, 500, 1500, 2000, 60_000, 90_000, 3_600_000]
            .map(|ms| axis_label(Duration::from_millis(ms)));
        assert_eq!(
            labels,
            ["0", "500ms", "1.5s", "2s", "1m", "1m 30s", "1h 0m"]
        );
        assert_eq!(memory_unit(3 * 1024 * MIB), 1024 * MIB);
        assert_eq!(memory_unit(1), 1);
    }

    #[test]
    fn a_bar_has_the_name_that_fits() {
        assert_eq!(fitting("Demo.Basic", 80.0), Some("Demo.Basic"));
        assert_eq!(fitting("Demo.Basic", 40.0), Some("Basic"));
        assert_eq!(fitting("Demo.Basic", 20.0), None);
        assert_eq!(fitting("Demo.Basic:c.o", 70.0), Some("Basic:c.o"));
        assert_eq!(fitting("demo:exe", 70.0), Some("demo:exe"));
    }

    #[test]
    fn the_page_has_the_reasons_in_plain_words() {
        for (reason, shown) in [
            ("it has no trace", "it was not built before"),
            (
                "its trace differs: /demo/Demo.lean: zan 12, disk 34",
                "its source changed",
            ),
            (
                "its trace differs: deps > imports > A:olean: zan 12, disk 34",
                "an input changed: A:olean",
            ),
            (
                "its trace differs: (top): zan 12, disk 34",
                "its trace differs: (top): zan 12, disk 34",
            ),
            ("an import can change", "an import can change"),
        ] {
            assert_eq!(plain(reason), shown);
        }
    }
}
