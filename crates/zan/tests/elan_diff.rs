//! A differential test of toolchain resolution against elan 4.5.0.
//!
//! A generator with a fixed seed makes [`COUNT`] cases. A case is a set of
//! files: toolchains of elan, linked toolchains, toolchains at a path,
//! `lean-toolchain` and `leanpkg.toml` files at several depths, elan's
//! `settings.toml` with a default and overrides, `ELAN_TOOLCHAIN`, and a
//! `+toolchain` argument. Many names are bad on purpose. Each toolchain is a
//! small shell script, not a real Lean.
//!
//! For each case, `tests/elan-diff/cases.txt` holds what elan 4.5.0 did for
//! two commands:
//!
//! - `elan dump-state --no-net`, then `elan toolchain gc --json`. zan must
//!   give the same JSON and exit codes.
//! - `lean [+toolchain] --probe` through the proxy. The script of the
//!   toolchain writes its path and `ELAN_TOOLCHAIN`. zan must give the same
//!   exit code and stdout. When elan succeeds, zan must give the same
//!   stderr too. When elan fails, zan must fail with the error code that
//!   matches the error of elan (see [`expected_codes`]).
//!
//! The network is off in both tools. elan gets a proxy that does not exist,
//! and zan gets `ZAN_OFFLINE`. So elan resolves a channel to the newest
//! installed toolchain, and zan must do the same. To write the file again,
//! get elan 4.5.0 and run:
//!
//! ```text
//! ZAN_ELAN_DIFF=/path/to/elan-init cargo test -p zan --test elan_diff -- --ignored
//! ```
//!
//! If one case fails, `ZAN_ELAN_DIFF_CASE=<n>` runs only case `n`.
//!
//! With `ZAN_ELAN_DIFF_OUT=<dir>`, the test writes the JSON of zan to
//! `dir`. `tests/elan-golden/check-schema.ts` checks it with the schemas
//! of vscode-lean4. See that file for the steps.

#![cfg(unix)]

use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_zan");
const GOLDEN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/elan-diff/cases.txt");

/// The seed of the generator. Change it only together with the golden file.
const SEED: u64 = 0x7a61_6e2d_656c_616e;
/// The number of cases.
const COUNT: usize = 1200;

/// A proxy that does not exist, so each request of elan fails at once.
const NO_PROXY: &str = "http://127.0.0.1:9";

/// The toolchain directories that a case can have in elan's toolchains.
/// `mylink` and `dev` here are plain directories, not links.
const TOOLCHAINS: &[&str] = &[
    "leanprover--lean4---v4.9.0",
    "leanprover--lean4---v4.10.0",
    "leanprover--lean4---v4.37.1",
    "leanprover--lean4---v4.38.0-rc2",
    "leanprover--lean4---v4.38.0",
    "leanprover--lean4-nightly---nightly-2026-12-01",
    "leanprover--lean4-nightly---nightly-2026-11-15",
    "other--fork---v4.40.0",
    "other--fork---v4.41.0-rc1",
    "mylink",
    "dev",
];

/// The names of linked toolchains.
const LINKS: &[&str] = &["mylink", "dev", "v4.37.1", "stable", "nightly-2026-12-01"];

/// Toolchain names for files, settings, `ELAN_TOOLCHAIN` and `+toolchain`.
/// `$ROOT` changes to the root of the case.
const NAMES: &[&str] = &[
    "v4.37.1",
    "4.37.1",
    "leanprover/lean4:v4.37.1",
    "leanprover/lean4:4.37.1",
    "v4.9.0",
    "v4.10.0",
    "v4.38.0",
    "v4.38.0-rc2",
    "leanprover/lean4:v4.38.0-rc2",
    "nightly-2026-12-01",
    "leanprover/lean4-nightly:nightly-2026-12-01",
    "leanprover/lean4:nightly-2026-12-01",
    "other/fork:v4.40.0",
    "other/fork:4.40.0",
    "other/fork:v4.41.0-rc1",
    "stable",
    "beta",
    "nightly",
    "leanprover/lean4:stable",
    "leanprover/lean4:beta",
    "leanprover/lean4:nightly",
    "leanprover/lean4-nightly:nightly",
    "other/fork:stable",
    "other/fork:beta",
    "other/fork:nightly",
    "leanprover/lean4:lean-toolchain",
    "other/fork:lean-toolchain",
    "mylink",
    "dev",
    "a/b:mylink",
    "leanprover/lean4:dev",
    "stage1",
    "./stage1",
    "../stage1",
    "$ROOT/tc/abs",
    "$ROOT/tc/missing",
    "./empty",
    "./missing",
    "v4.99.0",
    "leanprover/lean4:v4.99.0",
    "4",
    "lean4",
    "x",
    "bad name",
    "",
    "a/b/c:d",
    "a:b",
    ":v4.37.1",
    "leanprover/lean4:",
    "v4.37.1_x",
    "v4.37.1+1",
    "/",
    "\u{3bb}",
];

/// Names as `elan override set` writes them, and some that a person could
/// write by hand.
const OVERRIDE_NAMES: &[&str] = &[
    "leanprover/lean4:v4.37.1",
    "leanprover/lean4:v4.38.0-rc2",
    "leanprover/lean4:v4.99.0",
    "leanprover/lean4-nightly:nightly-2026-12-01",
    "other/fork:v4.40.0",
    "leanprover/lean4:stable",
    "mylink",
    "dev",
    "$ROOT/tc/abs",
    "$ROOT/tc/missing",
    "stable",
    "4.37.1",
    "v4.37.1",
    "nightly-2026-12-01",
];

/// The work tree: `w`, `w/a`, `w/a/b` and so on.
const LEVELS: &[&str] = &["w", "w/a", "w/a/b", "w/a/b/c", "w/a/b/c/d"];

/// A small random number generator (`SplitMix64`).
struct Rng(u64);

impl Rng {
    fn for_case(index: usize) -> Self {
        let mut rng = Rng(SEED ^ (index as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        rng.next();
        rng
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % n as u64).unwrap()
    }

    /// True with a chance of `percent` in 100.
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())]
    }
}

/// A file in the work tree.
#[derive(Debug, Clone)]
enum File {
    /// `lean-toolchain` with these bytes.
    Toolchain(Vec<u8>),
    /// `leanpkg.toml` with this text.
    Leanpkg(String),
}

/// The current directory of a case.
#[derive(Debug, Clone)]
enum Cwd {
    /// A level of the work tree.
    Work(usize),
    /// A directory in elan's toolchains: the toolchain and a path in it.
    Toolchain(&'static str, &'static str),
}

/// One generated case.
#[derive(Debug, Clone)]
struct Case {
    index: usize,
    toolchains: Vec<&'static str>,
    /// Linked toolchains, and whether the target exists.
    links: Vec<(&'static str, bool)>,
    depth: usize,
    cwd: Cwd,
    files: Vec<(usize, File)>,
    /// elan's `settings.toml`, or none.
    settings: Option<String>,
    elan_toolchain: Option<String>,
    argument: Option<String>,
}

fn generate(index: usize) -> Case {
    let mut rng = Rng::for_case(index);
    let mut toolchains = Vec::new();
    for dir in TOOLCHAINS {
        let percent = if dir.starts_with("leanprover") || dir.starts_with("other") {
            35
        } else {
            8
        };
        if rng.chance(percent) {
            toolchains.push(*dir);
        }
    }
    let mut links = Vec::new();
    for name in LINKS {
        if !toolchains.contains(name) && rng.chance(12) {
            links.push((*name, !rng.chance(15)));
        }
    }
    let depth = rng.below(LEVELS.len());
    let cwd = if rng.chance(8) && !(toolchains.is_empty() && links.is_empty()) {
        let mut inside: Vec<&'static str> = toolchains.clone();
        inside.extend(links.iter().filter(|l| l.1).map(|l| l.0));
        if inside.is_empty() {
            Cwd::Work(depth)
        } else {
            Cwd::Toolchain(rng.pick(&inside), rng.pick(&["", "bin", "lib/lean"]))
        }
    } else {
        Cwd::Work(depth)
    };

    let mut files = Vec::new();
    let mut overrides = Vec::new();
    for (level, dir) in LEVELS.iter().enumerate().take(depth + 1) {
        if rng.chance(30) {
            files.push((level, File::Toolchain(toolchain_file(&mut rng))));
        }
        if rng.chance(10) {
            files.push((level, File::Leanpkg(leanpkg_file(&mut rng))));
        }
        if rng.chance(12) {
            overrides.push((format!("$ROOT/{dir}"), override_name(&mut rng)));
        }
    }
    if rng.chance(5) {
        overrides.push(("$ROOT/gone".to_owned(), override_name(&mut rng)));
    }
    if rng.chance(3) {
        // Not the canonical path, so it never matches.
        overrides.push((format!("$ROOT/{}/", LEVELS[depth]), override_name(&mut rng)));
    }
    if let Cwd::Toolchain(dir, _) = cwd
        && rng.chance(20)
    {
        overrides.push((
            format!("$ROOT/elan/toolchains/{dir}"),
            override_name(&mut rng),
        ));
    }

    let settings = if rng.chance(15) && overrides.is_empty() {
        None
    } else {
        Some(settings_file(&mut rng, &overrides))
    };
    let elan_toolchain = rng.chance(20).then(|| {
        if rng.chance(10) {
            String::new()
        } else {
            rng.pick(NAMES).to_owned()
        }
    });
    let argument = rng.chance(40).then(|| rng.pick(NAMES).to_owned());
    Case {
        index,
        toolchains,
        links,
        depth,
        cwd,
        files,
        settings,
        elan_toolchain,
        argument,
    }
}

fn toolchain_file(rng: &mut Rng) -> Vec<u8> {
    let name = rng.pick(NAMES);
    let text = match rng.below(12) {
        0 => name.to_owned(),
        1 => format!("  {name}  \n"),
        2 => format!("{name}\r\n"),
        3 => format!("{name}\nleanprover/lean4:v4.9.0\n"),
        4 => String::new(),
        5 => format!("\n{name}\n"),
        6 if rng.chance(30) => return b"v4.37.1\xff\n".to_vec(),
        _ => format!("{name}\n"),
    };
    text.into_bytes()
}

fn leanpkg_file(rng: &mut Rng) -> String {
    let name = rng.pick(NAMES);
    match rng.below(6) {
        0 => "[package]\nname = \"p\"\n".to_owned(),
        1 => "[package]\nlean_version = 4\n".to_owned(),
        2 => "[package\n".to_owned(),
        _ => format!("[package]\nname = \"p\"\nlean_version = \"{name}\"\n"),
    }
}

fn override_name(rng: &mut Rng) -> String {
    if rng.chance(4) {
        rng.pick(&["bad name", "a/b/c:d", ""]).to_owned()
    } else {
        rng.pick(OVERRIDE_NAMES).to_owned()
    }
}

fn settings_file(rng: &mut Rng, overrides: &[(String, String)]) -> String {
    if rng.chance(3) {
        return rng
            .pick(&[
                "version = \"99\"\n",
                "not toml [\n",
                "default_toolchain = 4\n",
            ])
            .to_owned();
    }
    let mut text = format!(
        "version = \"{}\"\n",
        if rng.chance(10) { "2" } else { "12" }
    );
    if rng.chance(60) {
        writeln!(text, "default_toolchain = \"{}\"", rng.pick(NAMES)).unwrap();
    }
    text.push_str("\n[overrides]\n");
    for (dir, name) in overrides {
        writeln!(text, "\"{dir}\" = \"{name}\"").unwrap();
    }
    text
}

impl Case {
    /// A short text that describes the case, with `$ROOT`.
    fn describe(&self) -> String {
        let mut text = String::new();
        writeln!(text, "toolchains: {:?}", self.toolchains).unwrap();
        writeln!(text, "links: {:?}", self.links).unwrap();
        writeln!(text, "depth: {} cwd: {:?}", self.depth, self.cwd).unwrap();
        for (level, file) in &self.files {
            match file {
                File::Toolchain(bytes) => writeln!(
                    text,
                    "{}/lean-toolchain: {:?}",
                    LEVELS[*level],
                    String::from_utf8_lossy(bytes)
                ),
                File::Leanpkg(body) => {
                    writeln!(text, "{}/leanpkg.toml: {body:?}", LEVELS[*level])
                }
            }
            .unwrap();
        }
        writeln!(text, "settings: {:?}", self.settings).unwrap();
        writeln!(text, "ELAN_TOOLCHAIN: {:?}", self.elan_toolchain).unwrap();
        writeln!(text, "argument: {:?}", self.argument).unwrap();
        text
    }

    /// The arguments of the `lean` command.
    fn lean_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(argument) = &self.argument {
            args.push(format!("+{argument}"));
        }
        args.push("--probe".to_owned());
        args
    }
}

/// The files of one case in a temporary directory.
struct Home {
    _dir: tempfile::TempDir,
    root: PathBuf,
    /// The script of each toolchain, to link to.
    script: PathBuf,
}

/// The programs that the cases run: the tool as `elan` and `lean`, and the
/// script of each toolchain. The test writes them once, before the cases
/// start on threads, and each case only makes hard links to them. A case
/// must not write a program itself: while the file is open for writing,
/// another thread can fork, and the child keeps the file open until it
/// runs its own program. A run of the file in that time fails with "Text
/// file busy".
struct Programs {
    _dir: tempfile::TempDir,
    tool: PathBuf,
    script: PathBuf,
}

impl Programs {
    fn new(tool: &Path) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("lean");
        fs::write(&script, SCRIPT).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        // The cases link to this file, so it must be on their file system.
        let copy = dir.path().join("tool");
        place(tool, &copy);
        Self {
            _dir: dir,
            tool: copy,
            script,
        }
    }
}

/// Put `program` at `dest`, as a hard link if it can.
fn place(program: &Path, dest: &Path) {
    if fs::hard_link(program, dest).is_err() {
        fs::copy(program, dest).unwrap();
    }
}

/// The script of each toolchain.
const SCRIPT: &str = "#!/bin/sh\nprintf 'ran %s\\nELAN_TOOLCHAIN=%s\\nargs=%s\\n' \"$0\" \"$ELAN_TOOLCHAIN\" \"$*\"\n";

impl Home {
    fn new(case: &Case, programs: &Programs) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = Self {
            _dir: dir,
            root,
            script: programs.script.clone(),
        };
        for sub in ["home", "elan/toolchains", "cache", "config", "bin", "tc"] {
            fs::create_dir_all(home.path(sub)).unwrap();
        }
        for name in ["elan", "lean"] {
            place(&programs.tool, &home.path(&format!("bin/{name}")));
        }
        for dir in &case.toolchains {
            home.toolchain(&format!("elan/toolchains/{dir}"));
        }
        for (name, exists) in &case.links {
            let target = home.path(&format!("linked/{name}"));
            if *exists {
                home.toolchain(&format!("linked/{name}"));
            }
            symlink(target, home.path(&format!("elan/toolchains/{name}"))).unwrap();
        }
        home.toolchain("w/stage1");
        home.toolchain("w/a/stage1");
        home.toolchain("tc/abs");
        fs::create_dir_all(home.path("w/empty")).unwrap();
        for level in LEVELS {
            fs::create_dir_all(home.path(level)).unwrap();
        }
        for (level, file) in &case.files {
            let dir = home.path(LEVELS[*level]);
            match file {
                File::Toolchain(bytes) => {
                    let text = home.fill(&String::from_utf8_lossy(bytes));
                    let bytes = if std::str::from_utf8(bytes).is_ok() {
                        text.into_bytes()
                    } else {
                        bytes.clone()
                    };
                    fs::write(dir.join("lean-toolchain"), bytes).unwrap();
                }
                File::Leanpkg(text) => {
                    fs::write(dir.join("leanpkg.toml"), home.fill(text)).unwrap();
                }
            }
        }
        if let Some(settings) = &case.settings {
            fs::write(home.path("elan/settings.toml"), home.fill(settings)).unwrap();
        }
        home
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    /// The text with `$ROOT` changed to the root.
    fn fill(&self, text: &str) -> String {
        text.replace("$ROOT", self.root.to_str().unwrap())
    }

    /// The text with the root changed to `$ROOT`.
    fn relative(&self, text: &str) -> String {
        text.replace(self.root.to_str().unwrap(), "$ROOT")
    }

    fn toolchain(&self, rel: &str) {
        let lean = self.path(rel).join("bin/lean");
        fs::create_dir_all(lean.parent().unwrap()).unwrap();
        place(&self.script, &lean);
    }

    fn cwd(&self, case: &Case) -> PathBuf {
        match case.cwd {
            Cwd::Work(level) => self.path(LEVELS[level]),
            Cwd::Toolchain(dir, sub) => {
                let path = self.path(&format!("elan/toolchains/{dir}/{sub}"));
                fs::create_dir_all(&path).unwrap();
                path
            }
        }
    }

    /// Run `bin/<name>` with `args` in the directory of the case.
    fn run(&self, case: &Case, name: &str, args: &[String]) -> Output {
        self.run_program(case, &self.path(&format!("bin/{name}")), args)
    }

    /// Run `program` with `args` and the environment of the case.
    fn run_program(&self, case: &Case, program: &Path, args: &[String]) -> Output {
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(self.cwd(case))
            .env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.path("bin").display()),
            )
            .env("HOME", self.path("home"))
            .env("ELAN_HOME", self.path("elan"))
            .env("ZAN_CACHE_DIR", self.path("cache"))
            .env("ZAN_CONFIG_DIR", self.path("config"))
            .env("ZAN_OFFLINE", "1")
            .env("NO_COLOR", "1");
        for var in [
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
        ] {
            command.env(var, NO_PROXY);
        }
        if let Some(value) = &case.elan_toolchain {
            command.env("ELAN_TOOLCHAIN", self.fill(value));
        }
        command.output().unwrap()
    }
}

/// What a tool did for one case.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Record {
    describe: String,
    dump_exit: i32,
    /// The JSON of `dump-state` on one line, or the stderr if it failed.
    dump: String,
    gc_exit: i32,
    /// The JSON of `toolchain gc --json` on one line, or the stderr.
    gc: String,
    lean_exit: i32,
    lean_stdout: String,
    lean_stderr: String,
}

impl Record {
    fn text(&self, index: usize) -> String {
        let mut text = format!("=== case {index}\n");
        text.push_str(&self.describe);
        writeln!(text, "--- dump-state: exit {}", self.dump_exit).unwrap();
        text.push_str(&self.dump);
        writeln!(text, "--- gc: exit {}", self.gc_exit).unwrap();
        text.push_str(&self.gc);
        writeln!(text, "--- lean: exit {}", self.lean_exit).unwrap();
        text.push_str(&self.lean_stdout);
        text.push_str("--- lean stderr\n");
        text.push_str(&self.lean_stderr);
        text
    }

    fn parse(text: &str) -> Self {
        let (describe, rest) = text.split_once("--- dump-state: exit ").unwrap();
        let (dump_exit, rest) = rest.split_once('\n').unwrap();
        let (dump, rest) = rest.split_once("--- gc: exit ").unwrap();
        let (gc_exit, rest) = rest.split_once('\n').unwrap();
        let (gc, rest) = rest.split_once("--- lean: exit ").unwrap();
        let (lean_exit, rest) = rest.split_once('\n').unwrap();
        let (lean_stdout, lean_stderr) = rest.split_once("--- lean stderr\n").unwrap();
        Self {
            describe: describe.to_owned(),
            dump_exit: dump_exit.parse().unwrap(),
            dump: dump.to_owned(),
            gc_exit: gc_exit.parse().unwrap(),
            gc: gc.to_owned(),
            lean_exit: lean_exit.parse().unwrap(),
            lean_stdout: lean_stdout.to_owned(),
            lean_stderr: lean_stderr.to_owned(),
        }
    }
}

/// The newest version of elan, which differs between elan and zan.
fn without_newest(mut value: Value) -> Value {
    if let Some(version) = value.get_mut("elan_version") {
        version["newest"] = Value::Null;
    }
    value
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The JSON on stdout on one line, or the stderr if the command failed.
fn json_or_stderr(output: &Output) -> String {
    if output.status.success() {
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        format!("{}\n", without_newest(value))
    } else {
        text(&output.stderr)
    }
}

/// Run the commands of a case with the tool of `programs` as `elan` and
/// `lean`.
fn record(case: &Case, programs: &Programs) -> Record {
    let strings = |args: &[&str]| args.iter().map(|&a| a.to_owned()).collect::<Vec<_>>();
    let home = Home::new(case, programs);
    let dump = home.run(case, "elan", &strings(&["dump-state", "--no-net"]));
    // After `dump-state`, because the walk adds to `known-projects`.
    let gc = home.run(case, "elan", &strings(&["toolchain", "gc", "--json"]));
    write_json(case.index, "dump", &dump);
    write_json(case.index, "gc", &gc);
    let dump_text = home.relative(&json_or_stderr(&dump));
    let gc_text = home.relative(&json_or_stderr(&gc));
    // A new copy of the files, because elan writes `settings.toml`.
    let home = Home::new(case, programs);
    let args: Vec<String> = case.lean_args().iter().map(|a| home.fill(a)).collect();
    let lean = home.run(case, "lean", &args);
    Record {
        describe: case.describe(),
        dump_exit: dump.status.code().unwrap_or(-1),
        dump: dump_text,
        gc_exit: gc.status.code().unwrap_or(-1),
        gc: gc_text,
        lean_exit: lean.status.code().unwrap_or(-1),
        lean_stdout: home.relative(&text(&lean.stdout)),
        lean_stderr: home.relative(&text(&lean.stderr)),
    }
}

fn read_golden() -> Vec<Record> {
    let text = fs::read_to_string(GOLDEN).unwrap();
    let records: Vec<Record> = text
        .split("=== case ")
        .skip(1)
        .enumerate()
        .map(|(i, part)| {
            let (index, body) = part.split_once('\n').unwrap();
            assert_eq!(index.parse::<usize>().unwrap(), i);
            Record::parse(body)
        })
        .collect();
    assert_eq!(records.len(), COUNT);
    records
}

/// The cases to run: all, or the one in `ZAN_ELAN_DIFF_CASE`.
fn selected() -> Vec<usize> {
    match std::env::var("ZAN_ELAN_DIFF_CASE") {
        Ok(n) => vec![n.parse().unwrap()],
        Err(_) => (0..COUNT).collect(),
    }
}

/// Run `f` for each index on a few threads, and give the results in order.
fn parallel<T: Send>(indexes: &[usize], f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let threads = std::thread::available_parallelism().map_or(2, |n| n.get().min(8));
    let chunk = indexes.len().div_ceil(threads).max(1);
    std::thread::scope(|scope| {
        let handles: Vec<_> = indexes
            .chunks(chunk)
            .map(|part| scope.spawn(|| part.iter().map(|&i| f(i)).collect::<Vec<T>>()))
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect()
    })
}

#[test]
#[ignore = "needs elan 4.5.0 in ZAN_ELAN_DIFF"]
fn write_golden() {
    let elan = std::env::var_os("ZAN_ELAN_DIFF").expect("set ZAN_ELAN_DIFF to elan 4.5.0");
    let indexes: Vec<usize> = (0..COUNT).collect();
    let programs = Programs::new(Path::new(&elan));
    let records = parallel(&indexes, |i| record(&generate(i), &programs));
    let mut text = String::new();
    for (i, record) in records.iter().enumerate() {
        text.push_str(&record.text(i));
    }
    fs::create_dir_all(Path::new(GOLDEN).parent().unwrap()).unwrap();
    fs::write(GOLDEN, text).unwrap();
}

/// The first line of the error of elan, without `error: `.
fn elan_error(stderr: &str) -> &str {
    stderr
        .lines()
        .find_map(|line| line.strip_prefix("error: "))
        .unwrap_or("")
}

/// The error codes of zan that match an error of elan. An empty list means
/// that the test does not know the error, and the case fails.
///
/// elan has one error for a bad name in all places. zan gives Z0310 when
/// the name is in a `lean-toolchain` file, and Z0501 for other names.
fn expected_codes(error: &str) -> &'static [&'static str] {
    const TABLE: &[(&str, &[&str])] = &[
        // elan cannot reach the network: zan is offline.
        ("error during download", &["Z0101"]),
        // elan gives this error for a bad override in `settings.toml` too.
        // zan reports that as a bad settings file.
        ("invalid toolchain name", &["Z0501", "Z0310", "Z0309"]),
        ("no Lean toolchain found at", &["Z0501", "Z0310"]),
        ("no default toolchain configured", &["Z0310"]),
        ("empty toolchain file", &["Z0310"]),
        ("could not read toolchain file", &["Z0310"]),
        ("couldn't parse", &["Z0310"]),
        ("invalid 'package.lean_version' value", &["Z0310"]),
        ("channel 'beta' is not supported", &["Z0501"]),
        ("does not have the binary", &["Z0501"]),
        ("error parsing settings", &["Z0309"]),
        ("missing key", &["Z0309"]),
        ("unknown metadata version", &["Z0309"]),
    ];
    TABLE
        .iter()
        .find(|(text, _)| error.contains(text))
        .map_or(&[], |(_, codes)| *codes)
}

/// The stderr of a run of elan that worked, as zan must write it.
///
/// elan checks for a new elan on each run of a toolchain that it does not
/// install, and warns when the network is off. zan has no such check, so
/// the test removes the warning. elan warns when it uses an installed
/// toolchain for a channel. zan writes a note with other words, and the
/// same toolchain.
fn expected_stderr(elan: &str) -> String {
    let mut out = String::new();
    for line in elan.lines() {
        if line == "warning: could not check for elan self-update: error during download" {
            continue;
        }
        if let Some(rest) =
            line.strip_prefix("warning: failed to query latest release, using existing version ")
        {
            writeln!(
                out,
                "note: zan is offline, so it uses {rest}, the newest installed toolchain of the channel"
            )
            .unwrap();
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// The error code in the output of zan, as `error[Z0501]`.
fn zan_code(stderr: &str) -> Option<&str> {
    let start = stderr.find("error[")? + "error[".len();
    let end = start + stderr[start..].find(']')?;
    Some(&stderr[start..end])
}

/// Compare zan with the record of elan. Give the differences.
fn compare(index: usize, elan: &Record, zan: &Record) -> Vec<String> {
    let mut problems = Vec::new();
    if elan.describe != zan.describe {
        problems.push("the generator does not make the case of the golden file".to_owned());
        return problems;
    }
    if elan.dump_exit != zan.dump_exit {
        problems.push(format!(
            "dump-state exit {} in elan, {} in zan",
            elan.dump_exit, zan.dump_exit
        ));
    } else if elan.dump_exit == 0 {
        let a: Value = serde_json::from_str(&elan.dump).unwrap();
        let b: Value = serde_json::from_str(&zan.dump).unwrap();
        if a != b {
            problems.push(format!(
                "dump-state differs:\n  elan: {}  zan:  {}",
                elan.dump, zan.dump
            ));
        }
    }
    if elan.gc_exit != zan.gc_exit {
        problems.push(format!(
            "gc exit {} in elan, {} in zan",
            elan.gc_exit, zan.gc_exit
        ));
    } else if elan.gc_exit == 0 {
        let a: Value = serde_json::from_str(&elan.gc).unwrap();
        let b: Value = serde_json::from_str(&zan.gc).unwrap();
        if a != b {
            problems.push(format!(
                "gc differs:\n  elan: {}  zan:  {}",
                elan.gc, zan.gc
            ));
        }
    }
    if elan.lean_exit != zan.lean_exit {
        problems.push(format!(
            "lean exit {} in elan, {} in zan",
            elan.lean_exit, zan.lean_exit
        ));
    }
    if elan.lean_stdout != zan.lean_stdout {
        problems.push(format!(
            "lean stdout differs:\n  elan: {:?}\n  zan:  {:?}",
            elan.lean_stdout, zan.lean_stdout
        ));
    }
    if elan.lean_exit == 0 {
        let expected = expected_stderr(&elan.lean_stderr);
        if expected != zan.lean_stderr {
            problems.push(format!(
                "lean stderr differs:\n  elan: {:?}\n  zan:  {:?}",
                expected, zan.lean_stderr
            ));
        }
    } else {
        let error = elan_error(&elan.lean_stderr);
        let codes = expected_codes(error);
        let code = zan_code(&zan.lean_stderr);
        if !code.is_some_and(|c| codes.contains(&c)) {
            problems.push(format!(
                "lean error of elan {error:?} wants {codes:?}, zan gave {code:?}:\n  {:?}",
                zan.lean_stderr
            ));
        }
    }
    problems
        .into_iter()
        .map(|p| format!("case {index}: {p}"))
        .collect()
}

/// With `ZAN_ELAN_DIFF_OUT`, write the JSON as the program wrote it to
/// that directory, so that `tests/elan-golden/check-schema.ts` can check
/// it.
fn write_json(index: usize, name: &str, output: &Output) {
    let Some(dir) = std::env::var_os("ZAN_ELAN_DIFF_OUT") else {
        return;
    };
    if output.status.success() {
        let dir = Path::new(&dir);
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(format!("{name}-{index}.json")), &output.stdout).unwrap();
    }
}

#[test]
fn resolution_is_the_resolution_of_elan() {
    let golden = read_golden();
    let indexes = selected();
    let programs = Programs::new(Path::new(BIN));
    let problems: Vec<String> = parallel(&indexes, |i| {
        let case = generate(i);
        let zan = record(&case, &programs);
        compare(i, &golden[i], &zan)
    })
    .into_iter()
    .flatten()
    .collect();
    assert!(
        problems.is_empty(),
        "{} differences in {} cases:\n{}",
        problems.len(),
        indexes.len(),
        problems.join("\n")
    );
}
