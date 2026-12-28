//! The environments and proof states of a connection.
//!
//! Lean keeps a state in the memory of one worker, and that worker can end.
//! So the pool also keeps the command that made each state. When a client
//! uses a state that no worker has, the pool runs the commands again.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::message::{Answer, Numbers};
use crate::worker::{Lost, Worker};

/// A command that made states.
#[derive(Debug)]
pub(crate) enum Node {
    /// Only imports.
    Header(String),
    Command(Box<Command>),
}

#[derive(Debug)]
pub(crate) struct Command {
    /// The request, without its numbers.
    fields: Map<String, Value>,
    /// The request with its imports, for a header with messages: Lean must
    /// see it as the client sent it. `None` if the client sent no header.
    whole: Option<Map<String, Value>>,
    timeout: Option<Duration>,
    env: Option<State>,
    proof: Option<State>,
    /// The workers that have the states of this command.
    places: Mutex<Vec<Place>>,
    /// The time of this command and of the ones that it needs, in
    /// milliseconds.
    cost: AtomicU64,
}

#[derive(Debug, Clone)]
struct Place {
    worker: u64,
    numbers: Numbers,
}

/// An environment or a proof state.
#[derive(Debug, Clone)]
pub(crate) struct State {
    pub(crate) node: Arc<Node>,
    /// The position in the proof states of the answer. An environment has
    /// 0, because an answer has only one.
    pub(crate) index: usize,
}

impl Command {
    /// A command that uses the states `env` and `proof`.
    pub(crate) fn new(
        fields: Map<String, Value>,
        env: Option<State>,
        proof: Option<State>,
        timeout: Option<Duration>,
    ) -> Self {
        Command {
            fields,
            whole: None,
            timeout,
            env,
            proof,
            places: Mutex::default(),
            cost: AtomicU64::new(0),
        }
    }

    /// A command that starts with imports. `fields` is the command without
    /// them, and `whole` the one of the client.
    pub(crate) fn with_header(
        header: String,
        fields: Map<String, Value>,
        whole: Map<String, Value>,
        timeout: Option<Duration>,
    ) -> Self {
        let env = State {
            node: Arc::new(Node::Header(header)),
            index: 0,
        };
        let mut command = Command::new(fields, Some(env), None, timeout);
        command.whole = Some(whole);
        command
    }

    fn places(&self) -> MutexGuard<'_, Vec<Place>> {
        self.places.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The states that the command uses.
    fn uses(&self) -> impl Iterator<Item = &State> {
        self.env.iter().chain(&self.proof)
    }
}

/// A chain of commands can be long, and Rust drops one inside the other.
impl Drop for Command {
    fn drop(&mut self) {
        let mut open: Vec<State> = self
            .env
            .take()
            .into_iter()
            .chain(self.proof.take())
            .collect();
        while let Some(state) = open.pop() {
            if let Some(Node::Command(mut command)) = Arc::into_inner(state.node) {
                open.extend(command.env.take());
                open.extend(command.proof.take());
            }
        }
    }
}

/// Where a command can run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Wants {
    /// Each worker can run it. One that has these imports is the best.
    Header(String),
    /// These workers have its state. Another one needs about this time to
    /// make the state again.
    Workers(Vec<u64>, Duration),
    /// Each worker can run it.
    Nothing,
}

impl Node {
    /// The numbers of the states of this command in `worker`.
    fn on(&self, worker: &Worker) -> Option<Numbers> {
        match self {
            Node::Header(header) => worker.header(header).map(|loaded| Numbers {
                env: Some(loaded.env),
                proofs: Vec::new(),
            }),
            Node::Command(command) => command
                .places()
                .iter()
                .find(|place| place.worker == worker.id)
                .map(|place| place.numbers.clone()),
        }
    }

    pub(crate) fn wants(&self) -> Wants {
        let command = match self {
            Node::Header(header) => return Wants::Header(header.clone()),
            Node::Command(command) => command,
        };
        let Some(state) = command.uses().next() else {
            return Wants::Nothing;
        };
        match &*state.node {
            Node::Header(header) => Wants::Header(header.clone()),
            Node::Command(before) => Wants::Workers(
                before.places().iter().map(|place| place.worker).collect(),
                Duration::from_millis(before.cost.load(Ordering::Relaxed)),
            ),
        }
    }
}

/// Run `node` on `worker`, after the commands that it needs.
pub(crate) fn run(node: &Arc<Node>, worker: &mut Worker) -> Result<Answer, Lost> {
    // The chain of commands can be long, so this is no recursion.
    let mut open = vec![Arc::clone(node)];
    while let Some(next) = open.pop() {
        let answer = match &*next {
            Node::Header(header) => match worker.load(header)? {
                Ok(loaded) => loaded.answer,
                Err(answer) => answer,
            },
            Node::Command(command) => {
                let missing = command.uses().find(|state| state.node.on(worker).is_none());
                match missing.cloned() {
                    // The imports of the client, with an error.
                    Some(state) if !can_load(&state, command, worker)? => {
                        one(command, worker, true)?
                    }
                    Some(state) => {
                        open.extend([Arc::clone(&next), state.node]);
                        continue;
                    }
                    None => one(command, worker, false)?,
                }
            }
        };
        if open.is_empty() {
            return Ok(answer);
        }
        // The command made its states before, so it must do it again.
        if answer.numbers() == Numbers::default() {
            let error = answer.error().unwrap_or_default();
            return Err(Lost::Ended(format!(
                "a command that worked before gives an error now: {error}"
            )));
        }
    }
    Err(Lost::Ended("there is no command to run".to_owned()))
}

/// Whether `worker` can make `state` for `command`. This loads the imports
/// that the client sent with the command.
fn can_load(state: &State, command: &Command, worker: &mut Worker) -> Result<bool, Lost> {
    match &*state.node {
        Node::Header(header) if command.whole.is_some() => Ok(worker.load(header)?.is_ok()),
        _ => Ok(true),
    }
}

/// Run one command. `worker` has the states that it uses, or `is_whole`.
fn one(command: &Command, worker: &mut Worker, is_whole: bool) -> Result<Answer, Lost> {
    let has_messages = match command.env.as_ref().map(|state| &*state.node) {
        Some(Node::Header(header)) => worker
            .header(header)
            .is_some_and(|loaded| loaded.answer.has_messages()),
        _ => false,
    };
    if is_whole || command.uses().next().is_none() {
        // A file or a saved state brings its own imports.
        worker.imports += 1;
    }
    let start = Instant::now();
    let answer = match &command.whole {
        Some(whole) if is_whole || has_messages => worker.ask(whole, command.timeout)?,
        _ => worker.ask(&numbered(command, worker), command.timeout)?,
    };
    command.places().push(Place {
        worker: worker.id,
        numbers: answer.numbers(),
    });
    let time = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    let before = command.uses().map(|state| match &*state.node {
        Node::Header(_) => 0,
        Node::Command(before) => before.cost.load(Ordering::Relaxed),
    });
    let cost = before.fold(time, u64::saturating_add);
    command.cost.store(cost, Ordering::Relaxed);
    Ok(answer)
}

/// The request with the numbers of `worker`.
fn numbered(command: &Command, worker: &Worker) -> Map<String, Value> {
    let mut request = command.fields.clone();
    if let Some(state) = &command.env {
        let env = state.node.on(worker).and_then(|numbers| numbers.env);
        request.insert("env".to_owned(), json!(env));
    }
    if let Some(state) = &command.proof {
        let numbers = state.node.on(worker).unwrap_or_default();
        let proof = numbers.proofs.get(state.index);
        request.insert("proofState".to_owned(), json!(proof));
    }
    request
}

/// The states of a connection, by their numbers.
#[derive(Debug, Default)]
pub(crate) struct States {
    envs: Vec<State>,
    proofs: Vec<State>,
}

impl States {
    pub(crate) fn env(&self, number: u64) -> Option<State> {
        self.envs.get(usize::try_from(number).ok()?).cloned()
    }

    pub(crate) fn proof(&self, number: u64) -> Option<State> {
        self.proofs.get(usize::try_from(number).ok()?).cloned()
    }

    /// Give a number of the connection to each state of an answer.
    /// `same_env` is the number of the environment that the request used,
    /// if the answer only repeats it.
    pub(crate) fn add(
        &mut self,
        node: &Arc<Node>,
        numbers: &Numbers,
        same_env: Option<u64>,
    ) -> Numbers {
        let state = |index| State {
            node: Arc::clone(node),
            index,
        };
        let env = numbers.env.map(|_| {
            same_env.unwrap_or_else(|| {
                self.envs.push(state(0));
                number(self.envs.len() - 1)
            })
        });
        let first = self.proofs.len();
        self.proofs.extend((0..numbers.proofs.len()).map(state));
        Numbers {
            env,
            proofs: (first..self.proofs.len()).map(number).collect(),
        }
    }
}

fn number(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_numbers_of_a_connection_count_from_zero() {
        let mut states = States::default();
        let node = Arc::new(Node::Header(String::new()));
        let numbers = |env, proofs: &[u64]| Numbers {
            env,
            proofs: proofs.to_vec(),
        };
        let first = states.add(&node, &numbers(Some(40), &[7, 9]), None);
        assert_eq!(first, numbers(Some(0), &[0, 1]));
        let second = states.add(&node, &numbers(Some(2), &[3]), None);
        assert_eq!(second, numbers(Some(1), &[2]));
        assert_eq!(states.proof(1).unwrap().index, 1);
        assert!(states.env(2).is_none() && states.proof(3).is_none());

        // An answer that repeats the environment of its request.
        let same = states.add(&node, &numbers(Some(2), &[]), Some(1));
        assert_eq!(same, numbers(Some(1), &[]));
        assert!(states.env(2).is_none());
    }

    #[test]
    fn a_long_chain_of_commands_can_be_dropped() {
        let mut env = None;
        for _ in 0..200_000 {
            let command = Command::new(Map::new(), env, None, None);
            env = Some(State {
                node: Arc::new(Node::Command(Box::new(command))),
                index: 0,
            });
        }
        drop(env);
    }
}
