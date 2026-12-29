//! `zan add` and `zan remove`: change the `require` entries of
//! `lakefile.toml`, then update the manifest and the packages directory
//! as `lake update NAME` does.
//!
//! zan holds the lock of the workspace for the whole command. It reads
//! the lakefile, the manifest and `lean-toolchain` once at the start, and
//! works from these bytes. Before it writes, it reads them again. If
//! another program changed one in that time, zan writes nothing. It
//! writes the three files together, with the plan of [`crate::update`],
//! and then checks out the packages.
//!
//! zan does not edit `lakefile.lean`: it shows the line to add or the
//! line to delete.

mod files;
mod upgrade;
mod wish;

use std::collections::BTreeSet;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use serde_json::json;
use zan_cli::args::{AddArgs, GlobalArgs, PackagesArgs, ResolverArg, UpdateArgs};
use zan_errors::{Code, Diagnostic, Exit};
use zan_imports::Name;
use zan_lakefile::{Change, LakeVersion, Lakefile, NewRequire, NewSource, Pin};
use zan_manifest::{Manifest, PackageEntry};
use zan_resolver::select::{Choice, Rule, ToolchainMatch, Wanted, select};
use zan_resolver::{ConfigLang, Require, Source, Step};
use zan_version::lake::ToolchainVer;
use zan_workspace::{DEFAULT_PACKAGES_DIR, PackageConfig, config_of_toml, lake_name};

use crate::Output;
use crate::active::Found as Active;
use crate::pinned::refuse;
use crate::update::{
    self, Ended, Given, HookMode, Job, Keep, Last, LazyGit, NewFile, Removal, Rounds, Runner,
    Session, Snapshot, Start, Style, TOOLCHAIN_FILE, check_names, hooks, known_revs,
    lock_workspace, recover, run_steps, source_diagnostic, tidy, user_urls, with_session,
    write_files,
};

pub(crate) use upgrade::run_upgrade;

/// An error of `zan add`, `zan remove` or `zan upgrade`.
#[derive(Debug)]
pub(crate) enum Error {
    /// The arguments do not go together.
    Usage {
        /// What is wrong.
        message: String,
    },
    /// A name with no scope, and zan does not know its scope.
    NoScope {
        /// The name.
        name: String,
    },
    /// Reservoir does not have the package.
    NotIndexed {
        /// `scope/name`.
        full_name: String,
    },
    /// The Reservoir package has no Git repository.
    NoGitSource {
        /// `scope/name`.
        full_name: String,
    },
    /// A file changed while zan worked.
    Changed {
        /// The file, relative to the workspace.
        file: String,
    },
    /// A file operation failed.
    Io {
        /// The operation, for example `read`.
        op: &'static str,
        /// The path.
        path: PathBuf,
        /// The error of the operating system.
        source: io::Error,
    },
    /// The workspace has `lakefile.lean`. These are the lines to add.
    LeanAdd {
        /// The `require` lines.
        lines: Vec<String>,
        /// The names, for `lake update`.
        names: String,
    },
    /// The workspace has `lakefile.lean`. These are the entries to
    /// delete.
    LeanRemove {
        /// The places of the entries, such as `lakefile.lean:4`.
        places: Vec<String>,
        /// The names, for `lake update`.
        names: String,
    },
    /// `lakefile.lean` has no `require` with the name.
    LeanNotFound {
        /// The name.
        name: String,
    },
    /// zan does not know the `lake update` of the toolchain.
    UnknownRules {
        /// The toolchain.
        toolchain: String,
        /// `add`, `remove`, `upgrade` or `update --promote`.
        command: &'static str,
        /// The names, for `lake update`.
        names: String,
    },
    /// `zan upgrade` with no name, and the project does not require
    /// Mathlib.
    NoTarget,
    /// The root does not require the package.
    NotRequired {
        /// The name.
        name: String,
        /// The manifest has the package: another package requires it.
        inherited: bool,
    },
    /// zan does not know the Git repository of the package.
    NoRepo {
        /// The name.
        name: String,
        /// The package comes from a directory.
        from_dir: bool,
    },
    /// The workspace has `lakefile.lean`. These are the changes to make.
    LeanUpgrade {
        /// The changes, one for each line.
        lines: Vec<String>,
        /// The names, for `lake update`.
        names: String,
    },
    /// A step of `zan upgrade` failed, so zan put the old state back.
    NotApplied {
        /// The package.
        name: String,
        /// Its target revision.
        rev: String,
        /// The step that failed.
        reason: String,
        /// What zan put back.
        back: String,
    },
    /// The lakefile asks for the target of `zan upgrade`, but another file
    /// of the project does not have it.
    Unfinished {
        /// The package.
        name: String,
        /// Its target revision.
        rev: String,
        /// What is not at the target, one for each line.
        wrong: Vec<String>,
        /// What to run.
        fix: String,
    },
}

impl Error {
    /// The zan code of the error.
    pub(crate) fn code(&self) -> Code {
        match self {
            Error::Usage { .. } | Error::UnknownRules { .. } => Code::SettingInvalid,
            Error::NoScope { .. }
            | Error::NotIndexed { .. }
            | Error::NoGitSource { .. }
            | Error::LeanNotFound { .. }
            | Error::NoTarget
            | Error::NotRequired { .. }
            | Error::NoRepo { .. } => Code::UnknownPackage,
            Error::NotApplied { .. } | Error::Unfinished { .. } => Code::UpgradeFailed,
            Error::Changed { .. } => Code::LockTimeout,
            Error::Io { source, .. } => match source.kind() {
                io::ErrorKind::NotFound => Code::UnknownPackage,
                _ => Code::of_io(source),
            },
            Error::LeanAdd { .. } | Error::LeanRemove { .. } | Error::LeanUpgrade { .. } => {
                Code::LakefileLean
            }
        }
    }

    /// Make a diagnostic for the error.
    pub(crate) fn to_diagnostic(&self) -> Diagnostic {
        let base = Diagnostic::new(self.code(), self.to_string());
        match self {
            Error::Usage { .. } => base.exit(Exit::Usage),
            Error::NoScope { name } => base.hint(format!(
                "Give the scope, as in `zan add leanprover-community/{name}`, or use `--scope`"
            )),
            Error::Changed { .. } => base.hint("Run the command again"),
            Error::Io { path, source, .. } => {
                base.cause(source.to_string()).in_use_hint(path, source)
            }
            Error::LeanAdd { lines, names } => lines
                .iter()
                .fold(base, |d, line| d.detail(line.clone()))
                .hint(format!("Then run `lake update {names}`")),
            Error::LeanRemove { places, names } => places
                .iter()
                .fold(base, |d, place| d.detail(place.clone()))
                .hint(format!("Then run `lake update {names}`")),
            Error::LeanUpgrade { lines, names } => lines
                .iter()
                .fold(base, |d, line| d.detail(line.clone()))
                .hint(format!("Then run `lake update {names}` and `lake build`")),
            Error::Unfinished { wrong, fix, .. } => wrong
                .iter()
                .fold(base, |d, line| d.detail(line.clone()))
                .hint(fix.clone()),
            Error::UnknownRules { command, names, .. } => base.hint(format!(
                "{} the `require` in the lakefile yourself, then run `lake update {names}`",
                match *command {
                    "remove" => "Delete",
                    "upgrade" => "Change",
                    _ => "Add",
                }
            )),
            Error::NoTarget => base.hint("Name the package, as in `zan upgrade batteries`"),
            Error::NotRequired {
                name,
                inherited: true,
            } => base.hint(format!(
                "Upgrade the package that requires {name}, or add {name} with `zan add`"
            )),
            Error::NotRequired { .. } => base.hint("Run `zan tree` to see the dependencies"),
            Error::NoRepo {
                from_dir: false, ..
            } => base.hint("Run `zan update` first, so that the manifest has its URL"),
            Error::NotApplied { name, back, .. } => base.detail(back.clone()).hint(format!(
                "Fix the errors, then run `zan upgrade {name}` again"
            )),
            Error::NotIndexed { .. }
            | Error::NoGitSource { .. }
            | Error::LeanNotFound { .. }
            | Error::NoRepo { .. } => base,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Usage { message } => f.write_str(message),
            Error::NoScope { name } => write!(f, "zan does not know the scope of `{name}`"),
            Error::NotIndexed { full_name } => write!(f, "Reservoir has no package {full_name}"),
            Error::NoGitSource { full_name } => {
                write!(f, "Reservoir has no Git repository for {full_name}")
            }
            Error::Changed { file } => write!(
                f,
                "{file} changed while zan worked, so zan did not change the lakefile, \
                 the manifest or lean-toolchain"
            ),
            Error::Io { op, path, .. } => write!(f, "cannot {op} {}", path.display()),
            Error::LeanAdd { .. } => {
                f.write_str("zan does not edit lakefile.lean. Add this to it:")
            }
            Error::LeanRemove { .. } => {
                f.write_str("zan does not edit lakefile.lean. Delete the `require` at:")
            }
            Error::LeanNotFound { name } => {
                write!(f, "zan found no `require` of {name} in lakefile.lean")
            }
            Error::UnknownRules {
                toolchain, command, ..
            } => write!(
                f,
                "zan does not know the `lake update` of {toolchain}, so `zan {command}` cannot run"
            ),
            Error::NoTarget => f.write_str("this project does not require Mathlib"),
            Error::NotRequired {
                name,
                inherited: true,
            } => write!(
                f,
                "`{name}` comes from another package, and the lakefile does not require it"
            ),
            Error::NotRequired { name, .. } => {
                write!(f, "`{name}` is not a dependency of this project")
            }
            Error::NoRepo {
                name,
                from_dir: true,
            } => write!(f, "{name} comes from a directory, so it has no revisions"),
            Error::NoRepo { name, .. } => {
                write!(f, "zan does not know the Git repository of {name}")
            }
            Error::LeanUpgrade { .. } => {
                f.write_str("zan does not edit lakefile.lean. Make these changes:")
            }
            Error::NotApplied {
                name, rev, reason, ..
            } => {
                write!(f, "the upgrade to {name} {rev} did not apply: {reason}")
            }
            Error::Unfinished { name, rev, .. } => {
                write!(
                    f,
                    "the lakefile asks for {name} {rev}, but the project is not at it"
                )
            }
        }
    }
}

impl From<Error> for Diagnostic {
    fn from(e: Error) -> Diagnostic {
        e.to_diagnostic()
    }
}

/// `zan add`.
pub(crate) fn run_add(args: &AddArgs, global: &GlobalArgs, out: &Output) -> ExitCode {
    update::exit(add(args, global, out), out)
}

/// `zan remove`.
pub(crate) fn run_remove(args: &PackagesArgs, global: &GlobalArgs, out: &Output) -> ExitCode {
    update::exit(remove(args, global, out), out)
}

/// The new lakefile, and the lines to show for it.
struct Plan<'p> {
    /// The lakefile as zan read it at the start.
    lakefile: &'p Snapshot,
    /// The new text of the lakefile.
    text: &'p str,
    lines: Vec<String>,
    /// The names, for `lake update` in a hint.
    names: String,
    /// `add`, `remove` or `update --promote`.
    command: &'static str,
    /// The entries of `zan add`. zan warns when one of them is not at the
    /// pin of Mathlib.
    added: &'p [NewRequire],
}

impl Plan<'_> {
    /// The lakefile to write.
    fn new_lakefile(&self) -> NewFile<'_> {
        self.lakefile.with(self.text.as_bytes())
    }
}

/// What `zan add`, `zan remove` and `zan upgrade` change, for the error of
/// [`refuse`].
const FILES: &str = "the lakefile and the manifest";

/// What zan read at the start of `zan add` or `zan remove`.
struct Opened {
    /// The lakefile.
    lakefile: Snapshot,
    /// The manifest and `lean-toolchain`.
    start: Start,
    /// The toolchain of the workspace.
    active: Active,
    /// The lakefile, parsed from the bytes of `lakefile`.
    file: Lakefile,
    /// The configuration of the root.
    config: PackageConfig,
}

fn add(args: &AddArgs, global: &GlobalArgs, out: &Output) -> Result<Ended, Diagnostic> {
    refuse("add", FILES, global)?;
    with_session(global, out, |session| {
        let ws = session.ws().to_owned();
        let mut wanted = wish::wishes(args, &session.cx.cwd, &ws)?;
        let names = names_of(wanted.iter().map(|w| w.name.as_str()));
        let config_file = session.found.config_file();
        if session.found.lang == ConfigLang::Lean {
            let active = session.active()?;
            let lake = lake_version(&active.name.to_string())?;
            let file = zan_manifest::DEFAULT_MANIFEST_FILE;
            let old = parsed(&Snapshot::take(&ws, file)?);
            choose(session, &active, &[], old.as_ref(), &mut wanted, out)?;
            let lines = wanted
                .iter()
                .map(|new| zan_lakefile::lean_require_line(new, lake))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_diagnostic())?;
            return Err(Error::LeanAdd { lines, names }.into());
        }
        let _lock = lock_workspace(&ws, out)?;
        let opened = open(session, config_file, out)?;
        choose(
            session,
            &opened.active,
            &opened.config.requires,
            parsed(&opened.start.manifest).as_ref(),
            &mut wanted,
            out,
        )?;
        let mut edited = opened.file;
        let mut lines = Vec::new();
        for new in &wanted {
            let next = edited.add_require(new).map_err(|e| e.to_diagnostic())?;
            lines.extend(change_line(&new.name, config_file, &next.change));
            edited = next.file;
        }
        let text = edited.to_string();
        let plan = Plan {
            lakefile: &opened.lakefile,
            text: &text,
            lines,
            names,
            command: "add",
            added: &wanted,
        };
        let job = Job {
            to_update: wanted.iter().map(|w| lake_name(&w.name)).collect(),
            update_toolchain: true,
            dry_run: false,
            hooks: HookMode::Run,
            style: Style::Edit,
            resolver: ResolverArg::Lake,
        };
        resolve_and_write(session, &job, &plan, opened.start, None, global, out)
    })
}

fn remove(args: &PackagesArgs, global: &GlobalArgs, out: &Output) -> Result<Ended, Diagnostic> {
    refuse("remove", FILES, global)?;
    with_session(global, out, |session| {
        let ws = session.ws().to_owned();
        let names = names_of(args.packages.iter().map(String::as_str));
        let config_file = session.found.config_file();
        if session.found.lang == ConfigLang::Lean {
            let text = files::read(&ws, config_file)?.unwrap_or_default();
            return Err(lean_places(&String::from_utf8_lossy(&text), args, names)?.into());
        }
        let _lock = lock_workspace(&ws, out)?;
        let opened = open(session, config_file, out)?;
        let lake = lake_version(&opened.active.name.to_string())?;
        let manifest_file = &opened.start.manifest.rel;
        let mut edited = opened.file;
        let mut lines = Vec::new();
        for name in &args.packages {
            let next = edited.remove_require(name).map_err(|e| e.to_diagnostic())?;
            lines.extend(change_line(name, config_file, &next.change));
            edited = next.file;
        }
        let text = edited.to_string();
        let plan = Plan {
            lakefile: &opened.lakefile,
            text: &text,
            lines,
            names,
            command: "remove",
            added: &[],
        };
        let old = opened
            .start
            .manifest
            .bytes
            .as_deref()
            .map(zan_manifest::parse)
            .transpose()
            .map_err(|e| e.to_diagnostic(manifest_file))?;
        // `lake update NAME` for a name that the manifest does not have is
        // an error, and with no name it updates all packages.
        let to_update: Vec<Name> = args
            .packages
            .iter()
            .map(|name| lake_name(name))
            .filter(|name| {
                old.as_ref()
                    .is_some_and(|m| m.packages.iter().any(|e| e.name == *name))
            })
            .collect();
        if to_update.is_empty() {
            let written = write_files(&ws, &[plan.new_lakefile()]).map_err(|e| changed(&ws, e))?;
            out.data(json!({ "written": written, "changed": 0 }));
            show_lines(&plan.lines, out);
            crate::proxy::note_project(session.cx, &ws, &opened.active.name.to_string());
            return Ok(Ended::Done);
        }
        let job = Job {
            to_update,
            update_toolchain: false,
            dry_run: false,
            hooks: HookMode::Run,
            style: Style::Edit,
            resolver: ResolverArg::Lake,
        };
        let removing = old.as_ref().map(|old| Removing {
            old,
            names: &job.to_update,
            lake,
        });
        resolve_and_write(
            session,
            &job,
            &plan,
            opened.start,
            removing.as_ref(),
            global,
            out,
        )
    })
}

/// `zan update --promote`: add a `require` to the root for each named
/// package that only a dependency pins, at the input revision of the pin.
/// Then update the packages. A `require` of the root wins over the pins
/// of the dependencies, so the update can move the package.
pub(crate) fn promote(
    args: &UpdateArgs,
    global: &GlobalArgs,
    out: &Output,
) -> Result<Ended, Diagnostic> {
    let job = Job::of(args);
    with_session(global, out, |session| {
        let ws = session.ws().to_owned();
        let config_file = session.found.config_file();
        let lean = session.found.lang == ConfigLang::Lean;
        let active = session.active()?;
        let lake = lake_version(&active.name.to_string())?;
        // zan does not run a `lakefile.lean` to find its `require`s.
        let (requires, manifest_file) = if lean {
            (None, zan_manifest::DEFAULT_MANIFEST_FILE.to_owned())
        } else {
            let (_, config) = lakefile_of(&Snapshot::take(&ws, config_file)?, lake)?;
            let names: Vec<Name> = config.requires.iter().map(|r| r.name.clone()).collect();
            (Some(names), self::manifest_file(&config))
        };
        let old = Snapshot::take(&ws, &manifest_file)?
            .bytes
            .and_then(|bytes| zan_manifest::parse(&bytes).ok());
        check_names(&job.to_update, requires.as_deref(), old.as_ref())?;
        let mut wanted = Vec::new();
        let mut seen = BTreeSet::new();
        for (arg, name) in args.packages.iter().zip(&job.to_update) {
            if !seen.insert(name) {
                continue;
            }
            if requires.as_ref().is_some_and(|r| r.contains(name)) {
                out.note(&format!("{arg} is a direct dependency already"));
                continue;
            }
            let entry = old
                .iter()
                .flat_map(|m| &m.packages)
                .find(|e| e.name == *name);
            wanted.push(promoted(arg, entry)?);
            if old
                .as_ref()
                .is_some_and(|m| update::mathlib_clone_pins(&ws, m, name))
            {
                out.warn(&update::cache_note(arg));
            }
        }
        if wanted.is_empty() {
            return update::update_in(session, &job, args, out);
        }
        let names = names_of(wanted.iter().map(|w| w.name.as_str()));
        if lean {
            let lines = wanted
                .iter()
                .map(|new| zan_lakefile::lean_require_line(new, lake))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_diagnostic())?;
            return Err(Error::LeanAdd { lines, names }.into());
        }
        let _lock = lock_workspace(&ws, out)?;
        let opened = open(session, config_file, out)?;
        let mut edited = opened.file;
        let mut lines = Vec::new();
        for new in &wanted {
            let next = edited.add_require(new).map_err(|e| e.to_diagnostic())?;
            lines.extend(change_line(&new.name, config_file, &next.change));
            edited = next.file;
        }
        let text = edited.to_string();
        let plan = Plan {
            lakefile: &opened.lakefile,
            text: &text,
            lines,
            names,
            command: "update --promote",
            // The loop above gives the note about the Mathlib cache.
            added: &[],
        };
        resolve_and_write(session, &job, &plan, opened.start, None, global, out)
    })
}

/// The `require` that makes the pin of `entry` a pin of the root: the
/// same Git repository, at the input revision of the pin. `entry` is
/// `None` if the manifest does not have the package.
fn promoted(arg: &str, entry: Option<&PackageEntry>) -> Result<NewRequire, Error> {
    match entry.map(|e| &e.source) {
        Some(zan_manifest::Source::Git {
            url,
            rev,
            input_rev,
            sub_dir,
        }) => Ok(NewRequire {
            name: arg.to_owned(),
            source: NewSource::Git {
                url: url.clone(),
                rev: Some(input_rev.clone().unwrap_or_else(|| rev.clone())),
                sub_dir: sub_dir.clone(),
            },
        }),
        Some(zan_manifest::Source::Path { .. }) => Err(Error::Usage {
            message: format!("{arg} is a path dependency; zan can promote only a Git package"),
        }),
        None => Err(Error::Usage {
            message: format!(
                "the manifest has no pin of {arg}, so zan does not know what to add; run `zan update` first"
            ),
        }),
    }
}

/// Read the files at the start of `zan add` or `zan remove`: the
/// lakefile and `lean-toolchain` before zan looks at the toolchain, then
/// the manifest, whose name is in the lakefile. zan parses the lakefile
/// from the bytes that it read, so [`write_files`] sees an edit after
/// this read. Also finish an earlier write, and clean the packages
/// directory after a kill.
fn open(session: &mut Session<'_>, config_file: &str, out: &Output) -> Result<Opened, Diagnostic> {
    let ws = session.ws().to_owned();
    recover(&ws, session.global, out)?;
    let lakefile = Snapshot::take(&ws, config_file)?;
    let toolchain = Snapshot::take(&ws, TOOLCHAIN_FILE)?;
    let active = session.active()?;
    let lake = lake_version(&active.name.to_string())?;
    let (file, config) = lakefile_of(&lakefile, lake)?;
    for key in file.unknown_keys() {
        out.warn_diagnostic(&key.to_diagnostic(config_file));
    }
    let manifest = Snapshot::take(&ws, &manifest_file(&config))?;
    let packages_dir = config
        .packages_dir
        .as_deref()
        .unwrap_or(DEFAULT_PACKAGES_DIR);
    for warning in tidy(&ws, &zan_resolver::path::normalize(packages_dir))? {
        out.warn_diagnostic(&warning);
    }
    Ok(Opened {
        lakefile,
        start: Start {
            manifest,
            toolchain,
        },
        active,
        file,
        config,
    })
}

/// The error of [`write_files`], with the text of `zan add` and
/// `zan remove` for a file that changed.
fn changed(ws: &Path, e: update::Error) -> Diagnostic {
    let update::Error::Changed { path } = e else {
        return e.into();
    };
    let real = ws.canonicalize().unwrap_or_else(|_| ws.to_path_buf());
    let file = path
        .strip_prefix(ws)
        .or_else(|_| path.strip_prefix(&real))
        .map_or_else(
            |_| path.display().to_string(),
            |rel| rel.display().to_string(),
        );
    Error::Changed { file }.into()
}

/// What `zan remove` needs after the resolver.
struct Removing<'r> {
    /// The manifest before.
    old: &'r Manifest,
    /// The packages that the user removes and the old manifest has.
    names: &'r [Name],
    /// The Lake of the workspace, to read the lakefiles of the packages.
    lake: LakeVersion,
}

/// Run the resolver with the edited lakefile of `plan`, then write the
/// files and change the packages directory. For `zan remove`, zan then
/// removes the clones of the packages that are gone. Last, Lake runs the
/// `post_update` hooks.
fn resolve_and_write(
    session: &mut Session<'_>,
    job: &Job,
    plan: &Plan<'_>,
    start: Start,
    removing: Option<&Removing<'_>>,
    global: &GlobalArgs,
    out: &Output,
) -> Result<Ended, Diagnostic> {
    let file = &plan.lakefile.rel;
    let root = |toolchain: &str| config_of_text(file, plan.text, toolchain);
    let mut ended = Ended::Done;
    let mut finish = |last: &Last<'_>, git: &mut LazyGit<'_>| {
        hooks::check(last, job, global)?;
        warn_mathlib(last, plan.added, out);
        let written = write(last, git, plan, out)?;
        if let Some(removing) = removing {
            show_kept(last, removing, out);
            unlink(last, git, removing.old, &written, out)?;
        }
        ended = hooks::run(last, job, &written, global, out)?;
        Ok(())
    };
    let given = Given {
        root: &root,
        start,
        toolchain: None,
    };
    match session.rounds(job, Some(given), &mut finish, out)? {
        Rounds::Done => Ok(ended),
        Rounds::Unknown { toolchain } => Err(Error::UnknownRules {
            toolchain,
            command: plan.command,
            names: plan.names.clone(),
        }
        .into()),
    }
}

/// Warn for each entry of `zan add` that is not at the pin of Mathlib,
/// because the Mathlib cache then does not fit.
fn warn_mathlib(last: &Last<'_>, added: &[NewRequire], out: &Output) {
    for new in added {
        if let Some(warning) =
            update::not_the_pin_of_mathlib(&lake_name(&new.name), last.resolution)
        {
            // With no `require`, the pin of Mathlib counts again.
            out.warn_diagnostic(&warning.hint(format!(
                "Run `zan remove {}` to use the revision of Mathlib again",
                new.name
            )));
        }
    }
}

/// Write the lakefile, the manifest and `lean-toolchain` of the last
/// round, then run its steps. Gives the files that zan wrote.
fn write(
    last: &Last<'_>,
    git: &mut LazyGit<'_>,
    plan: &Plan<'_>,
    out: &Output,
) -> Result<Vec<String>, Diagnostic> {
    let disk = last.disk;
    let new = last.files(&[plan.new_lakefile()]);
    let written = write_files(disk.ws, &new).map_err(|e| changed(disk.ws, e))?;
    out.data(json!({ "written": written, "changed": null }));
    if written.contains(&plan.lakefile.rel) {
        show_lines(&plan.lines, out);
    }
    let manifest_file = &disk.start.manifest.rel;
    if written.contains(manifest_file) {
        let old = disk
            .start
            .manifest
            .bytes
            .as_deref()
            .and_then(|bytes| zan_manifest::parse(bytes).ok());
        let change = files::manifest_change(old.as_ref(), &last.resolution.manifest);
        out.summary(&format!("Updated {manifest_file} ({change})"));
    }
    if let Some(toolchain) = last.toolchain_file
        && written.iter().any(|rel| rel == TOOLCHAIN_FILE)
    {
        out.summary(&format!("Updated {TOOLCHAIN_FILE} to {}", toolchain.trim()));
    }
    let start = Instant::now();
    let steps = &last.steps(out)?;
    let ran = run_steps(disk, git, steps, out)
        .map_err(|d| checkout_failed(d, &written, manifest_file))?;
    out.add_data("changed", ran.changed);
    let checkouts = steps
        .iter()
        .filter(|s| matches!(s, Step::Checkout { .. }))
        .count();
    if checkouts > 0 {
        out.summary(&format!(
            "Checked out {checkouts} {} in {}ms",
            if checkouts == 1 {
                "package"
            } else {
                "packages"
            },
            start.elapsed().as_millis()
        ));
    }
    Ok(written)
}

/// Remove the clones of the Git packages that the new manifest does not
/// have. A clone with work of the user stays, and zan says why. When zan
/// cannot remove a clone, it goes on with the others, then gives the
/// error: the files are written and the packages are complete.
fn unlink(
    last: &Last<'_>,
    git: &mut LazyGit<'_>,
    old: &Manifest,
    written: &[String],
    out: &Output,
) -> Result<(), Diagnostic> {
    let disk = last.disk;
    let packages_dir = &disk.root.packages_dir;
    let gone = files::gone_clones(old, &last.resolution.manifest, packages_dir);
    let known = known_revs(disk.start.manifest.bytes.as_deref(), packages_dir);
    // The URL of a package that the root needed comes from the old
    // lakefile, which the user wrote, so it can be a local path.
    let mut user_urls = disk.user_urls.clone();
    user_urls.extend(gone.iter().filter(|g| g.direct).map(|g| g.url.clone()));
    let mut runner = Runner::new(disk.ws, packages_dir, git, &user_urls, &known);
    let mut failed: Option<Diagnostic> = None;
    let mut left = Vec::new();
    for gone in &gone {
        let dir = &gone.dir;
        match runner.remove_clone(dir, &gone.url, &gone.commit) {
            Ok(Removal::Removed) => out.summary(&format!("Removed {dir}")),
            Ok(Removal::Missing) => {}
            Ok(Removal::Kept(why)) => {
                out.note(&format!("zan kept {dir}: {why}"));
                if why != Keep::NotZan {
                    out.note("delete it yourself when you do not need its changes");
                }
            }
            Ok(Removal::NotDeleted { aside, cause }) => out.warn(&format!(
                "zan could not delete {}: {cause}. The next `zan update`, `zan add` or `zan remove` deletes it",
                aside.display()
            )),
            Err(e) => {
                left.push(dir.as_str());
                let note = format!("zan could not remove {dir}");
                failed = Some(match failed {
                    Some(d) => d.detail(note),
                    None => Diagnostic::from(e)
                        .detail(files_written(written))
                        .detail(note),
                });
            }
        }
    }
    match (failed, left.as_slice()) {
        (Some(d), [one]) => Err(d.hint(format!("Delete {one} yourself when you do not need it"))),
        (Some(d), _) => Err(d.hint("Delete these directories yourself when you do not need them")),
        (None, _) => Ok(()),
    }
}

/// For `zan remove`: say which removed packages stay in the manifest,
/// because another package needs them. Lake keeps them too.
fn show_kept(last: &Last<'_>, removing: &Removing<'_>, out: &Output) {
    let manifest = &last.resolution.manifest;
    for name in removing.names {
        if !manifest.packages.iter().any(|e| e.name == *name) {
            continue;
        }
        let by = manifest
            .packages
            .iter()
            .filter(|e| e.name != *name)
            .find(|e| needs(last, e, name, removing.lake));
        out.summary(&match by {
            Some(e) => format!(
                "{name} stays in {}, because {} needs it",
                last.disk.root.manifest_file, e.name
            ),
            None => format!(
                "{name} stays in {}, because another package needs it",
                last.disk.root.manifest_file
            ),
        });
    }
}

/// Whether the lakefile of the package `entry`, as it is in the packages
/// directory, has a `require` of `name`. zan reads a `lakefile.lean` as
/// text, with no Lean.
fn needs(last: &Last<'_>, entry: &PackageEntry, name: &Name, lake: LakeVersion) -> bool {
    crate::graph::package_requires(
        last.disk.ws,
        entry,
        &last.disk.root.packages_dir,
        false,
        lake,
    )
    .is_ok_and(|requires| requires.list.iter().any(|r| r.name == *name))
}

/// The detail that says which files zan wrote.
fn files_written(written: &[String]) -> String {
    if written.is_empty() {
        "zan changed no file".to_owned()
    } else {
        format!("zan already wrote {}", written.join(" and "))
    }
}

/// A failed checkout after zan wrote the files: say what is written and
/// how to go on. `lake build` checks out each package at the revision of
/// the manifest and chooses no new revision, as `lake update` would. An
/// offline zan does not name it, because it downloads too.
fn checkout_failed(diagnostic: Diagnostic, written: &[String], manifest_file: &str) -> Diagnostic {
    let diagnostic = diagnostic
        .detail(files_written(written))
        .detail("the packages directory is not complete");
    if diagnostic.code() == Code::OfflineMissing {
        return diagnostic;
    }
    diagnostic.hint(format!(
        "Run `lake build`: Lake checks out the packages at the revisions of {manifest_file}"
    ))
}

/// The manifest in `file`. `None` if there is no manifest or zan cannot
/// read it: the resolver gives that error.
fn parsed(file: &Snapshot) -> Option<Manifest> {
    zan_manifest::parse(file.bytes.as_deref()?).ok()
}

/// Choose a revision for each entry that has none, and show the choice. A
/// package that the manifest `old` already has from another package keeps
/// its revision. For any other package, zan chooses for the toolchain of
/// the workspace.
fn choose(
    session: &mut Session<'_>,
    active: &Active,
    requires: &[Require],
    old: Option<&Manifest>,
    wanted: &mut [NewRequire],
    out: &Output,
) -> Result<(), Diagnostic> {
    let have = ToolchainVer::parse(&active.name.to_string());
    for new in wanted.iter_mut() {
        let needs = matches!(
            &new.source,
            NewSource::Reservoir { pin: Pin::None, .. } | NewSource::Git { rev: None, .. }
        );
        if !needs {
            continue;
        }
        let mut urls = user_urls(requires, session.url_map);
        if let NewSource::Git { url, .. } = &new.source {
            urls.insert(url.clone());
        }
        let name = lake_name(&new.name);
        let inherited = old.and_then(|m| m.packages.iter().find(|e| e.name == name && e.inherited));
        let mapped = session.url_map.get(&name).cloned();
        let wish: &NewRequire = new;
        let chosen = session.with_source(active, urls, |source| {
            if let Some(entry) = inherited
                && let Some(chosen) = keep(wish, entry, mapped.as_deref(), source)
            {
                return Ok(chosen);
            }
            pick(wish, &have, source).map(|(shown, choice)| Chosen::New { shown, choice })
        })?;
        let chosen_rev = match chosen {
            Chosen::New { shown, choice } => {
                show_choice(&new.name, &shown, &choice, out);
                choice.rev
            }
            Chosen::Kept { shown, rev, commit } => {
                let short = commit.get(..7).unwrap_or(&commit);
                out.summary(&format!(
                    "Resolved {} → {shown}@{} (rev {short}, already in the manifest)",
                    new.name,
                    if rev == commit { short } else { rev.as_str() }
                ));
                out.note(&format!(
                    "the project already has {} through another package, so zan keeps that revision",
                    new.name
                ));
                rev
            }
        };
        match &mut new.source {
            NewSource::Reservoir { pin, .. } => *pin = Pin::Rev(chosen_rev),
            NewSource::Git { rev, .. } => *rev = Some(chosen_rev),
            NewSource::Path { .. } => {}
        }
    }
    Ok(())
}

/// The revision of an entry of `zan add` that has none.
enum Chosen {
    /// The choice of [`pick`].
    New {
        /// The package, as zan shows it.
        shown: String,
        /// The revision.
        choice: Choice,
    },
    /// The revision that the manifest already has.
    Kept {
        /// The package, as zan shows it.
        shown: String,
        /// The `rev` to write: a tag or the commit.
        rev: String,
        /// The commit.
        commit: String,
    },
}

/// Keep the pin of `entry`, which the manifest has from another package.
/// With another commit in the `require`, Lake would replace that pin, and
/// a cache such as the one of Mathlib would not fit. `mapped` is the URL of
/// the package in `LAKE_PKG_URL_MAP`, which Lake writes into the manifest.
/// `None` if `new` is not the same package of the same repository.
fn keep(
    new: &NewRequire,
    entry: &PackageEntry,
    mapped: Option<&str>,
    source: &mut dyn Source,
) -> Option<Chosen> {
    let zan_manifest::Source::Git {
        url,
        rev,
        input_rev,
        sub_dir,
    } = &entry.source
    else {
        return None;
    };
    let (wanted, wanted_dir, shown) = match &new.source {
        NewSource::Reservoir { scope, .. } => {
            let git = source.reservoir_package(scope, &new.name).ok()??.git?;
            (git.url, git.sub_dir, format!("{scope}/{}", new.name))
        }
        NewSource::Git { url, sub_dir, .. } => (url.clone(), sub_dir.clone(), zan_git::redact(url)),
        NewSource::Path { .. } => return None,
    };
    if wanted_dir != *sub_dir || !zan_resolver::same_repo(source, mapped.unwrap_or(&wanted), url) {
        return None;
    }
    Some(Chosen::Kept {
        shown,
        rev: zan_resolver::lasting_rev(source, url, rev, input_rev.as_deref()),
        commit: rev.clone(),
    })
}

/// Choose the revision of `new` with the rules of 8.4.4 of the spec.
/// Gives the package as zan shows it, and the choice.
fn pick(
    new: &NewRequire,
    have: &ToolchainVer,
    source: &mut dyn Source,
) -> Result<(String, Choice), Diagnostic> {
    let source_error = |e: zan_resolver::SourceError| source_diagnostic("", &e);
    let (url, sub_dir, versions, shown) = match &new.source {
        NewSource::Reservoir { scope, .. } => {
            let full_name = format!("{scope}/{}", new.name);
            let pkg = source
                .reservoir_package(scope, &new.name)
                .map_err(source_error)?
                .ok_or_else(|| Error::NotIndexed {
                    full_name: full_name.clone(),
                })?;
            let git = pkg.git.ok_or_else(|| Error::NoGitSource {
                full_name: full_name.clone(),
            })?;
            let versions = source
                .reservoir_versions(scope, &new.name)
                .map_err(source_error)?;
            (git.url, git.sub_dir, versions, full_name)
        }
        NewSource::Git { url, sub_dir, .. } => (
            url.clone(),
            sub_dir.clone(),
            Vec::new(),
            zan_git::redact(url),
        ),
        NewSource::Path { dir, .. } => (dir.clone(), None, Vec::new(), dir.clone()),
    };
    let wanted = Wanted {
        name: &new.name,
        url: &url,
        sub_dir: sub_dir.as_deref(),
        versions: &versions,
        mathlib: new.name.eq_ignore_ascii_case("mathlib"),
    };
    let choice =
        select(&wanted, have, ToolchainMatch::default(), source).map_err(|e| e.to_diagnostic())?;
    Ok((shown, choice))
}

/// Show a choice of [`pick`] and its notes.
fn show_choice(name: &str, shown: &str, choice: &Choice, out: &Output) {
    let how = match choice.rule {
        Rule::SameMinor => "same minor version",
        Rule::Older => "older toolchain",
        Rule::Unchecked => "toolchain not checked",
        _ => "toolchain matches",
    };
    let short = choice.commit.get(..7).unwrap_or(&choice.commit);
    out.summary(&format!(
        "Resolved {name} → {shown}@{} (rev {short}, {how})",
        choice.rev
    ));
    for notice in &choice.notices {
        match notice.to_diagnostic() {
            Some(diagnostic) => out.warn_diagnostic(&diagnostic),
            None => out.note(&notice.to_string()),
        }
    }
}

/// The line to show for a change of the lakefile.
fn change_line(name: &str, file: &str, change: &Change) -> Option<String> {
    match change {
        Change::Added => Some(format!("Added `{name}` to {file}")),
        Change::Removed => Some(format!("Removed `{name}` from {file}")),
        Change::Updated(keys) => Some(format!(
            "Updated requirement {name}: {}",
            keys.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )),
        Change::Unchanged => None,
    }
}

fn show_lines(lines: &[String], out: &Output) {
    for line in lines {
        out.summary(line);
    }
}

/// The places of the `require`s of `args` in `lakefile.lean`, for
/// [`Error::LeanRemove`].
fn lean_places(text: &str, args: &PackagesArgs, names: String) -> Result<Error, Error> {
    let found = zan_lakefile::lean_requires(text);
    let mut places = Vec::new();
    for name in &args.packages {
        match &found {
            Some(requires) => {
                let line = requires
                    .iter()
                    .find(|r| r.name.as_ref().is_some_and(|n| n.plain() == *name))
                    .map(|r| r.line)
                    .ok_or_else(|| Error::LeanNotFound { name: name.clone() })?;
                places.push(format!("lakefile.lean:{line} ({name})"));
            }
            None => places.push(format!("lakefile.lean ({name})")),
        }
    }
    Ok(Error::LeanRemove { places, names })
}

/// The names for a hint, with a space between them.
fn names_of<'n>(names: impl Iterator<Item = &'n str>) -> String {
    names.collect::<Vec<_>>().join(" ")
}

/// The release of Lake in the toolchain.
fn lake_version(toolchain: &str) -> Result<LakeVersion, Diagnostic> {
    Ok(zan_workspace::lake_version(Some(toolchain))?)
}

/// Parse and check `lakefile.toml` from the bytes of `snapshot`.
fn lakefile_of(
    snapshot: &Snapshot,
    lake: LakeVersion,
) -> Result<(Lakefile, PackageConfig), Diagnostic> {
    let file = &snapshot.rel;
    let bytes = snapshot.bytes.as_deref().unwrap_or_default();
    let text = std::str::from_utf8(bytes).map_err(|_| {
        Diagnostic::new(Code::LakefileInvalid, format!("{file} is not valid UTF-8"))
    })?;
    let lakefile = Lakefile::parse(file, text, lake).map_err(|e| e.to_diagnostic())?;
    let config = config_of_toml(&lakefile).map_err(|e| e.to_diagnostic())?;
    Ok((lakefile, config))
}

/// The configuration of the edited lakefile, with the rules of the Lake
/// of `toolchain`.
fn config_of_text(file: &str, text: &str, toolchain: &str) -> Result<PackageConfig, Diagnostic> {
    let lake = lake_version(toolchain)?;
    let lakefile = Lakefile::parse(file, text, lake).map_err(|e| e.to_diagnostic())?;
    config_of_toml(&lakefile).map_err(|e| e.to_diagnostic())
}

/// The manifest file of the root.
fn manifest_file(config: &PackageConfig) -> String {
    config
        .manifest_file
        .clone()
        .unwrap_or_else(|| zan_manifest::DEFAULT_MANIFEST_FILE.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lakefile_comes_from_the_bytes_that_zan_compares() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("lakefile.toml");
        std::fs::write(&path, "name = \"a\"\n").unwrap();
        let snapshot = Snapshot::take(tmp.path(), "lakefile.toml").unwrap();
        // An editor saves the file after the read of zan.
        std::fs::write(&path, "name = \"b\"\n").unwrap();
        let lake = LakeVersion::of_toolchain("leanprover/lean4:v4.38.0").unwrap();
        let (file, _) = lakefile_of(&snapshot, lake).unwrap();
        assert_eq!(file.to_string(), "name = \"a\"\n");
        let e = write_files(tmp.path(), &[snapshot.with(b"name = \"c\"\n")]).unwrap_err();
        // A restart round can have changed `.lake/packages` already, so the
        // error names only the files that zan did not write.
        assert_eq!(
            changed(tmp.path(), e).message(),
            "lakefile.toml changed while zan worked, so zan did not change \
             the lakefile, the manifest or lean-toolchain"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "name = \"b\"\n");
    }
}
