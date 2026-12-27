//! The cache of compiled object files.
//!
//! Lake compiles the C file of each module that an executable needs, also
//! those of Mathlib: the Mathlib cache has the C files, but not the object
//! files. So the first program that imports Mathlib compiles thousands of
//! C files, and the same again in the next project.
//!
//! zan keeps these object files in the store. Before Lake runs, zan puts
//! the ones that the build needs into the build directories, with the
//! `.trace` and `.hash` files that Lake writes after it compiles a file. So
//! Lake finds them up to date, and does not know about the cache. After
//! Lake ran, zan puts the object files of this build into the store.
//!
//! The key of a file is a hash of all that the compiler reads (see
//! [`Objects::key`]). zan only takes part if it knows all of this:
//!
//! - The compiler is the one of the Lean toolchain. With `LEAN_CC`, or with
//!   another variable that changes what a compiler does, there is no cache.
//! - Each argument is one that cannot name a file and does not depend on
//!   the computer (see [`is_plain`]).
//! - The C file includes only `lean/lean.h`, and does not use its own path
//!   or the time (see [`is_closed`]).
//!
//! `ZAN_OBJECT_CACHE=0` turns the cache off. An error here changes nothing
//! for the build: Lake compiles what is not there.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use zan_cli::args::GlobalArgs;
use zan_hash::Hash;
use zan_output::format;
use zan_plan::File;
use zan_store::{CompiledFile, Store};
use zan_trace::{
    Artifact, BuildTrace, Compile, Make, Toolchain, TraceFile, object_trace, write_hash_file,
};

use crate::Output;
use crate::gate::Planned;
use crate::toolchain::Context;

/// `0` turns the cache off.
const OFF: &str = "ZAN_OBJECT_CACHE";

/// The first part of each key. Change it when the key or the rules change.
const FORMAT: &str = "zan-cc-object-1";

/// The variables that change the compiler or its input.
const COMPILER_VARS: [&str; 12] = [
    "LEAN_CC",
    "LEAN_SYSROOT",
    "CPATH",
    "C_INCLUDE_PATH",
    "CPLUS_INCLUDE_PATH",
    "OBJC_INCLUDE_PATH",
    "CCC_OVERRIDE_OPTIONS",
    "CCC_ADD_ARGS",
    "COMPILER_PATH",
    "GCC_EXEC_PREFIX",
    "DEPENDENCIES_OUTPUT",
    "SUNPRO_DEPENDENCIES",
];

/// The variables that enter the key: clang on macOS reads them.
const KEY_VARS: [&str; 2] = ["SDKROOT", "MACOSX_DEPLOYMENT_TARGET"];

/// The object files of one build that can come from the store.
pub(crate) struct Objects<'a> {
    store: Store,
    /// The part of the key that is the same for all files.
    base: blake3::Hasher,
    toolchain: &'a Toolchain,
    platform: &'a str,
    threads: usize,
    /// The files that Lake makes or can make.
    files: Vec<Object<'a>>,
    /// The time before Lake runs.
    started: SystemTime,
}

/// An object file, and how Lake compiles it.
struct Object<'a> {
    file: &'a Path,
    compile: &'a Compile,
    /// Whether the file came from the store.
    restored: AtomicBool,
}

impl<'a> Objects<'a> {
    /// Put the object files that `planned` needs and the store has into the
    /// build directories. `None` if there is nothing to compile, or if zan
    /// cannot know what the compiler reads.
    pub(crate) fn restore(
        planned: &'a Planned,
        global: &GlobalArgs,
        out: &Output,
    ) -> Option<Objects<'a>> {
        let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
        if var(OFF).is_some_and(|value| value == "0")
            || COMPILER_VARS.iter().any(|name| var(name).is_some())
        {
            return None;
        }
        let files: Vec<Object> = planned.plan.objects.iter().filter_map(object).collect();
        if files.is_empty() {
            return None;
        }
        let workspace = &planned.project.loaded.workspace;
        let platform = workspace.platform_target.as_deref()?;
        let base = base(&planned.project.lean, platform, var)?;
        let store = Store::open(Context::new(global).ok()?.dirs.cache).ok()?;
        let threads = global.jobs.map_or(usize::MAX, std::num::NonZero::get);
        let cores = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
        let mut objects = Objects {
            store,
            base,
            toolchain: &workspace.toolchain,
            platform,
            threads: threads.min(cores).min(16),
            files,
            started: UNIX_EPOCH,
        };
        let stored = objects.store.compiled().unwrap_or_default();
        if !stored.is_empty() {
            let count = objects.each(|object| {
                let done = objects.put_back(object, &stored).is_some();
                object.restored.store(done, Ordering::Relaxed);
                done
            });
            note(global, out, count, "from the store");
        }
        objects.started = SystemTime::now();
        Some(objects)
    }

    /// Put the object files that Lake compiled in this build into the store.
    pub(crate) fn save(&self, global: &GlobalArgs, out: &Output) {
        let stored = self.store.compiled().unwrap_or_default();
        let count = self.each(|object| {
            !object.restored.load(Ordering::Relaxed) && self.keep(object, &stored).is_some()
        });
        note(global, out, count, "put into the store");
    }

    /// Run `run` for all files on some threads, and count the `true` ones.
    fn each(&self, run: impl Fn(&Object) -> bool + Sync) -> usize {
        let next = AtomicUsize::new(0);
        let count = AtomicUsize::new(0);
        let work = || {
            while let Some(object) = self.files.get(next.fetch_add(1, Ordering::Relaxed)) {
                if run(object) {
                    count.fetch_add(1, Ordering::Relaxed);
                }
            }
        };
        std::thread::scope(|scope| {
            for _ in 1..self.threads.min(self.files.len()) {
                scope.spawn(work);
            }
            work();
        });
        count.into_inner()
    }

    /// Put `object` into the build directory. `None` if the store does not
    /// have it, or after an error.
    fn put_back(&self, object: &Object, stored: &HashMap<String, CompiledFile>) -> Option<()> {
        let compile = object.compile;
        // Without this hash, Lake can still write another C file.
        let input = compile.input?;
        let c = fs::read(&compile.c).ok()?;
        let trace = self.trace(compile, &c);
        if trace.hash != input {
            return None;
        }
        let found = stored.get(&self.key(compile, &c)?)?;
        let hash = Hash::of_bytes(&fs::read(&found.path).ok()?);
        if hash.to_string() != found.hash {
            found.remove();
            return None;
        }
        place(&found.path, object.file, hash, &trace)?;
        found.used();
        Some(())
    }

    /// Put `object` into the store. `None` if Lake did not compile it in
    /// this build, if zan cannot know all that the compiler read, or if the
    /// store has it.
    fn keep(&self, object: &Object, stored: &HashMap<String, CompiledFile>) -> Option<()> {
        let compile = object.compile;
        // An older file can come from another compiler: the trace does not
        // name the compiler or the weak arguments.
        if fs::metadata(object.file).ok()?.modified().ok()? < self.started {
            return None;
        }
        let trace = TraceFile::parse(&fs::read(beside(object.file, ".trace")).ok()?).ok()?;
        // Lake shows the warnings of the compiler again in each build, and
        // the store does not have them.
        if trace.synthetic || trace.shows_log() {
            return None;
        }
        let c = fs::read(&compile.c).ok()?;
        if self.trace(compile, &c).hash != trace.dep_hash || !is_closed(&c) {
            return None;
        }
        let key = self.key(compile, &c)?;
        if stored.contains_key(&key) {
            return None;
        }
        let hash = Artifact::parse(trace.outputs.as_ref()?.as_str()?)?.hash;
        if Hash::of_bytes(&fs::read(object.file).ok()?) != hash {
            return None;
        }
        let hash = hash.to_string();
        self.store.put_compiled(&key, &hash, object.file).ok()
    }

    /// The trace of Lake for the object file with the C file `c`.
    fn trace(&self, compile: &Compile, c: &[u8]) -> BuildTrace {
        // On Windows, Lake writes only `\`, and the manifest has `/`.
        let c_file: PathBuf = compile.c.components().collect();
        let name = c_file.to_string_lossy();
        object_trace(
            &compile.module,
            (Hash::of_bytes(c), name.as_ref()),
            self.toolchain,
            &compile.args,
            self.platform,
        )
    }

    /// The key of the object file with the C file `c`: a hash of the C file,
    /// of its name with no directory, which the compiler writes into the
    /// object file, of the arguments, and of what [`base`] gives. `None` if
    /// an argument is not plain.
    fn key(&self, compile: &Compile, c: &[u8]) -> Option<String> {
        let mut key = self.base.clone();
        field(&mut key, blake3::hash(c).as_bytes());
        field(&mut key, compile.c.file_name()?.to_str()?.as_bytes());
        for args in [&compile.args, &compile.weak_args] {
            field(&mut key, &args.len().to_le_bytes());
            for arg in args {
                if !is_plain(arg) {
                    return None;
                }
                field(&mut key, arg.as_bytes());
            }
        }
        Some(key.finalize().to_hex().to_string())
    }
}

/// The object file `file` of a plan, if Lake makes it or can make it and zan
/// knows how.
fn object(file: &File) -> Option<Object<'_>> {
    if matches!(file.make, Make::UpToDate | Make::Restores) {
        return None;
    }
    Some(Object {
        file: &file.file,
        compile: file.compile.as_ref()?,
        restored: AtomicBool::new(false),
    })
}

/// The part of the key that is the same for all files: the compiler and the
/// headers in the toolchain directory `lean`, the platform and the variables
/// that the compiler reads. `None` if the toolchain has no compiler.
fn base(
    lean: &Path,
    platform: &str,
    var: impl Fn(&str) -> Option<OsString>,
) -> Option<blake3::Hasher> {
    let lean = fs::canonicalize(lean).ok()?;
    let clang = if cfg!(windows) { "clang.exe" } else { "clang" };
    let mut key = blake3::Hasher::new();
    field(&mut key, FORMAT.as_bytes());
    field(&mut key, platform.as_bytes());
    field(&mut key, lean.as_os_str().as_encoded_bytes());
    for file in [
        lean.join("bin").join(clang),
        lean.join("include").join("lean").join("lean.h"),
    ] {
        let meta = fs::metadata(file).ok()?;
        let time = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
        field(&mut key, &meta.len().to_le_bytes());
        field(&mut key, &time.as_nanos().to_le_bytes());
    }
    for name in KEY_VARS {
        let value = var(name).unwrap_or_default();
        field(&mut key, value.as_encoded_bytes());
    }
    Some(key)
}

/// Add `bytes` to the key with their length, so two lists of fields never
/// give the same input.
fn field(key: &mut blake3::Hasher, bytes: &[u8]) {
    key.update(&bytes.len().to_le_bytes());
    key.update(bytes);
}

/// Whether the compiler argument `arg` names no file, takes no other
/// argument, and does the same on each computer. zan does not know the
/// other arguments, so a file with one of them stays out of the cache.
fn is_plain(arg: &str) -> bool {
    let Some(rest) = arg.strip_prefix('-') else {
        return false;
    };
    let define = |rest: &str| {
        let first = rest.chars().next();
        first.is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && is_fixed(rest)
    };
    match rest.split_at_checked(1) {
        Some(("O", _) | ("w", "")) => true,
        Some(("D" | "U", rest)) => define(rest),
        // `-Wl,`, `-Wa,` and `-Wp,` give arguments to other programs.
        Some(("W", rest)) => !rest.contains(','),
        Some(("s", rest)) => rest.starts_with("td="),
        Some(("f", rest)) => {
            matches!(rest, "PIC" | "pic" | "PIE" | "pie")
                || rest.starts_with("visibility=")
                || rest.starts_with("no-") && !rest.contains('=')
        }
        // `-march=native` is another machine on each computer, and `-mllvm`
        // takes the next argument.
        Some(("m", rest)) => !rest.is_empty() && rest != "llvm" && !rest.contains("native"),
        _ => false,
    }
}

/// Whether the C file `c` includes only `lean/lean.h`, and does not use its
/// own path or the time. If this is not sure, it is `false`.
fn is_closed(c: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(c) else {
        return false;
    };
    is_fixed(text)
        && text
            .lines()
            .filter_map(|line| line.trim_start().strip_prefix('#'))
            .map(str::trim)
            .filter(|line| {
                ["include", "import", "embed"]
                    .iter()
                    .any(|w| line.starts_with(w))
            })
            .all(|line| line == "include <lean/lean.h>")
}

/// Whether `text` has no macro that gives a path or a time.
fn is_fixed(text: &str) -> bool {
    [
        "__FILE",
        "__BASE_FILE__",
        "__DATE__",
        "__TIME",
        "__has_include",
        "__has_embed",
    ]
    .iter()
    .all(|word| !text.contains(word))
}

/// Put a clone or a copy of `stored` at `file`, with the files that Lake
/// writes next to it. The old trace goes first and the new one comes last,
/// so at each moment Lake either finds a complete file or compiles it again.
fn place(stored: &Path, file: &Path, hash: Hash, trace: &BuildTrace) -> Option<()> {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let trace_file = beside(file, ".trace");
    match zan_fs::remove_file(&trace_file) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return None,
        _ => {}
    }
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = beside(file, &format!(".zan-{}-{n}.tmp", std::process::id()));
    let moved = zan_fs::clone_or_copy(stored, &tmp).is_ok() && zan_fs::rename(&tmp, file).is_ok();
    if !moved {
        zan_fs::clean_file(&tmp);
        return None;
    }
    zan_fs::write_atomic(&beside(file, ".hash"), write_hash_file(hash).as_bytes()).ok()?;
    let outputs = Value::String(format!("{hash}.o"));
    let text = TraceFile::new(trace.hash, trace.to_inputs(), Some(outputs), json!([])).write();
    zan_fs::write_atomic(&trace_file, text.as_bytes()).ok()
}

/// The path of `file` with `end` after its name.
fn beside(file: &Path, end: &str) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(end);
    name.into()
}

/// With `--verbose`, say how many object files zan put somewhere.
fn note(global: &GlobalArgs, out: &Output, count: usize, what: &str) {
    if global.verbose > 0 && count > 0 {
        let count = u64::try_from(count).unwrap_or(u64::MAX);
        let files = format::count(count, "compiled object", "compiled objects");
        out.note(&format!("{files} {what}"));
    }
}

#[cfg(test)]
mod tests {
    use zan_imports::Name;

    use super::*;

    #[test]
    fn an_argument_that_names_a_file_or_the_computer_is_not_plain() {
        for arg in [
            "-O3",
            "-O",
            "-DNDEBUG",
            "-DA=1",
            "-UA",
            "-Wall",
            "-Wno-unused",
            "-w",
            "-std=c11",
            "-fPIC",
            "-fno-plt",
            "-fvisibility=hidden",
            "-mavx2",
            "-march=x86-64-v3",
        ] {
            assert!(is_plain(arg), "{arg}");
        }
        for arg in [
            "",
            "-",
            "a.c",
            "@args",
            "-D",
            "-U",
            "-DA=__FILE__",
            "-DA=__TIME__",
            "-I",
            "-Idir",
            "-include",
            "-Wl,-s",
            "-Wp,-MD,x",
            "-g",
            "-march=native",
            "-mtune=native",
            "-mllvm",
            "-fprofile-use=x",
            "-fno-x=y",
            "-fplugin=x",
            "-save-temps",
            "-static",
            "-Xclang",
            "-isystem",
            "-m",
            "-é",
        ] {
            assert!(!is_plain(arg), "{arg}");
        }
    }

    #[test]
    fn a_c_file_with_another_header_or_its_path_is_not_closed() {
        let lean = "// Lean compiler output\n#include <lean/lean.h>\n#if defined(__clang__)\n\
                    #pragma clang diagnostic ignored \"-Wunused-parameter\"\n#endif\n";
        assert!(is_closed(lean.as_bytes()));
        for more in [
            "#include \"other.h\"",
            "  #  include <stdio.h>",
            "#include_next <lean/lean.h>",
            "const char *f = __FILE__;",
            "const char *f = __FILE_NAME__;",
            "const char *f = __DATE__ __TIME__;",
            "const char *f = __TIMESTAMP__;",
            "#if __has_include(\"a.h\")",
        ] {
            assert!(!is_closed(format!("{lean}{more}\n").as_bytes()), "{more}");
        }
        assert!(!is_closed(b"\xff"));
    }

    /// A toolchain with a compiler, a store, a project and one C file.
    struct Place {
        dir: tempfile::TempDir,
        toolchain: Toolchain,
        compile: Compile,
        file: PathBuf,
    }

    impl Place {
        fn new() -> Place {
            let dir = tempfile::tempdir().unwrap();
            let ir = dir.path().join("app/ir");
            let clang = if cfg!(windows) { "clang.exe" } else { "clang" };
            for part in ["lean/bin", "lean/include/lean", "app/ir"] {
                fs::create_dir_all(dir.path().join(part)).unwrap();
            }
            fs::write(dir.path().join("lean/bin").join(clang), "").unwrap();
            fs::write(dir.path().join("lean/include/lean/lean.h"), "").unwrap();
            fs::write(ir.join("A.c"), "#include <lean/lean.h>\n").unwrap();
            Place {
                toolchain: Toolchain {
                    version_core: "4.36.0".to_owned(),
                    githash: "0".repeat(40),
                },
                compile: Compile {
                    module: Name::parse("A"),
                    c: ir.join("A.c"),
                    args: vec!["-O3".to_owned()],
                    weak_args: Vec::new(),
                    input: None,
                },
                file: ir.join("A.c.o.export"),
                dir,
            }
        }

        fn objects(&self) -> Objects<'_> {
            Objects {
                store: Store::open(self.dir.path().join("store")).unwrap(),
                base: base(&self.dir.path().join("lean"), "x86_64", |_| None).unwrap(),
                toolchain: &self.toolchain,
                platform: "x86_64",
                threads: 2,
                files: vec![Object {
                    file: &self.file,
                    compile: &self.compile,
                    restored: AtomicBool::new(false),
                }],
                started: UNIX_EPOCH,
            }
        }

        /// The hash of the inputs, as the plan gives it.
        fn plan(&mut self) {
            let c = fs::read(&self.compile.c).unwrap();
            let input = self.objects().trace(&self.compile, &c).hash;
            self.compile.input = Some(input);
        }

        /// What Lake writes when it compiles the file.
        fn compile(&mut self, object: &str) {
            self.plan();
            let stored = self.dir.path().join("object");
            fs::write(&stored, object).unwrap();
            let c = fs::read(&self.compile.c).unwrap();
            let trace = self.objects().trace(&self.compile, &c);
            place(
                &stored,
                &self.file,
                Hash::of_bytes(object.as_bytes()),
                &trace,
            )
            .unwrap();
        }

        fn keep(&self) -> bool {
            let objects = self.objects();
            let stored = objects.store.compiled().unwrap();
            objects.keep(&objects.files[0], &stored).is_some()
        }

        fn put_back(&self) -> bool {
            let objects = self.objects();
            let stored = objects.store.compiled().unwrap();
            objects.put_back(&objects.files[0], &stored).is_some()
        }

        fn clean(&self) {
            for end in ["", ".trace", ".hash"] {
                zan_fs::remove_file(beside(&self.file, end)).unwrap();
            }
        }
    }

    #[test]
    fn a_compiled_file_comes_back_with_the_files_of_lake() {
        let mut place = Place::new();
        place.compile("object");
        let trace = fs::read(beside(&place.file, ".trace")).unwrap();
        assert!(place.keep());
        // The store has it now.
        assert!(!place.keep());
        place.clean();
        assert!(place.put_back());
        assert_eq!(fs::read(&place.file).unwrap(), b"object");
        assert_eq!(fs::read(beside(&place.file, ".trace")).unwrap(), trace);
        assert_eq!(
            fs::read_to_string(beside(&place.file, ".hash")).unwrap(),
            Hash::of_bytes(b"object").to_string()
        );
        // No other file is left.
        assert_eq!(
            fs::read_dir(place.file.parent().unwrap()).unwrap().count(),
            4
        );
    }

    #[test]
    fn other_inputs_do_not_get_the_file() {
        let mut place = Place::new();
        place.compile("object");
        assert!(place.keep());
        place.clean();
        // Lake can still write another C file.
        place.compile.input = None;
        assert!(!place.put_back());
        // Weak arguments are not in the trace of Lake.
        place.plan();
        place.compile.weak_args = vec!["-w".to_owned()];
        assert!(!place.put_back());
        place.compile.weak_args = Vec::new();
        // The C file is not the one of the plan.
        fs::write(&place.compile.c, "#include <lean/lean.h>\nint a;\n").unwrap();
        assert!(!place.put_back());
        place.plan();
        assert!(!place.put_back());
        assert!(!place.file.exists());
    }

    #[test]
    fn a_damaged_file_in_the_store_goes_away() {
        let mut place = Place::new();
        place.compile("object");
        assert!(place.keep());
        place.clean();
        let stored = place.objects().store.compiled().unwrap();
        let file = stored.into_values().next().unwrap();
        fs::write(&file.path, "damage").unwrap();
        assert!(!place.put_back());
        assert!(!place.file.exists() && !file.path.exists());
    }

    #[test]
    fn a_file_that_this_build_did_not_compile_stays_out() {
        let mut place = Place::new();
        place.compile("object");
        // The trace is of another C file.
        let c = fs::read(&place.compile.c).unwrap();
        fs::write(&place.compile.c, "int a;\n").unwrap();
        assert!(!place.keep());
        fs::write(&place.compile.c, c).unwrap();
        // The object file is not the one of the trace.
        fs::write(&place.file, "other").unwrap();
        assert!(!place.keep());
        fs::write(&place.file, "object").unwrap();
        // The file is older than the build.
        let mut objects = place.objects();
        objects.started = SystemTime::now() + std::time::Duration::from_hours(1);
        assert!(objects.keep(&objects.files[0], &HashMap::new()).is_none());
        assert!(place.keep());
    }
}
