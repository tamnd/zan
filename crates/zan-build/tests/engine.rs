//! The engine with a fake `lean`: a shell script that copies the source to
//! the `.olean`. It fails on a source that has `FAIL`, and writes a byte
//! that is not UTF-8 for a source that has `BYTES`. A source with `SLOW`
//! makes the file `slow` and does not end. A source with `WAIT` waits for
//! this file first. A source with `KILL` kills the script: the first time,
//! or with `ALWAYS` each time.

#![cfg(unix)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use zan_build::{Config, Event, Kind, Library, Outcome, Package, Profile, Summary, Target};
use zan_imports::Name;
use zan_trace::{BuildTrace, Glob, LeanOptions, Toolchain, TraceFile};

const FAKE_LEAN: &str = r#"#!/bin/sh
src=; o=; i=; c=
while [ $# -gt 0 ]; do
  case "$1" in
    -o) o=$2; shift 2;;
    -i) i=$2; shift 2;;
    -c) c=$2; shift 2;;
    --setup) shift 2;;
    --json|-D*) shift;;
    *) src=$1; shift;;
  esac
done
[ ! -e "${o%.olean}.trace" ] || : > trace-seen
text=$(while IFS= read -r l; do printf '%s\n' "$l"; done < "$src")
case "$text" in
  *WAIT*)
    while [ ! -e slow ]; do sleep 0.05; done;;
  *KILL*)
    if [ ! -e killed ] || [ "$text" != "${text#*ALWAYS}" ]; then
      : > killed
      printf 'half' > "$o"
      kill -9 $$
    fi;;
  *SLOW*)
    printf 'half' > "$o"
    : > slow
    exec sleep 600;;
esac
case "$text" in
  *FAIL*)
    printf '%s\n' '{"fileName":"x","pos":{"line":1,"column":0},"endPos":null,"keepFullRange":false,"severity":"error","isSilent":false,"caption":"","data":"boom","kind":"x"}'
    exit 1;;
  *BYTES*)
    printf '\377\n'
    exit 0;;
esac
printf '%s\n' "$text" > "$o"
printf 'ilean' > "$i"
printf '%s|%s|%s' "$ZAN_TEST_VAR" "$LEAN_PATH" "$HOME" > "$c"
printf 'note\n'
"#;

/// The fake `lean`, written one time. Each test that writes its own script
/// while another test starts a process can fail with "text file busy".
fn fake_lean() -> &'static Path {
    static LEAN: OnceLock<PathBuf> = OnceLock::new();
    LEAN.get_or_init(|| {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap().keep();
        let path = dir.join("lean");
        std::fs::write(&path, FAKE_LEAN).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    })
}

struct Work {
    _dir: tempfile::TempDir,
    root: String,
}

impl Work {
    fn new(files: &[(&str, &str)]) -> Work {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap().to_owned();
        let work = Work { _dir: dir, root };
        for (path, text) in files {
            work.write(path, text);
        }
        work
    }

    fn write(&self, path: &str, text: &str) {
        let path = Path::new(&self.root).join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn lib_dir(&self) -> String {
        format!("{}/.lake/build/lib/lean", self.root)
    }

    fn config(&self, targets: &[&str], jobs: usize) -> Config {
        let lib = Library {
            name: Name::parse("App"),
            src_dir: self.root.clone(),
            roots: vec![Name::parse("App")],
            globs: vec![Glob::One(Name::parse("App"))],
            options: LeanOptions::new(),
            lean_args: vec!["-DmaxHeartbeats=1".into()],
            weak_lean_args: vec!["-DmaxRecDepth=2".into()],
            platform_independent: None,
            lake_only: None,
            extra_dep: None,
            requires_module_system: false,
            allow_non_modules: false,
        };
        let package = Package {
            name: Name::parse("app"),
            id: Some("app".into()),
            dir: self.root.clone(),
            lib_dir: self.lib_dir(),
            ir_dir: format!("{}/.lake/build/ir", self.root),
            libs: vec![lib],
        };
        Config {
            profile: Profile::for_tag("v4.37.1").unwrap(),
            toolchain: Toolchain {
                version_core: "4.37.1".into(),
                githash: "0".repeat(40),
            },
            platform_target: None,
            packages: vec![package],
            targets: targets
                .iter()
                .map(|m| Target {
                    module: Name::parse(m),
                    package: 0,
                    library: 0,
                })
                .collect(),
            lean: fake_lean().to_owned(),
            env: vec![(OsString::from("ZAN_TEST_VAR"), OsString::from("x"))],
            cwd: PathBuf::from(&self.root),
            jobs,
            memory: zan_build::Limit::Percent(80),
            history: None,
            fail_fast: false,
        }
    }

    fn read(&self, path: &str) -> Vec<u8> {
        std::fs::read(Path::new(&self.root).join(path)).unwrap()
    }

    fn exists(&self, path: &str) -> bool {
        Path::new(&self.root).join(path).exists()
    }
}

/// Run the engine and keep the events.
fn run(config: &Config) -> (Outcome, Vec<(String, Kind, Vec<String>)>) {
    let events = Mutex::new(Vec::new());
    let on_event = |e: &Event<'_>| {
        let log = e.log.iter().map(ToString::to_string).collect();
        events
            .lock()
            .unwrap()
            .push((e.module.to_string(), e.kind, log));
    };
    let outcome = zan_build::build(config, &on_event);
    (outcome, events.into_inner().unwrap())
}

fn done(replayed: usize, built: usize, failed: usize, blocked: usize) -> Outcome {
    Outcome::Done {
        summary: Summary {
            replayed,
            built,
            failed,
            blocked,
            stopped: 0,
        },
        warnings: Vec::new(),
    }
}

const OLD_TRACE: &str = r#"{"schemaVersion":"2025-09-10","depHash":"0000000000000001","inputs":[],"outputs":null,"log":[]}"#;

const CHAIN: [(&str, &str); 3] = [
    ("App/A.lean", "def a := 1\n"),
    ("App/B.lean", "import App.A\ndef b := 2\n"),
    ("App.lean", "import App.B\n"),
];

#[test]
fn a_second_build_replays_and_a_change_builds_again() {
    let work = Work::new(&CHAIN);
    let config = work.config(&["App"], 2);
    let (outcome, events) = run(&config);
    assert_eq!(outcome, done(0, 3, 0, 0));
    let order: Vec<&str> = events.iter().map(|e| e.0.as_str()).collect();
    assert_eq!(order, ["App.A", "App.B", "App"]);

    let lib = ".lake/build/lib/lean";
    assert_eq!(work.read(&format!("{lib}/App/A.olean")), b"def a := 1\n");
    let hash = String::from_utf8(work.read(&format!("{lib}/App/A.olean.hash"))).unwrap();
    assert_eq!(hash, zan_hash::Hash::of_bytes(b"def a := 1\n").to_string());
    let c = String::from_utf8(work.read(".lake/build/ir/App/B.c")).unwrap();
    assert_eq!(c, format!("x|{}|", work.lib_dir()));

    let setup: serde_json::Value =
        serde_json::from_slice(&work.read(".lake/build/ir/App/B.setup.json")).unwrap();
    let olean = format!("{}/App/A.olean", work.lib_dir());
    assert_eq!(setup["importArts"], serde_json::json!({"App.A": [[olean]]}));

    let trace = TraceFile::parse(&work.read(&format!("{lib}/App/B.trace"))).unwrap();
    let log = trace.log.as_array().unwrap();
    assert_eq!(log[0]["level"], "trace");
    let line = log[0]["message"].as_str().unwrap();
    let want = format!(
        ".> LEAN_PATH={} {} -DmaxRecDepth=2 -DmaxHeartbeats=1 {}/App/B.lean -o",
        work.lib_dir(),
        fake_lean().display(),
        work.root
    );
    assert!(line.starts_with(&want), "{line}");
    // Lake splits "note\n" at each newline and adds a newline for the empty
    // last part too.
    assert_eq!(log[1]["message"], "stdout:\nnote\n\n");
    assert_eq!(events[1].2.len(), 2);

    let (outcome, events) = run(&config);
    assert_eq!(outcome, done(3, 0, 0, 0));
    assert!(events.iter().all(|e| e.1 == Kind::Replayed));
    assert_eq!(events[1].2[1], "info: stdout:\nnote\n\n");

    work.write("App/A.lean", "def a := 3\n");
    let (outcome, _) = run(&config);
    assert_eq!(outcome, done(0, 3, 0, 0));
}

// `LeanLib.recBuildExtraDepTargets` in `Build/Library.lean`: the trace
// of the library starts with `nil`, then mixes the job of the package and
// the job of each target. From v4.37, Lake registers the job of the
// library, so the module trace keeps only its hash.
#[test]
fn the_job_of_a_custom_target_enters_the_trace_of_each_module() {
    let work = Work::new(&CHAIN);
    let mut config = work.config(&["App"], 2);
    let job = zan_hash::Hash(0x141f_310d_0743_806d);
    config.packages[0].libs[0].extra_dep = Some(job);
    assert_eq!(run(&config).0, done(0, 3, 0, 0));
    let trace = TraceFile::parse(&work.read(".lake/build/lib/lean/App/A.trace")).unwrap();
    let extra = zan_trace::recorded_extra_dep(config.profile.epoch, &trace).unwrap();
    let want = BuildTrace::nil("app/App:extraDep")
        .mix(BuildTrace::nil("@app:extraDep"))
        .mix(BuildTrace::of_hash(job, "<nil>"));
    assert_eq!(extra.caption, "app/App:extraDep");
    assert_eq!(extra.hash, want.hash);
    assert!(extra.inputs.is_empty(), "{extra:?}");
    assert_eq!(run(&config).0, done(3, 0, 0, 0));

    // Another job: each module of the library builds again.
    config.packages[0].libs[0].extra_dep = Some(zan_hash::Hash(1));
    assert_eq!(run(&config).0, done(0, 3, 0, 0));
    assert_eq!(run(&config).0, done(3, 0, 0, 0));
    // The library needs no custom target any more.
    config.packages[0].libs[0].extra_dep = None;
    assert_eq!(run(&config).0, done(0, 3, 0, 0));
}

#[test]
fn a_failure_blocks_the_importers_and_the_other_branches_go_on() {
    let work = Work::new(&[
        ("App/Bad.lean", "FAIL\n"),
        ("App/Good.lean", "def g := 1\n"),
        ("App.lean", "import App.Bad\nimport App.Good\n"),
    ]);
    let (outcome, events) = run(&work.config(&["App"], 1));
    assert_eq!(outcome, done(0, 1, 1, 1));
    let bad = events.iter().find(|e| e.0 == "App.Bad").unwrap();
    assert_eq!(bad.1, Kind::Failed);
    assert_eq!(bad.2[1], "error: App/Bad.lean:1:0: boom");
    assert_eq!(bad.2.len(), 2, "code 1 with an error adds no entry");
    assert!(!work.exists(".lake/build/lib/lean/App/Bad.trace"));
    assert!(!work.exists(".lake/build/lib/lean/App.trace"));
    assert!(work.exists(".lake/build/lib/lean/App/Good.trace"));
    assert!(work.exists(".lake/build/ir/App/Bad.setup.json"));
}

#[test]
fn fail_fast_stops_the_modules_that_build_and_starts_no_other() {
    let files = [
        ("App/Bad.lean", "WAIT FAIL\n"),
        ("App/Slow.lean", "SLOW\n"),
        ("App/Next.lean", "import App.Slow\n"),
        ("App/User.lean", "import App.Bad\n"),
        ("App.lean", "import App.User\nimport App.Next\n"),
    ];
    for tag in Profile::tags() {
        let work = Work::new(&files);
        let mut config = work.config(&["App"], 2);
        config.profile = Profile::for_tag(tag).unwrap();
        config.fail_fast = true;
        // The trace of an older build of `Slow`.
        work.write(".lake/build/lib/lean/App/Slow.trace", OLD_TRACE);
        let (outcome, events) = run(&config);
        let mut want = done(0, 0, 1, 2);
        if let Outcome::Done { summary, .. } = &mut want {
            summary.stopped = 2;
        }
        assert_eq!(outcome, want);
        assert_eq!(events.len(), 1);
        assert_eq!(
            (events[0].0.as_str(), events[0].1),
            ("App.Bad", Kind::Failed)
        );
        for ext in ["olean", "trace"] {
            let file = format!(".lake/build/lib/lean/App/Slow.{ext}");
            assert!(!work.exists(&file), "{tag}: {file}");
        }

        // The next build does the rest.
        work.write("App/Bad.lean", "def bad := 1\n");
        work.write("App/Slow.lean", "def slow := 1\n");
        assert_eq!(run(&config).0, done(0, 5, 0, 0));
    }
}

#[test]
fn output_that_is_not_text_fails_the_module_as_in_lake() {
    let work = Work::new(&[("App.lean", "BYTES\n")]);
    let (outcome, events) = run(&work.config(&["App"], 1));
    assert_eq!(outcome, done(0, 0, 1, 0));
    let lean = fake_lean().display();
    let want = format!(
        "error: failed to execute '{lean}': process '{lean}' wrote non-UTF-8 data to its standard output"
    );
    assert_eq!(events[0].2[1..], [want]);
    assert!(!work.exists(".lake/build/lib/lean/App.trace"));
}

#[test]
fn a_panic_in_the_caller_ends_the_build() {
    let work = Work::new(&CHAIN);
    let config = work.config(&["App"], 2);
    let on_event = |_: &Event<'_>| panic!("the caller panics");
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        zan_build::build(&config, &on_event)
    }));
    assert!(result.is_err(), "the panic comes out of the build");
}

#[test]
fn an_archive_in_the_middle_gives_the_build_to_lake() {
    let work = Work::new(&CHAIN);
    work.write(".lake/build/ir/App/B.ltar", "");
    let (outcome, events) = run(&work.config(&["App"], 1));
    let Outcome::Fallback(reason) = outcome else {
        panic!("{outcome:?}");
    };
    assert!(reason.contains("B.ltar"), "{reason}");
    assert_eq!(events.len(), 1);
    assert!(work.exists(".lake/build/lib/lean/App/A.trace"));
    assert!(!work.exists(".lake/build/lib/lean/App/B.trace"));
    assert!(!work.exists(".lake/build/lib/lean/App.trace"));
}

#[test]
fn a_trace_from_another_build_is_built_again() {
    let work = Work::new(&CHAIN);
    let config = work.config(&["App"], 1);
    run(&config);
    let path = format!("{}/App/A.trace", work.lib_dir());
    let file = TraceFile::parse(&std::fs::read(&path).unwrap()).unwrap();
    let other = TraceFile::new(
        zan_hash::Hash(1),
        file.inputs.clone(),
        file.outputs.clone(),
        file.log.clone(),
    );
    std::fs::write(&path, other.write()).unwrap();
    let (outcome, events) = run(&config);
    assert_eq!(outcome, done(2, 1, 0, 0));
    assert_eq!(events[0].1, Kind::Built);
}

#[test]
fn cases_that_the_engine_does_not_model_go_to_lake() {
    let work = Work::new(&[("App.lean", "import App\n")]);
    assert!(matches!(
        run(&work.config(&["App"], 1)).0,
        Outcome::Fallback(_)
    ));

    let work = Work::new(&[("App.lean", "import App.Gone\n")]);
    assert!(matches!(
        run(&work.config(&["App"], 1)).0,
        Outcome::Fallback(_)
    ));

    let work = Work::new(&CHAIN);
    let mut config = work.config(&["App"], 1);
    config.packages[0].dir.push('/');
    assert!(matches!(run(&config).0, Outcome::Fallback(_)));
}

#[test]
fn a_file_with_no_module_header_has_the_warnings_of_lake() {
    let work = Work::new(&[
        ("App/A.lean", "import Pre\ndef a := 1\n"),
        ("App/B.lean", "import App.A\n"),
        ("App.lean", "import App.B\n"),
        ("Pre.lean", "def p := 1\n"),
    ]);
    let mut config = work.config(&["App"], 1);
    let mut pre = config.packages[0].libs[0].clone();
    pre.name = Name::parse("Pre");
    pre.roots = vec![Name::parse("Pre")];
    pre.globs = vec![Glob::One(Name::parse("Pre"))];
    pre.requires_module_system = true;
    config.packages[0].libs.push(pre);
    let warning =
        "App/A.lean: missing `module` header as required by the `requiresModuleSystem` option";
    let result = |replayed, built| {
        let mut outcome = done(replayed, built, 0, 0);
        if let Outcome::Done { warnings, .. } = &mut outcome {
            warnings.push(warning.to_owned());
        }
        outcome
    };
    let count = |module: &str| {
        let trace = work.read(&format!(".lake/build/lib/lean/{module}.trace"));
        String::from_utf8(trace).unwrap().matches(warning).count()
    };
    let (outcome, events) = run(&config);
    assert_eq!(outcome, result(0, 4));
    // Lake v4.37 puts the warnings of an indirect import in the trace, two
    // times. The caller gets each warning one time.
    assert_eq!([count("App/A"), count("App/B"), count("App")], [0, 0, 2]);
    let shown = |log: &[String]| log.iter().any(|line| line.contains(warning));
    assert!(!events.iter().any(|e| shown(&e.2)), "{events:?}");
    let (outcome, events) = run(&config);
    assert_eq!(outcome, result(4, 0));
    assert!(!events.iter().any(|e| shown(&e.2)), "{events:?}");

    for (tag, text) in [
        ("v4.35.0", "import App.B\n\n"),
        ("v4.36.0", "import App.B\n\n\n"),
        ("v4.38.0-rc2", "import App.B\n\n\n\n"),
    ] {
        config.profile = Profile::for_tag(tag).unwrap();
        work.write("App.lean", text);
        run(&config);
        assert_eq!(count("App"), 0, "{tag}");
    }
}

#[test]
fn an_import_from_a_library_for_lake_only_gives_the_build_to_lake() {
    let work = Work::new(&[("App.lean", "import Pre\n"), ("Pre.lean", "def p := 1\n")]);
    let mut config = work.config(&["App"], 1);
    let mut pre = config.packages[0].libs[0].clone();
    pre.name = Name::parse("Pre");
    pre.roots = vec![Name::parse("Pre")];
    pre.globs = vec![Glob::One(Name::parse("Pre"))];
    pre.lake_only = Some("the library Pre: is precompiled".into());
    config.packages[0].libs.push(pre);
    let (outcome, events) = run(&config);
    let Outcome::Fallback(reason) = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(
        reason,
        "the library Pre: is precompiled (the build needs Pre)"
    );
    assert_eq!(events, []);
    assert!(!work.exists(".lake/build/lib/lean/App.trace"));
}

/// Lake builds a module one time, for the library that asks first. A target
/// names its library, and an import finds the module in the last library that
/// has it.
#[test]
fn an_import_can_find_a_module_of_a_target_in_another_library() {
    let build = |targets: &[&str]| {
        let work = Work::new(&CHAIN);
        let mut config = work.config(targets, 1);
        let mut part = config.packages[0].libs[0].clone();
        part.name = Name::parse("Part");
        part.roots = vec![Name::parse("Part")];
        part.globs = vec![Glob::Submodules(Name::parse("App"))];
        config.packages[0].libs.push(part);
        assert_eq!(run(&config).0, done(0, 3, 0, 0));
        let labels = ["App/A", "App/B"].map(|module| {
            let trace = work.read(&format!(".lake/build/lib/lean/{module}.trace"));
            let trace = TraceFile::parse(&trace).unwrap();
            let extra = zan_trace::recorded_extra_dep(config.profile.epoch, &trace);
            extra.unwrap().caption
        });
        assert_eq!(run(&config).0, done(3, 0, 0, 0));
        (work, config, labels)
    };
    let (app, part) = ("app/App:extraDep", "app/Part:extraDep");
    // `App` imports `App.B`, which imports `App.A`.
    assert_eq!(build(&["App", "App.A"]).2, [part, part]);
    assert_eq!(build(&["App.B", "App", "App.A"]).2, [part, app]);
    let (_work, mut config, labels) = build(&["App.A", "App"]);
    assert_eq!(labels, [app, part]);

    config.packages[0].libs[1].lean_args.clear();
    let (outcome, _) = run(&config);
    let Outcome::Fallback(reason) = outcome else {
        panic!("{outcome:?}");
    };
    assert!(reason.ends_with("with different settings"), "{reason}");
}

const CROWD: [(&str, &str); 5] = [
    ("App/A.lean", "def a := 1\n"),
    ("App/B.lean", "def b := 1\n"),
    ("App/C.lean", "def c := 1\n"),
    ("App/D.lean", "def d := 1\n"),
    (
        "App.lean",
        "import App.A\nimport App.B\nimport App.C\nimport App.D\n",
    ),
];

#[test]
fn a_small_limit_runs_one_lean_at_a_time() {
    let work = Work::new(&CROWD);
    let mut config = work.config(&["App"], 4);
    config.memory = zan_build::Limit::Bytes(1);
    let seen = Mutex::new(Vec::new());
    let on_event = |e: &Event<'_>| seen.lock().unwrap().push(e.time);
    let outcome = zan_build::build(&config, &on_event);
    assert_eq!(outcome, done(0, 5, 0, 0));
    let mut times = seen.into_inner().unwrap();
    times.sort_by_key(|time| time.start);
    for pair in times.windows(2) {
        // The end of the job is after the end of `lean`, so compare the
        // starts, with the time that `lean` ran at least.
        let ran = pair[1].start - pair[0].start;
        let cpu = pair[0].usage.user.unwrap() + pair[0].usage.system.unwrap();
        assert!(ran >= cpu, "{pair:?}");
    }
}

/// Lake v4.35.0 removes the `.hash` files only after `lean` made the new
/// files.
#[test]
fn a_failure_leaves_the_hash_files_of_v4_35() {
    let hash = ".lake/build/lib/lean/App.olean.hash";
    for (tag, kept) in [("v4.35.0", true), ("v4.36.0", false), ("v4.37.1", false)] {
        let work = Work::new(&[("App.lean", "one\n")]);
        let mut config = work.config(&["App"], 1);
        config.profile = Profile::for_tag(tag).unwrap();
        assert_eq!(run(&config).0, done(0, 1, 0, 0), "{tag}");
        let old = work.read(hash);
        work.write("App.lean", "FAIL\n");
        assert_eq!(run(&config).0, done(0, 0, 1, 0), "{tag}");
        assert_eq!(work.exists(hash), kept, "{tag}");
        assert!(!work.exists(".lake/build/lib/lean/App.olean"), "{tag}");
        work.write("App.lean", "two\n");
        assert_eq!(run(&config).0, done(0, 1, 0, 0), "{tag}");
        assert_ne!(work.read(hash), old, "{tag}");
    }
}

/// A process that stops while `lean` runs must not leave the old trace: it
/// would match again with the old source, but not with the new files.
#[test]
fn the_old_trace_is_away_while_lean_runs() {
    let trace = ".lake/build/lib/lean/App.trace";
    for (tag, kept) in [
        ("v4.35.0", true),
        ("v4.36.0", true),
        ("v4.37.1", false),
        ("v4.38.0-rc2", false),
    ] {
        let work = Work::new(&[("App.lean", "one\n")]);
        let mut config = work.config(&["App"], 1);
        config.profile = Profile::for_tag(tag).unwrap();
        assert_eq!(run(&config).0, done(0, 1, 0, 0), "{tag}");
        let old = work.read(trace);
        work.write("App.lean", "FAIL\n");
        assert_eq!(run(&config).0, done(0, 0, 1, 0), "{tag}");
        assert_eq!(work.exists(trace), kept, "{tag}");
        if kept {
            assert_eq!(work.read(trace), old);
        }
        work.write("App.lean", "two\n");
        assert_eq!(run(&config).0, done(0, 1, 0, 0), "{tag}");
        assert!(!work.exists("trace-seen"), "{tag}");
    }
}

#[test]
fn a_killed_lean_runs_one_more_time() {
    let mut files = CROWD.to_vec();
    files[1].1 = "KILL\n";
    let work = Work::new(&files);
    let mut config = work.config(&["App"], 4);
    let history = Path::new(&work.root).join("zan/history");
    config.history = Some(history.clone());
    let (outcome, events) = run(&config);
    assert_eq!(outcome, done(0, 5, 0, 0), "{events:?}");
    assert_eq!(work.read(".lake/build/lib/lean/App/B.olean"), b"KILL\n");
    let text = std::fs::read_to_string(history).unwrap();
    assert!(text.starts_with("zan build history 1\n"), "{text}");
    assert_eq!(text.lines().count(), 6, "{text}");
}

#[test]
fn a_lean_that_is_killed_two_times_fails() {
    for fail_fast in [false, true] {
        let work = Work::new(&[("App.lean", "KILL ALWAYS\n")]);
        let mut config = work.config(&["App"], 1);
        config.fail_fast = fail_fast;
        let seen = Mutex::new(Vec::new());
        let on_event = |e: &Event<'_>| {
            let last = e.log.last().map(ToString::to_string);
            seen.lock()
                .unwrap()
                .push((e.kind, e.killed.is_some(), last));
        };
        let outcome = zan_build::build(&config, &on_event);
        assert_eq!(outcome, done(0, 0, 1, 0));
        let text = "error: Lean exited with code 137".to_owned();
        assert_eq!(
            seen.into_inner().unwrap(),
            [(Kind::Failed, true, Some(text))]
        );
        assert!(!work.exists(".lake/build/lib/lean/App.olean"));
    }
}

#[test]
fn each_module_has_its_times() {
    let work = Work::new(&CHAIN);
    let config = work.config(&["App"], 2);
    let times = || {
        let seen = Mutex::new(Vec::new());
        let on_event = |e: &Event<'_>| seen.lock().unwrap().push((e.kind, e.time));
        zan_build::build(&config, &on_event);
        seen.into_inner().unwrap()
    };
    let built = times();
    assert_eq!(built.len(), CHAIN.len());
    for (kind, time) in &built {
        assert_eq!(*kind, Kind::Built);
        assert!(time.ready <= time.start && time.start < time.end);
        assert!(time.usage.user.is_some() && time.usage.peak_memory > Some(0));
    }
    // Each module of the chain waits for the one before.
    for pair in built.windows(2) {
        assert!(pair[0].1.end <= pair[1].1.ready);
    }
    // No `lean` ran for the second build.
    for (kind, time) in times() {
        assert_eq!(kind, Kind::Replayed);
        assert_eq!(time.usage, zan_build::Usage::default());
    }
}
