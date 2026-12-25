//! `zan new` and `zan init`: make a Lean package.
//!
//! zan writes the files that `lake new` and `lake init` write, with the same
//! bytes. The templates are in `zan-lakefile`. They are the templates of
//! Lake v4.35.0 and later. For an older release, zan runs `lake init` of
//! that release, so the files are the files of that Lake.
//!
//! A Mathlib template then needs Mathlib. `lake new` runs `lake update`
//! for it. zan does the same work itself with [`update::new_project`], so
//! the manifest is the one that Lake writes. Then zan gets the build files
//! of Mathlib as `zan cache get` does, in the same process, so that
//! `lake build` does not build Mathlib from source. `--no-artifacts`
//! skips that step. If the toolchain is not installed, zan installs it on
//! another thread during these two steps. The `lake init` of an older
//! release gets Mathlib itself, and zan then gets the build files.

use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus, Stdio};
use std::thread;

use zan_cli::args::{CacheGetArgs, GlobalArgs, InitArgs, NewArgs, Template as TemplateArg};
use zan_errors::{Code, Diagnostic, Exit};
use zan_lakefile::{CONFIG_FILES, Lang, Options, PackageName, Template};
use zan_output::Event;
use zan_toolchain::{Request as ActiveRequest, Settings};
use zan_version::{LeanRelease, ToolchainName};

use crate::cache_get::Install;
use crate::pinned::Hold;
use crate::toolchain::{Context, Installer};
use crate::update::{self, Ended};
use crate::{Output, proxy};

/// The first release with the templates of `zan-lakefile`. zan runs the
/// real `lake init` for an older release.
const FIRST_TEMPLATE_RELEASE: (u16, u16) = (4, 35);

/// The arguments of `zan new` and `zan init`.
#[derive(Debug)]
struct Request<'a> {
    /// `true` for `zan new`, `false` for `zan init`.
    new: bool,
    /// The directory. `zan init` uses the current directory without it.
    path: Option<&'a Path>,
    template: Option<TemplateArg>,
    /// `--mathlib`, with the revision or an empty string.
    mathlib: Option<&'a str>,
    /// `--lean`.
    lean: bool,
    /// `--no-artifacts`.
    no_artifacts: bool,
}

/// Run `zan new`.
pub(crate) fn new(args: &NewArgs, global: &GlobalArgs, out: &Output) -> ExitCode {
    let request = Request {
        new: true,
        path: Some(&args.path),
        template: args.template,
        mathlib: args.mathlib.as_deref(),
        lean: args.lean,
        no_artifacts: args.no_artifacts,
    };
    run(&request, global, out)
}

/// Run `zan init`.
pub(crate) fn init(args: &InitArgs, global: &GlobalArgs, out: &Output) -> ExitCode {
    let request = Request {
        new: false,
        path: args.path.as_deref(),
        template: args.template,
        mathlib: args.mathlib.as_deref(),
        lean: args.lean,
        no_artifacts: args.no_artifacts,
    };
    run(&request, global, out)
}

/// Run `zan new` or `zan init`.
fn run(request: &Request<'_>, global: &GlobalArgs, out: &Output) -> ExitCode {
    let template = match template(request.template, request.mathlib) {
        Ok(template) => template,
        Err(message) => return out.error(&message, Exit::Usage),
    };
    match create(request, template, global, out) {
        Ok(code) => code,
        Err(diagnostic) => out.finish(Err(diagnostic)),
    }
}

/// The template. `--mathlib` alone selects `math`. A template without
/// Mathlib and `--mathlib` together is a usage error.
fn template(template: Option<TemplateArg>, mathlib: Option<&str>) -> Result<Template, String> {
    let chosen = match template {
        None if mathlib.is_some() => Template::Math,
        None | Some(TemplateArg::Std) => Template::Std,
        Some(TemplateArg::Lib) => Template::Lib,
        Some(TemplateArg::Exe) => Template::Exe,
        Some(TemplateArg::Math) => Template::Math,
        Some(TemplateArg::MathLax) => Template::MathLax,
    };
    if mathlib.is_some() && !chosen.is_math() {
        return Err(format!(
            "`--template {}` has no Mathlib, so it cannot be used with `--mathlib`. Use `--template math` or `--template math-lax`",
            chosen.name()
        ));
    }
    Ok(chosen)
}

/// The toolchain of the new package.
struct Chosen {
    name: ToolchainName,
    /// The directory, if the toolchain is installed.
    dir: Option<PathBuf>,
}

fn create(
    request: &Request<'_>,
    template: Template,
    global: &GlobalArgs,
    out: &Output,
) -> Result<ExitCode, Diagnostic> {
    let cx = Context::new(global)?;
    let (dir, name_text) = target(request, &cx.cwd)?;
    let name = PackageName::parse(&name_text).map_err(|e| e.to_diagnostic())?;
    if template.is_math() {
        name.check_mathlib().map_err(|e| e.to_diagnostic())?;
    }
    no_lakefile(&dir)?;
    let lang = if request.lean { Lang::Lean } else { Lang::Toml };
    // `--mathlib=<rev>` with a revision that is not empty.
    let rev = request.mathlib.filter(|rev| !rev.is_empty());

    let mut chosen = choose(&cx, &dir, global, request.mathlib, out)?;
    // The real `lake init` also gets Mathlib, so zan does not run
    // `lake update` after it. zan gets the build files after it.
    let delegated = rev.is_none() && needs_lake(&chosen.name);
    let mathlib_next = template.is_math() && !global.offline && !delegated;
    let writes = Writes {
        toolchain: &chosen.name.to_string(),
        mathlib: template.is_math() && (delegated || !global.offline),
        moves: delegated || rev.is_some_and(|rev| !is_release_tag(rev)),
    };
    keeps_files(&dir, &writes, request, global)?;
    let install_later = install(&cx, &mut chosen, mathlib_next, global, out)?;
    let toolchain = chosen.name.to_string();
    fs::create_dir_all(&dir).map_err(io_error("create directory", &dir))?;

    let mut mathlib_rev = None;
    let files = if delegated {
        let spec = format!("{}.{}", template.name(), lang.name());
        let status = lake_init(&dir, &toolchain, &name_text, &spec, global)?;
        if !status.success() {
            return Ok(lake_failed(status, "init", &dir, out));
        }
        None
    } else {
        let options = Options {
            name: &name,
            template,
            lang,
            toolchain: &toolchain,
            mathlib_rev: rev,
        };
        let (files, plan_rev) = write_plan(&dir, &options, out)?;
        mathlib_rev = plan_rev;
        Some(files)
    };

    proxy::note_project(&cx, &dir, &toolchain);
    let shown = shown_path(request, &dir, &cx.cwd);
    let installed = chosen.dir.is_some();
    out.event(
        &Event::new("project.created", out.elapsed_ms())
            .field("name", name.name().to_string())
            .field("path", dir.display().to_string())
            .field("template", template.name())
            .field("config", lang.config_file())
            .field("toolchain", toolchain.as_str())
            .field("installed", installed)
            .field("files", files),
    );
    out.summary(&format!("Created project `{name}` at {shown}"));
    let state = match (installed, &install_later) {
        (true, _) => "installed",
        (false, Some(_)) => "installing",
        (false, None) => "not installed",
    };
    out.summary(&format!("Toolchain {toolchain} ({state})"));

    let mut no_build = false;
    if mathlib_next {
        let mathlib = Mathlib {
            dir: &dir,
            rev,
            lakefile_rev: mathlib_rev.as_deref(),
            no_artifacts: request.no_artifacts,
            toolchain: &toolchain,
            install: install_later.as_deref(),
        };
        match get_mathlib(&cx, &mathlib, global, out)? {
            Got::Stop(code) => return Ok(code),
            Got::All => {}
            Got::NoBuildFiles => no_build = true,
        }
    } else if delegated && template.is_math() && !global.offline {
        if request.no_artifacts {
            no_build = true;
        } else if let Got::Stop(code) = get_build_files(&dir, None, &[], true, global, out) {
            return Ok(code);
        }
    } else if template.is_math() && global.offline {
        out.summary(
            "zan is offline, so it did not get Mathlib. Run `lake update` in the project to get it",
        );
    }
    let cd = if request.new || request.path.is_some() {
        format!("cd {shown} && ")
    } else {
        String::new()
    };
    crate::selfcmd::hint_proxies(out);
    if no_build {
        out.summary(&no_build_files(&dir));
    } else {
        out.summary(&format!("Ready: {cd}lake build"));
    }
    Ok(Exit::Success.into())
}

/// The Mathlib of a new project.
#[derive(Debug)]
struct Mathlib<'a> {
    /// The project.
    dir: &'a Path,
    /// `--mathlib=<rev>`, if a revision was given.
    rev: Option<&'a str>,
    /// The revision of Mathlib in the lakefile.
    lakefile_rev: Option<&'a str>,
    /// `--no-artifacts`.
    no_artifacts: bool,
    /// The toolchain of the project, as in `lean-toolchain`.
    toolchain: &'a str,
    /// The release to install, if the toolchain is not installed.
    install: Option<&'a str>,
}

/// Install the toolchain of a new project if it is not installed. For a
/// Mathlib project (`mathlib_next`), zan installs it on another thread
/// while it gets the packages, so this gives the release to install then.
fn install(
    cx: &Context,
    chosen: &mut Chosen,
    mathlib_next: bool,
    global: &GlobalArgs,
    out: &Output,
) -> Result<Option<String>, Diagnostic> {
    if chosen.dir.is_some() || global.offline {
        return Ok(None);
    }
    let ToolchainName::Remote(remote) = &chosen.name else {
        return Ok(None);
    };
    if mathlib_next {
        return Ok(Some(remote.to_string()));
    }
    chosen.dir = Some(Installer::new(cx, global)?.install(cx, &remote.to_string(), out)?);
    Ok(None)
}

/// Install the release `remote` on another thread while `f` runs.
fn install_while<T>(
    cx: &Context,
    remote: &str,
    global: &GlobalArgs,
    out: &Output,
    f: impl FnOnce(&Install<'_>) -> Result<T, Diagnostic>,
) -> Result<T, Diagnostic> {
    // The install shows no progress and no summary lines, so that they do
    // not mix with the lines of the packages. In JSON mode it still writes
    // its events.
    let mut quiet = global.clone();
    quiet.no_progress = true;
    if !quiet.json {
        quiet.quiet = quiet.quiet.max(1);
    }
    let quiet = &quiet;
    thread::scope(|scope| {
        let install = Install::spawn(scope, move |stop| {
            let out = Output::new(quiet);
            Installer::new(cx, quiet)?.install_until(cx, remote, stop, &out)
        });
        let result = f(&install);
        install.end(remote, result, out)
    })
}

/// What [`get_mathlib`] got.
#[derive(Debug)]
enum Got {
    /// The packages and the build files of Mathlib.
    All,
    /// The packages, and no build files because of `--no-artifacts`.
    NoBuildFiles,
    /// A step failed and printed its error. `zan new` stops with this
    /// exit code.
    Stop(ExitCode),
}

/// Get Mathlib and its packages, as the `lake update` of `lake new` does,
/// then the build files of Mathlib. The install of the toolchain, if it
/// is needed, runs at the same time.
fn get_mathlib(
    cx: &Context,
    mathlib: &Mathlib<'_>,
    global: &GlobalArgs,
    out: &Output,
) -> Result<Got, Diagnostic> {
    match mathlib.install {
        Some(remote) => install_while(cx, remote, global, out, |install| {
            let got = mathlib_steps(mathlib, Some(install), global, out);
            // A failed step ends `zan new`, so the install stops too.
            if matches!(got, Ok(Got::Stop(_))) {
                install.stop();
            }
            got
        }),
        None => mathlib_steps(mathlib, None, global, out),
    }
}

/// The steps of [`get_mathlib`].
fn mathlib_steps(
    mathlib: &Mathlib<'_>,
    install: Option<&Install<'_>>,
    global: &GlobalArgs,
    out: &Output,
) -> Result<Got, Diagnostic> {
    let dir = mathlib.dir;
    let wait = install.map(|install| move || install.wait().clone());
    let installing = wait.as_ref().map(|wait| update::Installing {
        name: mathlib.toolchain,
        wait,
    });
    // Lake keeps the toolchain when the Mathlib revision is a release tag.
    // For another revision, Lake takes the toolchain of Mathlib.
    let update_toolchain = !mathlib.rev.is_none_or(is_release_tag);
    let tag = mathlib.lakefile_rev.filter(|rev| is_release_tag(rev));
    let new = update::new_project(dir, tag, update_toolchain, installing.as_ref(), global, out)
        .map_err(|e| {
            e.hint(format!(
                "The project files are in {}. Fix the problem, then run `zan update --lake-compat` there",
                dir.display()
            ))
        })?;
    if let Ended::Lake(status) = new.ended
        && !status.success()
    {
        return Ok(Got::Stop(lake_failed(status, "update", dir, out)));
    }
    if mathlib.no_artifacts {
        return Ok(Got::NoBuildFiles);
    }
    // The get clones, hashes and downloads while the install goes on.
    let running = install.map(|install| (mathlib.toolchain, install));
    Ok(get_build_files(
        dir,
        running,
        &new.clean,
        new.delegated,
        global,
        out,
    ))
}

/// Get the build files of Mathlib into the project `dir`. `running` is
/// the install that goes on, and `clean` is as in
/// [`update::NewProject::clean`].
/// `delegated` is true when the Lake of the toolchain got the packages.
/// If the get fails, this prints the error and [`get_failed`].
fn get_build_files(
    dir: &Path,
    running: Option<(&str, &Install<'_>)>,
    clean: &[(String, String)],
    delegated: bool,
    global: &GlobalArgs,
    out: &Output,
) -> Got {
    let args = CacheGetArgs {
        items: Vec::new(),
        service: None,
        rev: None,
        mathlib: true,
        lake: false,
        force: false,
        needed: false,
    };
    match crate::cache_get::get_in(dir, &args, running, clean, global, out) {
        Ok(()) => Got::All,
        Err(diagnostic) => {
            let code = out.finish(Err(diagnostic));
            out.summary(&get_failed(dir, delegated));
            Got::Stop(code)
        }
    }
}

/// The last line when the get of `zan new` failed. When zan ran the
/// `lake update` or `lake init` of the toolchain (`delegated`), zan does not know that
/// Lake, so it gives the `get` of Mathlib itself, which knows each Mathlib
/// that has it.
fn get_failed(dir: &Path, delegated: bool) -> String {
    let command = if delegated {
        "lake exe cache get"
    } else {
        "zan cache get"
    };
    format!(
        "The project has no build files of Mathlib. Before `lake build`, run `{command}` in {}",
        dir.display()
    )
}

/// The last line when the project has no build files of Mathlib.
fn no_build_files(dir: &Path) -> String {
    format!(
        "Before `lake build` in {}, run `zan cache get` for all of Mathlib, or `zan cache get --needed` for only the modules that you import",
        dir.display()
    )
}

/// What `zan new` or `zan init` writes in `lake-manifest.json` and
/// `lean-toolchain`.
struct Writes<'a> {
    /// The toolchain of the new project.
    toolchain: &'a str,
    /// zan or Lake gets Mathlib, and then writes the manifest.
    mathlib: bool,
    /// With Mathlib, `lean-toolchain` can take the toolchain of Mathlib.
    moves: bool,
}

/// With `--locked` or `--frozen`, refuse a directory that has one of the
/// two files, if zan would change it. A new file in it is not a change of
/// a project, because the directory has no lakefile.
fn keeps_files(
    dir: &Path,
    writes: &Writes<'_>,
    request: &Request<'_>,
    global: &GlobalArgs,
) -> Result<(), Diagnostic> {
    let Some(hold) = Hold::of(global) else {
        return Ok(());
    };
    let command = if request.new {
        "`zan new`"
    } else {
        "`zan init`"
    };
    let manifest = dir.join(zan_manifest::DEFAULT_MANIFEST_FILE);
    let toolchain = dir.join("lean-toolchain");
    let change = if writes.mathlib && manifest.exists() {
        format!("{command} changes {}", manifest.display())
    } else if !toolchain.exists() {
        return Ok(());
    } else if writes.mathlib && writes.moves {
        format!("{command} can change {}", toolchain.display())
    } else if fs::read(&toolchain).ok() != Some(format!("{}\n", writes.toolchain).into_bytes()) {
        format!(
            "{command} writes {} in {}",
            writes.toolchain,
            toolchain.display()
        )
    } else {
        return Ok(());
    };
    Err(hold.diagnostic(&change).hint(hold.run_without(command)))
}

/// Refuse a directory that has a lakefile, as Lake does.
fn no_lakefile(dir: &Path) -> Result<(), Diagnostic> {
    for file in CONFIG_FILES {
        let path = dir.join(file);
        if path.exists() {
            return Err(Diagnostic::new(
                Code::LakefileExists,
                format!("`{}` exists already", path.display()),
            )
            .cause("this directory is a Lake package already")
            .hint("zan does not change a lakefile that exists. Use another directory"));
        }
    }
    Ok(())
}

/// Write the files of the template, make the git repository, and give the
/// paths of the files and the Mathlib revision of the lakefile.
fn write_plan(
    dir: &Path,
    options: &Options<'_>,
    out: &Output,
) -> Result<(Vec<String>, Option<String>), Diagnostic> {
    let plan = zan_lakefile::plan(options, |path| dir.join(path).exists());
    for file in &plan.files {
        write(dir, file)?;
    }
    if let Some(warning) = git_init(dir) {
        out.warn_diagnostic(&warning);
    }
    if plan.non_release && options.mathlib_rev.is_none() {
        out.warn_diagnostic(
            &Diagnostic::new(
                Code::MathlibNotRelease,
                format!(
                    "`{}` is not a Lean release, so the lakefile asks for Mathlib at `master`",
                    options.toolchain
                ),
            )
            .hint(
                "Give a release with `--toolchain`, or a Mathlib revision with `--mathlib=<rev>`",
            ),
        );
    }
    let files = plan
        .files
        .iter()
        .map(|file| file.path.display().to_string())
        .collect();
    Ok((files, plan.mathlib_rev))
}

/// The directory of the package and the text of its name.
fn target(request: &Request<'_>, cwd: &Path) -> Result<(PathBuf, String), Diagnostic> {
    let (dir, from) = match request.path {
        Some(path) => (cwd.join(path), path.to_path_buf()),
        None => (cwd.to_path_buf(), cwd.to_path_buf()),
    };
    // `zan init` in a directory that exists takes the real name of the
    // directory, as `lake init` does. `.` gives the name of the directory.
    let named = if !request.new && dir.is_dir() {
        fs::canonicalize(&dir).unwrap_or_else(|_| from.clone())
    } else {
        from.clone()
    };
    let name = named.file_name().and_then(|name| name.to_str());
    match name {
        Some(name) => Ok((dir, name.to_owned())),
        None => Err(Diagnostic::new(
            Code::PackageNameInvalid,
            format!(
                "`{}` has no directory name to use as the package name",
                from.display()
            ),
        )
        .hint("Give a path that ends in a name, such as `zan new my_project`")),
    }
}

/// The toolchain for a package in `dir`.
///
/// `--mathlib` without a toolchain from the user selects the release of
/// the Mathlib tag, the toolchain of another Mathlib revision, or the
/// newest stable release. Otherwise zan finds the
/// active toolchain for `dir`, as a proxy does. If there is none, zan uses
/// the newest stable release. A channel becomes its release, so
/// `lean-toolchain` always names a release.
fn choose(
    cx: &Context,
    dir: &Path,
    global: &GlobalArgs,
    mathlib: Option<&str>,
    out: &Output,
) -> Result<Chosen, Diagnostic> {
    let zan_toolchain = std::env::var("ZAN_TOOLCHAIN").ok();
    let elan_toolchain = std::env::var("ELAN_TOOLCHAIN").ok();
    let from_user = global.toolchain.is_some()
        || zan_toolchain.as_deref().is_some_and(|s| !s.is_empty())
        || elan_toolchain.as_deref().is_some_and(|s| !s.is_empty());
    // The directory may not exist yet, so start at the nearest directory
    // that exists.
    let start = dir.ancestors().find(|d| d.is_dir()).unwrap_or(dir);

    let name = match mathlib {
        Some(rev) if !from_user => {
            // The build files of Mathlib only fit its own toolchain, so
            // zan looks at the toolchain of a revision that is no release.
            let text = if is_release_tag(rev) {
                format!("leanprover/lean4:{rev}")
            } else if rev.is_empty() {
                "stable".to_owned()
            } else {
                update::mathlib_toolchain(cx, dir, rev, global, out)?
                    .map_or_else(|| "stable".to_owned(), |toolchain| toolchain.to_string())
            };
            ToolchainName::Remote(
                zan_toolchain::canonical(&text, start, cx.catalogue())
                    .map_err(|e| e.to_diagnostic())?,
            )
        }
        _ => {
            let settings = Settings::load(&cx.dirs).map_err(|e| e.to_diagnostic())?;
            let request = ActiveRequest {
                argument: global.toolchain.as_deref(),
                zan_toolchain: zan_toolchain.as_deref(),
                elan_toolchain: elan_toolchain.as_deref(),
                cwd: start,
            };
            let name = match zan_toolchain::active(&request, &cx.dirs, &settings) {
                Ok(resolution) => resolution.active.name,
                Err(zan_toolchain::Error::NoToolchain) => {
                    zan_toolchain::parse("stable", start).map_err(|e| e.to_diagnostic())?
                }
                Err(e) => return Err(e.to_diagnostic()),
            };
            match name {
                ToolchainName::Remote(remote) => ToolchainName::Remote(
                    cx.resolve_channel(remote).map_err(|e| e.to_diagnostic())?,
                ),
                other => other,
            }
        }
    };
    let dir = zan_toolchain::locate(&cx.dirs, &name).map(|(dir, _)| dir);
    Ok(Chosen { name, dir })
}

/// `true` for a Mathlib tag that names a Lean release, such as `v4.36.0`.
fn is_release_tag(rev: &str) -> bool {
    rev.starts_with('v') && zan_lakefile::lean_version(rev).is_some()
}

/// `true` for a release of Lean older than the templates of `zan-lakefile`.
fn needs_lake(name: &ToolchainName) -> bool {
    let ToolchainName::Remote(remote) = name else {
        return false;
    };
    if remote.origin != "leanprover/lean4" {
        return false;
    }
    match LeanRelease::parse(&remote.release) {
        LeanRelease::Version { major, minor, .. } => (major, minor) < FIRST_TEMPLATE_RELEASE,
        _ => false,
    }
}

/// Write one file of the plan.
fn write(dir: &Path, file: &zan_lakefile::File) -> Result<(), Diagnostic> {
    let path = dir.join(&file.path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(io_error("create directory", parent))?;
    }
    if file.append {
        let mut handle = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(io_error("open", &path))?;
        handle
            .write_all(file.contents.as_bytes())
            .map_err(io_error("write", &path))
    } else {
        fs::write(&path, &file.contents).map_err(io_error("write", &path))
    }
}

/// Make a git repository in `dir`, as Lake does: only if `dir` is not in a
/// git work tree. Give a warning if git fails.
fn git_init(dir: &Path) -> Option<Diagnostic> {
    let inside = Command::new("git")
        .args(["rev-parse", "--is-inside-work-tree"])
        .current_dir(dir)
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|out| out.status.success() && out.stdout.trim_ascii() == b"true");
    if inside {
        return None;
    }
    let warning = |cause: String| {
        Some(
            Diagnostic::new(
                Code::GitInitFailed,
                format!("zan could not make a git repository in `{}`", dir.display()),
            )
            .cause(cause)
            .hint("The project files are in place. Run `git init` in the project when git works"),
        )
    };
    match Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir)
        .stdout(Stdio::null())
        .output()
    {
        Ok(out) if out.status.success() => None,
        Ok(out) => warning(format!(
            "`git init` stopped with {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            warning("git is not installed, or it is not on `PATH`".to_owned())
        }
        Err(e) => warning(format!("zan could not run git: {e}")),
    }
}

/// The text for the directory in the summary: the path that the user gave,
/// or `.`.
fn shown_path(request: &Request<'_>, dir: &Path, cwd: &Path) -> String {
    match request.path {
        Some(path) if path.is_absolute() => path.display().to_string(),
        Some(path) => Path::new(".").join(path).display().to_string(),
        None if dir == cwd => ".".to_owned(),
        None => dir.display().to_string(),
    }
}

/// Run `lake init NAME SPEC` of `toolchain` in `dir`. `spec` is the
/// template and the language, as in `math.toml`.
fn lake_init(
    dir: &Path,
    toolchain: &str,
    name: &str,
    spec: &str,
    global: &GlobalArgs,
) -> Result<ExitStatus, Diagnostic> {
    let mut args = vec!["init", name, spec];
    if global.offline {
        args.push("--offline");
    }
    // zan gets the build files after this, so the hook of Mathlib must not
    // get them too.
    let vars = [update::hooks::NO_CACHE];
    proxy::lake_with_vars_in(dir, Some(toolchain), &args, &vars, global)
}

/// Lake printed its error. Tell what zan did and exit as Lake did.
fn lake_failed(status: ExitStatus, command: &str, dir: &Path, out: &Output) -> ExitCode {
    out.summary(&format!(
        "`lake {command}` failed in {}. Fix the problem above, then run `lake {command}` there again",
        dir.display()
    ));
    match status.code().and_then(|code| u8::try_from(code).ok()) {
        Some(code) if code != 0 => ExitCode::from(code),
        _ => Exit::Failure.into(),
    }
}

fn io_error(op: &'static str, path: &Path) -> impl FnOnce(io::Error) -> Diagnostic {
    let path = path.to_path_buf();
    move |source| zan_toolchain::Error::Io { op, path, source }.to_diagnostic()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mathlib_selects_the_math_template() {
        assert_eq!(template(None, None), Ok(Template::Std));
        assert_eq!(template(None, Some("")), Ok(Template::Math));
        assert_eq!(
            template(Some(TemplateArg::MathLax), Some("v4.36.0")),
            Ok(Template::MathLax)
        );
        assert!(template(Some(TemplateArg::Lib), Some("")).is_err());
    }

    #[test]
    fn old_releases_need_lake() {
        let name = |text: &str| zan_toolchain::parse(text, Path::new("/")).unwrap();
        assert!(needs_lake(&name("leanprover/lean4:v4.34.0")));
        assert!(needs_lake(&name("leanprover/lean4:v4.9.1")));
        assert!(!needs_lake(&name("leanprover/lean4:v4.35.0-rc1")));
        assert!(!needs_lake(&name("leanprover/lean4:v4.36.0")));
        assert!(!needs_lake(&name("leanprover/lean4:v5.0.0")));
        assert!(!needs_lake(&name(
            "leanprover/lean4-nightly:nightly-2024-01-01"
        )));
    }

    #[test]
    fn init_takes_the_name_of_the_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("my_pkg");
        fs::create_dir(&dir).unwrap();
        let init = |path: Option<&'static Path>| Request {
            new: false,
            path,
            template: None,
            mathlib: None,
            lean: false,
            no_artifacts: false,
        };
        let (found, name) = target(&init(None), &dir).unwrap();
        assert_eq!((found, name.as_str()), (dir.clone(), "my_pkg"));
        let (_, name) = target(&init(Some(Path::new("."))), &dir).unwrap();
        assert_eq!(name, "my_pkg");
        let (_, name) = target(&init(Some(Path::new("next"))), &dir).unwrap();
        assert_eq!(name, "next");

        let new = Request {
            new: true,
            path: Some(Path::new("..")),
            template: None,
            mathlib: None,
            lean: false,
            no_artifacts: false,
        };
        assert_eq!(
            target(&new, &dir).unwrap_err().code(),
            Code::PackageNameInvalid
        );
    }
}
