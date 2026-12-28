//! One worker: a process of the REPL.

use std::collections::HashMap;
use std::io::{self, BufRead as _, BufReader, Read, Write as _};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::message::Answer;
use crate::{Config, Memory};

/// How often zan looks at the memory of a worker that runs a request.
const TICK: Duration = Duration::from_millis(200);

/// The time to load the imports. A first `import Mathlib` from a slow disk
/// can take minutes.
const LOAD: Duration = Duration::from_mins(15);

/// How much of stderr zan keeps.
const TAIL: usize = 4096;

/// Why a worker gave no answer. It is gone then.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Lost {
    Timeout(Duration),
    /// The memory that it used.
    Memory(u64),
    /// It ended, with the end of its stderr.
    Ended(String),
    /// The pool stops.
    Stopped,
}

/// Whether the pool must stop.
#[derive(Debug, Clone)]
pub(crate) struct Stop {
    own: Arc<AtomicBool>,
    outside: fn() -> bool,
}

impl Stop {
    pub(crate) fn new(outside: fn() -> bool) -> Self {
        Stop {
            own: Arc::default(),
            outside,
        }
    }

    pub(crate) fn set(&self) {
        self.own.store(true, Ordering::Relaxed);
    }

    pub(crate) fn is_set(&self) -> bool {
        self.own.load(Ordering::Relaxed) || (self.outside)()
    }
}

/// The imports that a worker has.
#[derive(Debug, Clone)]
pub(crate) struct Loaded {
    pub(crate) env: u64,
    pub(crate) answer: Answer,
}

pub(crate) struct Worker {
    /// A number that no other worker of the pool has or had.
    pub(crate) id: u64,
    child: Child,
    input: Option<ChildStdin>,
    answers: Receiver<Vec<u8>>,
    errors: Arc<Mutex<Vec<u8>>>,
    /// The environments of the headers that it has loaded.
    headers: HashMap<String, Loaded>,
    memory_of: fn(u32) -> Option<Memory>,
    stop: Stop,
    /// The private memory that it can use.
    pub(crate) limit: Option<u64>,
    /// The requests that it has answered.
    pub(crate) served: u64,
    /// How often it loaded imports. Lean maps the files of the first ones,
    /// and all processes share them. It copies later ones if a module comes
    /// again.
    pub(crate) imports: u32,
}

impl Worker {
    pub(crate) fn start(
        id: u64,
        config: &Config,
        threads: usize,
        stop: &Stop,
    ) -> io::Result<Worker> {
        let mut command = Command::new(&config.program);
        command
            .current_dir(&config.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (name, value) in &config.env {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        command.env("LEAN_NUM_THREADS", threads.to_string());
        // Ctrl-C goes only to zan, which then ends its workers with all the
        // processes that they started.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = command.spawn()?;
        let (sender, answers) = mpsc::channel();
        if let Some(stdout) = child.stdout.take() {
            std::thread::spawn(move || read_answers(stdout, &sender));
        }
        let errors = Arc::new(Mutex::new(Vec::new()));
        if let Some(stderr) = child.stderr.take() {
            let errors = Arc::clone(&errors);
            std::thread::spawn(move || keep_tail(stderr, &errors));
        }
        Ok(Worker {
            id,
            input: child.stdin.take(),
            child,
            answers,
            errors,
            headers: HashMap::new(),
            memory_of: config.memory_of,
            stop: stop.clone(),
            limit: None,
            served: 0,
            imports: 0,
        })
    }

    /// Whether the process still runs.
    pub(crate) fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub(crate) fn memory(&self) -> Option<Memory> {
        (self.memory_of)(self.child.id())
    }

    /// Send `request` and wait for the answer.
    pub(crate) fn ask(
        &mut self,
        request: &Map<String, Value>,
        timeout: Option<Duration>,
    ) -> Result<Answer, Lost> {
        let mut text = serde_json::to_string(request).unwrap_or_default();
        text.push_str("\n\n");
        let sent = self
            .input
            .as_mut()
            .ok_or(io::ErrorKind::BrokenPipe.into())
            .and_then(|input| {
                input.write_all(text.as_bytes())?;
                input.flush()
            });
        if sent.is_err() {
            return Err(self.ended());
        }
        let end = timeout.and_then(|timeout| Instant::now().checked_add(timeout));
        loop {
            let left = end.map(|end| end.saturating_duration_since(Instant::now()));
            if left.is_some_and(|left| left.is_zero()) {
                return Err(Lost::Timeout(timeout.unwrap_or_default()));
            }
            match self.answers.recv_timeout(left.unwrap_or(TICK).min(TICK)) {
                Ok(text) => {
                    return Answer::parse(&text).ok_or_else(|| {
                        let text = String::from_utf8_lossy(&text);
                        Lost::Ended(format!("this is not JSON: {}", text.trim()))
                    });
                }
                Err(RecvTimeoutError::Timeout) => {
                    if self.stop.is_set() {
                        return Err(Lost::Stopped);
                    }
                    if let Some(used) = self.over_limit() {
                        return Err(Lost::Memory(used));
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return Err(self.ended()),
            }
        }
    }

    /// The private memory, if it is more than the worker can use.
    fn over_limit(&self) -> Option<u64> {
        let limit = self.limit?;
        let used = self.memory()?.private;
        (used > limit).then_some(used)
    }

    fn ended(&mut self) -> Lost {
        if self.stop.is_set() {
            return Lost::Stopped;
        }
        // The end of stderr can come a moment after the end of stdout.
        let end = Instant::now() + TICK * 5;
        let mut status = None;
        while Instant::now() < end && status.is_none() {
            status = self.child.try_wait().ok().flatten();
            std::thread::sleep(Duration::from_millis(10));
        }
        let errors = self.errors.lock().unwrap_or_else(PoisonError::into_inner);
        let errors = String::from_utf8_lossy(&errors);
        let status = status.map_or_else(String::new, |status| status.to_string());
        Lost::Ended(match (status.as_str(), errors.trim()) {
            ("", "") => "it closed its output".to_owned(),
            (status, "") => status.to_owned(),
            ("", errors) => errors.to_owned(),
            (status, errors) => format!("{status}\n{errors}"),
        })
    }

    /// The environment of `header`, if the worker has it.
    pub(crate) fn header(&self, header: &str) -> Option<&Loaded> {
        self.headers.get(header)
    }

    /// The headers that the worker has loaded.
    pub(crate) fn headers(&self) -> impl Iterator<Item = &str> {
        self.headers.keys().map(String::as_str)
    }

    /// Load `header`. If Lean cannot, this is its answer.
    pub(crate) fn load(&mut self, header: &str) -> Result<Result<Loaded, Answer>, Lost> {
        if let Some(loaded) = self.header(header) {
            return Ok(Ok(loaded.clone()));
        }
        self.imports += 1;
        let mut request = Map::new();
        request.insert("cmd".to_owned(), json!(header));
        let answer = self.ask(&request, Some(LOAD))?;
        let Some(env) = answer.numbers().env else {
            return Ok(Err(answer));
        };
        let loaded = Loaded { env, answer };
        self.headers.insert(header.to_owned(), loaded.clone());
        Ok(Ok(loaded))
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // The REPL ends at the end of its input, but not in the middle of a
        // request.
        self.input = None;
        end_group(self.child.id());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// End the process group `pid`, which a worker started.
fn end_group(pid: u32) {
    #[cfg(unix)]
    {
        use rustix::process::{Pid, Signal, kill_process_group};
        if let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) {
            // The process can be gone already.
            let _ = kill_process_group(pid, Signal::KILL);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// Send each answer of the REPL. An empty line ends an answer.
fn read_answers(stdout: impl Read, sender: &mpsc::Sender<Vec<u8>>) {
    let mut stdout = BufReader::new(stdout);
    let mut text = Vec::new();
    loop {
        let start = text.len();
        match stdout.read_until(b'\n', &mut text) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if !text[start..].trim_ascii().is_empty() {
            continue;
        }
        text.truncate(start);
        if !text.is_empty() && sender.send(std::mem::take(&mut text)).is_err() {
            return;
        }
    }
}

/// Read `stderr` to its end, and keep the last part.
fn keep_tail(mut stderr: impl Read, tail: &Mutex<Vec<u8>>) {
    let mut buffer = [0; 1024];
    while let Ok(n @ 1..) = stderr.read(&mut buffer) {
        let mut tail = tail.lock().unwrap_or_else(PoisonError::into_inner);
        tail.extend_from_slice(&buffer[..n]);
        let extra = tail.len().saturating_sub(TAIL);
        tail.drain(..extra);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_ends_at_an_empty_line() {
        let (sender, answers) = mpsc::channel();
        read_answers(
            &b"\n{\"env\":\n 0}\n\n{\"env\": 1}\r\n\r\n{\"env\""[..],
            &sender,
        );
        drop(sender);
        let answers: Vec<_> = answers.iter().collect();
        assert_eq!(answers, [&b"{\"env\":\n 0}\n"[..], b"{\"env\": 1}\r\n"]);
    }

    #[test]
    fn only_the_end_of_stderr_stays() {
        let tail = Mutex::new(Vec::new());
        let text = [vec![b'a'; 5000], b"end".to_vec()].concat();
        keep_tail(text.as_slice(), &tail);
        let tail = tail.into_inner().unwrap();
        assert_eq!(tail.len(), TAIL);
        assert!(tail.ends_with(b"aend"));
    }
}
