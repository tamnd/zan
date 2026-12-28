//! A pool of Lean workers that have their imports loaded.
//!
//! Each worker is one process of the REPL of leanprover-community. A
//! worker loads the imports one time, and then runs many requests on them.
//! The pool gives each request to a free worker, and starts a worker again
//! when it uses too much memory, needs too long or crashes.
//!
//! A client talks to the pool with the messages of the REPL ([`message`]).
//! Two fields are new: a request with an `id` can be answered out of order,
//! and `timeout` is the time for one request in seconds.
//!
//! The numbers of environments and proof states are those of the
//! connection, not those of a worker. If a worker is gone, the pool runs
//! the commands that made a state again on another worker ([`state`]).

mod listen;
mod message;
mod pool;
mod serve;
mod state;
mod worker;

pub use listen::{Address, Listener};
pub use pool::{Pool, StartError, Stats};

use std::ffi::OsString;
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::PathBuf;
use std::time::Duration;

/// The memory of a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Memory {
    /// The memory that only this process uses.
    pub private: u64,
    /// The pages of files that it maps. The workers share them.
    pub shared: u64,
}

/// What a pool needs.
#[derive(Debug, Clone)]
pub struct Config {
    /// The program of the REPL.
    pub program: PathBuf,
    /// Changes to the environment. `None` removes the variable.
    pub env: Vec<(OsString, Option<OsString>)>,
    /// The directory of the workers.
    pub cwd: PathBuf,
    /// The modules that each worker loads at its start.
    pub imports: Vec<String>,
    /// The number of workers. `None`: as many as the CPUs and the memory
    /// allow.
    pub workers: Option<NonZeroUsize>,
    /// The threads of each worker. `None`: the CPUs, shared between them.
    pub threads: Option<NonZeroUsize>,
    /// The CPUs that the pool can use.
    pub cpus: NonZeroUsize,
    /// The time for a request that sets none. `None`: no limit.
    pub timeout: Option<Duration>,
    /// Start a worker again after so many requests.
    pub max_requests: Option<NonZeroU64>,
    /// The private memory that one worker can use. `None`: an equal part
    /// of `memory`.
    pub worker_memory: Option<u64>,
    /// The memory for all workers. `None`: no limit.
    pub memory: Option<u64>,
    /// Read the memory of a process. `None` when the system does not say.
    pub memory_of: fn(u32) -> Option<Memory>,
    /// Whether the pool must stop now.
    pub stopped: fn() -> bool,
}
