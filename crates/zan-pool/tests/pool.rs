//! Whole pools, with a stand-in for the REPL (`repl.py`).
#![cfg(unix)]

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::num::{NonZeroU64, NonZeroUsize};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use zan_pool::{Address, Config, Listener, Memory, Pool, StartError};

/// `repl.py` writes this file when it takes much memory.
fn memory_of(pid: u32) -> Option<Memory> {
    let file = std::env::temp_dir().join(format!("zan-pool-{pid}"));
    let private = match std::fs::read_to_string(file) {
        Ok(text) => text.parse().ok()?,
        Err(_) => 100,
    };
    Some(Memory { private, shared: 0 })
}

fn config(workers: usize) -> Config {
    Config {
        program: Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/repl.py"),
        env: Vec::new(),
        cwd: std::env::temp_dir(),
        imports: vec!["Main".to_owned()],
        workers: NonZeroUsize::new(workers),
        threads: None,
        cpus: NonZeroUsize::new(4).unwrap(),
        timeout: Some(Duration::from_secs(60)),
        max_requests: None,
        worker_memory: None,
        memory: None,
        memory_of,
        stopped: || false,
    }
}

/// An output that the test can read.
#[derive(Clone, Default)]
struct Text(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Text {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The answers to `requests`, one on each line.
fn answers(pool: &Pool, requests: &[Value]) -> Vec<Value> {
    let lines: Vec<String> = requests.iter().map(Value::to_string).collect();
    let input = lines.join("\n") + "\n";
    let output = Text::default();
    pool.serve(input.as_bytes(), output.clone(), false).unwrap();
    let text = output.0.lock().unwrap().clone();
    serde_json::Deserializer::from_slice(&text)
        .into_iter()
        .map(Result::unwrap)
        .collect()
}

/// The text of the first message.
fn said(answer: &Value) -> &str {
    answer["messages"][0]["data"].as_str().unwrap_or_default()
}

/// A stand-in that starts slowly on a busy computer needs time.
fn start(config: Config) -> Pool {
    Pool::start(config).unwrap()
}

#[test]
fn a_client_of_the_repl_gets_the_same_answers() {
    let pool = start(config(2));
    let answers = answers(
        &pool,
        &[
            json!({"cmd": "import Main"}),
            json!({"cmd": "def a", "env": 0}),
            json!({"cmd": "#show", "env": 1}),
            json!({"cmd": "import Main\ntheorem b sorry sorry"}),
            json!({"tactic": "simp", "proofState": 1}),
            json!({"tactic": "ring", "proofState": 2}),
            json!({"cmd": "#show", "env": 0}),
            json!({"pickleTo": "x", "env": 1}),
            json!({"cmd": "#show", "env": 9}),
            json!({"tactic": "ring", "proofState": 9}),
        ],
    );
    assert_eq!(answers[0], json!({"env": 0}));
    assert_eq!(answers[1], json!({"env": 1}));
    assert_eq!(answers[2]["env"], 2);
    assert_eq!(said(&answers[2]), "import Main|def a");
    assert_eq!(
        answers[3],
        json!({"env": 3, "sorries": [{"proofState": 0}, {"proofState": 1}]})
    );
    assert_eq!(
        answers[4],
        json!({"proofState": 2, "goals": ["theorem b sorry sorry", "simp"]})
    );
    assert_eq!(answers[5]["proofState"], 3);
    assert_eq!(answers[5]["goals"].as_array().unwrap().len(), 3);
    assert_eq!(said(&answers[6]), "import Main");
    assert_eq!(answers[7], json!({"env": 1}));
    let unknown = |what: &str| json!({"message": what, "status": "invalid"});
    assert_eq!(answers[8], unknown("Unknown environment."));
    assert_eq!(answers[9], unknown("Unknown proof state."));
    assert_eq!(answers.len(), 10);
}

#[test]
fn answers_with_an_id_come_when_they_are_ready() {
    let pool = start(config(2));
    let mixed = answers(
        &pool,
        &[
            json!({"id": "slow", "cmd": "SLEEP2"}),
            json!({"id": "fast", "cmd": "def a"}),
        ],
    );
    let ids: Vec<_> = mixed.iter().map(|answer| answer["id"].clone()).collect();
    assert_eq!(ids, ["fast", "slow"]);

    // Without an `id`, the order stays, and the commands still run at the
    // same time.
    let start = Instant::now();
    let ordered = answers(
        &pool,
        &[json!({"cmd": "SLEEP2"}), json!({"cmd": "SLEEP2 #pid"})],
    );
    assert!(start.elapsed() < Duration::from_millis(3900));
    assert_eq!(ordered[0], json!({"env": 0}));
    assert_eq!(ordered[1]["env"], 1);
}

#[test]
fn a_lost_worker_costs_only_its_command() {
    let pool = start(config(1));
    let answers = answers(
        &pool,
        &[
            json!({"cmd": "import Main\ndef a"}),
            json!({"cmd": "def b sorry", "env": 0}),
            json!({"cmd": "SLEEP30", "env": 0, "timeout": 0.5}),
            json!({"cmd": "#show", "env": 1}),
            json!({"cmd": "CRASH", "env": 1}),
            json!({"tactic": "simp", "proofState": 0}),
            json!({"cmd": "#show", "env": 1}),
        ],
    );
    assert_eq!(answers[2]["status"], "timeout");
    assert!(answers[2].get("env").is_none());
    assert_eq!(said(&answers[3]), "import Main|def a|def b sorry");
    assert_eq!(answers[4]["status"], "crashed");
    let message = answers[4]["message"].as_str().unwrap();
    assert!(message.contains("the stand-in crashed"), "{message}");
    assert_eq!(answers[5]["goals"], json!(["def b sorry", "simp"]));
    assert_eq!(said(&answers[6]), "import Main|def a|def b sorry");
    let stats = pool.stop();
    assert_eq!((stats.answered, stats.timeouts, stats.crashes), (5, 1, 1));
}

#[test]
fn a_worker_that_takes_too_much_memory_starts_again() {
    let pool = start(Config {
        memory: Some(4000),
        ..config(1)
    });
    assert_eq!(pool.worker_memory(), Some(4000));
    let answers = answers(&pool, &[json!({"cmd": "GROW"}), json!({"cmd": "#pid"})]);
    assert_eq!(answers[0]["status"], "memory");
    assert_eq!(answers[1]["env"], 0);
    assert_eq!(pool.stop().over_memory, 1);
}

#[test]
fn a_command_gets_a_new_process_when_its_worker_is_full() {
    let pool = start(Config {
        memory: Some(4000),
        ..config(1)
    });
    let requests = [
        json!({"cmd": "import Main\n#pid"}),
        json!({"cmd": "import Other\nROOM #pid"}),
        json!({"cmd": "#show", "env": 1}),
        json!({"cmd": "#show", "env": 0}),
    ];
    let answers = answers(&pool, &requests);
    assert_ne!(said(&answers[0]), said(&answers[1]));
    assert_eq!(said(&answers[2]), "import Other|ROOM #pid");
    assert_eq!(said(&answers[3]), "import Main|#pid");
    let stats = pool.stop();
    assert_eq!((stats.answered, stats.over_memory), (4, 0));
    assert_eq!(stats.renewed, 1);
}

#[test]
fn a_worker_starts_again_after_its_last_command() {
    let pool = start(Config {
        max_requests: NonZeroU64::new(2),
        ..config(1)
    });
    let requests = vec![json!({"cmd": "#pid"}); 6];
    let answers = answers(&pool, &requests);
    let pids: Vec<_> = answers.iter().map(said).collect();
    assert_eq!(pids[0], pids[1]);
    assert_eq!(pids[2], pids[3]);
    assert!(pids[0] != pids[2] && pids[2] != pids[4], "{pids:?}");
    assert_eq!(pool.stop().renewed, 3);
}

#[test]
fn imports_with_a_message_stay_with_their_command() {
    let pool = start(config(1));
    let answers = answers(
        &pool,
        &[
            json!({"cmd": "import Missing\n#show"}),
            json!({"cmd": "import Odd\ndef a"}),
            json!({"cmd": "import Odd"}),
            json!({"cmd": "#show", "env": 1}),
        ],
    );
    assert_eq!(
        answers[0],
        json!({"message": "unknown module prefix 'Missing'"})
    );
    // Lean saw the whole text of the client.
    assert_eq!(said(&answers[1]), "odd: 'import Odd\\ndef a'");
    assert_eq!(answers[1]["env"], 0);
    assert_eq!(said(&answers[2]), "odd: 'import Odd'");
    assert_eq!(said(&answers[3]), "import Odd");
}

#[test]
fn wrong_imports_or_a_wrong_program_are_an_error_at_the_start() {
    let error = Pool::start(Config {
        imports: vec!["Missing".to_owned()],
        ..config(1)
    });
    let error = error.unwrap_err();
    assert!(matches!(&error, StartError::Imports(text) if text.contains("Missing")));
    let program = "/no/such/program".into();
    let error = Pool::start(Config {
        program,
        ..config(1)
    });
    assert!(matches!(error, Err(StartError::Program(_))));
    let error = Pool::start(Config {
        program: "/bin/ls".into(),
        ..config(1)
    });
    assert!(matches!(error, Err(StartError::Ended(_))), "{error:?}");
    let error = Pool::start(Config {
        memory: Some(150),
        ..config(2)
    });
    assert!(matches!(
        error,
        Err(StartError::Memory {
            needs: 100,
            limit: 75
        })
    ));
}

#[test]
fn a_stopped_pool_answers_everything() {
    let pool = Arc::new(start(config(1)));
    let (sender, done) = mpsc::channel();
    let other = Arc::clone(&pool);
    std::thread::spawn(move || {
        let requests = [json!({"cmd": "SLEEP60"}), json!({"cmd": "def a"})];
        sender.send(answers(&other, &requests)).unwrap();
    });
    std::thread::sleep(Duration::from_millis(500));
    pool.stop();
    let answers = done.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_eq!(answers.len(), 2);
    assert!(answers.iter().all(|answer| answer["status"] == "stopped"));
}

#[test]
fn each_client_of_a_socket_has_its_own_numbers() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("pool");
    let listener = Listener::bind(&Address::Unix(file.clone())).unwrap();
    let pool = Arc::new(start(config(2)));
    std::thread::spawn(move || pool.listen(&listener));
    let connect = || {
        let stream = UnixStream::connect(&file).unwrap();
        (BufReader::new(stream.try_clone().unwrap()), stream)
    };
    let mut clients = [connect(), connect()];
    for round in 0..2 {
        for (input, output) in &mut clients {
            writeln!(output, "{}", json!({"id": 1, "cmd": "def a"})).unwrap();
            let mut line = String::new();
            input.read_line(&mut line).unwrap();
            let answer: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(answer, json!({"env": round, "id": 1}));
        }
    }

    // A browser cannot send a command.
    let (mut input, mut output) = connect();
    let body = json!({"cmd": "def a"});
    write!(output, "POST / HTTP/1.1\r\nHost: x\r\n\r\n{body}\r\n\r\n").unwrap();
    let mut text = String::new();
    input.read_to_string(&mut text).unwrap();
    let answer: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(answer["status"], "invalid");
}
