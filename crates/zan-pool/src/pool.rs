//! The workers, and the queue of commands that they take from.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::message::Answer;
use crate::state::{self, Node, Wants};
use crate::worker::{Lost, Stop, Worker};
use crate::{Config, Memory};

/// The memory for the commands of one worker, when zan chooses the number
/// of workers. The memory of its imports comes on top.
const ROOM: u64 = 2 << 30;

/// The pool ends when so many starts in a row fail.
const MAX_FAILURES: u32 = 5;

/// The longest time that a command waits for a worker with its imports,
/// while a worker without them is free. It is also the longest time that a
/// free worker prefers other commands to it.
const PATIENCE: Duration = Duration::from_secs(1);

/// Running workers with their imports loaded.
#[derive(Debug)]
pub struct Pool {
    shared: Arc<Shared>,
    slots: Mutex<Vec<JoinHandle<()>>>,
}

/// What a pool did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// The commands that Lean answered.
    pub answered: u64,
    /// The commands that needed too long.
    pub timeouts: u64,
    /// The commands that needed too much memory.
    pub over_memory: u64,
    /// The commands in which the worker ended.
    pub crashes: u64,
    /// The workers that zan started again because they had grown, or after
    /// the maximum number of commands. No command was lost.
    pub renewed: u64,
}

/// Why there is no pool.
#[derive(Debug)]
pub enum StartError {
    /// The program did not start.
    Program(std::io::Error),
    /// Lean cannot load the imports. This is its message.
    Imports(String),
    /// The first worker ended.
    Ended(String),
    /// One worker with its imports needs more memory than there is.
    Memory {
        /// The memory of the first worker.
        needs: u64,
        /// The memory that it can use.
        limit: u64,
    },
    /// The user stopped the pool.
    Stopped,
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StartError::Program(e) => write!(f, "the REPL did not start: {e}"),
            StartError::Imports(message) => write!(f, "Lean cannot load the imports: {message}"),
            StartError::Ended(message) => write!(f, "the first worker ended: {message}"),
            StartError::Memory { needs, limit } => write!(
                f,
                "one worker needs {needs} bytes, and the limit is {limit} bytes"
            ),
            StartError::Stopped => f.write_str("the pool was stopped"),
        }
    }
}

impl std::error::Error for StartError {}

/// A command that waits for a worker.
pub(crate) struct Job {
    pub(crate) node: Arc<Node>,
    /// Set when nobody waits for the answer.
    pub(crate) is_gone: Arc<AtomicBool>,
    pub(crate) done: Box<dyn FnOnce(Result<Answer, Lost>) + Send>,
}

struct Waiting {
    job: Job,
    wants: Wants,
    since: Instant,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Waiting>,
    /// The workers that run, with the headers that they have.
    live: HashMap<u64, Vec<String>>,
    failures: u32,
    /// Why the pool ended.
    failed: Option<String>,
    stats: Stats,
}

struct Shared {
    config: Config,
    header: String,
    plan: Plan,
    stop: Stop,
    next: AtomicU64,
    queue: Mutex<Queue>,
    changed: Condvar,
}

impl fmt::Debug for Shared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Shared")
            .field("config", &self.config)
            .field("plan", &self.plan)
            .finish_non_exhaustive()
    }
}

/// The size of a pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Plan {
    workers: usize,
    threads: usize,
    /// The private memory that one worker can use.
    limit: Option<u64>,
    /// zan starts a worker again when it has more than this.
    renew: Option<u64>,
    /// A worker with more than this has much less room for a command than a
    /// new one.
    full: Option<u64>,
}

impl Plan {
    /// `warm` is the memory of a worker with its imports.
    fn new(config: &Config, warm: Option<Memory>) -> Result<Plan, StartError> {
        let threads = threads(config);
        let by_cpus = (config.cpus.get() / threads).max(1);
        let Some(warm) = warm else {
            return Ok(Plan {
                workers: config.workers.map_or(by_cpus, NonZeroUsize::get),
                threads,
                limit: None,
                renew: None,
                full: None,
            });
        };
        let room = config
            .memory
            .map(|memory| memory.saturating_sub(warm.shared));
        let workers = match (config.workers, room) {
            (Some(workers), _) => workers.get(),
            (None, None) => by_cpus,
            (None, Some(room)) => {
                let one = config.worker_memory.unwrap_or(warm.private + ROOM).max(1);
                let by_memory = usize::try_from(room / one).unwrap_or(usize::MAX);
                by_memory.clamp(1, by_cpus)
            }
        };
        let part = room.map(|room| room / u64::try_from(workers).unwrap_or(u64::MAX));
        let limit = config.worker_memory.or(part);
        if let Some(limit) = limit
            && warm.private >= limit
        {
            return Err(StartError::Memory {
                needs: warm.private,
                limit,
            });
        }
        let quarters = |n| limit.map(|limit| warm.private + (limit - warm.private) / 4 * n);
        Ok(Plan {
            workers,
            threads,
            limit,
            renew: quarters(3),
            full: quarters(1),
        })
    }
}

/// The threads of a worker. Lean uses more than one only for some commands,
/// so one is the best for many commands at once.
fn threads(config: &Config) -> usize {
    match (config.threads, config.workers) {
        (Some(threads), _) => threads.get(),
        (None, Some(workers)) => (config.cpus.get() / workers).max(1),
        (None, None) => 1,
    }
}

impl Pool {
    /// Start the pool. This returns when the first worker has its imports.
    /// The other workers start in the background.
    pub fn start(config: Config) -> Result<Pool, StartError> {
        let stop = Stop::new(config.stopped);
        let imports = config.imports.iter().map(|name| format!("import {name}"));
        let header = imports.collect::<Vec<_>>().join("\n");
        let mut first =
            Worker::start(0, &config, threads(&config), &stop).map_err(StartError::Program)?;
        warm(&mut first, &header)?;
        let plan = Plan::new(&config, first.memory())?;
        first.limit = plan.limit;
        let shared = Arc::new(Shared {
            config,
            header,
            plan,
            stop,
            next: AtomicU64::new(1),
            queue: Mutex::default(),
            changed: Condvar::new(),
        });
        let mut first = Some(first);
        let slots = (0..plan.workers)
            .map(|_| {
                let (shared, worker) = (Arc::clone(&shared), first.take());
                std::thread::spawn(move || shared.slot(worker))
            })
            .collect();
        Ok(Pool {
            shared,
            slots: Mutex::new(slots),
        })
    }

    /// The number of workers.
    #[must_use]
    pub fn workers(&self) -> usize {
        self.shared.plan.workers
    }

    /// The threads of each worker.
    #[must_use]
    pub fn threads(&self) -> usize {
        self.shared.plan.threads
    }

    /// The private memory that one worker can use.
    #[must_use]
    pub fn worker_memory(&self) -> Option<u64> {
        self.shared.plan.limit
    }

    /// Why the pool ended without [`Pool::stop`]. It answers each request
    /// with an error then.
    #[must_use]
    pub fn failed(&self) -> Option<String> {
        self.shared.queue().failed.clone()
    }

    /// End all workers. A command that runs or waits gets an error.
    pub fn stop(&self) -> Stats {
        self.shared.stop.set();
        self.shared.changed.notify_all();
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        for slot in slots.drain(..) {
            let _ = slot.join();
        }
        self.shared.queue().stats
    }

    /// The directory of the workers.
    pub(crate) fn cwd(&self) -> &std::path::Path {
        &self.shared.config.cwd
    }

    /// The time for a request that sets none.
    pub(crate) fn timeout(&self) -> Option<Duration> {
        self.shared.config.timeout
    }

    pub(crate) fn add(&self, job: Job) {
        let mut queue = self.shared.queue();
        let end = self.shared.end(&queue);
        if let Some(end) = end {
            drop(queue);
            (job.done)(Err(end));
            return;
        }
        queue.jobs.push_back(Waiting {
            wants: job.node.wants(),
            job,
            since: Instant::now(),
        });
        drop(queue);
        self.shared.changed.notify_all();
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Load the imports of the pool.
fn warm(worker: &mut Worker, header: &str) -> Result<(), StartError> {
    match worker.load(header) {
        Ok(Ok(loaded)) => match loaded.answer.error() {
            None => Ok(()),
            Some(error) => Err(StartError::Imports(error)),
        },
        Ok(Err(answer)) => Err(StartError::Imports(answer.error().unwrap_or_default())),
        Err(Lost::Stopped) => Err(StartError::Stopped),
        Err(Lost::Ended(message)) => Err(StartError::Ended(message)),
        Err(Lost::Timeout(time)) => Err(StartError::Ended(format!(
            "it did not load the imports in {} s",
            time.as_secs()
        ))),
        Err(Lost::Memory(needs)) => Err(StartError::Memory {
            needs,
            limit: worker.limit.unwrap_or_default(),
        }),
    }
}

/// What a free worker does.
#[derive(Debug, PartialEq, Eq)]
enum Choice {
    /// Take the command at this place in the queue.
    Take(usize),
    /// Look again after this time.
    Wait(Duration),
}

impl Queue {
    /// Choose a command for the free worker `id`, which `has` some imports.
    ///
    /// A command that uses a state goes to a worker that has it. Another
    /// worker takes it when it has waited as long as this worker needs to
    /// make the state again. So a slow command does not hold up the others,
    /// and a cheap state does not stay on one worker. In the same way, a
    /// command waits a short time for a worker with its imports.
    fn choose(&self, id: u64, has: impl Fn(&str) -> bool) -> Choice {
        let mut warm = None;
        let mut other = None;
        // The user can stop the pool at each moment.
        let mut wait = Duration::from_millis(200);
        for (n, waiting) in self.jobs.iter().enumerate() {
            match &waiting.wants {
                Wants::Workers(workers, _) if workers.contains(&id) => return Choice::Take(n),
                Wants::Workers(workers, cost) => {
                    let left = cost.saturating_sub(waiting.since.elapsed());
                    if left.is_zero() || !workers.iter().any(|id| self.live.contains_key(id)) {
                        other = other.or(Some(n));
                    } else {
                        wait = wait.min(left);
                    }
                }
                Wants::Header(header) if has(header) => warm = warm.or(Some(n)),
                // Lean loads imports into a process that has others only as
                // a copy, which is slow and takes much memory.
                Wants::Header(header) if self.live.values().flatten().any(|h| h == header) => {
                    let left = PATIENCE.saturating_sub(waiting.since.elapsed());
                    if left.is_zero() {
                        other = other.or(Some(n));
                    } else {
                        wait = wait.min(left);
                    }
                }
                Wants::Header(_) | Wants::Nothing => other = other.or(Some(n)),
            }
        }
        // Other imports take long to load, but such a command must not wait
        // for ever.
        let is_late = |n: usize| self.jobs[n].since.elapsed() > PATIENCE;
        match (warm, other) {
            (Some(warm), Some(other)) if other < warm && is_late(other) => Choice::Take(other),
            (Some(n), _) | (None, Some(n)) => Choice::Take(n),
            (None, None) => Choice::Wait(wait),
        }
    }
}

impl Shared {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Why the pool takes no more commands.
    fn end(&self, queue: &Queue) -> Option<Lost> {
        if self.stop.is_set() {
            return Some(Lost::Stopped);
        }
        queue.failed.clone().map(Lost::Ended)
    }

    /// Keep one worker running, and give it commands.
    fn slot(&self, first: Option<Worker>) {
        let mut worker = first;
        if let Some(worker) = &worker {
            self.publish(worker);
        }
        while let Some(mut current) = worker.take().or_else(|| self.start(Some(&self.header))) {
            let Some(next) = self.take(&current) else {
                break;
            };
            // It can end while it waits for a command.
            if !current.is_alive() {
                let mut queue = self.queue();
                queue.live.remove(&current.id);
                queue.jobs.push_front(next);
                continue;
            }
            let (result, last) = self.run(&next.job.node, current);
            self.count(&result);
            let stays = |worker: &Worker| result.is_ok() && !self.renews(worker);
            let stays = last.as_ref().is_some_and(stays);
            match &last {
                Some(worker) if stays => self.publish(worker),
                Some(worker) => drop(self.queue().live.remove(&worker.id)),
                None => {}
            }
            (next.job.done)(result);
            // To end a large process takes time, so the answer is first.
            worker = last.filter(|_| stays);
        }
        self.refuse_all();
    }

    /// Other slots can see `worker` and its imports from now on.
    fn publish(&self, worker: &Worker) {
        let headers = worker.headers().map(str::to_owned).collect();
        self.queue().live.insert(worker.id, headers);
    }

    /// Run `node`. This also gives the worker that ran it last.
    ///
    /// A command must not fail because of what its worker did before. So a
    /// command that needs too much memory runs once more, in a new process
    /// that has only what the command needs.
    fn run(&self, node: &Arc<Node>, mut worker: Worker) -> (Result<Answer, Lost>, Option<Worker>) {
        let is_full = self.plan.full.is_some_and(|full| {
            let memory = worker.memory();
            memory.is_some_and(|memory| memory.private > full)
        });
        let result = state::run(node, &mut worker);
        worker.served += 1;
        let had_more = is_full || worker.imports > 1;
        if !had_more || !matches!(result, Err(Lost::Memory(_))) {
            return (result, Some(worker));
        }
        let mut queue = self.queue();
        queue.live.remove(&worker.id);
        queue.stats.renewed += 1;
        drop(queue);
        // The new process needs the memory.
        drop(worker);
        let Some(mut worker) = self.start(None) else {
            let end = self.end(&self.queue());
            return (Err(end.unwrap_or(Lost::Stopped)), None);
        };
        let result = state::run(node, &mut worker);
        worker.served += 1;
        (result, Some(worker))
    }

    fn count(&self, result: &Result<Answer, Lost>) {
        let stats = &mut self.queue().stats;
        match result {
            Ok(_) => stats.answered += 1,
            Err(Lost::Timeout(_)) => stats.timeouts += 1,
            Err(Lost::Memory(_)) => stats.over_memory += 1,
            Err(Lost::Ended(_)) => stats.crashes += 1,
            Err(Lost::Stopped) => {}
        }
    }

    /// Whether zan starts `worker` again, which could go on. Only a part of
    /// the workers does this at the same time.
    fn renews(&self, worker: &Worker) -> bool {
        let max = self.config.max_requests;
        let is_old = max.is_some_and(|max| worker.served >= max.get());
        let has_grown = |limit| {
            let memory = worker.memory();
            memory.is_some_and(|memory| memory.private > limit)
        };
        if !is_old && !self.plan.renew.is_some_and(has_grown) {
            return false;
        }
        let mut queue = self.queue();
        let missing = self.plan.workers.saturating_sub(queue.live.len());
        if missing >= (self.plan.workers / 4).max(1) {
            return false;
        }
        queue.stats.renewed += 1;
        true
    }

    /// Start a worker with the imports of `header`. `None` when the pool
    /// ends.
    fn start(&self, header: Option<&str>) -> Option<Worker> {
        loop {
            let end = self.end(&self.queue());
            if end.is_some() {
                return None;
            }
            let id = self.next.fetch_add(1, Ordering::Relaxed);
            let started = Worker::start(id, &self.config, self.plan.threads, &self.stop)
                .map_err(StartError::Program)
                .and_then(|mut worker| {
                    worker.limit = self.plan.limit;
                    header.map_or(Ok(()), |header| warm(&mut worker, header))?;
                    Ok(worker)
                });
            let mut queue = self.queue();
            let error = match started {
                Ok(worker) => {
                    queue.failures = 0;
                    drop(queue);
                    self.publish(&worker);
                    return Some(worker);
                }
                Err(StartError::Stopped) => return None,
                Err(error) => error,
            };
            queue.failures += 1;
            let failures = queue.failures;
            if failures >= MAX_FAILURES {
                queue.failed = Some(error.to_string());
                drop(queue);
                self.changed.notify_all();
                return None;
            }
            drop(queue);
            std::thread::sleep(Duration::from_millis(100) * failures * failures);
        }
    }

    /// Wait for a command for `worker`. `None` when the pool ends.
    fn take(&self, worker: &Worker) -> Option<Waiting> {
        let has = |header: &str| worker.header(header).is_some();
        let mut queue = self.queue();
        loop {
            if self.end(&queue).is_some() {
                return None;
            }
            let is_gone = |waiting: &Waiting| waiting.job.is_gone.load(Ordering::Relaxed);
            queue.jobs.retain(|waiting| !is_gone(waiting));
            let wait = match queue.choose(worker.id, has) {
                Choice::Take(n) => return queue.jobs.remove(n),
                Choice::Wait(wait) => wait,
            };
            let wait = self.changed.wait_timeout(queue, wait);
            queue = wait.unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// Answer all commands that wait, if the pool has ended.
    fn refuse_all(&self) {
        let mut queue = self.queue();
        let Some(end) = self.end(&queue) else {
            return;
        };
        let jobs = std::mem::take(&mut queue.jobs);
        drop(queue);
        for waiting in jobs {
            (waiting.job.done)(Err(end.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    fn config() -> Config {
        Config {
            program: "repl".into(),
            env: Vec::new(),
            cwd: ".".into(),
            imports: Vec::new(),
            workers: None,
            threads: None,
            cpus: NonZeroUsize::new(16).unwrap(),
            timeout: None,
            max_requests: None,
            worker_memory: None,
            memory: Some(64 * GIB),
            memory_of: |_| None,
            stopped: || false,
        }
    }

    fn warm(private: u64, shared: u64) -> Memory {
        Memory {
            private: private * GIB,
            shared: shared * GIB,
        }
    }

    #[test]
    fn the_size_of_a_pool_follows_the_cpus_and_the_memory() {
        let size = |config: &Config, warm| {
            let plan = Plan::new(config, warm).unwrap();
            (plan.workers, plan.threads, plan.limit.map(|n| n / GIB))
        };
        // 58 GiB for commands, and 3 GiB for each worker.
        assert_eq!(size(&config(), Some(warm(1, 6))), (16, 1, Some(3)));
        let small = Config {
            memory: Some(16 * GIB),
            ..config()
        };
        assert_eq!(size(&small, Some(warm(1, 6))), (3, 1, Some(3)));
        let two = Config {
            workers: NonZeroUsize::new(2),
            ..config()
        };
        assert_eq!(size(&two, Some(warm(1, 6))), (2, 8, Some(29)));
        let set = Config {
            worker_memory: Some(8 * GIB),
            threads: NonZeroUsize::new(2),
            ..config()
        };
        assert_eq!(size(&set, Some(warm(1, 6))), (7, 2, Some(8)));
        assert_eq!(size(&config(), None), (16, 1, None));
        let free = Config {
            memory: None,
            ..config()
        };
        assert_eq!(size(&free, Some(warm(1, 6))), (16, 1, None));
    }

    #[test]
    fn a_pool_that_does_not_fit_is_an_error() {
        let config = Config {
            workers: NonZeroUsize::new(16),
            memory: Some(20 * GIB),
            ..config()
        };
        let error = Plan::new(&config, Some(warm(1, 6))).unwrap_err();
        assert!(matches!(error, StartError::Memory { needs: GIB, limit } if limit < GIB));
    }

    fn queue(wants: Vec<(Wants, u64)>) -> Queue {
        let jobs = wants.into_iter().map(|(wants, waited)| Waiting {
            job: Job {
                node: Arc::new(Node::Header(String::new())),
                is_gone: Arc::default(),
                done: Box::new(|_| ()),
            },
            wants,
            since: Instant::now()
                .checked_sub(Duration::from_secs(waited))
                .unwrap(),
        });
        Queue {
            jobs: jobs.collect(),
            live: HashMap::from([
                (1, vec!["A".to_owned()]),
                (2, vec!["A".to_owned(), "C".to_owned()]),
            ]),
            ..Queue::default()
        }
    }

    #[test]
    fn a_command_goes_to_a_worker_that_has_its_state() {
        let header = |name: &str| Wants::Header(name.to_owned());
        let workers = |ids: &[u64], cost| Wants::Workers(ids.to_vec(), Duration::from_secs(cost));
        let choose = |wants, id| queue(wants).choose(id, |header| header == "A");

        let both = vec![(header("A"), 0), (workers(&[2], 60), 0)];
        assert_eq!(choose(both.clone(), 1), Choice::Take(0));
        assert_eq!(choose(both, 2), Choice::Take(1));
        // It waits for the other worker, but not longer than it takes to
        // make the state again.
        let wait = Choice::Wait(Duration::from_millis(200));
        assert_eq!(choose(vec![(workers(&[2], 60), 0)], 1), wait);
        assert_eq!(choose(vec![(workers(&[2], 60), 61)], 1), Choice::Take(0));
        // The worker 3 is gone.
        assert_eq!(choose(vec![(workers(&[3], 60), 0)], 1), Choice::Take(0));
        // Imports that the worker has are first, for a short time.
        let other = |waited| vec![(header("B"), waited), (header("A"), 0)];
        assert_eq!(choose(other(0), 1), Choice::Take(1));
        assert_eq!(choose(other(5), 1), Choice::Take(0));
        // No worker has the imports B, and another one has the imports C.
        assert_eq!(choose(vec![(header("B"), 0)], 1), Choice::Take(0));
        assert_eq!(choose(vec![(header("C"), 0)], 1), wait);
        assert_eq!(choose(vec![(header("C"), 5)], 1), Choice::Take(0));
        assert_eq!(choose(Vec::new(), 1), wait);
    }
}
