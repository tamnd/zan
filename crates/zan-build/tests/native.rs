//! The object files and the executables with a fake `clang`: a shell script
//! that copies the `.c` file to the object file, and the response file to
//! the executable. It writes a note for a `.c` file that has `NOTE`, and
//! fails on one that has `FAIL`. For a file with `KILL` it kills itself the
//! first time.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use zan_build::{
    Compiler, Event, ExecutableFile, Kind, Limit, NativeConfig, NativeSummary, ObjectFile, Profile,
    build_native,
};
use zan_imports::Name;
use zan_trace::Toolchain;

const FAKE_CLANG: &str = r#"#!/bin/sh
if [ "$1" != -c ]; then
  exec /bin/cp "${3#@}" "$2"
fi
[ ! -e "$3.trace" ] || : > trace-seen
text=$(/bin/cat "$4")
case "$text" in
  *KILL*)
    if [ ! -e killed ]; then
      : > killed
      printf 'half' > "$3"
      kill -9 $$
    fi;;
  *NOTE*) printf 'a note\n\n' >&2;;
  *FAIL*)
    printf 'bad C\n' >&2
    exit 3;;
esac
exec /bin/cp "$4" "$3"
"#;

/// The fake `clang`, written one time. Each test that writes its own script
/// while another test starts a process can fail with "text file busy".
fn fake_clang() -> &'static str {
    static CLANG: OnceLock<String> = OnceLock::new();
    CLANG.get_or_init(|| {
        use std::os::unix::fs::PermissionsExt;
        let file = tempfile::tempdir().unwrap().keep().join("clang");
        std::fs::write(&file, FAKE_CLANG).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        file.to_str().unwrap().to_owned()
    })
}

struct Work {
    dir: tempfile::TempDir,
    toolchain: Toolchain,
    tag: &'static str,
    fail_fast: bool,
}

/// The kind and the log of each file.
type Events = Vec<(String, Kind, Vec<String>)>;

impl Work {
    /// A project with the modules `A` and `B`, with this text in their `.c`
    /// files.
    fn new(a: &str, b: &str) -> Work {
        let work = Work {
            dir: tempfile::tempdir().unwrap(),
            toolchain: Toolchain {
                version_core: "4.37.1".into(),
                githash: "0".repeat(40),
            },
            tag: "v4.37.1",
            fail_fast: false,
        };
        work.write("A.c", a);
        work.write("B.c", b);
        work
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn text(&self, name: &str) -> String {
        self.path(name).to_str().unwrap().to_owned()
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.path(name), text).unwrap();
        let _ = zan_fs::remove_file(self.path(&format!("{name}.hash")));
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(name)).unwrap()
    }

    fn object(&self, module: &str) -> ObjectFile {
        ObjectFile {
            module: Name::parse(module),
            file: self.text(&format!("ir/{module}.c.o.export")),
            c: self.text(&format!("{module}.c")),
            args: vec!["-O3".into()],
            weak_args: vec!["-Dweak".into()],
            built: exists(&self.path(&format!("{module}.c"))),
        }
    }

    /// Make the executables `one` of `A`, and `two` of `A` and `B`. The
    /// result also has the number of the times that the engine asked for
    /// the compiler.
    fn run(&self) -> (Result<NativeSummary, String>, Events, usize) {
        let exe = |name: &str, objects: &[usize]| ExecutableFile {
            name: Name::parse(name),
            root: Name::parse("A"),
            file: self.text(&format!("bin/{name}")),
            objects: objects.to_vec(),
            interpreter: name == "two",
            args: vec!["-lq\"".into()],
            weak_args: vec!["-Lweak".into()],
        };
        let config = NativeConfig {
            profile: Profile::for_tag(self.tag).unwrap(),
            toolchain: &self.toolchain,
            platform: "x86_64-unknown-linux-gnu",
            objects: vec![self.object("A"), self.object("B")],
            executables: vec![exe("one", &[0]), exe("two", &[1, 0])],
            env: Vec::new(),
            cwd: self.dir.path().to_owned(),
            jobs: 1,
            memory: Limit::Percent(80),
            fail_fast: self.fail_fast,
        };
        let asked = AtomicUsize::new(0);
        let compiler = || {
            asked.fetch_add(1, Ordering::Relaxed);
            Ok(Compiler {
                clang: fake_clang().to_owned(),
                include_dir: "/t/include".into(),
                c_flags: vec!["-fPIC".into()],
                lib_dir: "/t/lib/lean".into(),
                link_flags: vec!["-lLean".into()],
                shared_link_flags: Vec::new(),
            })
        };
        let events = Mutex::new(Vec::new());
        let on_event = |e: &Event<'_>| {
            let log = e.log.iter().map(ToString::to_string).collect();
            let name = format!("{}{}", e.module, e.facet);
            events.lock().unwrap().push((name, e.kind, log));
        };
        let ran = build_native(&config, &compiler, &on_event);
        let events = events.into_inner().unwrap();
        (ran, events, asked.into_inner())
    }
}

fn kinds(events: &Events) -> Vec<(&str, Kind)> {
    events.iter().map(|e| (e.0.as_str(), e.1)).collect()
}

fn made(compiled: usize, linked: usize) -> NativeSummary {
    NativeSummary {
        compiled,
        linked,
        ..NativeSummary::default()
    }
}

fn exists(path: &Path) -> bool {
    path.try_exists().unwrap()
}

#[test]
fn the_first_run_makes_all_files_and_the_second_run_none() {
    let work = Work::new("int a;\n", "int b; // NOTE\n");
    let (ran, events, asked) = work.run();
    assert_eq!(ran, Ok(made(2, 2)));
    assert_eq!(asked, 1);
    assert_eq!(
        kinds(&events),
        [
            ("A:c.o", Kind::Built),
            ("B:c.o", Kind::Built),
            ("one:exe", Kind::Built),
            ("two:exe", Kind::Built),
        ]
    );
    let line = format!(
        ".> {} -c -o {} {} -I /t/include -fPIC -Dweak -O3",
        fake_clang(),
        work.text("ir/A.c.o.export"),
        work.text("A.c")
    );
    assert!(events[0].2[0].contains(&line), "{:?}", events[0].2);
    assert!(events[1].2[1].contains("stderr:\na note"), "{events:?}");
    // The fake `clang` copies the response file to the executable.
    let rsp = format!(
        "\"{}\"\n\"{}\"\n\"-rdynamic\"\n\"-Lweak\"\n\"-lq\\\"\"\n\"-L\"\n\"/t/lib/lean\"\n\"-lLean\"\n",
        work.text("ir/B.c.o.export"),
        work.text("ir/A.c.o.export")
    );
    assert_eq!(work.read("bin/two"), rsp);
    assert_eq!(work.read("bin/two.rsp"), rsp);
    assert!(!work.read("bin/one").contains("-rdynamic"));

    let (ran, events, asked) = work.run();
    assert_eq!(ran, Ok(made(0, 0)));
    assert_eq!(asked, 0);
    assert!(events.iter().all(|e| e.1 == Kind::Replayed));
    assert!(events[1].2[1].contains("a note"), "{events:?}");
}

#[test]
fn a_change_compiles_one_file_and_links_what_needs_it() {
    let work = Work::new("int a;\n", "int b;\n");
    work.run().0.unwrap();
    work.write("B.c", "int c;\n");
    let (ran, events, _) = work.run();
    assert_eq!(ran, Ok(made(1, 1)));
    assert_eq!(
        kinds(&events),
        [
            ("A:c.o", Kind::Replayed),
            ("B:c.o", Kind::Built),
            ("one:exe", Kind::Replayed),
            ("two:exe", Kind::Built),
        ]
    );
}

#[test]
fn a_failure_blocks_only_the_executables_that_need_the_file() {
    let work = Work::new("int a;\n", "FAIL\n");
    let (ran, events, _) = work.run();
    let summary = ran.unwrap();
    assert_eq!(
        summary,
        NativeSummary {
            failed: 1,
            blocked: 1,
            ..made(1, 1)
        }
    );
    assert!(!summary.is_success());
    assert_eq!(kinds(&events)[1], ("B:c.o", Kind::Failed));
    let log = &events[1].2;
    assert!(log[1].contains("stderr:\nbad C"), "{log:?}");
    let end = format!("external command '{}' exited with code 3", fake_clang());
    assert!(log[2].contains(&end), "{log:?}");
    assert!(exists(&work.path("bin/one")));
    assert!(!exists(&work.path("bin/two")));
    assert!(!exists(&work.path("ir/B.c.o.export.trace")));
}

#[test]
fn a_module_that_is_not_built_blocks_its_executables() {
    let work = Work::new("int a;\n", "int b;\n");
    zan_fs::remove_file(work.path("B.c")).unwrap();
    let (ran, events, _) = work.run();
    let blocked = NativeSummary {
        blocked: 1,
        ..made(1, 1)
    };
    assert_eq!(ran, Ok(blocked));
    assert_eq!(
        kinds(&events),
        [("A:c.o", Kind::Built), ("one:exe", Kind::Built)]
    );
}

#[test]
fn fail_fast_stops_at_the_first_failure() {
    let mut work = Work::new("FAIL\n", "int b;\n");
    work.fail_fast = true;
    let (ran, events, _) = work.run();
    let summary = ran.unwrap();
    assert!(summary.stopped && !summary.is_success());
    assert_eq!(kinds(&events), [("A:c.o", Kind::Failed)]);
}

#[test]
fn a_failure_keeps_the_old_trace_only_before_v4_37() {
    for (tag, kept) in [("v4.35.0", true), ("v4.36.0", true), ("v4.37.1", false)] {
        let mut work = Work::new("int a;\n", "int b;\n");
        work.tag = tag;
        work.run().0.unwrap();
        work.write("A.c", "FAIL\n");
        assert_eq!(work.run().0.unwrap().failed, 1);
        assert_eq!(exists(&work.path("ir/A.c.o.export.trace")), kept, "{tag}");
        assert!(!exists(&work.path("ir/A.c.o.export")), "{tag}");
        assert!(!exists(&work.path("trace-seen")), "{tag}");
    }
}

#[test]
fn a_killed_clang_runs_one_more_time() {
    let work = Work::new("int a; // KILL\n", "int b;\n");
    assert_eq!(work.run().0, Ok(made(2, 2)));
    assert_eq!(work.read("ir/A.c.o.export"), "int a; // KILL\n");
}

#[test]
fn a_trace_of_another_form_gives_the_build_to_lake() {
    let work = Work::new("int a;\n", "int b;\n");
    std::fs::create_dir(work.path("ir")).unwrap();
    work.write("ir/A.c.o.export.trace", "1234\n");
    let (ran, events, _) = work.run();
    assert!(ran.unwrap_err().contains("A.c.o.export.trace"));
    assert_eq!(events, []);
}
