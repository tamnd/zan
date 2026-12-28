//! The executables of `zan build --engine native`.
//!
//! The engine first builds the modules. Then zan plans the targets again,
//! because only now all `.c` files are there, and gives the object files
//! and the executables of this plan to [`zan_build::build_native`]. The
//! object files can come from the store (see [`crate::objects`]).
//!
//! Lake runs the `clang` of the toolchain with flags that are part of the
//! program `leanc`. zan asks `leanc` for them, so it does not need a list
//! for each toolchain and platform.

use std::collections::HashSet;
use std::env::consts::EXE_SUFFIX;
use std::ffi::OsString;
use std::path::Path;
use std::process::Command;

use zan_build::{Compiler, ExecutableFile, NativeConfig, NativeSummary, ObjectFile};
use zan_cli::args::{BuildArgs, GlobalArgs};
use zan_imports::Name;
use zan_plan::Plan;
use zan_trace::Link;

use crate::Output;
use crate::engine::{check_plan, moved, package_dirs, text};
use crate::gate::Planned;
use crate::objects::Objects;

/// Fail if the engine cannot make the object files and the links of `plan`
/// in the environment `env` of Lake.
pub(crate) fn check(
    plan: &Plan,
    ws: &zan_trace::Workspace,
    env: &[(OsString, OsString)],
) -> Result<(), String> {
    if plan.links.is_empty() && plan.objects.is_empty() {
        return Ok(());
    }
    // With these, Lake takes another compiler, or other flags.
    for name in ["LEAN_CC", "LEAN_SYSROOT"] {
        if env.iter().any(|(k, _)| zan_build::same_variable(k, name)) {
            return Err(format!("{name} is set"));
        }
    }
    let restored = |file: &zan_plan::File| file.make == zan_plan::Make::Restores;
    if let Some(file) = plan.objects.iter().chain(&plan.links).find(|f| restored(f)) {
        return Err(format!("{} comes from a cache", file.target));
    }
    if let Some(file) = plan.objects.iter().find(|f| f.compile.is_none()) {
        return Err(not_compiled(file));
    }
    for file in &plan.links {
        executable(file, ws)?;
    }
    Ok(())
}

fn not_compiled(file: &zan_plan::File) -> String {
    format!("zan does not know how Lake compiles {}", file.target)
}

/// The settings of an executable of a plan. The path of its file is the one
/// of the plan.
fn executable(file: &zan_plan::File, ws: &zan_trace::Workspace) -> Result<ExecutableFile, String> {
    let Some(Link::Exe(p, e)) = file.link else {
        return Err(format!("{} is a static library", file.target));
    };
    let exe = &ws.packages[p].exes[e];
    let known = |args: &Result<Vec<String>, String>| {
        args.clone()
            .map_err(|why| format!("{}: {why}", file.target))
    };
    Ok(ExecutableFile {
        name: exe.lib.name.clone(),
        root: exe.root.clone(),
        file: text(&file.file)?,
        objects: file.objects.clone(),
        interpreter: exe.link.interpreter,
        args: known(&exe.link.args)?,
        weak_args: known(&exe.link.weak_args)?,
    })
}

/// Compile and link the executables of `args` after the engine built the
/// modules with `config`. `complete` says that no module failed. Else the
/// executables that need the module are not linked, and the others are, as
/// Lake does. An error says why Lake must do it.
pub(crate) fn build(
    planned: &mut Planned,
    config: &zan_build::Config,
    (args, complete): (&BuildArgs, bool),
    (global, out): (&GlobalArgs, &Output),
    on_event: &(dyn Fn(&zan_build::Event<'_>) + Sync),
) -> Result<NativeSummary, String> {
    let next = planned.project.plan(&args.targets, global);
    let (plan, reports) = next.map_err(|e| e.to_string())?;
    check_plan(&plan)?;
    if complete && plan.builds.len() + plan.may_build.len() > 0 {
        return Err("a source file changed during the build".to_owned());
    }
    check(&plan, &planned.project.loaded.workspace, &config.env)?;
    // `Objects` reads the plan from `planned`. The caller still needs the
    // first plan: it says why each module was built.
    let first = (
        std::mem::replace(&mut planned.plan, plan),
        std::mem::replace(&mut planned.reports, reports),
    );
    let ran = make(planned, config, (global, out), on_event);
    (planned.plan, planned.reports) = first;
    ran
}

/// Make the object files and the executables of the plan in `planned`.
fn make(
    planned: &Planned,
    config: &zan_build::Config,
    (global, out): (&GlobalArgs, &Output),
    on_event: &(dyn Fn(&zan_build::Event<'_>) + Sync),
) -> Result<NativeSummary, String> {
    let Planned { project, plan, .. } = planned;
    let ws = &project.loaded.workspace;
    let platform = config
        .platform_target
        .as_deref()
        .ok_or("zan does not know the platform of the toolchain")?;
    let dirs = package_dirs(project)?;
    let at = |file: &zan_plan::File, path: &Path| {
        let p = ws.packages.iter().position(|p| p.name == file.package);
        let (joined, dir) = p
            .and_then(|p| dirs.get(p))
            .ok_or_else(|| format!("zan cannot find the package {}", file.package))?;
        text(&moved(path, (joined, dir)))
    };
    let failed = plan.builds.iter().chain(&plan.may_build);
    let failed: HashSet<&Name> = failed.map(|entry| &entry.module).collect();
    let mut objects = Vec::with_capacity(plan.objects.len());
    for file in &plan.objects {
        let compile = file.compile.as_ref().ok_or_else(|| not_compiled(file))?;
        objects.push(ObjectFile {
            module: compile.module.clone(),
            file: at(file, &file.file)?,
            c: at(file, &compile.c)?,
            args: compile.args.clone(),
            weak_args: compile.weak_args.clone(),
            built: !failed.contains(&compile.module),
        });
    }
    let mut executables = Vec::with_capacity(plan.links.len());
    for file in &plan.links {
        executables.push(ExecutableFile {
            file: at(file, &file.file)?,
            ..executable(file, ws)?
        });
    }
    let native = NativeConfig {
        profile: config.profile,
        toolchain: &config.toolchain,
        platform,
        objects,
        executables,
        env: config.env.clone(),
        cwd: config.cwd.clone(),
        jobs: config.jobs,
        memory: config.memory,
        fail_fast: config.fail_fast,
    };
    let stored = Objects::restore(planned, global, out);
    let compiler = || compiler(&config.lean, &config.env);
    let ran = zan_build::build_native(&native, &compiler, on_event);
    if let Some(stored) = stored {
        stored.save(global, out);
    }
    ran
}

/// The compiler of the toolchain of `lean`, with the flags of Lake.
fn compiler(lean: &Path, env: &[(OsString, OsString)]) -> Result<Compiler, String> {
    let bin = lean.parent().unwrap_or(Path::new(""));
    let root = text(bin.parent().unwrap_or(Path::new("")))?;
    let leanc = bin.join(format!("leanc{EXE_SUFFIX}"));
    let run = |args: &[&str]| {
        let mut command = Command::new(&leanc);
        command.args(args).env_clear();
        command.envs(env.iter().map(|(k, v)| (k, v)));
        let ended = command
            .output()
            .map_err(|e| format!("cannot run {}: {e}", leanc.display()))?;
        if ended.status.success() {
            Ok(ended)
        } else {
            let status = ended.status;
            Err(format!("{} ended with {status}", leanc.display()))
        }
    };
    let read = |first: &[&str]| {
        let flags = run(&[first, &["--print-ldflags"]].concat())?.stdout;
        let line = run(&[first, &["-v", "--version"]].concat())?.stderr;
        let texts = [flags, line].map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
        parse(&root, cfg!(windows), &texts[0], &texts[1])
            .ok_or_else(|| format!("zan cannot read the flags of {}", leanc.display()))
    };
    let mut compiler = read(&[])?;
    if cfg!(windows) {
        compiler.shared_link_flags = read(&["-leanshared"])?.link_flags;
    }
    Ok(compiler)
}

/// The flag that `leanc` and Lake give to `clang` besides the ones of the
/// toolchain.
const NO_WARNING: &str = "-Wno-unused-command-line-argument";

/// Read the compiler of the toolchain at `root` from two outputs of `leanc`
/// (`src/Leanc.lean` and `src/Lean/Compiler/FFI.lean`).
///
/// `flags` is the output of `--print-ldflags`: `getCFlags` and
/// `getLinkerFlags`. `ran` has the line of `-v --version`: the compiler,
/// `getCFlags`, `getInternalCFlags`, the two arguments,
/// `getInternalLinkerFlags`, `getLinkerFlags` and [`NO_WARNING`]. `None` if
/// the outputs are not like this.
///
/// On Windows `leanc` also has the arguments that link the manifest after
/// `getLinkerFlags`, and it writes the path of `clang.exe` with `/`.
fn parse(root: &str, windows: bool, flags: &str, ran: &str) -> Option<Compiler> {
    let (sep, exe, manifest) = if windows {
        ("\\", ".exe", zan_trace::exe_only_link_args(true, false))
    } else {
        ("/", "", [].as_slice())
    };
    let leanc_clang = format!("{root}/bin/clang{exe}");
    let clang = [root, "bin", &format!("clang{exe}")].join(sep);
    let include_dir = [root, "include"].join(sep);
    let lib_dir = [root, "lib", "lean"].join(sep);
    let words = |text: &str| -> Vec<String> {
        let words = text.split(' ').map(str::trim);
        words.filter(|w| !w.is_empty()).map(str::to_owned).collect()
    };
    let flags = words(flags);
    let flags = without_end(&flags, manifest)?;
    let at = flags
        .windows(2)
        .position(|pair| pair[0] == "-L" && pair[1] == lib_dir)?;
    let (c, link) = flags.split_at(at);
    let ran = ran
        .lines()
        .find_map(|line| line.strip_prefix(&leanc_clang)?.strip_prefix(' '))?;
    let ran = words(ran);
    let ran = ran
        .strip_prefix(c)?
        .strip_suffix(&[NO_WARNING.to_owned()])?;
    let ran = without_end(ran, manifest)?.strip_suffix(link)?;
    let at = ran
        .windows(2)
        .position(|pair| pair[0] == "-v" && pair[1] == "--version")?;
    let c = c.strip_prefix(&["-I".to_owned(), include_dir.clone()])?;
    let mut c_flags = c.to_vec();
    c_flags.push(NO_WARNING.to_owned());
    c_flags.extend_from_slice(&ran[..at]);
    let mut link_flags = ran[at + 2..].to_vec();
    link_flags.extend_from_slice(&link[2..]);
    Some(Compiler {
        clang,
        include_dir,
        c_flags,
        lib_dir,
        link_flags,
        shared_link_flags: Vec::new(),
    })
}

/// `words` without the words `end` at its end. `None` if they are not there.
fn without_end<'a>(words: &'a [String], end: &[&str]) -> Option<&'a [String]> {
    let (words, last) = words.split_at_checked(words.len().checked_sub(end.len())?)?;
    (last == end).then_some(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FLAGS: &str = "-I /t/include -fPIC -fvisibility=hidden -L /t/lib/lean \
                         -Wl,--start-group -lleancpp -lLean -Wl,--end-group\n";
    const RAN: &str = "/t/bin/clang -I /t/include -fPIC -fvisibility=hidden --sysroot /t -nostdinc \
                       -v --version -L /t/lib/glibc -fuse-ld=lld -L /t/lib/lean \
                       -Wl,--start-group -lleancpp -lLean -Wl,--end-group \
                       -Wno-unused-command-line-argument\nclang version 19.1.2\n";

    #[test]
    fn the_flags_of_leanc_become_those_of_lake() {
        let compiler = parse("/t", false, FLAGS, RAN).unwrap();
        assert_eq!(compiler.clang, "/t/bin/clang");
        assert_eq!(
            compiler.c_flags.join(" "),
            "-fPIC -fvisibility=hidden -Wno-unused-command-line-argument --sysroot /t -nostdinc"
        );
        assert_eq!(
            compiler.link_flags.join(" "),
            "-L /t/lib/glibc -fuse-ld=lld -Wl,--start-group -lleancpp -lLean -Wl,--end-group"
        );
        assert_eq!(compiler.include_dir, "/t/include");
        assert_eq!(compiler.lib_dir, "/t/lib/lean");
    }

    #[test]
    fn another_output_of_leanc_gives_no_compiler() {
        assert_eq!(parse("/other", false, FLAGS, RAN), None);
        assert_eq!(parse("/t", false, "", RAN), None);
        let another = RAN.replace("/t/bin/clang", "/usr/bin/cc");
        assert_eq!(parse("/t", false, FLAGS, &another), None);
        let more = RAN.replace("-lLean", "-lLean -lm");
        assert_eq!(parse("/t", false, FLAGS, &more), None);
        // Only on Windows does `leanc` link a manifest.
        assert_eq!(parse("/t", true, FLAGS, RAN), None);
    }

    #[test]
    fn the_flags_of_leanc_on_windows_have_the_manifest() {
        let flags = r"-I c:\t\include -DX -L c:\t\lib\lean -lLean -Wl,--whole-archive -lleanmanifest -Wl,--no-whole-archive";
        let ran = r"c:\t/bin/clang.exe -I c:\t\include -DX --sysroot c:\t -isystem c:\t/include/clang -v --version -L c:\t/lib -L c:\t\lib\lean -lLean -Wl,--whole-archive -lleanmanifest -Wl,--no-whole-archive -Wno-unused-command-line-argument";
        let compiler = parse(
            r"c:\t",
            true,
            &format!("{flags}\r\n"),
            &format!("{ran}\r\n"),
        )
        .unwrap();
        assert_eq!(compiler.clang, r"c:\t\bin\clang.exe");
        assert_eq!(compiler.include_dir, r"c:\t\include");
        assert_eq!(compiler.lib_dir, r"c:\t\lib\lean");
        assert_eq!(
            compiler.c_flags.join(" "),
            r"-DX -Wno-unused-command-line-argument --sysroot c:\t -isystem c:\t/include/clang"
        );
        assert_eq!(compiler.link_flags.join(" "), r"-L c:\t/lib -lLean");
    }
}
