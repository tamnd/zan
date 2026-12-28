//! When a `lean` process can start, so that the build keeps its limit of
//! the memory.
//!
//! A job has a slot of [`crate::Config::jobs`], but before it runs `lean`
//! it also waits here. A process starts when the reserved memory of all
//! the running ones and its own estimate are not more than the limit, or
//! when no other one runs. The job with the highest priority is the next.
//!
//! The processes map the `.olean` files that they import, and a page of a
//! file is in the memory one time for all of them. So the estimate counts
//! each file one time, also when more than one process maps it.
//!
//! [`Admission::sample`] looks at the running processes. A process that has
//! more than its estimate gets a larger reservation, so fewer new ones
//! start. zan never stops a process to get its memory, because its work
//! would be lost.

use std::cmp::Reverse;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use crate::memory::{self, Limit, Process};

/// A `lean` has this part of the `.olean` files that it imports in the
/// memory, in percent. In 300 runs on modules of Mathlib with Lean v4.36.0
/// and v4.37.1, the pages of files were always near a line: this part of
/// the imports, and 560 to 640 MiB for the files of Lean itself. It is more
/// than 100, because a module can have more files than its `.olean`.
const PART_OF_IMPORTS: u64 = 118;

/// The pages of the files of Lean itself, before a process shows it.
pub(crate) const FILES_OF_LEAN: u64 = 640 << 20;

/// A process with so many looks has opened all its files.
const LOOKS_OF_A_LONG_RUN: u32 = 3;

/// The files that a process maps: the number of the module and the size of
/// its `.olean`.
pub(crate) type Imports = Arc<[(usize, u64)]>;

/// A job that wants to run `lean`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Request {
    /// No other job that waits or runs has this number.
    pub(crate) node: usize,
    /// The job with the highest value starts first.
    pub(crate) priority: u64,
    /// The private memory that the process probably needs, in bytes.
    pub(crate) memory: u64,
    pub(crate) imports: Imports,
    /// Run it when nothing else runs, and before all other jobs.
    pub(crate) alone: bool,
}

/// A process that has its permit.
#[derive(Debug)]
struct Running {
    node: usize,
    alone: bool,
    /// The process ID, when it runs.
    pid: Option<u32>,
    reserved: u64,
    /// The private memory at the last look, and the most of all looks.
    now: u64,
    peak: Option<u64>,
    imports: Imports,
    looks: u32,
}

#[derive(Debug, Default)]
struct State {
    running: Vec<Running>,
    waiting: Vec<Request>,
    /// How many running processes import each module.
    uses: Vec<u32>,
    /// The size of all modules that a running process imports.
    imported: u64,
    /// The pages of other files, which each process maps: the estimate, and
    /// the most that a process had.
    expected: u64,
    seen: u64,
    /// A long process has shown what the other files need.
    known: bool,
    /// The limit in bytes. `None` if zan cannot read the memory.
    budget: Option<u64>,
    /// The system is short of memory.
    short: bool,
    stopping: bool,
}

impl State {
    /// Whether the job `request`, which is in `waiting`, can start now.
    fn admits(&self, request: &Request) -> bool {
        let order = |r: &Request| (r.alone, r.priority, r.memory, Reverse(r.node));
        if self.waiting.iter().any(|r| order(r) > order(request)) {
            return false;
        }
        if self.running.is_empty() {
            return true;
        }
        if self.short || request.alone || self.running.iter().any(|r| r.alone) {
            return false;
        }
        let new = |n: usize| self.uses.get(n).is_none_or(|&uses| uses == 0);
        let more: u64 = request
            .imports
            .iter()
            .filter(|(n, _)| new(*n))
            .map(|(_, size)| size)
            .sum();
        let files = resident(self.imported + more).saturating_add(self.other_files());
        let used = self
            .running
            .iter()
            .map(|r| r.reserved)
            .fold(files.saturating_add(request.memory), u64::saturating_add);
        self.budget.is_none_or(|budget| used <= budget)
    }

    /// The pages of the files that are not an import.
    fn other_files(&self) -> u64 {
        if self.known {
            self.seen
        } else {
            self.seen.max(self.expected)
        }
    }

    /// The process of `request` starts.
    fn start(&mut self, request: Request) {
        debug_assert!(self.running.iter().all(|r| r.node != request.node));
        for &(n, size) in &*request.imports {
            if self.uses.len() <= n {
                self.uses.resize(n + 1, 0);
            }
            if self.uses[n] == 0 {
                self.imported += size;
            }
            self.uses[n] += 1;
        }
        self.running.push(Running {
            node: request.node,
            alone: request.alone,
            pid: None,
            reserved: request.memory,
            now: 0,
            peak: None,
            imports: request.imports,
            looks: 0,
        });
    }

    /// The process of the job `node` is done.
    fn end(&mut self, node: usize) {
        let Some(at) = self.running.iter().position(|r| r.node == node) else {
            return;
        };
        let old = self.running.swap_remove(at);
        self.known |= old.looks >= LOOKS_OF_A_LONG_RUN;
        for &(n, size) in &*old.imports {
            self.uses[n] -= 1;
            if self.uses[n] == 0 {
                self.imported -= size;
            }
        }
    }

    /// Take what a look at the process `pid` gave.
    fn looked(&mut self, pid: u32, process: Process) {
        let Some(running) = self.running.iter_mut().find(|r| r.pid == Some(pid)) else {
            return;
        };
        let private = process.private;
        running.now = private;
        running.peak = running.peak.max(Some(private));
        if private > running.reserved {
            running.reserved = private.saturating_add(private / 10);
        }
        running.looks += 1;
        let imports = resident(running.imports.iter().map(|(_, size)| size).sum());
        self.seen = self.seen.max(process.shared.saturating_sub(imports));
    }
}

/// The pages of `.olean` files with `bytes` bytes that are in the memory.
fn resident(bytes: u64) -> u64 {
    (bytes / 100).saturating_mul(PART_OF_IMPORTS)
}

/// The jobs that run `lean` or wait for it.
#[derive(Debug)]
pub(crate) struct Admission {
    limit: Limit,
    state: Mutex<State>,
    /// Wakes the jobs that wait.
    changed: Condvar,
}

impl Admission {
    /// `expected` is the memory of the files that each process maps, when
    /// they are not in [`Request::imports`].
    pub(crate) fn new(limit: Limit, expected: u64) -> Admission {
        let admission = Admission {
            limit,
            state: Mutex::new(State {
                expected,
                ..State::default()
            }),
            changed: Condvar::new(),
        };
        admission.read_system();
        admission
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait until the job can run `lean`. `None` if [`Admission::stop`]
    /// came first.
    pub(crate) fn wait(&self, request: Request) -> Option<Permit<'_>> {
        let node = request.node;
        let mut state = self.lock();
        state.waiting.push(request.clone());
        while !state.stopping && !state.admits(&request) {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        state.waiting.retain(|r| r.node != node);
        if state.stopping {
            return None;
        }
        state.start(request);
        drop(state);
        // The next job is now the first one that waits.
        self.changed.notify_all();
        Some(Permit {
            admission: self,
            node,
        })
    }

    /// Let no other job start.
    pub(crate) fn stop(&self) {
        self.lock().stopping = true;
        self.changed.notify_all();
    }

    /// Look at the memory of the running processes.
    pub(crate) fn sample(&self) {
        let pids: Vec<u32> = self.lock().running.iter().filter_map(|r| r.pid).collect();
        let looks: Vec<(u32, Process)> = pids
            .into_iter()
            .filter_map(|pid| Some((pid, memory::process(pid)?)))
            .collect();
        let mut state = self.lock();
        for (pid, process) in looks {
            state.looked(pid, process);
        }
    }

    /// Read the memory of the system again. The limit in percent is of the
    /// memory that the build has or can get.
    pub(crate) fn read_system(&self) {
        let system = memory::system();
        let short = memory::is_short(system);
        let mut state = self.lock();
        let own: u64 = state.running.iter().map(|r| r.now).sum();
        state.short = short;
        state.budget = self
            .limit
            .bytes(system.map(|s| s.available.saturating_add(own)));
        drop(state);
        self.changed.notify_all();
    }

    /// The limit in bytes, as it is now.
    pub(crate) fn budget(&self) -> Option<u64> {
        self.lock().budget
    }
}

/// Lets one job run `lean`. The memory is free again when it drops.
#[derive(Debug)]
pub(crate) struct Permit<'a> {
    admission: &'a Admission,
    node: usize,
}

impl Permit<'_> {
    /// The process `pid` runs for this job. With `None` it is about to
    /// end, and its ID can go to another process.
    pub(crate) fn set(&self, pid: Option<u32>) {
        let mut state = self.admission.lock();
        if let Some(running) = state.running.iter_mut().find(|r| r.node == self.node) {
            running.pid = pid;
        }
    }

    /// The most private memory of all looks. `None` if the process was
    /// too short for a look.
    pub(crate) fn peak(&self) -> Option<u64> {
        let state = self.admission.lock();
        state
            .running
            .iter()
            .find(|r| r.node == self.node)
            .and_then(|r| r.peak)
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.admission.lock().end(self.node);
        self.admission.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(node: usize, priority: u64, memory: u64) -> Request {
        Request {
            node,
            priority,
            memory,
            imports: Imports::default(),
            alone: false,
        }
    }

    fn running(node: usize, reserved: u64) -> Running {
        Running {
            node,
            alone: false,
            pid: Some(u32::try_from(node).unwrap()),
            reserved,
            now: 0,
            peak: None,
            imports: Imports::default(),
            looks: 0,
        }
    }

    fn state(budget: u64) -> State {
        State {
            budget: Some(budget),
            ..State::default()
        }
    }

    #[test]
    fn a_job_starts_when_its_memory_is_free() {
        let mut s = state(100);
        s.running = vec![running(0, 60)];
        s.waiting = vec![request(1, 1, 40)];
        assert!(s.admits(&s.waiting[0]));
        s.seen = 1;
        assert!(!s.admits(&s.waiting[0]));
        s.budget = None;
        assert!(s.admits(&s.waiting[0]));
        s.short = true;
        assert!(!s.admits(&s.waiting[0]));
        // With no other process it starts always.
        s.running.clear();
        s.budget = Some(1);
        assert!(s.admits(&s.waiting[0]));
    }

    #[test]
    fn the_highest_priority_is_first() {
        let mut s = state(100);
        s.waiting = vec![request(1, 1, 1), request(2, 9, 50), request(3, 9, 60)];
        let first: Vec<usize> = s
            .waiting
            .iter()
            .filter(|r| s.admits(r))
            .map(|r| r.node)
            .collect();
        assert_eq!(first, [3]);
        // A small job does not go before a large one that waits.
        s.running = vec![running(0, 70)];
        assert!(!s.waiting.iter().any(|r| s.admits(r)));
    }

    #[test]
    fn a_job_that_runs_alone_waits_for_all_others() {
        let mut s = state(100);
        let alone = Request {
            alone: true,
            ..request(1, 0, 1)
        };
        s.waiting = vec![alone.clone(), request(2, 9, 1)];
        s.running = vec![running(0, 1)];
        assert!(!s.waiting.iter().any(|r| s.admits(r)));
        s.running.clear();
        assert!(s.admits(&alone));
        assert!(!s.admits(&s.waiting[1]));
        s.waiting.remove(0);
        s.running = vec![Running {
            alone: true,
            ..running(1, 1)
        }];
        assert!(!s.admits(&s.waiting[0]));
    }

    #[test]
    fn a_look_makes_the_reservation_larger_but_not_smaller() {
        let mut s = state(100);
        s.running = vec![running(7, 50)];
        let look = |private, shared| Process { private, shared };
        s.looked(7, look(100, 30));
        s.looked(7, look(20, 10));
        s.looked(8, look(900, 900));
        let r = &s.running[0];
        assert_eq!((r.reserved, r.now, r.peak), (110, 20, Some(100)));
        assert_eq!(s.seen, 30);
    }

    #[test]
    fn a_file_that_two_processes_import_counts_one_time() {
        let job = |node, imports: &[(usize, u64)]| Request {
            imports: imports.into(),
            ..request(node, 1, 10)
        };
        let mut s = state(10 + 10 + 354);
        s.start(job(0, &[(5, 100), (7, 100)]));
        assert_eq!(s.imported, 200);
        s.waiting = vec![job(1, &[(5, 100), (6, 100)])];
        assert!(s.admits(&s.waiting[0]));
        s.waiting = vec![job(1, &[(5, 100), (6, 200)])];
        assert!(!s.admits(&s.waiting[0]));
        s.start(job(2, &[(5, 100)]));
        s.end(0);
        assert_eq!(s.imported, 100);
        s.end(2);
        assert_eq!((s.imported, s.running.len()), (0, 0));
    }

    #[test]
    fn a_long_run_shows_the_size_of_the_other_files() {
        let mut s = state(1000);
        s.expected = 600;
        let job = Request {
            imports: Imports::from([(0, 100)]),
            ..request(3, 1, 10)
        };
        let look = Process {
            private: 5,
            shared: 418,
        };
        for (looks, other) in [(1, 600), (LOOKS_OF_A_LONG_RUN, 300)] {
            s.start(job.clone());
            s.running[0].pid = Some(3);
            for _ in 0..looks {
                s.looked(3, look);
            }
            assert_eq!(s.other_files(), 600.max(other));
            s.end(3);
            assert_eq!(s.other_files(), other);
        }
        // A larger process counts at once.
        s.start(job);
        s.running[0].pid = Some(3);
        s.looked(
            3,
            Process {
                shared: 518,
                ..look
            },
        );
        assert_eq!(s.other_files(), 400);
    }

    #[test]
    fn a_permit_gives_its_memory_back() {
        let admission = Admission::new(Limit::Bytes(100), 0);
        let first = admission.wait(request(0, 1, 80)).unwrap();
        assert_eq!(first.peak(), None);
        std::thread::scope(|scope| {
            let second = scope.spawn(|| admission.wait(request(1, 1, 80)).is_some());
            while admission.lock().waiting.is_empty() {
                std::thread::yield_now();
            }
            drop(first);
            assert!(second.join().unwrap());
        });
        assert_eq!(admission.budget(), Some(100));
        assert_eq!(admission.lock().running.len(), 0);
    }

    #[test]
    fn a_stop_ends_the_wait() {
        let admission = Admission::new(Limit::Bytes(100), 0);
        let _first = admission.wait(request(0, 1, 80)).unwrap();
        std::thread::scope(|scope| {
            let second = scope.spawn(|| admission.wait(request(1, 1, 80)).is_none());
            while admission.lock().waiting.is_empty() {
                std::thread::yield_now();
            }
            admission.stop();
            assert!(second.join().unwrap());
        });
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_sample_reads_the_running_process() {
        let admission = Admission::new(Limit::Percent(80), 0);
        assert!(admission.budget().unwrap() > 0);
        let permit = admission.wait(request(0, 1, 1)).unwrap();
        permit.set(Some(std::process::id()));
        admission.sample();
        assert!(permit.peak().unwrap() > 0);
        permit.set(None);
        admission.read_system();
        assert!(admission.lock().running[0].pid.is_none());
    }
}
