//! Build the probe for one toolchain (spec 8.6.2).
//!
//! The probe must be a native program. `lean --run` cannot run it: the
//! interpreter stops at Lake's builtin environment extensions, for example
//! "cannot evaluate 'Lake.nameExt', its IR body is unreachable". So zan
//! compiles `Main.lean` to C with the toolchain's `lean`, then compiles and
//! links the C with the toolchain's `leanc` against the shared Lake and Lean
//! libraries of the toolchain. The program is about 100 KiB.
//!
//! The result goes to `<tools>/probe/<epoch>/<githash>/zan-probe`, next to a
//! `source.b3` file with the hash of the source. A zan with another source
//! for the same epoch builds the probe again.
//!
//! The probe does not hold the path of the toolchain. Its run path is
//! `$ORIGIN/lib` (`@loader_path/lib` on macOS), and `lib` is a symbolic link
//! in the probe directory. Before each run, zan points the link to the
//! `lib/lean` directory of the toolchain that it uses. So one probe works for
//! each copy of a toolchain with the same Lean commit, for example the copy
//! of elan and the copy of zan, and it still works when one copy is removed.
//! zan does not set `LD_LIBRARY_PATH`, because the programs that a lakefile
//! starts would get it too.
//!
//! Windows has no run path, and a symbolic link can need a privilege there.
//! The DLLs of a toolchain are in its `bin`, and zan puts that directory
//! first in the `PATH` of each probe run. So the probe has no `lib` link on
//! Windows, and one probe works for each copy of a toolchain there too.
//!
//! A lock file `<tools>/probe/<epoch>/<githash>.lock` lets one zan at a time
//! check, build and link the probe. A zan that waits for the lock waits as
//! long as the holder lives, not the 10 minutes of other locks of zan. The
//! holder builds with no time limit, and the OS frees the lock when the holder
//! stops. On a busy host the build can take longer than 10 minutes: on one
//! test host, a build that takes 7 s on a quiet machine took more than 10
//! minutes, and the second zan stopped while the first one went on.
//! `ZAN_LOCK_TIMEOUT` still sets a limit when it is set.
//!
//! For a toolchain that zan does not know, zan tries the epoch of the nearest
//! older known toolchain. If `lean -c` fails on that source, zan writes
//! `<tools>/probe/<epoch>/<githash>.failed` with the source hash, the exit
//! code and the error, so that it does not try the same build again.
//!
//! On Windows, a rule for new programs or a virus scanner can stop a build
//! or the start of a probe. zan then writes `<githash>.later` next to it, and
//! asks Lake for one hour. After that it tries the probe again.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use zan_fs::LockOptions;

use crate::Step;
use crate::epoch::Epoch;
use crate::error::{Error, tail};
use crate::toolchain::Toolchain;

/// The name of the probe program.
const PROGRAM: &str = "zan-probe";

/// The name of the file with the source hash.
const STAMP: &str = "source.b3";

/// The build step that compiles the probe source. It fails when the source
/// does not fit the toolchain's Lake.
const LEAN_C: &str = "lean -c";

/// The name of the link to the toolchain's libraries.
#[cfg(unix)]
const LIB: &str = "lib";

/// The run path of the probe. The linker gets it as it is, and the loader
/// replaces `$ORIGIN` or `@loader_path` with the probe's directory.
#[cfg(unix)]
const RPATH: &str = if cfg!(target_os = "macos") {
    "-Wl,-rpath,@loader_path/lib"
} else {
    "-Wl,-rpath,$ORIGIN/lib"
};

/// How long zan asks Lake after it could not build or start the probe on
/// Windows, before it tries again.
const TRY_AGAIN: Duration = Duration::from_hours(1);

/// The exit code of a Windows program that Ctrl+C stopped
/// (`STATUS_CONTROL_C_EXIT`, `0xC000013A`).
const CTRL_C: i32 = 0xC000_013A_u32.cast_signed();

static TEMP: AtomicU64 = AtomicU64::new(0);

/// A name for a temporary file or directory that no other process or
/// thread uses.
fn temp_name(prefix: &str) -> String {
    format!(
        "{prefix}-{}-{}",
        std::process::id(),
        TEMP.fetch_add(1, Ordering::Relaxed)
    )
}

/// The file that records a failed `lean -c` of one epoch with one toolchain.
fn failed_path(tools: &Path, epoch: &Epoch, toolchain: &Toolchain) -> PathBuf {
    probe_dir(tools, epoch, toolchain).with_extension("failed")
}

/// The `lean -c` failure of this epoch's source with this toolchain, if zan
/// recorded one. A record of another source does not count.
pub(crate) fn failed(tools: &Path, epoch: &Epoch, toolchain: &Toolchain) -> Option<Error> {
    let text = fs::read_to_string(failed_path(tools, epoch, toolchain)).ok()?;
    let mut lines = text.splitn(3, '\n');
    if lines.next()? != epoch.source_hash().to_hex().as_str() {
        return None;
    }
    // A record with `-` in place of the exit code does not count: a signal
    // stopped that `lean`. Earlier builds of this code wrote such records.
    let status = lines.next()?.parse().ok()?;
    Some(Error::Compile {
        step: LEAN_C,
        status: Some(status),
        stderr: lines.next().unwrap_or_default().to_owned(),
    })
}

/// Record that `lean -c` failed, if `error` says that the source does not
/// compile. Other errors can pass, for example a full disk, so zan does not
/// record them.
pub(crate) fn remember_failure(
    tools: &Path,
    epoch: &Epoch,
    toolchain: &Toolchain,
    error: &Error,
) -> Result<(), Error> {
    let Some((status, stderr)) = source_failure(error) else {
        return Ok(());
    };
    let text = format!("{}\n{status}\n{stderr}", epoch.source_hash().to_hex());
    zan_fs::write_atomic(&failed_path(tools, epoch, toolchain), text.as_bytes())?;
    Ok(())
}

/// The exit code and the error text of a `lean -c` that failed on the
/// source. A `lean` that a signal stopped has no exit code, and 137 and 143
/// are the codes that a shell gives for `SIGKILL` and `SIGTERM`. Then the OOM
/// killer or a user stopped `lean`, for example on a full host, and the same
/// source can compile at the next try.
fn source_failure(error: &Error) -> Option<(i32, &str)> {
    match error {
        Error::Compile {
            step: LEAN_C,
            status: Some(status),
            stderr,
        } if !matches!(*status, 137 | 143) => Some((*status, stderr.as_str())),
        _ => None,
    }
}

/// The file that says that zan could not build or start the probe a short
/// time ago.
fn later_path(tools: &Path, epoch: &Epoch, toolchain: &Toolchain) -> PathBuf {
    probe_dir(tools, epoch, toolchain).with_extension("later")
}

/// Why zan could not build or start the probe, if that was less than one
/// hour ago. A record of another source does not count, and a record from the
/// future does not count, because the clock changed.
pub(crate) fn failed_recently(tools: &Path, epoch: &Epoch, toolchain: &Toolchain) -> Option<Error> {
    let path = later_path(tools, epoch, toolchain);
    let text = fs::read_to_string(&path).ok()?;
    let age = fs::metadata(&path).ok()?.modified().ok()?.elapsed().ok()?;
    let (source, why) = text.split_once('\n')?;
    (age < TRY_AGAIN && source == epoch.source_hash().to_hex().as_str()).then(|| Error::Later {
        why: why.to_owned(),
    })
}

/// Record that zan could not build or start the probe. If zan cannot write
/// the record, the next load tries the probe again, which is only slower.
pub(crate) fn remember_for_later(
    tools: &Path,
    epoch: &Epoch,
    toolchain: &Toolchain,
    error: &Error,
) {
    let passes = match error {
        // Another zan builds the probe, or the store is not ours.
        Error::Lock(_) | Error::Later { .. } => true,
        Error::Compile { status, .. } => matches!(status, None | Some(CTRL_C)),
        _ => false,
    };
    if !passes {
        let text = format!("{}\n{error}", epoch.source_hash().to_hex());
        let _ = zan_fs::write_atomic(&later_path(tools, epoch, toolchain), text.as_bytes());
    }
}

/// The directory of the probe for one epoch and one toolchain.
pub(crate) fn probe_dir(tools: &Path, epoch: &Epoch, toolchain: &Toolchain) -> PathBuf {
    tools
        .join("probe")
        .join(epoch.number.to_string())
        .join(toolchain.githash())
}

/// The file name of the probe program: `zan-probe.exe` on Windows.
fn program_name() -> String {
    format!("{PROGRAM}{}", std::env::consts::EXE_SUFFIX)
}

/// The probe program, if it was built from this source.
pub(crate) fn built(tools: &Path, epoch: &Epoch, toolchain: &Toolchain) -> Option<PathBuf> {
    let dir = probe_dir(tools, epoch, toolchain);
    let stamp = fs::read_to_string(dir.join(STAMP)).ok()?;
    let program = dir.join(program_name());
    (stamp.trim() == epoch.source_hash().to_hex().as_str() && program.is_file()).then_some(program)
}

/// Build the probe if it is not there, and link it to this toolchain's
/// libraries.
pub(crate) fn ensure(
    tools: &Path,
    epoch: &Epoch,
    toolchain: &Toolchain,
    progress: &mut dyn FnMut(Step<'_>),
) -> Result<PathBuf, Error> {
    let dir = probe_dir(tools, epoch, toolchain);
    let parent = dir.parent().unwrap_or(tools);
    fs::create_dir_all(parent).map_err(Error::io("create", parent))?;
    let lock_path = parent.join(format!("{}.lock", toolchain.githash()));
    let wait = lock_wait(std::env::var_os(zan_fs::TIMEOUT_VAR).as_deref());
    let lib =
        std::path::absolute(toolchain.lib_dir()).map_err(Error::io("find", toolchain.lib_dir()))?;
    let _lock = match LockOptions::exclusive()
        .timeout(wait)
        .lock(&lock_path, |holder| progress(Step::Wait { holder }))
    {
        Ok(lock) => lock,
        Err(e) => {
            // The store can be read-only or of another user. A probe that is
            // ready needs no lock: a builder renames a complete directory or
            // link into place, and removes only a probe of another source.
            return built(tools, epoch, toolchain)
                .filter(|_| e.is_not_writable() && links_to(&dir, &lib))
                .ok_or(Error::Lock(e));
        }
    };

    if built(tools, epoch, toolchain).is_none() {
        progress(Step::Build {
            githash: toolchain.githash(),
        });
        build(&dir, epoch, toolchain)?;
    }
    link_lib(&dir, &lib)?;
    built(tools, epoch, toolchain).ok_or_else(|| Error::Toolchain {
        dir: toolchain.dir().to_owned(),
        message: format!(
            "the probe is missing from {} after its build",
            dir.display()
        ),
    })
}

/// The time to wait for the build lock: the value of `ZAN_LOCK_TIMEOUT`, or
/// no limit if it is not set or not valid.
fn lock_wait(var: Option<&OsStr>) -> Option<Duration> {
    var.and_then(zan_fs::parse_timeout)
}

/// Build the probe in a staging directory, then move it to `dir`. The
/// caller holds the lock.
fn build(dir: &Path, epoch: &Epoch, toolchain: &Toolchain) -> Result<(), Error> {
    let parent = dir.parent().unwrap_or(dir);
    let staging = parent.join(temp_name(".staging"));
    let result = build_in(&staging, epoch, toolchain).and_then(|()| {
        // A probe from another source is in the way of the rename.
        if dir.exists() {
            zan_fs::remove_dir_all(dir).map_err(Error::io("remove", dir))?;
        }
        zan_fs::rename(&staging, dir).map_err(Error::io("rename", &staging))
    });
    if staging.exists() {
        // The staging directory is only left after a failure. A failed
        // removal leaves garbage, not a wrong probe.
        zan_fs::clean_dir(&staging);
    }
    result
}

/// Whether the link `<dir>/lib` points to `lib`.
#[cfg(unix)]
fn links_to(dir: &Path, lib: &Path) -> bool {
    fs::read_link(dir.join(LIB)).is_ok_and(|target| target == lib)
}

/// Point the link `<dir>/lib` to `lib`, if it points somewhere else or
/// nowhere. A new link replaces the old one in one rename, so a probe that
/// starts at the same time sees the old link or the new one.
#[cfg(unix)]
fn link_lib(dir: &Path, lib: &Path) -> Result<(), Error> {
    if links_to(dir, lib) {
        return Ok(());
    }
    let link = dir.join(LIB);
    let temp = dir.join(temp_name(".lib"));
    std::os::unix::fs::symlink(lib, &temp).map_err(Error::io("link", &temp))?;
    zan_fs::rename(&temp, &link).map_err(|e| {
        zan_fs::clean_file(&temp);
        Error::io("rename", &temp)(e)
    })
}

/// The probe has no link on Windows, so it is always right.
#[cfg(not(unix))]
fn links_to(_dir: &Path, _lib: &Path) -> bool {
    true
}

#[cfg(not(unix))]
#[allow(clippy::unnecessary_wraps, reason = "it can fail on Unix")]
fn link_lib(_dir: &Path, _lib: &Path) -> Result<(), Error> {
    Ok(())
}

fn build_in(staging: &Path, epoch: &Epoch, toolchain: &Toolchain) -> Result<(), Error> {
    fs::create_dir_all(staging).map_err(Error::io("create", staging))?;
    let main = staging.join("Main.lean");
    fs::write(&main, epoch.source).map_err(Error::io("write", &main))?;

    let shared = shared_args(toolchain)?;

    step(
        LEAN_C,
        Command::new(toolchain.bin("lean"))
            .current_dir(staging)
            .args(["-c", "Main.c", "Main.lean"]),
    )?;
    step(
        "leanc -c",
        Command::new(toolchain.bin("leanc"))
            .current_dir(staging)
            // The probe spends nearly all its time in Lake's library, so
            // `-O3` makes it no faster. `-O0` makes the build about 1.5 s
            // shorter.
            .args(["-c", "-o", "Main.o", "Main.c", "-O0", "-DNDEBUG"]),
    )?;
    step(
        "leanc -o",
        Command::new(toolchain.bin("leanc"))
            .current_dir(staging)
            .args(["-o", &program_name(), "Main.o"])
            .args(&shared),
    )?;

    for tmp in ["Main.lean", "Main.c", "Main.o"] {
        zan_fs::clean_file(staging.join(tmp));
    }
    let stamp = staging.join(STAMP);
    fs::write(&stamp, epoch.source_hash().to_hex().as_bytes()).map_err(Error::io("write", &stamp))
}

/// Run one build step and keep its standard error on failure.
fn step(name: &'static str, cmd: &mut Command) -> Result<(), Error> {
    // A `LEAN_PATH` from the caller's shell must not change the build.
    cmd.env_remove("LEAN_PATH");
    let program = PathBuf::from(cmd.get_program());
    let out = cmd.output().map_err(Error::io("run", program))?;
    if out.status.success() {
        return Ok(());
    }
    let mut stderr = out.stderr;
    stderr.extend_from_slice(&out.stdout);
    Err(Error::Compile {
        step: name,
        status: out.status.code(),
        stderr: tail(&stderr),
    })
}

/// The arguments of `leanc` that link the probe against the shared Lake and
/// Lean libraries of the toolchain.
#[cfg(unix)]
fn shared_args(toolchain: &Toolchain) -> Result<Vec<OsString>, Error> {
    let lib = toolchain.lib_dir();
    let libs = shared_libs(&lib)?;
    let mut l = OsString::from("-L");
    l.push(&lib);
    let mut args = vec![l];
    args.extend(libs.iter().map(|name| OsString::from(format!("-l{name}"))));
    args.push(RPATH.into());
    Ok(args)
}

/// The arguments of `leanc` that link the probe against the shared Lake and
/// Lean libraries of the toolchain. `-leanshared` selects the flags that
/// Lake uses for a program with `supportInterpreter`. Without it, `leanc`
/// adds the static libraries of Lean, and data of Lean could then come from
/// them and not from the DLLs, so the probe would have it twice.
#[cfg(not(unix))]
#[allow(clippy::unnecessary_wraps, reason = "it can fail on Unix")]
fn shared_args(_toolchain: &Toolchain) -> Result<Vec<OsString>, Error> {
    Ok(vec!["-leanshared".into()])
}

/// The shared libraries that the probe links, in the order that the
/// toolchain's own `lake` program needs them: `Lake_shared`, `Init_shared`,
/// then `leanshared_N` from the highest `N` down, then `leanshared`.
#[cfg(unix)]
fn shared_libs(lib: &Path) -> Result<Vec<String>, Error> {
    let entries = fs::read_dir(lib).map_err(Error::io("read", lib))?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(Error::io("read", lib))?;
        if let Some(name) = entry.file_name().to_str().and_then(lib_name) {
            names.push(name.to_owned());
        }
    }
    order(&names).ok_or_else(|| Error::Toolchain {
        dir: lib.to_owned(),
        message: "it has no `libLake_shared`, `libInit_shared` or `libleanshared`".to_owned(),
    })
}

/// `libLake_shared.so` gives `Lake_shared`.
#[cfg(unix)]
fn lib_name(file: &str) -> Option<&str> {
    let stem = file
        .strip_suffix(".so")
        .or_else(|| file.strip_suffix(".dylib"))?;
    stem.strip_prefix("lib")
}

#[cfg(unix)]
fn order(names: &[String]) -> Option<Vec<String>> {
    let has = |n: &str| names.iter().any(|x| x == n);
    if !has("Lake_shared") || !has("Init_shared") || !has("leanshared") {
        return None;
    }
    let mut numbered: Vec<(u32, String)> = names
        .iter()
        .filter_map(|n| {
            let k = n.strip_prefix("leanshared_")?.parse().ok()?;
            Some((k, n.clone()))
        })
        .collect();
    numbered.sort_by_key(|(k, _)| std::cmp::Reverse(*k));
    let mut out = vec!["Lake_shared".to_owned(), "Init_shared".to_owned()];
    out.extend(numbered.into_iter().map(|(_, n)| n));
    out.push("leanshared".to_owned());
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_failure_of_the_source_is_recorded() {
        let compile = |step, status| Error::Compile {
            step,
            status,
            stderr: "Main.lean:31:10: error: Function expected".to_owned(),
        };
        assert_eq!(
            source_failure(&compile(LEAN_C, Some(1))),
            Some((1, "Main.lean:31:10: error: Function expected"))
        );
        // A signal stopped `lean`, or a shell killed it.
        assert_eq!(source_failure(&compile(LEAN_C, None)), None);
        assert_eq!(source_failure(&compile(LEAN_C, Some(137))), None);
        assert_eq!(source_failure(&compile(LEAN_C, Some(143))), None);
        // A failure after `lean -c` is not a failure of the source.
        assert_eq!(source_failure(&compile("leanc -o", Some(1))), None);
    }

    #[test]
    fn a_failure_is_remembered_for_an_hour() {
        let dir = tempfile::tempdir().unwrap();
        let tools = dir.path();
        let toolchain = Toolchain::with_githash("/toolchain", "0");
        let epoch = &crate::EPOCHS[0];
        let path = later_path(tools, epoch, &toolchain);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let why = || failed_recently(tools, epoch, &toolchain).map(|e| e.to_string());
        let failed = |status| Error::Compile {
            step: "leanc -o",
            status,
            stderr: String::new(),
        };

        // A build that the user stopped can work at the next try.
        for status in [None, Some(CTRL_C)] {
            remember_for_later(tools, epoch, &toolchain, &failed(status));
            assert_eq!(why(), None);
        }
        remember_for_later(tools, epoch, &toolchain, &failed(Some(5)));
        assert_eq!(
            why().as_deref(),
            Some(
                "zan tries its lakefile probe again later. The last try failed: the build of the lakefile probe failed: `leanc -o` exited with code 5"
            )
        );

        let set_age = |time| {
            let file = fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(time).unwrap();
        };
        let now = std::time::SystemTime::now();
        set_age(now - TRY_AGAIN);
        assert_eq!(why(), None);
        set_age(now + TRY_AGAIN);
        assert_eq!(why(), None);
        set_age(now);
        assert!(why().is_some());
        fs::write(&path, "another source\nwhy").unwrap();
        assert_eq!(why(), None);
    }

    #[test]
    fn the_build_lock_waits_as_long_as_the_holder_lives() {
        assert_eq!(lock_wait(None), None);
        assert_eq!(lock_wait(Some(OsStr::new("soon"))), None);
        assert_eq!(
            lock_wait(Some(OsStr::new("90"))),
            Some(Duration::from_secs(90))
        );
        assert_eq!(lock_wait(Some(OsStr::new("0"))), Some(Duration::ZERO));
    }

    #[cfg(unix)]
    #[test]
    fn orders_the_shared_libraries_as_lake_does() {
        let files = [
            "libleanshared.so",
            "libleanshared_1.so",
            "libInit_shared.so",
            "libleanshared_3.so",
            "libLake_shared.so",
            "libleanshared_2.so",
            "libleanrt.a",
            "Init.olean",
        ];
        let names: Vec<String> = files
            .iter()
            .filter_map(|f| lib_name(f))
            .map(str::to_owned)
            .collect();
        assert_eq!(
            order(&names).unwrap(),
            [
                "Lake_shared",
                "Init_shared",
                "leanshared_3",
                "leanshared_2",
                "leanshared_1",
                "leanshared"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn macos_libraries_are_dylibs() {
        assert_eq!(lib_name("libLake_shared.dylib"), Some("Lake_shared"));
        assert_eq!(lib_name("Lake.olean"), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_toolchain_without_lake_has_no_probe() {
        assert_eq!(order(&["leanshared".to_owned()]), None);
    }

    #[cfg(unix)]
    #[test]
    fn the_run_path_is_relative_to_the_probe() {
        assert!(RPATH.ends_with("/lib"));
        assert!(!RPATH.contains(",/"));
    }

    #[cfg(unix)]
    #[test]
    fn a_ready_probe_in_a_store_of_another_user_needs_no_lock() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let tools = root.path().join("tools");
        let known = crate::epoch::KNOWN.last().unwrap();
        let epoch = crate::epoch::get(known.epoch).unwrap();
        let toolchain = Toolchain::with_githash(root.path().join("lean"), known.githash);
        let dir = probe_dir(&tools, epoch, &toolchain);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(PROGRAM), b"").unwrap();
        link_lib(&dir, &toolchain.lib_dir()).unwrap();
        let lock = dir.with_extension("lock");
        fs::write(&lock, b"").unwrap();
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o444)).unwrap();
        if fs::OpenOptions::new().write(true).open(&lock).is_ok() {
            // Root can write each file.
            return;
        }

        // The probe has no stamp, so it can be of another source.
        let error = ensure(&tools, epoch, &toolchain, &mut |_| {}).unwrap_err();
        assert!(matches!(error, Error::Lock(_)), "{error:?}");
        fs::write(dir.join(STAMP), epoch.source_hash().to_hex().as_str()).unwrap();
        let program = ensure(&tools, epoch, &toolchain, &mut |_| {}).unwrap();
        assert_eq!(program, dir.join(PROGRAM));
        // The link must point to the toolchain in use.
        let moved = Toolchain::with_githash(root.path().join("moved"), known.githash);
        ensure(&tools, epoch, &moved, &mut |_| {}).unwrap_err();
    }

    #[cfg(unix)]
    #[test]
    fn the_lib_link_follows_the_toolchain() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("probe");
        let first = root.path().join("first");
        let second = root.path().join("second");
        for d in [&dir, &first, &second] {
            fs::create_dir_all(d).unwrap();
        }
        let link = dir.join(LIB);

        link_lib(&dir, &first).unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), first);
        link_lib(&dir, &first).unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), first);

        // The first copy of the toolchain is gone. The link now points to
        // the copy in use.
        fs::remove_dir(&first).unwrap();
        link_lib(&dir, &second).unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), second);

        let mut names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, [LIB]);
    }
}
