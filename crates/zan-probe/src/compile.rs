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
//! A lock file `<tools>/probe/<epoch>/<githash>.lock` lets one zan at a time
//! check, build and link the probe.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use zan_fs::LockOptions;

use crate::Step;
use crate::epoch::Epoch;
use crate::error::{Error, tail};
use crate::toolchain::Toolchain;

/// The name of the probe program.
const PROGRAM: &str = "zan-probe";

/// The name of the file with the source hash.
const STAMP: &str = "source.b3";

/// The name of the link to the toolchain's libraries.
const LIB: &str = "lib";

/// The run path of the probe. The linker gets it as it is, and the loader
/// replaces `$ORIGIN` or `@loader_path` with the probe's directory.
const RPATH: &str = if cfg!(target_os = "macos") {
    "-Wl,-rpath,@loader_path/lib"
} else {
    "-Wl,-rpath,$ORIGIN/lib"
};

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

/// The directory of the probe for one epoch and one toolchain.
pub(crate) fn probe_dir(tools: &Path, epoch: &Epoch, toolchain: &Toolchain) -> PathBuf {
    tools
        .join("probe")
        .join(epoch.number.to_string())
        .join(toolchain.githash())
}

/// The probe program, if it was built from this source.
pub(crate) fn built(tools: &Path, epoch: &Epoch, toolchain: &Toolchain) -> Option<PathBuf> {
    let dir = probe_dir(tools, epoch, toolchain);
    let stamp = fs::read_to_string(dir.join(STAMP)).ok()?;
    let program = dir.join(format!("{PROGRAM}{}", std::env::consts::EXE_SUFFIX));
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
    if cfg!(windows) {
        return Err(Error::Unsupported {
            os: std::env::consts::OS,
        });
    }
    let dir = probe_dir(tools, epoch, toolchain);
    let parent = dir.parent().unwrap_or(tools);
    fs::create_dir_all(parent).map_err(Error::io("create", parent))?;
    let lock_path = parent.join(format!("{}.lock", toolchain.githash()));
    let _lock = LockOptions::exclusive()
        .lock(&lock_path, |holder| progress(Step::Wait { holder }))
        .map_err(Error::Lock)?;

    if built(tools, epoch, toolchain).is_none() {
        progress(Step::Build {
            githash: toolchain.githash(),
        });
        build(&dir, epoch, toolchain)?;
    }
    let lib =
        std::path::absolute(toolchain.lib_dir()).map_err(Error::io("find", toolchain.lib_dir()))?;
    link_lib(&dir, &lib)?;
    built(tools, epoch, toolchain).ok_or_else(|| Error::Toolchain {
        dir: toolchain.dir().to_owned(),
        message: format!(
            "the probe is missing from {} after its build",
            dir.display()
        ),
    })
}

/// Build the probe in a staging directory, then move it to `dir`. The
/// caller holds the lock.
fn build(dir: &Path, epoch: &Epoch, toolchain: &Toolchain) -> Result<(), Error> {
    let parent = dir.parent().unwrap_or(dir);
    let staging = parent.join(temp_name(".staging"));
    let result = build_in(&staging, epoch, toolchain).and_then(|()| {
        // A probe from another source is in the way of the rename.
        if dir.exists() {
            fs::remove_dir_all(dir).map_err(Error::io("remove", dir))?;
        }
        fs::rename(&staging, dir).map_err(Error::io("rename", &staging))
    });
    if staging.exists() {
        // The staging directory is only left after a failure. A failed
        // removal leaves garbage, not a wrong probe.
        let _ = fs::remove_dir_all(&staging);
    }
    result
}

/// Point the link `<dir>/lib` to `lib`, if it points somewhere else or
/// nowhere. A new link replaces the old one in one rename, so a probe that
/// starts at the same time sees the old link or the new one.
fn link_lib(dir: &Path, lib: &Path) -> Result<(), Error> {
    let link = dir.join(LIB);
    if fs::read_link(&link).is_ok_and(|target| target == lib) {
        return Ok(());
    }
    let temp = dir.join(temp_name(".lib"));
    symlink_dir(lib, &temp).map_err(Error::io("link", &temp))?;
    fs::rename(&temp, &link).map_err(|e| {
        let _ = fs::remove_file(&temp);
        Error::io("rename", &temp)(e)
    })
}

#[cfg(unix)]
fn symlink_dir(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn symlink_dir(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(target, link)
}

fn build_in(staging: &Path, epoch: &Epoch, toolchain: &Toolchain) -> Result<(), Error> {
    fs::create_dir_all(staging).map_err(Error::io("create", staging))?;
    let main = staging.join("Main.lean");
    fs::write(&main, epoch.source).map_err(Error::io("write", &main))?;

    let lib = toolchain.lib_dir();
    let libs = shared_libs(&lib)?;

    step(
        "lean -c",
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
    let mut link_args: Vec<OsString> = vec!["-o".into(), PROGRAM.into(), "Main.o".into()];
    let mut l = OsString::from("-L");
    l.push(&lib);
    link_args.push(l);
    link_args.extend(libs.iter().map(|name| OsString::from(format!("-l{name}"))));
    link_args.push(RPATH.into());
    step(
        "leanc -o",
        Command::new(toolchain.bin("leanc"))
            .current_dir(staging)
            .args(&link_args),
    )?;

    for tmp in ["Main.lean", "Main.c", "Main.o"] {
        let _ = fs::remove_file(staging.join(tmp));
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

/// The shared libraries that the probe links, in the order that the
/// toolchain's own `lake` program needs them: `Lake_shared`, `Init_shared`,
/// then `leanshared_N` from the highest `N` down, then `leanshared`.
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
fn lib_name(file: &str) -> Option<&str> {
    let stem = file
        .strip_suffix(".so")
        .or_else(|| file.strip_suffix(".dylib"))?;
    stem.strip_prefix("lib")
}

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

    #[test]
    fn macos_libraries_are_dylibs() {
        assert_eq!(lib_name("libLake_shared.dylib"), Some("Lake_shared"));
        assert_eq!(lib_name("Lake.olean"), None);
    }

    #[test]
    fn a_toolchain_without_lake_has_no_probe() {
        assert_eq!(order(&["leanshared".to_owned()]), None);
    }

    #[test]
    fn the_run_path_is_relative_to_the_probe() {
        assert!(RPATH.ends_with("/lib"));
        assert!(!RPATH.contains(",/"));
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
