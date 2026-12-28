//! `zan pool`: many Lean commands on workers that have their imports
//! loaded. The crate `zan-pool` has the workers and the messages. This
//! module finds the REPL and the project, and handles the options.
//!
//! stdin and stdout are for requests and answers only, also with `--json`.
//! zan writes all other text to stderr.

use std::io::{self, BufReader};
use std::num::NonZeroUsize;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use zan_cli::args::{GlobalArgs, PoolArgs};
use zan_cli::value::MemLimit;
use zan_errors::{Code, Diagnostic, Exit};
use zan_output::format;
use zan_pool::{Address, Config, Listener, Memory, Pool, StartError, Stats};

use crate::Output;
use crate::tool::{self, Prepared};
use crate::watch::child;

/// How often zan looks if the pool must end.
const TICK: Duration = Duration::from_millis(50);

/// `zan pool`.
pub(crate) fn run(args: &PoolArgs, global: &GlobalArgs) -> ExitCode {
    // stdout is for the answers only.
    let global = GlobalArgs {
        json: false,
        ..global.clone()
    };
    let out = Output::new(&global);
    run_pool(args, &global, &out).unwrap_or_else(|diagnostic| out.finish(Err(diagnostic)))
}

fn run_pool(args: &PoolArgs, global: &GlobalArgs, out: &Output) -> Result<ExitCode, Diagnostic> {
    check_imports(&args.imports)?;
    let worker_memory = worker_memory(args)?;
    // An address that is wrong or in use is an error before the long part.
    let listener = args.listen.as_deref().map(listen).transpose()?;
    let result = serve(args, worker_memory, listener.as_ref(), (global, out));
    if let Some(listener) = &listener {
        listener.close();
    }
    result
}

fn serve(
    args: &PoolArgs,
    worker_memory: Option<u64>,
    listener: Option<&Arc<Listener>>,
    (global, out): (&GlobalArgs, &Output),
) -> Result<ExitCode, Diagnostic> {
    let ready = match tool::repl("`zan pool`", global, out)? {
        Prepared::Ready(ready) => ready,
        Prepared::End(code) => return Ok(code),
    };
    child::catch_stop();
    let memory = crate::engine::memory(global.mem).now();
    let config = Config {
        program: ready.program,
        env: ready.env.into_iter().collect(),
        cwd: ready.cwd,
        imports: args.imports.clone(),
        workers: args.workers,
        threads: args.threads_per_worker,
        cpus: std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN),
        timeout: (args.timeout > 0).then(|| Duration::from_secs(args.timeout)),
        max_requests: args.max_requests,
        worker_memory,
        memory,
        memory_of,
        stopped: child::stopped,
    };
    let start = Instant::now();
    let pool = match Pool::start(config) {
        Ok(pool) => Arc::new(pool),
        Err(StartError::Stopped) => return Ok(Exit::Interrupted.into()),
        Err(error) => return Err(not_started(&error, args)),
    };
    out.note(&started(&pool, args, start.elapsed()));
    let served = {
        let (pool, listener) = (Arc::clone(&pool), listener.cloned());
        std::thread::spawn(move || match listener {
            Some(listener) => {
                pool.listen(&listener);
                Ok(())
            }
            None => pool.serve(BufReader::new(io::stdin()), io::stdout(), false),
        })
    };
    if let Some(listener) = listener {
        out.note(&format!("The pool listens on {}", listener.address()));
    }
    while !served.is_finished() && !child::stopped() && pool.failed().is_none() {
        std::thread::sleep(TICK);
    }
    let failed = pool.failed();
    let is_done = served.is_finished();
    let stats = pool.stop();
    report(stats, start.elapsed(), out);
    // The lock of the REPL ends here, after the last worker.
    drop(ready.lock);
    if let Some(error) = failed {
        return Err(Diagnostic::new(
            Code::PoolStart,
            "the pool ended because its workers do not start again",
        )
        .detail(error));
    }
    if !is_done {
        // Ctrl-C is the usual end of a pool with a socket.
        let exit = listener.map_or(Exit::Interrupted, |_| Exit::Success);
        return Ok(exit.into());
    }
    match served.join().unwrap_or(Ok(())) {
        Ok(()) => Ok(Exit::Success.into()),
        // The reader of the answers has enough, as `head` does.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(Exit::Success.into()),
        Err(e) => Err(Diagnostic::new(
            Code::Internal,
            format!("zan could not read the requests or write the answers: {e}"),
        )),
    }
}

/// The memory of a worker.
fn memory_of(pid: u32) -> Option<Memory> {
    let memory = zan_build::process_memory(pid)?;
    Some(Memory {
        private: memory.private,
        shared: memory.shared,
    })
}

fn check_imports(imports: &[String]) -> Result<(), Diagnostic> {
    let is_name = |name: &str| !name.is_empty() && !name.contains(char::is_whitespace);
    match imports.iter().find(|name| !is_name(name)) {
        None => Ok(()),
        Some(name) => Err(Diagnostic::new(
            Code::SettingInvalid,
            format!("`{name}` in --import is not the name of a module"),
        )
        .hint("Give --import once for each module, for example --import Mathlib.Data.Nat.Basic")
        .exit(Exit::Usage)),
    }
}

fn worker_memory(args: &PoolArgs) -> Result<Option<u64>, Diagnostic> {
    match args.worker_mem {
        None => Ok(None),
        Some(MemLimit::Bytes(bytes)) => Ok(Some(bytes)),
        Some(MemLimit::Percent(_)) => Err(Diagnostic::new(
            Code::SettingInvalid,
            "--worker-mem must be a size, not a percentage",
        )
        .hint("Give a size such as --worker-mem 4GiB")
        .exit(Exit::Usage)),
    }
}

fn listen(text: &str) -> Result<Arc<Listener>, Diagnostic> {
    let address = Address::parse(text).map_err(|why| {
        Diagnostic::new(
            Code::SettingInvalid,
            format!("`{text}` in --listen is not valid: {why}"),
        )
        .exit(Exit::Usage)
    })?;
    let listener = Listener::bind(&address).map_err(|e| {
        Diagnostic::new(
            Code::SettingInvalid,
            format!("zan cannot listen on {address}: {e}"),
        )
        .hint("Stop the program that uses the address, or give another one")
    })?;
    Ok(Arc::new(listener))
}

fn not_started(error: &StartError, args: &PoolArgs) -> Diagnostic {
    match error {
        StartError::Memory { needs, limit } => Diagnostic::new(
            Code::PoolMemory,
            format!(
                "one worker needs {} with its imports, and it can use {}",
                format::bytes(*needs),
                format::bytes(*limit)
            ),
        )
        .hint(
            "Start fewer workers with --workers, or allow more memory with --mem or --worker-mem",
        ),
        StartError::Imports(message) => Diagnostic::new(
            Code::PoolStart,
            format!("Lean cannot load `{}`", args.imports.join("`, `")),
        )
        .detail(message)
        .hint("Run `zan cache get` for Mathlib, or `zan build` for modules of your project"),
        error => Diagnostic::new(
            Code::PoolStart,
            "the first worker of the pool did not start",
        )
        .detail(error.to_string()),
    }
}

/// `8 workers with 2 threads each, and up to 6.2 GiB for each one (3.1s)`.
fn started(pool: &Pool, args: &PoolArgs, time: Duration) -> String {
    let count =
        |n: usize, one, many| format::count(u64::try_from(n).unwrap_or(u64::MAX), one, many);
    let mut text = count(pool.workers(), "worker", "workers");
    text.push_str(" with ");
    text.push_str(&count(pool.threads(), "thread", "threads"));
    if pool.workers() > 1 {
        text.push_str(" each");
    }
    if let Some(memory) = pool.worker_memory() {
        text.push_str(", up to ");
        text.push_str(&format::bytes(memory));
        text.push_str(" of memory for each one");
    }
    if !args.imports.is_empty() {
        text.push_str(", ");
        text.push_str(&args.imports.join(", "));
        text.push_str(" loaded in ");
        text.push_str(&format::duration(time));
    }
    text
}

/// Say what the pool did.
fn report(stats: Stats, time: Duration, out: &Output) {
    let replaced = [
        (stats.timeouts, "needed too long"),
        (stats.over_memory, "used too much memory"),
        (stats.crashes, "crashed"),
    ];
    let lost: u64 = replaced.iter().map(|(n, _)| n).sum();
    if lost > 0 {
        let why: Vec<String> = replaced
            .iter()
            .filter(|(n, _)| *n > 0)
            .map(|(n, why)| format!("{n} {why}"))
            .collect();
        out.warn_diagnostic(
            &Diagnostic::new(
                Code::WorkerReplaced,
                format!(
                    "zan replaced {}: {}",
                    format::count(lost, "worker", "workers"),
                    why.join(", ")
                ),
            )
            .detail("the answers to these commands have a `status`"),
        );
    }
    out.summary(&format!(
        "Answered {} in {}",
        format::count(stats.answered, "command", "commands"),
        format::duration(time)
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_import_is_one_name() {
        let check = |name: &str| check_imports(&[name.to_owned()]).is_ok();
        assert!(check("Mathlib") && check("A.«b-c».D"));
        assert!(!check("") && !check("import Mathlib") && !check("A\nB"));
    }

    #[test]
    fn the_memory_of_a_worker_is_a_size() {
        let args = |worker_mem| PoolArgs {
            imports: Vec::new(),
            workers: None,
            threads_per_worker: None,
            timeout: 60,
            worker_mem,
            max_requests: None,
            listen: None,
        };
        assert_eq!(worker_memory(&args(None)).unwrap(), None);
        let size = args(Some(MemLimit::Bytes(5)));
        assert_eq!(worker_memory(&size).unwrap(), Some(5));
        assert!(worker_memory(&args(Some(MemLimit::Percent(5)))).is_err());
    }

    #[test]
    fn a_wrong_address_is_an_error_of_the_command_line() {
        let error = listen("tcp:0.0.0.0:80").unwrap_err();
        assert_eq!(error.code(), Code::SettingInvalid);
    }
}
