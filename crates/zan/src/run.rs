//! `zan run [NAME] [ARGS]...`: build an executable of the project, then
//! run it.
//!
//! zan finds the executable as `lake exe` does: `NAME` is the first one
//! with this name in the packages of the workspace, and `PACKAGE/NAME` is
//! the one of a package. With no name, it is the only executable of the
//! project itself. The build is the one of `zan build`, with the build gate
//! (see the `build` module).
//!
//! The program runs in the current directory, with the environment of
//! `lake env`. On Linux and macOS, zan keeps this environment (see the
//! `serve` module). So when all is up to date, Lake does not run.
//!
//! If zan cannot load the project, `lake exe` does it all.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use zan_cli::args::{BuildArgs, GlobalArgs, RunArgs};
use zan_errors::{Code, Diagnostic};
use zan_imports::Name;
use zan_output::Mode;

use crate::drivers::{name_of, word};
use crate::plan::Project;
use crate::toolchain::Context;
use crate::{Output, build, gate, proxy, tool};

/// `zan run [NAME] [ARGS]...`.
pub(crate) fn run(args: &RunArgs, global: &GlobalArgs, out: &Output) -> ExitCode {
    program(args, global, out).unwrap_or_else(|diagnostic| out.finish(Err(diagnostic)))
}

fn program(args: &RunArgs, global: &GlobalArgs, out: &Output) -> Result<ExitCode, Diagnostic> {
    let cx = Context::new(global)?;
    let root = zan_workspace::find_root(&cx.cwd, global.project.as_deref())
        .map_err(|e| e.to_diagnostic())?
        .dir;
    build::hold(&root, global, "`zan run`")?;
    if gate::is_off() {
        proxy::install_active(global)?;
    } else {
        let allow = gate::Allow::load(args.allow_build.as_deref(), &root)?;
        crate::fetch::before_build(&root, &allow, global, out)?;
    }
    let project = match crate::plan::load(global, "the program") {
        Ok(project) => project,
        Err(diagnostic) => {
            // Lake needs a name.
            let Some(name) = &args.name else {
                return Err(diagnostic);
            };
            build::cannot_plan(out, diagnostic.message());
            return lake_exe(&root, name, &args.args, global, out);
        }
    };
    let found = find(&packages(&project), args.name.as_deref())?;
    let targets = vec![found.target];
    let words: Vec<String> = args
        .name
        .iter()
        .cloned()
        .chain(args.name.is_none().then(|| "--".to_owned()))
        .chain(args.args.iter().map(|a| a.to_string_lossy().into_owned()))
        .collect();
    let build = BuildArgs {
        targets,
        allow_build: args.allow_build.clone(),
        keep_going: false,
        fail_fast: false,
        timings: false,
        engine: args.engine,
    };
    let command = gate::Command::Run(&words);
    let code = build::build(&build, &command, Some(project), global, out)?;
    if code != ExitCode::SUCCESS {
        return Ok(code);
    }
    // From here on, Ctrl-C stops zan again.
    proxy::restore_interrupt();
    let mut command = Command::new(&found.file);
    command.args(&args.args);
    set_environment(&mut command, &root, global)?;
    start(command, out)
}

/// Run the program in place of zan. With `--json`, stdout has only the
/// events of zan, so the program writes to stderr.
fn start(mut command: Command, out: &Output) -> Result<ExitCode, Diagnostic> {
    if out.mode() == Mode::Json {
        command.stdout(Stdio::from(io::stderr()));
    }
    proxy::exec(command)
}

/// Give `command` the environment of `lake env` in the workspace at `root`.
fn set_environment(
    command: &mut Command,
    root: &Path,
    global: &GlobalArgs,
) -> Result<(), Diagnostic> {
    #[cfg(unix)]
    {
        let lake = lake(root, global)?;
        let given = crate::lake::environment(&lake.command);
        if let Some(env) = crate::serve::environment(&lake, &given, false)? {
            command.env_clear().envs(env);
            return Ok(());
        }
    }
    for (name, value) in tool::environment(Some(root), global)? {
        match value {
            // This is only for the git of Lake.
            _ if name == "GIT_ALLOW_PROTOCOL" => {}
            Some(value) => {
                command.env(name, value);
            }
            None => {
                command.env_remove(name);
            }
        }
    }
    Ok(())
}

/// The `lake` of the workspace at `root`, with its environment.
fn lake(root: &Path, global: &GlobalArgs) -> Result<proxy::Prepared, Diagnostic> {
    let global = GlobalArgs {
        directory: Some(root.to_path_buf()),
        ..global.clone()
    };
    let line = [std::env::args_os().next().unwrap_or_default()];
    proxy::prepare("lake", &line, &global)
}

/// Run `lake exe NAME ARGS` for the workspace at `root`, in the current
/// directory.
fn lake_exe(
    root: &Path,
    name: &str,
    args: &[OsString],
    global: &GlobalArgs,
    out: &Output,
) -> Result<ExitCode, Diagnostic> {
    let mut command = lake(root, global)?.command;
    command
        .arg("--dir")
        .arg(root)
        .args(["exe", name])
        .args(args);
    for (name, value) in build::build_vars(global) {
        command.env(name, value);
    }
    if global.offline {
        command.env("GIT_ALLOW_PROTOCOL", "file");
    }
    start(command, out)
}

/// A package, for the search of an executable.
struct Package {
    name: Name,
    /// The name and the file of each executable.
    exes: Vec<(Name, PathBuf)>,
    scripts: Vec<Name>,
}

/// The packages of `project` in the order of Lake, with the root first.
fn packages(project: &Project) -> Vec<Package> {
    let scripts = project.drivers.iter().map(|p| p.scripts.clone());
    let packages = &project.loaded.workspace.packages;
    packages
        .iter()
        .zip(scripts)
        .map(|(package, scripts)| Package {
            name: package.name.clone(),
            exes: package
                .exes
                .iter()
                .map(|exe| {
                    let file = package.bin_dir.join(&exe.link.file_name);
                    (exe.lib.name.clone(), file)
                })
                .collect(),
            scripts: scripts.unwrap_or_default(),
        })
        .collect()
}

/// An executable that zan found.
#[derive(Debug, PartialEq, Eq)]
struct Found {
    /// The target of Lake that builds it.
    target: String,
    /// The file that Lake makes.
    file: PathBuf,
}

impl Found {
    fn new(package: &Package, (name, file): &(Name, PathBuf)) -> Self {
        Self {
            // With the `@`, Lake never takes the target as a path.
            target: format!("@{}/{}", word(&package.name), word(name)),
            file: file.clone(),
        }
    }
}

/// The executable `text`, or the only one of the root with no `text`.
fn find(packages: &[Package], text: Option<&str>) -> Result<Found, Diagnostic> {
    let Some(text) = text else {
        return only(&packages[0]);
    };
    let (searched, exe) = match text.strip_prefix('@').unwrap_or(text).split_once('/') {
        Some((package, exe)) => {
            let wanted = name_of(package);
            let Some(at) = packages.iter().position(|p| p.name == wanted) else {
                let known = packages.iter().map(|p| p.name.to_string_unescaped());
                return Err(unknown(
                    format!("the workspace has no package `{package}`"),
                    near(package, known).map(|p| format!("{p}/{exe}")),
                ));
            };
            (&packages[at..=at], exe)
        }
        None => (packages, text),
    };
    let wanted = name_of(exe);
    for package in searched {
        if let Some(exe) = package.exes.iter().find(|(name, _)| *name == wanted) {
            return Ok(Found::new(package, exe));
        }
    }
    let prefix = text.strip_suffix(exe).unwrap_or_default();
    let known = searched.iter().flat_map(|p| &p.exes);
    let diagnostic = unknown(
        format!("there is no executable `{text}`"),
        near(exe, known.map(|(name, _)| name.to_string_unescaped()))
            .map(|name| format!("{prefix}{name}")),
    );
    Err(if searched.iter().any(|p| p.scripts.contains(&wanted)) {
        diagnostic.hint(format!(
            "`{text}` is a script. Run it with `lake run {text}`"
        ))
    } else {
        diagnostic
    })
}

/// The only executable of the package `root`.
fn only(root: &Package) -> Result<Found, Diagnostic> {
    match root.exes.as_slice() {
        [exe] => Ok(Found::new(root, exe)),
        [] => Err(unknown("the project has no executable".to_owned(), None)
            .hint("Name the executable of a dependency, or add one to the lakefile")),
        [(first, _), ..] => {
            let names: Vec<String> = root
                .exes
                .iter()
                .map(|(name, _)| format!("`{}`", name.to_string_unescaped()))
                .collect();
            Err(unknown(
                "the project has more than one executable, and the command names none".to_owned(),
                None,
            )
            .detail(format!("The executables are {}", names.join(", ")))
            .hint(format!("Run `zan run {}`", word(first))))
        }
    }
}

fn near(name: &str, known: impl Iterator<Item = String>) -> Option<String> {
    let known: Vec<String> = known.collect();
    let known: Vec<&str> = known.iter().map(String::as_str).collect();
    zan_lakefile::nearest(name, &known)
}

fn unknown(message: String, near: Option<String>) -> Diagnostic {
    let diagnostic = Diagnostic::new(Code::UnknownTarget, message);
    match near {
        Some(near) => diagnostic.hint(format!("Did you mean `{near}`?")),
        None => diagnostic,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(name: &str, exes: &[&str], scripts: &[&str]) -> Package {
        Package {
            name: name_of(name),
            exes: exes
                .iter()
                .map(|exe| (name_of(exe), PathBuf::from(format!("/{name}/{exe}"))))
                .collect(),
            scripts: scripts.iter().map(|script| name_of(script)).collect(),
        }
    }

    fn workspace() -> Vec<Package> {
        vec![
            package("app", &["serve", "smoke-two"], &["release"]),
            package("dep", &["probe", "serve"], &[]),
        ]
    }

    fn found(text: &str) -> String {
        let found = find(&workspace(), Some(text)).unwrap();
        format!("{} {}", found.target, found.file.display())
    }

    fn error(packages: &[Package], text: Option<&str>) -> String {
        let error = find(packages, text).unwrap_err();
        assert_eq!(error.code(), Code::UnknownTarget);
        format!("{error:?}")
    }

    #[test]
    fn a_name_is_the_first_one_in_the_packages() {
        assert_eq!(found("serve"), "@app/serve /app/serve");
        assert_eq!(found("probe"), "@dep/probe /dep/probe");
        assert_eq!(found("dep/serve"), "@dep/serve /dep/serve");
        assert_eq!(found("@dep/serve"), "@dep/serve /dep/serve");
        assert_eq!(found("smoke-two"), "@app/smoke-two /app/smoke-two");
    }

    #[test]
    fn an_unknown_name_has_a_hint() {
        let ws = workspace();
        assert!(error(&ws, Some("prob")).contains("Did you mean `probe`?"));
        assert!(error(&ws, Some("dep/prob")).contains("Did you mean `dep/probe`?"));
        assert!(error(&ws, Some("app/probe")).contains("no executable `app/probe`"));
        assert!(error(&ws, Some("appp/serve")).contains("Did you mean `app/serve`?"));
        assert!(error(&ws, Some("release")).contains("lake run release"));
    }

    #[test]
    fn with_no_name_there_is_only_one() {
        let one = [package("app", &["main"], &[]), package("dep", &["x"], &[])];
        assert_eq!(find(&one, None).unwrap().target, "@app/main");
        let text = error(&workspace(), None);
        assert!(text.contains("`serve`, `smoke-two`"), "{text}");
        assert!(text.contains("zan run serve"), "{text}");
        let none = [package("app", &[], &[]), package("dep", &["x"], &[])];
        assert!(error(&none, None).contains("no executable"));
    }
}
