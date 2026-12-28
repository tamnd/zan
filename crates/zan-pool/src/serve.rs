//! A connection: read its requests, and write the answers.

use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::message::{Answer, Request, Requests, Status, failure, split};
use crate::pool::{Job, Pool};
use crate::state::{Command, Node, State, States};
use crate::worker::Lost;

/// The requests of a connection that can be open at the same time. zan
/// reads no more of them until there are answers.
const MAX_OPEN: usize = 1024;

/// An answer, or why there is none.
type Outcome = Result<Answer, (Status, String)>;

/// A request that has an answer.
struct Finished {
    id: Option<Value>,
    /// The command, for the states in the answer.
    node: Option<Arc<Node>>,
    /// The number of the environment that the answer only repeats.
    same_env: Option<u64>,
    outcome: Outcome,
}

/// The part of a connection that the workers use too.
struct Session {
    state: Mutex<Open>,
    changed: Condvar,
    output: mpsc::Sender<String>,
    is_gone: Arc<AtomicBool>,
}

#[derive(Default)]
struct Open {
    states: States,
    /// The requests with no answer yet.
    count: usize,
    /// The requests with no `id` get their answers in this order.
    next_in: u64,
    next_out: u64,
    ready: BTreeMap<u64, Finished>,
}

/// The place of a request in the order. A request with an `id` has none.
type Place = Option<u64>;

impl Session {
    fn open(&self) -> MutexGuard<'_, Open> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait for a change, or a short time: nothing tells when the client is
    /// gone.
    fn wait<'a>(&self, open: MutexGuard<'a, Open>) -> MutexGuard<'a, Open> {
        self.changed
            .wait_timeout(open, Duration::from_millis(500))
            .unwrap_or_else(PoisonError::into_inner)
            .0
    }

    fn is_gone(&self) -> bool {
        self.is_gone.load(Ordering::Relaxed)
    }

    /// Wait until no request is open.
    fn wait_for_all(&self) {
        let mut open = self.open();
        while open.count > 0 && !self.is_gone() {
            open = self.wait(open);
        }
    }

    /// Take a new request.
    fn begin(&self, has_id: bool) -> Place {
        let mut open = self.open();
        while open.count >= MAX_OPEN && !self.is_gone() {
            open = self.wait(open);
        }
        open.count += 1;
        if has_id {
            return None;
        }
        open.next_in += 1;
        Some(open.next_in - 1)
    }

    /// The state that `find` gives. A client can send a request before it
    /// has the answer that makes the state, so this waits for the requests
    /// before this one.
    fn state(&self, find: impl Fn(&States) -> Option<State>) -> Option<State> {
        let mut open = self.open();
        loop {
            // The request itself is open too.
            if let Some(state) = find(&open.states) {
                return Some(state);
            }
            if open.count <= 1 || self.is_gone() {
                return None;
            }
            open = self.wait(open);
        }
    }

    fn finish(&self, place: Place, finished: Finished) {
        let mut open = self.open();
        match place {
            None => self.write(&mut open, finished),
            Some(place) => {
                open.ready.insert(place, finished);
                loop {
                    let next = open.next_out;
                    let Some(finished) = open.ready.remove(&next) else {
                        break;
                    };
                    open.next_out += 1;
                    self.write(&mut open, finished);
                }
            }
        }
        drop(open);
        self.changed.notify_all();
    }

    /// Give the states their numbers, and send the answer.
    fn write(&self, open: &mut Open, finished: Finished) {
        let id = finished.id.as_ref();
        let text = match finished.outcome {
            Ok(mut answer) => {
                if let Some(node) = &finished.node {
                    let numbers = answer.numbers();
                    let numbers = open.states.add(node, &numbers, finished.same_env);
                    answer.renumber(&numbers);
                }
                answer.text(id)
            }
            Err((status, message)) => failure(status, &message, id),
        };
        open.count -= 1;
        // The writer is gone when the client is.
        let _ = self.output.send(text);
    }
}

impl Pool {
    /// Answer the requests of `input` until its end. `is_strict`: stop at a
    /// request that is not JSON.
    pub fn serve(
        &self,
        input: impl BufRead,
        output: impl Write + Send + 'static,
        is_strict: bool,
    ) -> io::Result<()> {
        let (sender, texts) = mpsc::channel::<String>();
        let is_gone = Arc::new(AtomicBool::new(false));
        let writer = std::thread::spawn({
            let is_gone = Arc::clone(&is_gone);
            move || {
                let result = write_all(output, &texts);
                if result.is_err() {
                    is_gone.store(true, Ordering::Relaxed);
                }
                result
            }
        });
        let session = Arc::new(Session {
            state: Mutex::default(),
            changed: Condvar::new(),
            output: sender,
            is_gone,
        });
        let result = self.read(&session, input, is_strict);
        session.wait_for_all();
        // The writer ends when it cannot write, or when no command has the
        // session.
        drop(session);
        result.and(writer.join().unwrap_or(Ok(())))
    }

    fn read(&self, session: &Arc<Session>, input: impl BufRead, is_strict: bool) -> io::Result<()> {
        let mut requests = Requests::new(input);
        while !session.is_gone() {
            let Some(text) = requests.next()? else {
                break;
            };
            match Request::parse(&text) {
                Ok(request) => self.answer(session, request),
                Err(invalid) => {
                    let place = session.begin(invalid.id.is_some());
                    let is_end = is_strict && !invalid.is_json;
                    session.finish(place, refused(invalid.id, invalid.message));
                    if is_end {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    /// Give `request` to the workers.
    fn answer(&self, session: &Arc<Session>, mut request: Request) {
        let id = request.id.take();
        let place = session.begin(id.is_some());
        // An answer to `pickleTo` has the environment of the request.
        let same_env = request
            .fields
            .contains_key("pickleTo")
            .then_some(request.env)
            .flatten();
        let node = match self.command(session, request) {
            Ok(command) => Arc::new(command),
            Err(message) => {
                session.finish(place, refused(id, message));
                return;
            }
        };
        let session = Arc::clone(session);
        self.add(Job {
            node: Arc::clone(&node),
            is_gone: Arc::clone(&session.is_gone),
            done: Box::new(move |result| {
                let finished = Finished {
                    id,
                    node: Some(node),
                    same_env,
                    outcome: result.map_err(|lost| describe(&lost)),
                };
                session.finish(place, finished);
            }),
        });
    }

    /// The command of `request`, or an error for the client.
    fn command(&self, session: &Session, mut request: Request) -> Result<Node, String> {
        let timeout = request.timeout.or(self.timeout());
        if request.text("cmd").is_none()
            && let Some(file) = request.text("path")
        {
            let text = std::fs::read_to_string(self.cwd().join(file))
                .map_err(|e| format!("{e}: {file}"))?;
            request.fields.shift_remove("path");
            request.fields.insert("cmd".to_owned(), json!(text));
        }
        let state = |number: Option<u64>, find: fn(&States, u64) -> Option<State>, error: &str| {
            let Some(number) = number else {
                return Ok(None);
            };
            session
                .state(|states| find(states, number))
                .ok_or_else(|| error.to_owned())
                .map(Some)
        };
        let env = state(request.env, States::env, "Unknown environment.")?;
        let proof = state(request.proof, States::proof, "Unknown proof state.")?;
        if env.is_none()
            && proof.is_none()
            && let Some(split) = request.text("cmd").and_then(split)
        {
            let Some(body) = split.body else {
                return Ok(Node::Header(split.header));
            };
            let fields = with_command(&request.fields, body);
            let command = Command::with_header(split.header, fields, request.fields, timeout);
            return Ok(Node::Command(Box::new(command)));
        }
        Ok(Node::Command(Box::new(Command::new(
            request.fields,
            env,
            proof,
            timeout,
        ))))
    }
}

fn with_command(fields: &Map<String, Value>, command: String) -> Map<String, Value> {
    let mut fields = fields.clone();
    fields.insert("cmd".to_owned(), Value::String(command));
    fields
}

/// The answer to a request that is wrong.
fn refused(id: Option<Value>, message: String) -> Finished {
    Finished {
        id,
        node: None,
        same_env: None,
        outcome: Err((Status::Invalid, message)),
    }
}

fn describe(lost: &Lost) -> (Status, String) {
    match lost {
        Lost::Timeout(time) => (
            Status::Timeout,
            format!(
                "Lean needed more than {}, so zan stopped it.",
                seconds(*time)
            ),
        ),
        Lost::Memory(used) => (
            Status::Memory,
            format!(
                "Lean used {} MiB of memory, which is more than one worker can use, so zan stopped it.",
                used >> 20
            ),
        ),
        Lost::Ended(message) => (Status::Crashed, format!("Lean ended: {message}")),
        Lost::Stopped => (Status::Stopped, "zan stops.".to_owned()),
    }
}

/// `1.5 s`.
fn seconds(time: Duration) -> String {
    format!("{} s", time.as_secs_f64())
}

fn write_all(mut output: impl Write, texts: &mpsc::Receiver<String>) -> io::Result<()> {
    for text in texts {
        output.write_all(text.as_bytes())?;
        output.flush()?;
    }
    Ok(())
}
