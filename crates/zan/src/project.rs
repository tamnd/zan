//! `zan new` and `zan init`: make a Lean package.
//!
//! zan writes the files that `lake new` and `lake init` write, with the same
//! bytes. The templates are in `zan-lakefile`. They are the templates of
//! Lake v4.35.0 and later. For an older release, zan runs `lake init` of
//! that release, so the files are the files of that Lake.
//!
//! A Mathlib template then needs Mathlib. zan runs `lake update` through
//! the proxy, as `lake new` does, and Mathlib gets its cache.

use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus, Stdio};

use zan_cli::args::{GlobalArgs, InitArgs, NewArgs, Template as TemplateArg};
use zan_errors::{Code, Diagnostic, Exit};
use zan_lakefile::{CONFIG_FILES, Lang, Options, PackageName, Template};
use zan_output::Event;
use zan_toolchain::{Request as ActiveRequest, Settings};
use zan_version::{LeanRelease, ToolchainName};

use crate::Output;
use crate::proxy;
use crate::toolchain::{Context, Installer};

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
}

/// Run `zan new`.
pub(crate) fn new(args: &NewArgs, global: &GlobalArgs, out: &Output) -> ExitCode {
    let request = Request {
        new: true,
        path: Some(&args.path),
        template: args.template,
        mathlib: args.mathlib.as_deref(),
        lean: args.lean,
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
    no_lakefile(&dir)?;
    let lang = if request.lean { Lang::Lean } else { Lang::Toml };
    // `--mathlib=<rev>` with a revision that is not empty.
    let rev = request.mathlib.filter(|rev| !rev.is_empty());

    let mut chosen = choose(&cx, &dir, global, request.mathlib)?;
    if chosen.dir.is_none()
        && !global.offline
        && let ToolchainName::Remote(remote) = &chosen.name
    {
        chosen.dir = Some(Installer::new(&cx, global)?.install(&cx, &remote.to_string(), out)?);
    }
    let toolchain = chosen.name.to_string();
    fs::create_dir_all(&dir).map_err(io_error("create directory", &dir))?;

    // The real `lake init` also gets Mathlib, so zan does not run
    // `lake update` after it.
    let delegated = rev.is_none() && needs_lake(&chosen.name);
    let files = if delegated {
        let mut args = vec!["init", name_text.as_str()];
        let spec = format!("{}.{}", template.name(), lang.name());
        args.push(&spec);
        if global.offline {
            args.push("--offline");
        }
        let status = proxy::lake_in(&dir, Some(&toolchain), &args, global)?;
        if !status.success() {
            return Ok(lake_failed(status, "init", &dir, out));
        }
        None
    } else {
        Some(write_plan(
            &dir,
            &Options {
                name: &name,
                template,
                lang,
                toolchain: &toolchain,
                mathlib_rev: rev,
            },
            out,
        )?)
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
    let state = if installed {
        "installed"
    } else {
        "not installed"
    };
    out.summary(&format!("Toolchain {toolchain} ({state})"));

    if template.is_math() && !global.offline && !delegated {
        let mut args = vec!["update"];
        // Lake keeps the toolchain when the Mathlib revision is a release tag.
        // For another revision, Lake takes the toolchain of Mathlib.
        if rev.is_none_or(is_release_tag) {
            args.push("--keep-toolchain");
        }
        let status = proxy::lake_in(&dir, None, &args, global)?;
        if !status.success() {
            return Ok(lake_failed(status, "update", &dir, out));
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
    out.summary(&format!("Ready: {cd}lake build"));
    Ok(Exit::Success.into())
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
/// paths of the files.
fn write_plan(dir: &Path, options: &Options<'_>, out: &Output) -> Result<Vec<String>, Diagnostic> {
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
    Ok(plan
        .files
        .iter()
        .map(|file| file.path.display().to_string())
        .collect())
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
/// the Mathlib tag, or the newest stable release. Otherwise zan finds the
/// active toolchain for `dir`, as a proxy does. If there is none, zan uses
/// the newest stable release. A channel becomes its release, so
/// `lean-toolchain` always names a release.
fn choose(
    cx: &Context,
    dir: &Path,
    global: &GlobalArgs,
    mathlib: Option<&str>,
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
            let text = if is_release_tag(rev) {
                format!("leanprover/lean4:{rev}")
            } else {
                "stable".to_owned()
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
                    zan_toolchain::resolve_channel(remote, cx.catalogue())
                        .map_err(|e| e.to_diagnostic())?,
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
        };
        assert_eq!(
            target(&new, &dir).unwrap_err().code(),
            Code::PackageNameInvalid
        );
    }
}
