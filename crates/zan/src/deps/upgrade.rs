//! `zan upgrade`: move a package to a newer revision, and for Mathlib the
//! toolchain too, then build. zan keeps the change only if the build
//! works (8.5.6 of the spec).
//!
//! 1. The target. For Mathlib it is the newest release tag, and the
//!    toolchain is the `lean-toolchain` at that tag. Each other `require`
//!    that asks for the tag of the old toolchain, such as `v4.37.0`, gets
//!    its revision for the new toolchain by the rules of 8.4.4. For
//!    another package the target is its revision for the toolchain of the
//!    project by the same rules. `--to` gives the revision.
//! 2. zan changes the `rev` of these `require`s and resolves the packages
//!    as `zan update` does for them, with the new toolchain.
//! 3. zan saves the old lakefile, manifest and `lean-toolchain` in a
//!    journal (see [`crate::update::journal`]), then writes the new files
//!    and checks out the packages. Lake reads these files for the build.
//! 4. It gets the build files of Mathlib, and runs `lake build`.
//! 5. If a step fails, zan puts the old files and the old checkouts back
//!    and stops with Z0402. Else it removes the journal.
//! 6. It writes `.lake/zan/upgrade-report.json`.
//!
//! With `--no-build`, zan builds nothing, and removes the journal after the
//! checkouts. zan does not edit `lakefile.lean`: it names the lines to
//! change (Z0302).
//!
//! If the lakefile asks for the target already, zan looks at the rest of
//! the project. If that is not at the target, zan stops with Z0402 and
//! names the command that completes the upgrade.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{ExitCode, ExitStatus};

use serde_json::{Value, json};
use zan_cli::args::{CacheGetArgs, GlobalArgs, ResolverArg, UpgradeArgs};
use zan_errors::Diagnostic;
use zan_imports::Name;
use zan_manifest::{Manifest, Source as ManifestSource};
use zan_resolver::select::{self, ToolchainMatch, Wanted};
use zan_resolver::{ConfigLang, InputVer, Require, RequireSource, Source, Step};
use zan_version::lake::ToolchainVer;
use zan_workspace::{DEFAULT_PACKAGES_DIR, lake_name};

use super::{
    Error, FILES, Plan, change_line, config_of_text, open, show_choice, show_lines, write,
};
use crate::Output;
use crate::pinned::refuse;
use crate::update::{
    self, Ended, Given, HookMode, Job, Last, LazyGit, Rounds, Runner, Session, Snapshot, Start,
    Style, TOOLCHAIN_FILE, hooks, journal, known_revs, lock_workspace, with_session,
};

/// The name of Mathlib, the default package of `zan upgrade`.
const MATHLIB: &str = "mathlib";

/// The report of the last upgrade, relative to the workspace.
const REPORT: [&str; 3] = [".lake", "zan", "upgrade-report.json"];

/// `zan upgrade`.
pub(crate) fn run_upgrade(args: &UpgradeArgs, global: &GlobalArgs, out: &Output) -> ExitCode {
    update::exit(upgrade(args, global, out), out)
}

/// A `require` of the root, as `zan upgrade` needs it.
#[derive(Debug, Clone)]
struct Req {
    /// The name of the package.
    name: String,
    /// The revision that the `require` asks for.
    rev: Option<String>,
    /// The URL of the repository, if zan knows it.
    url: Option<String>,
    /// The package comes from a directory.
    from_dir: bool,
    /// The directory of the package in the repository.
    sub_dir: Option<String>,
}

/// A change of the revision of a `require`.
#[derive(Debug, Clone)]
struct Edit {
    /// The package.
    name: String,
    /// The revision before.
    old: Option<String>,
    /// The new revision.
    new: String,
}

/// What `zan upgrade` changes.
#[derive(Debug)]
struct Target {
    /// The package that the user named.
    name: String,
    /// Its new revision.
    rev: String,
    /// The toolchain of the new Mathlib, if it is not the toolchain of the
    /// project.
    toolchain: Option<ToolchainVer>,
    /// The `require`s to change: the package first. Empty if the lakefile
    /// asks for the target already.
    edits: Vec<Edit>,
}

fn upgrade(args: &UpgradeArgs, global: &GlobalArgs, out: &Output) -> Result<Ended, Diagnostic> {
    refuse("upgrade", FILES, global)?;
    with_session(global, out, |session| {
        if session.found.lang == ConfigLang::Lean {
            return match lean_lines(session, args, out)? {
                Some(error) => Err(error.into()),
                None => Ok(Ended::Done),
            };
        }
        let ws = session.ws().to_owned();
        let config_file = session.found.config_file();
        let _lock = lock_workspace(&ws, out)?;
        let opened = open(session, config_file, out)?;
        let manifest = opened
            .start
            .manifest
            .bytes
            .as_deref()
            .and_then(|bytes| zan_manifest::parse(bytes).ok());
        let reqs: Vec<Req> = opened
            .config
            .requires
            .iter()
            .map(|r| req_of_toml(r, manifest.as_ref(), session.url_map))
            .collect();
        let have = ToolchainVer::parse(&opened.active.name.to_string());
        let urls = update::user_urls(&opened.config.requires, session.url_map);
        let target = session.with_source(&opened.active, urls, |source| {
            choose(args, &reqs, manifest.as_ref(), &have, source, out)
        })?;
        let Some(target) = target else {
            return Ok(Ended::Done);
        };
        if target.edits.is_empty() {
            at_target(session, &target, &opened.start, manifest.as_ref(), out)?;
            return Ok(Ended::Done);
        }
        let mut edited = opened.file;
        let mut lines = Vec::new();
        for edit in &target.edits {
            let next = edited
                .set_require_rev(&edit.name, &edit.new)
                .map_err(|e| e.to_diagnostic())?;
            lines.extend(change_line(&edit.name, config_file, &next.change));
            edited = next.file;
        }
        let text = edited.to_string();
        let names = target.names();
        let plan = Plan {
            lakefile: &opened.lakefile,
            text: &text,
            lines,
            names: names.join(" "),
            command: "upgrade",
            added: &[],
        };
        let build = !args.no_build;
        let job = job_of(args, &names);
        let file = &plan.lakefile.rel;
        let root = |toolchain: &str| config_of_text(file, plan.text, toolchain);
        let given = Given {
            root: &root,
            start: opened.start,
            toolchain: target.toolchain.as_ref().map(ToString::to_string),
        };
        let upgrading = Upgrading {
            plan: &plan,
            job: &job,
            target: &target,
            have: &have,
            build,
            global,
            out,
        };
        let mut ended = Ended::Done;
        let mut finish = |last: &Last<'_>, git: &mut LazyGit<'_>| {
            if args.dry_run {
                upgrading.dry_run(last);
            } else {
                ended = upgrading.apply(last, git)?;
            }
            Ok(())
        };
        match session.rounds(&job, Some(given), &mut finish, out)? {
            Rounds::Done => Ok(ended),
            Rounds::Unknown { toolchain } => Err(Error::UnknownRules {
                toolchain,
                command: "upgrade",
                names: plan.names.clone(),
            }
            .into()),
        }
    })
}

/// The update of the packages `names`. Before a build, zan gets the
/// Mathlib cache itself, so the hook of Mathlib does not run.
fn job_of(args: &UpgradeArgs, names: &[String]) -> Job {
    Job {
        to_update: names.iter().map(|n| lake_name(n)).collect(),
        update_toolchain: true,
        dry_run: args.dry_run,
        hooks: if args.no_build {
            HookMode::Run
        } else {
            HookMode::CacheNext
        },
        style: Style::Plain,
        resolver: ResolverArg::Lake,
    }
}

impl Target {
    /// The names of the `require`s that change.
    fn names(&self) -> Vec<String> {
        self.edits.iter().map(|e| e.name.clone()).collect()
    }
}

/// The revision that a `require` of `lakefile.toml` asks for.
fn rev_of(require: &Require) -> Option<&str> {
    match (&require.source, &require.version) {
        (Some(RequireSource::Git { rev: Some(rev), .. }), _) | (_, InputVer::Git(rev)) => Some(rev),
        _ => None,
    }
}

/// The [`Req`] of a `require` of `lakefile.toml`. The URL is the one of
/// `LAKE_PKG_URL_MAP`, else the one of the `require`, else the one of the
/// manifest.
fn req_of_toml(
    require: &Require,
    manifest: Option<&Manifest>,
    url_map: &BTreeMap<Name, String>,
) -> Req {
    let name = require.pretty_name();
    let (url, sub_dir) = match &require.source {
        Some(RequireSource::Path { .. }) => (None, None),
        Some(RequireSource::Git { url, sub_dir, .. }) => (Some(url.clone()), sub_dir.clone()),
        None => entry_place(manifest, &require.name),
    };
    Req {
        url: url_map.get(&require.name).cloned().or(url),
        rev: rev_of(require).map(str::to_owned),
        from_dir: matches!(require.source, Some(RequireSource::Path { .. })),
        sub_dir,
        name,
    }
}

/// The URL and the `subDir` of the Git package `name` in the manifest.
fn entry_place(manifest: Option<&Manifest>, name: &Name) -> (Option<String>, Option<String>) {
    let entry = manifest.and_then(|m| m.packages.iter().find(|e| e.name == *name));
    match entry.map(|e| &e.source) {
        Some(ManifestSource::Git { url, sub_dir, .. }) => (Some(url.clone()), sub_dir.clone()),
        _ => (None, None),
    }
}

/// The name of the package to upgrade: the argument, or Mathlib.
fn wanted_name(
    args: &UpgradeArgs,
    reqs: &[Req],
    manifest: Option<&Manifest>,
) -> Result<String, Error> {
    let name = match &args.package {
        Some(name) => name.clone(),
        None if reqs.iter().any(|r| r.name == MATHLIB) => MATHLIB.to_owned(),
        None => return Err(Error::NoTarget),
    };
    if reqs.iter().any(|r| r.name == name) {
        return Ok(name);
    }
    let inherited = manifest.is_some_and(|m| m.packages.iter().any(|e| e.name == lake_name(&name)));
    Err(Error::NotRequired { name, inherited })
}

/// Choose the target and the other `require`s to change, and show them.
/// There is no edit if the lakefile asks for the target already. `None` if
/// zan must change nothing.
fn choose(
    args: &UpgradeArgs,
    reqs: &[Req],
    manifest: Option<&Manifest>,
    have: &ToolchainVer,
    source: &mut dyn Source,
    out: &Output,
) -> Result<Option<Target>, Diagnostic> {
    let name = wanted_name(args, reqs, manifest)?;
    let main = reqs
        .iter()
        .find(|r| r.name == name)
        .ok_or(Error::NoTarget)?;
    let url = main.url.as_deref().ok_or_else(|| Error::NoRepo {
        name: name.clone(),
        from_dir: main.from_dir,
    })?;
    let mathlib = name.eq_ignore_ascii_case(MATHLIB);
    let wanted = Wanted {
        name: &name,
        url,
        sub_dir: main.sub_dir.as_deref(),
        versions: &[],
        mathlib,
    };
    let failed = |e: select::SelectError| e.to_diagnostic();
    let (rev, toolchain) = match (&args.to, mathlib) {
        (Some(rev), _) => {
            let at = select::at_rev(&wanted, rev, source).map_err(failed)?;
            (rev.clone(), at.and_then(|n| n.toolchain))
        }
        (None, true) => {
            let newest = select::newest_release(&wanted, source).map_err(failed)?;
            (newest.rev, newest.toolchain)
        }
        (None, false) => {
            let choice =
                select::select(&wanted, have, ToolchainMatch::default(), source).map_err(failed)?;
            for notice in &choice.notices {
                match notice.to_diagnostic() {
                    Some(diagnostic) => out.warn_diagnostic(&diagnostic),
                    None => out.note(&notice.to_string()),
                }
            }
            (choice.rev, choice.toolchain)
        }
    };
    // Only Mathlib moves the toolchain.
    let toolchain = toolchain.filter(|t| mathlib && t != have);
    if let Some(t) = &toolchain
        && t.lt(have)
        && args.to.is_none()
    {
        out.summary(&format!(
            "{name} needs {have} now, and its newest release {rev} needs the older {t}, so zan changed nothing"
        ));
        return Ok(None);
    }
    match &toolchain {
        Some(t) => out.summary(&format!(
            "Target: {name} {rev} (toolchain {t}, from {have})"
        )),
        None => out.summary(&format!("Target: {name} {rev}")),
    }
    let mut edits = Vec::new();
    if main.rev.as_deref() != Some(rev.as_str()) {
        edits.push(Edit {
            name: name.clone(),
            old: main.rev.clone(),
            new: rev.clone(),
        });
    }
    if let Some(new) = &toolchain {
        follow(&name, reqs, have, new, source, &mut edits, out)?;
    }
    Ok(Some(Target {
        name,
        rev,
        toolchain,
        edits,
    }))
}

/// The lakefile asks for `target` already: say so, if the rest of the
/// project is at the target too. A `zan update` that a kill stopped, or an
/// edit of the lakefile, can leave it half changed. Then zan names the
/// command that completes it.
///
/// # Errors
///
/// `lean-toolchain`, the manifest or a checkout is not at the target.
fn at_target(
    session: &mut Session<'_>,
    target: &Target,
    start: &Start,
    manifest: Option<&Manifest>,
    out: &Output,
) -> Result<(), Diagnostic> {
    let Target { name, rev, .. } = target;
    let mut wrong = Vec::new();
    let mut fix = format!("Run `zan update {name}` to complete the upgrade");
    if let Some(new) = &target.toolchain {
        let file = start.toolchain.bytes.as_deref().unwrap_or_default();
        let old = ToolchainVer::from_file(&String::from_utf8_lossy(file));
        if old != *new {
            wrong.push(format!("{TOOLCHAIN_FILE} does not have {new}"));
            // `zan update` moves the toolchain only to a newer one.
            if !old.lt(new) {
                fix = format!("Write {new} to {TOOLCHAIN_FILE}, then run `zan update {name}`");
            }
        }
    }
    let lake = lake_name(name);
    let entry = manifest.and_then(|m| m.packages.iter().find(|e| e.name == lake));
    let pinned = entry.is_some_and(|e| match &e.source {
        ManifestSource::Git { input_rev, .. } => input_rev.as_deref() == Some(rev),
        ManifestSource::Path { .. } => false,
    });
    if !pinned {
        wrong.push(format!("{} does not have {name} {rev}", start.manifest.rel));
    }
    if wrong.is_empty()
        && let Some(manifest) = manifest
    {
        let away = clones_away(session, manifest)?;
        if !away.is_empty() {
            wrong.push(format!(
                "these checkouts are not at their revisions in {}: {}",
                start.manifest.rel,
                away.join(", ")
            ));
            "Run `zan sync` to complete the upgrade".clone_into(&mut fix);
        }
    }
    if wrong.is_empty() {
        out.data(json!({ "package": name, "rev": rev, "applied": false }));
        out.summary(&format!(
            "{name} asks for {rev} already, so zan changed nothing"
        ));
        return Ok(());
    }
    Err(Error::Unfinished {
        name: name.clone(),
        rev: rev.clone(),
        wrong,
        fix,
    }
    .into())
}

/// The Git packages of `manifest` that are not at their revisions in the
/// packages directory. If the directory has none of them, there are no
/// checkouts yet, and the list is empty.
fn clones_away(session: &mut Session<'_>, manifest: &Manifest) -> Result<Vec<String>, Diagnostic> {
    let ws = session.ws().to_owned();
    let packages_dir = zan_resolver::path::normalize(
        manifest
            .packages_dir
            .as_deref()
            .unwrap_or(DEFAULT_PACKAGES_DIR),
    );
    let (names, steps): (Vec<String>, Vec<Step>) = manifest
        .packages
        .iter()
        .filter_map(|entry| {
            let ManifestSource::Git { url, rev, .. } = &entry.source else {
                return None;
            };
            let name = entry.name.to_string_unescaped();
            let step = Step::Checkout {
                dir: zan_resolver::path::join(&packages_dir, &name),
                url: url.clone(),
                commit: rev.clone(),
            };
            Some((name, step))
        })
        .unzip();
    let dirs = |step: &Step| match step {
        Step::Checkout { dir, .. } => ws.join(dir).is_dir(),
        _ => false,
    };
    if !steps.iter().any(dirs) {
        return Ok(Vec::new());
    }
    let changing = update::changing(&ws, &mut session.git, &steps)?;
    Ok(names
        .into_iter()
        .zip(&steps)
        .filter(|(_, step)| changing.contains(step))
        .map(|(name, _)| name)
        .collect())
}

/// For a new toolchain `new`: each other `require` that asks for the
/// release tag of the toolchain `have` gets the revision for `new` by the
/// rules of 8.4.4, as in `require batteries @ "v4.37.0"`.
fn follow(
    name: &str,
    reqs: &[Req],
    have: &ToolchainVer,
    new: &ToolchainVer,
    source: &mut dyn Source,
    edits: &mut Vec<Edit>,
    out: &Output,
) -> Result<(), Diagnostic> {
    let ToolchainVer::Release(old) = have else {
        return Ok(());
    };
    let old_tag = format!("v{old}");
    for req in reqs {
        if req.name == name || req.rev.as_deref() != Some(old_tag.as_str()) {
            continue;
        }
        let Some(url) = req.url.as_deref() else {
            continue;
        };
        let wanted = Wanted {
            name: &req.name,
            url,
            sub_dir: req.sub_dir.as_deref(),
            versions: &[],
            mathlib: false,
        };
        let choice = select::select(&wanted, new, ToolchainMatch::Strict, source).map_err(|e| {
            e.to_diagnostic().hint(format!(
                "{} asks for {old_tag}, the tag of the old toolchain. Give it a revision for {new} in the lakefile, then run `zan upgrade` again",
                req.name
            ))
        })?;
        show_choice(&req.name, &zan_git::redact(url), &choice, out);
        if choice.rev != old_tag {
            edits.push(Edit {
                name: req.name.clone(),
                old: Some(old_tag.clone()),
                new: choice.rev,
            });
        }
    }
    Ok(())
}

/// For a `lakefile.lean` root: choose the target, and give the lines to
/// change as an error. `None` if there is nothing to change.
fn lean_lines(
    session: &mut Session<'_>,
    args: &UpgradeArgs,
    out: &Output,
) -> Result<Option<Error>, Diagnostic> {
    let ws = session.ws().to_owned();
    let file = session.found.config_file();
    let text = Snapshot::take(&ws, file)?
        .bytes
        .map_or_else(String::new, |bytes| {
            String::from_utf8_lossy(&bytes).into_owned()
        });
    let manifest = Snapshot::take(&ws, zan_manifest::DEFAULT_MANIFEST_FILE)?
        .bytes
        .and_then(|bytes| zan_manifest::parse(&bytes).ok());
    let found = zan_lakefile::lean_requires(&text).unwrap_or_default();
    let reqs: Vec<Req> = found
        .iter()
        .filter_map(|r| {
            let name = r.name.as_ref()?.plain();
            let lake = lake_name(&name);
            let (url, sub_dir) = entry_place(manifest.as_ref(), &lake);
            Some(Req {
                url: session.url_map.get(&lake).cloned().or(url),
                rev: r.rev.clone(),
                from_dir: false,
                sub_dir,
                name,
            })
        })
        .collect();
    let active = session.active()?;
    let have = ToolchainVer::parse(&active.name.to_string());
    let urls = update::user_urls(&[], session.url_map);
    let target = session.with_source(&active, urls, |source| {
        choose(args, &reqs, manifest.as_ref(), &have, source, out)
    })?;
    let Some(target) = target else {
        return Ok(None);
    };
    if target.edits.is_empty() {
        let start = Start {
            manifest: Snapshot::take(&ws, zan_manifest::DEFAULT_MANIFEST_FILE)?,
            toolchain: Snapshot::take(&ws, TOOLCHAIN_FILE)?,
        };
        at_target(session, &target, &start, manifest.as_ref(), out)?;
        return Ok(None);
    }
    let mut lines: Vec<String> = target
        .edits
        .iter()
        .map(|edit| {
            let old = edit.old.as_deref().unwrap_or_default();
            match zan_lakefile::set_lean_require_rev(file, &text, &edit.name, old, &edit.new) {
                Ok(done) => format!("{file}:{}: {}: {}", done.line, edit.name, done.change),
                Err(e) => {
                    let place = e
                        .line
                        .or_else(|| {
                            found
                                .iter()
                                .find(|r| r.name.as_ref().is_some_and(|n| n.plain() == edit.name))
                                .map(|r| r.line)
                        })
                        .map_or_else(String::new, |line| format!(":{line}"));
                    format!(
                        "{file}{place}: {}: set the revision to \"{}\"",
                        edit.name, edit.new
                    )
                }
            }
        })
        .collect();
    if let Some(toolchain) = &target.toolchain {
        lines.push(format!("{TOOLCHAIN_FILE}: set it to {toolchain}"));
    }
    Ok(Some(Error::LeanUpgrade {
        lines,
        names: target.names().join(" "),
    }))
}

/// What zan writes to `.lake/zan/upgrade-report.json`.
struct Report {
    /// The report, as zan writes it.
    json: Value,
}

impl Report {
    /// Set the result of the build and whether the change stays.
    fn ended(&mut self, build: &str, applied: bool) {
        self.json["build"] = json!(build);
        self.json["applied"] = json!(applied);
    }

    /// Write the report, which is also the result with `--json`. A failure
    /// is a warning: the report is only a record.
    fn write(&self, ws: &Path, out: &Output) {
        out.data(self.json.clone());
        let path = REPORT
            .iter()
            .fold(ws.to_path_buf(), |path, part| path.join(part));
        let text = format!("{:#}\n", self.json);
        if let Err(e) = zan_fs::write_atomic(&path, text.as_bytes()) {
            out.warn(&format!("zan could not write {}: {e}", path.display()));
        }
    }
}

/// Why the upgrade did not apply.
enum Failure {
    /// A step of zan failed.
    Step(Diagnostic),
    /// Lake failed.
    Lake {
        /// What ran, such as `` `lake build` ``.
        what: &'static str,
        /// Its exit status.
        status: ExitStatus,
    },
}

/// What the last round of `zan upgrade` needs.
struct Upgrading<'u> {
    /// The new lakefile.
    plan: &'u Plan<'u>,
    /// The job of the resolver.
    job: &'u Job,
    /// The target.
    target: &'u Target,
    /// The toolchain of the project at the start.
    have: &'u ToolchainVer,
    /// Run `lake build`.
    build: bool,
    /// The global options.
    global: &'u GlobalArgs,
    /// Where the messages go.
    out: &'u Output,
}

impl Upgrading<'_> {
    /// The rows of the table of the packages that change.
    fn rows(last: &Last<'_>) -> Vec<update::Change> {
        let old = last
            .disk
            .start
            .manifest
            .bytes
            .as_deref()
            .and_then(|bytes| zan_manifest::parse(bytes).ok());
        update::changes(
            old.as_ref(),
            &last.resolution.manifest,
            &last.resolution.origins,
        )
    }

    /// The report of the upgrade, before the build.
    fn report(&self, last: &Last<'_>) -> Report {
        let rows = Self::rows(last);
        let json = json!({
            "package": self.target.name,
            "rev": self.target.rev,
            "toolchain": {
                "old": self.have.to_string(),
                "new": last.toolchain,
            },
            "requires": self.target.edits.iter().map(|e| json!({
                "name": e.name,
                "old": e.old,
                "new": e.new,
            })).collect::<Vec<_>>(),
            "packages": rows.iter().map(|row| json!({
                "name": row.package,
                "old": row.old.as_ref().map(update::pin_of),
                "new": row.new.as_ref().map(update::pin_of),
                "why": row.why,
            })).collect::<Vec<_>>(),
            "build": if self.build { "not-run" } else { "skipped" },
            "applied": !self.build,
        });
        Report { json }
    }

    /// Show what the upgrade would change, and change nothing.
    fn dry_run(&self, last: &Last<'_>) {
        let out = self.out;
        show_lines(&self.plan.lines, out);
        update::show_changes(&Self::rows(last), out);
        for file in last.files(&[self.plan.new_lakefile()]) {
            if file.old != Some(file.bytes) {
                out.summary(&format!("would write {}", file.rel));
            }
        }
        if self.build {
            out.summary(&format!("would run `lake build` with {}", last.toolchain));
        }
        let mut report = self.report(last);
        report.ended("not-run", false);
        out.data(report.json);
    }

    /// Write the files and check out the packages. With a build, zan
    /// then gets the build files and builds. If a step fails, zan puts the
    /// old state back.
    ///
    /// The journal is there until the packages are complete, also with
    /// `--no-build`. Else a kill in the checkouts leaves the new files with
    /// old packages, and the next `zan upgrade` finds the package at its
    /// target and does not repair them.
    fn apply(&self, last: &Last<'_>, git: &mut LazyGit<'_>) -> Result<Ended, Diagnostic> {
        let (ws, out) = (last.disk.ws, self.out);
        hooks::check(last, self.job, self.global)?;
        let mut report = self.report(last);
        journal::begin(ws, &last.files(&[self.plan.new_lakefile()]))?;
        let failure = match write(last, git, self.plan, out) {
            Ok(written) => {
                update::show_changes(&Self::rows(last), out);
                if !self.build {
                    let ended = hooks::run(last, self.job, &written, self.global, out);
                    journal::end(ws)?;
                    let ended = ended?;
                    report.write(ws, out);
                    return Ok(ended);
                }
                self.build_steps(last, &written).err()
            }
            Err(diagnostic) => Some(Failure::Step(diagnostic)),
        };
        let Some(failure) = failure else {
            journal::end(ws)?;
            report.ended("ok", true);
            report.write(ws, out);
            out.summary(&format!(
                "Upgraded {} to {}",
                self.target.name, self.target.rev
            ));
            return Ok(Ended::Done);
        };
        let back = roll_back(last, git, out);
        report.ended("failed", false);
        report.write(ws, out);
        Err(match failure {
            Failure::Step(diagnostic) => diagnostic.detail(back),
            Failure::Lake { what, status } => Error::NotApplied {
                name: self.target.name.clone(),
                rev: self.target.rev.clone(),
                reason: format!("{what} failed ({status})"),
                back,
            }
            .into(),
        })
    }

    /// Run the hooks, get the build files of Mathlib, and run
    /// `lake build`.
    fn build_steps(&self, last: &Last<'_>, written: &[String]) -> Result<(), Failure> {
        let (ws, global, out) = (last.disk.ws, self.global, self.out);
        let ended = hooks::run(last, self.job, written, global, out).map_err(Failure::Step)?;
        if let Ended::Lake(status) = ended
            && !status.success()
        {
            return Err(Failure::Lake {
                what: "`lake update` for the `post_update` hooks",
                status,
            });
        }
        let mathlib = lake_name(MATHLIB);
        let packages = &last.resolution.manifest.packages;
        if packages.iter().any(|e| e.name == mathlib) {
            let args = CacheGetArgs {
                items: Vec::new(),
                service: None,
                rev: None,
                mathlib: true,
                lake: false,
                force: false,
                needed: false,
            };
            crate::cache_get::get_in(ws, &args, None, &[], global, out).map_err(Failure::Step)?;
        }
        out.summary(&format!("Running `lake build` with {}", last.toolchain));
        let status = crate::proxy::lake_in(ws, Some(last.toolchain), &["build"], global)
            .map_err(Failure::Step)?;
        if status.success() {
            Ok(())
        } else {
            Err(Failure::Lake {
                what: "`lake build`",
                status,
            })
        }
    }
}

/// Put back the old files and the old checkouts. Gives the line that says
/// what zan did, for the error.
fn roll_back(last: &Last<'_>, git: &mut LazyGit<'_>, out: &Output) -> String {
    let disk = last.disk;
    let back = match journal::roll_back(disk.ws, journal::Author::ThisRun) {
        Ok(back) => back,
        Err(e) => {
            return format!(
                "zan could not put back the old files: {}",
                Diagnostic::from(e).message()
            );
        }
    };
    let packages_dir = &disk.root.packages_dir;
    let old = disk
        .start
        .manifest
        .bytes
        .as_deref()
        .and_then(|bytes| zan_manifest::parse(bytes).ok());
    // The clones are at the commits of the new manifest now.
    let known = known_revs(Some(last.resolution.text.as_bytes()), packages_dir);
    let mut runner = Runner::new(disk.ws, packages_dir, git, disk.user_urls, &known);
    let mut failed = Vec::new();
    for entry in old.iter().flat_map(|m| &m.packages) {
        let ManifestSource::Git { url, rev, .. } = &entry.source else {
            continue;
        };
        let dir = zan_resolver::path::join(packages_dir, &entry.name.to_string_unescaped());
        let step = Step::Checkout {
            dir: dir.clone(),
            url: url.clone(),
            commit: rev.clone(),
        };
        if runner.run(&step).is_err() {
            failed.push(dir);
        }
    }
    for warning in &runner.warnings {
        out.warn_diagnostic(warning);
    }
    let files = if back.is_empty() {
        "zan changed no file".to_owned()
    } else {
        format!("zan put back the old {}", back.join(", "))
    };
    if failed.is_empty() {
        files
    } else {
        format!(
            "{files}. zan could not check out {} again: `lake build` does it",
            failed.join(", ")
        )
    }
}
