//! `zan-dev stress`: many processes use one store at the same time.
//!
//! ```text
//! zan-dev stress [--seed N] [--procs N] [--seconds N] [--kill-ms N]
//!                [--grace-ms N] [--crash-workers N] [--crash-kills N]
//!                [--no-faults] [--dir DIR] [--keep]
//! ```
//!
//! The driver starts a local HTTP server with three small toolchains, and
//! `--procs` worker processes (64) on one store. Each worker adds files and
//! checks them out into a project, adopts a directory as a project, reads
//! toolchains, installs, uninstalls, prunes and runs gc, in a loop. On average every `--kill-ms` milliseconds
//! (200), the driver kills a random worker and starts a new one in its
//! slot. Prune uses a grace period of `--grace-ms` milliseconds (2000), so
//! that objects become old during the run. After `--seconds` (60), the
//! driver stops the workers and checks the whole store. See section 18.5
//! of the spec.
//!
//! At each moment, `--crash-workers` of the workers (4) have a crash point:
//! a named place between two steps of the store, where the worker stops and
//! the driver kills it. With `--crash-kills N`, the run fails if a point had
//! fewer than N kills. A release build has no crash points.
//!
//! The run prints its seed. With the same seed, each slot runs the same
//! operations, and the kills come at the same times in the same slots. The
//! order in which the processes reach the store depends on the system, so
//! a run with the same seed is close to the first run, but not the same.
//!
//! The run fails if a worker reports a failed operation, if a worker exits
//! before the end, or if the check finds a problem. The directory of a
//! failed run stays, with a log for each worker in `log/`. For an add
//! that did not find an object, `trace/` has the times of its put and of
//! the prunes that removed the object, and the report checks them.

mod check;
mod points;
mod server;
mod trace;
mod worker;

use std::collections::BTreeMap;
use std::error::Error;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use points::Points;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// The number of problems that the report shows. The logs have all.
const SHOW: usize = 30;

/// The time that the workers get to finish their operation at the end.
const STOP_WAIT: Duration = Duration::from_mins(2);

struct Options {
    seed: Option<u64>,
    procs: u64,
    seconds: u64,
    kill_ms: u64,
    grace_ms: u64,
    crash_workers: u64,
    crash_kills: u64,
    faults: bool,
    dir: Option<PathBuf>,
    keep: bool,
}

fn parse_options(args: &[String]) -> Result<Options> {
    let mut options = Options {
        seed: None,
        procs: 64,
        seconds: 60,
        kill_ms: 200,
        grace_ms: 2000,
        crash_workers: 4,
        crash_kills: 0,
        faults: true,
        dir: None,
        keep: false,
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("`{arg}` needs a value"));
        match arg.as_str() {
            "--seed" => options.seed = Some(value()?.parse()?),
            "--procs" => options.procs = value()?.parse()?,
            "--seconds" => options.seconds = value()?.parse()?,
            "--kill-ms" => options.kill_ms = value()?.parse()?,
            "--grace-ms" => options.grace_ms = value()?.parse()?,
            "--crash-workers" => options.crash_workers = value()?.parse()?,
            "--crash-kills" => options.crash_kills = value()?.parse()?,
            "--no-faults" => options.faults = false,
            "--dir" => options.dir = Some(PathBuf::from(value()?)),
            "--keep" => options.keep = true,
            other => return Err(format!("unknown option `{other}`").into()),
        }
    }
    if options.procs == 0 {
        return Err("--procs must be 1 or more".into());
    }
    Ok(options)
}

/// The entry point of `zan-dev stress`.
pub(crate) fn run(args: &[String]) -> Result<()> {
    if args.first().map(String::as_str) == Some("worker") {
        return worker::run(&args[1..]);
    }
    let options = parse_options(args)?;
    let seed = options.seed.unwrap_or_else(new_seed);
    println!(
        "stress: seed {seed}, {} processes for {} s, a kill every {} ms on average, grace {} ms",
        options.procs, options.seconds, options.kill_ms, options.grace_ms
    );

    let (root, temp) = if let Some(dir) = &options.dir {
        if dir.exists() && fs::read_dir(dir)?.next().is_some() {
            return Err(format!("{} is not empty", dir.display()).into());
        }
        fs::create_dir_all(dir)?;
        (dir.clone(), None)
    } else {
        let temp = tempfile::Builder::new().prefix("zan-stress-").tempdir()?;
        (temp.path().to_path_buf(), Some(temp))
    };
    println!("stress: directory {}", root.display());
    for dir in ["log", "projects", "config", points::DIR] {
        fs::create_dir_all(root.join(dir))?;
    }
    zan_store::Store::open(root.join("store"))?;
    let server = server::start(seed, options.faults)?;

    let start = Instant::now();
    let mut problems = drive(&options, seed, &root, server.port)?;
    let run_time = start.elapsed();
    let ops = read_logs(&root.join("log"), &mut problems)?;
    let notes = match trace::check(&root, options.grace_ms) {
        Ok(found) => {
            problems.extend(found.problems);
            found.notes
        }
        Err(e) => {
            problems.push(format!("the trace check stopped: {e}"));
            Vec::new()
        }
    };

    let check_start = Instant::now();
    let report = check::run(&root, server.port).unwrap_or_else(|e| check::Report {
        problems: vec![format!("the check stopped: {e}")],
        ..check::Report::default()
    });
    problems.extend(report.problems);
    let check_time = check_start.elapsed();

    println!(
        "stress: ran {:.1} s, checked {:.1} s",
        run_time.as_secs_f64(),
        check_time.as_secs_f64()
    );
    for (op, counts) in &ops {
        let text: Vec<String> = counts.iter().map(|(k, n)| format!("{n} {k}")).collect();
        println!("stress: {op}: {}", text.join(", "));
    }
    println!(
        "stress: {} requests, {} with a fault",
        server.counts.requests.load(Ordering::Relaxed),
        server.counts.faults.load(Ordering::Relaxed)
    );
    println!(
        "stress: the store had {} objects, {} toolchains, {} projects and {} tmp entries",
        report.objects, report.toolchains, report.projects, report.tmp
    );

    let replay = format!(
        "zan-dev stress --seed {seed} --procs {} --seconds {} --kill-ms {} --grace-ms {} --crash-workers {}{}",
        options.procs,
        options.seconds,
        options.kill_ms,
        options.grace_ms,
        options.crash_workers,
        if options.faults { "" } else { " --no-faults" }
    );
    for note in &notes {
        println!("note: {note}");
    }
    if problems.is_empty() {
        println!("stress: no problems with seed {seed}");
        if options.keep {
            keep(temp);
        }
        return Ok(());
    }
    for problem in problems.iter().take(SHOW) {
        println!("problem: {problem}");
    }
    if problems.len() > SHOW {
        println!("problem: and {} more", problems.len() - SHOW);
    }
    keep(temp);
    println!("stress: the files stay in {}", root.display());
    Err(format!(
        "{} problems with seed {seed}. Run `{replay}` again.",
        problems.len()
    )
    .into())
}

/// Do not delete the temporary directory.
fn keep(temp: Option<tempfile::TempDir>) {
    if let Some(temp) = temp {
        let _ = temp.keep();
    }
}

/// A seed from the clock and the process id.
fn new_seed() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() ^ (u64::from(d.subsec_nanos()) << 32));
    let mut rng = Rng::new(nanos ^ u64::from(std::process::id()));
    rng.next() % 1_000_000_000
}

/// A worker process in a slot.
struct Worker {
    child: Child,
    generation: u64,
}

/// The driver: it starts the workers, kills some of them, and stops them
/// at the end.
struct Driver<'a> {
    exe: PathBuf,
    root: &'a Path,
    port: u16,
    seed: u64,
    grace_ms: u64,
    points: Points,
    workers: Vec<Worker>,
    problems: Vec<String>,
}

impl Driver<'_> {
    fn spawn(&mut self, slot: u64, generation: u64) -> Result<Worker> {
        let err = File::create(
            self.root
                .join("log")
                .join(format!("{slot}-{generation}.err")),
        )?;
        let mut command = Command::new(&self.exe);
        command
            .arg("stress")
            .arg("worker")
            .arg("--root")
            .arg(self.root)
            .args(["--port", &self.port.to_string()])
            .args(["--seed", &self.seed.to_string()])
            .args(["--slot", &slot.to_string()])
            .args(["--gen", &generation.to_string()])
            .args(["--grace-ms", &self.grace_ms.to_string()])
            .env_remove(points::VARIABLE)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(err);
        if let Some(point) = self.points.arm(slot, generation) {
            command.env(points::VARIABLE, point);
        }
        Ok(Worker {
            child: command.spawn()?,
            generation,
        })
    }

    /// Start a new worker in the place of one that ended.
    fn replace(&mut self, slot: u64) -> Result<()> {
        let i = usize::try_from(slot)?;
        self.workers[i] = self.spawn(slot, self.workers[i].generation + 1)?;
        Ok(())
    }

    /// Kill a worker, and start a new one in its place. The result is
    /// `false` if the worker ended before.
    fn kill(&mut self, slot: u64) -> Result<bool> {
        let worker = &mut self.workers[usize::try_from(slot)?];
        if worker.child.try_wait()?.is_some() {
            return Ok(false);
        }
        // The worker can exit between the check and the kill.
        let _ = worker.child.kill();
        worker.child.wait()?;
        self.replace(slot)?;
        Ok(true)
    }

    /// Replace each worker that ended, and kill each one that waits at its
    /// crash point.
    fn look(&mut self) -> Result<()> {
        for slot in 0..self.workers.len() as u64 {
            let worker = &mut self.workers[usize::try_from(slot)?];
            let generation = worker.generation;
            if let Some(status) = worker.child.try_wait()? {
                self.problems.push(format!(
                    "worker {slot}.{generation} stopped before the end: {status}"
                ));
                self.replace(slot)?;
            } else if self.points.is_reached(slot, generation) {
                self.points.count(slot);
                self.kill(slot)?;
            }
        }
        Ok(())
    }

    /// Wait until each worker has finished its operation. Each round looks
    /// at all the workers: one that waits at its crash point can hold a lock
    /// that another one needs.
    fn stop(&mut self) -> Result<()> {
        fs::write(self.root.join("stop"), "")?;
        let stop = Instant::now();
        let mut running: Vec<(u64, Worker)> = (0..).zip(self.workers.drain(..)).collect();
        while !running.is_empty() {
            let late = stop.elapsed() > STOP_WAIT;
            for (slot, mut worker) in std::mem::take(&mut running) {
                let name = format!("worker {slot}.{}", worker.generation);
                if let Some(status) = worker.child.try_wait()? {
                    if !status.success() {
                        self.problems.push(format!("{name} exited with {status}"));
                    }
                } else if self.points.is_reached(slot, worker.generation) {
                    let _ = worker.child.kill();
                    worker.child.wait()?;
                    self.points.count(slot);
                } else if late {
                    let _ = worker.child.kill();
                    worker.child.wait()?;
                    let wait = STOP_WAIT.as_secs();
                    self.problems
                        .push(format!("{name} did not stop in {wait} s"));
                } else {
                    running.push((slot, worker));
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        println!(
            "stress: stopped the workers in {:.1} s",
            stop.elapsed().as_secs_f64()
        );
        Ok(())
    }
}

/// Run the workers, kill some of them, and stop them at the end. Gives the
/// problems: workers that exited before the end or with an error, and
/// crash points with too few kills.
fn drive(options: &Options, seed: u64, root: &Path, port: u16) -> Result<Vec<String>> {
    let points = Points::new(
        root,
        options.crash_workers,
        Rng::new(seed).fork(u64::MAX, 1),
    );
    let mut driver = Driver {
        exe: std::env::current_exe()?,
        root,
        port,
        seed,
        grace_ms: options.grace_ms,
        points,
        workers: Vec::new(),
        problems: Vec::new(),
    };
    for slot in 0..options.procs {
        let worker = driver.spawn(slot, 0)?;
        driver.workers.push(worker);
    }
    let mut rng = Rng::new(seed).fork(u64::MAX, 0);
    let start = Instant::now();
    let deadline = start + Duration::from_secs(options.seconds);
    let mut next_kill = start + rng.exp(options.kill_ms);
    let mut kills = 0u64;
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        driver.look()?;
        if options.kill_ms > 0 && now >= next_kill {
            kills += u64::from(driver.kill(rng.below(options.procs))?);
            next_kill += rng.exp(options.kill_ms);
            continue;
        }
        let until = if options.kill_ms > 0 {
            next_kill.min(deadline)
        } else {
            deadline
        };
        thread::sleep(
            until
                .saturating_duration_since(now)
                .min(Duration::from_millis(10)),
        );
    }
    driver.stop()?;

    println!("stress: killed {kills} workers at random moments");
    if options.crash_workers > 0 {
        let counts: Vec<String> = driver
            .points
            .kills()
            .map(|(name, kills)| format!("{kills} {name}"))
            .collect();
        println!("stress: killed at crash points: {}", counts.join(", "));
    }
    for (name, kills) in driver.points.kills() {
        if kills < options.crash_kills {
            driver.problems.push(format!(
                "{kills} kills at the crash point {name}, and the run needs {}",
                options.crash_kills
            ));
        }
    }
    Ok(driver.problems)
}

/// Read the logs of the workers. Gives the count of each result of each
/// operation, and adds each failure and each error output to `problems`.
fn read_logs(
    dir: &Path,
    problems: &mut Vec<String>,
) -> Result<BTreeMap<String, BTreeMap<String, u64>>> {
    let mut ops: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)?
        .map(|e| e.map(|e| e.path()))
        .collect::<std::io::Result<_>>()?;
    paths.sort();
    for path in paths {
        let Some(name) = path.file_name() else {
            continue;
        };
        let name = name.to_string_lossy().into_owned();
        let text = fs::read_to_string(&path)?;
        if let Some(worker) = name.strip_suffix(".err") {
            if !text.trim().is_empty() {
                let first = text.lines().next().unwrap_or_default();
                problems.push(format!("worker {worker} wrote an error: {first}"));
            }
            continue;
        }
        let worker = name.trim_end_matches(".txt");
        for line in text.lines() {
            let mut parts = line.splitn(4, ' ');
            let (Some(op), Some(result)) = (parts.next(), parts.next()) else {
                continue;
            };
            *ops.entry(op.to_owned())
                .or_default()
                .entry(result.to_owned())
                .or_default() += 1;
            if result == "fail" {
                problems.push(format!("worker {worker}: {line}"));
            }
        }
    }
    Ok(ops)
}

/// `SplitMix64`: a small random generator. The same seed gives the same
/// numbers on each system.
#[derive(Debug, Clone)]
pub(crate) struct Rng(u64);

impl Rng {
    /// A generator that starts at `seed`.
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// A generator for one worker generation in a slot.
    pub(crate) fn fork(&self, slot: u64, generation: u64) -> Self {
        let mut base = Self(self.0 ^ slot.wrapping_mul(0xA076_1D64_78BD_642F));
        let mut rng = Self(base.next() ^ generation.wrapping_mul(0xE703_7ED1_A0B4_28DB));
        rng.next();
        rng
    }

    /// The next number.
    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A number below `n`.
    pub(crate) fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    /// A time with an exponential distribution and a mean of `mean_ms`
    /// milliseconds.
    pub(crate) fn exp(&mut self, mean_ms: u64) -> Duration {
        let high = u32::try_from(self.next() >> 32).unwrap_or(0);
        let unit = (f64::from(high) + 1.0) / 4_294_967_296.0;
        let mean = Duration::from_millis(mean_ms).as_secs_f64();
        Duration::from_secs_f64(-unit.ln() * mean)
    }
}
