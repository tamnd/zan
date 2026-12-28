//! Plain `zan lock`: write the manifest again so that it matches the
//! lakefiles, and keep each pin that already matches.
//!
//! zan finds the differences as `zan lock --check` does. Then it runs the
//! resolver of `zan update` for the packages that differ, and keeps the
//! entry of each other package that the root requires. This is what
//! `lake update NAME...` does for those names. The entries that only a
//! dependency pins come again from the manifests of the dependencies, as
//! in Lake. A missing entry of a dependency or another packages directory
//! names no package: then zan keeps every pin of the root.
//!
//! `zan lock` writes the manifest only. It checks out nothing, runs no
//! `post_update` hook and does not change `lean-toolchain`. If the new
//! pins need another toolchain, it stops and names the `zan update`
//! command. Lake checks out the new pins at the next `lake build`.

use std::collections::BTreeSet;

use serde_json::json;
use zan_cli::args::{GlobalArgs, ResolverArg};
use zan_errors::{Code, Diagnostic};
use zan_imports::Name;
use zan_manifest::Manifest;

use super::{Drift, Inspection, inspect, note_project, notes, verdict};
use crate::Output;
use crate::pinned::Hold;
use crate::update::{self, Finish, HookMode, Job, Last, LazyGit, Rounds, Session, Style};

/// `zan lock`.
pub(super) fn write(global: &GlobalArgs, out: &Output) -> Result<(), Diagnostic> {
    if let Some(hold) = Hold::of(global) {
        return Err(hold
            .diagnostic("`zan lock` can change the manifest")
            .hint("Run `zan lock --check` to see the differences"));
    }
    update::with_session(global, out, |session| {
        let ws = session.ws().to_owned();
        let _lock = update::lock_workspace(&ws, out)?;
        update::recover(&ws, global, out)?;
        let seen = inspect(global, out)?;
        notes(&seen.report, seen.files(), seen.overrides, out);
        if seen.report.drift.is_empty() {
            out.data(json!({ "written": [] }));
            out.summary(&format!(
                "{}, so zan lock changes nothing",
                verdict(&seen.report, seen.files())
            ));
            note_project(session.cx, &ws);
            return Ok(());
        }
        let written = resolve(session, &seen, &mut |_, _| Ok(()), out)?;
        out.data(json!({ "written": written }));
        if out.mode() == zan_output::Mode::Json {
            return Ok(());
        }
        if written.is_empty() {
            out.summary(&format!("{} is up to date", seen.manifest));
        } else {
            out.summary(&format!(
                "wrote {}. zan checked out nothing: Lake checks out the new pins at the next `lake build`",
                written.join(" and ")
            ));
        }
        Ok(())
    })
}

/// The lock step of `zan sync`. The caller holds the lock of the
/// workspace. If the manifest does not match the lakefiles, zan chooses
/// the pins as `zan lock` does, runs `steps` with the result, and then
/// writes the manifest. So a kill before the write leaves the old
/// manifest, and the next sync starts again from it.
///
/// With `--locked` a difference is an error, and so it is with
/// `--offline`, because zan needs the network to choose the new pins.
/// Both errors come before zan uses the network.
pub(crate) fn sync_step(
    global: &GlobalArgs,
    steps: &mut Finish<'_>,
    out: &Output,
) -> Result<Synced, Diagnostic> {
    let seen = inspect(global, out)?;
    if seen.report.drift.is_empty() {
        return Ok(Synced {
            manifest: seen.manifest,
            written: Vec::new(),
        });
    }
    let files = seen.files();
    if global.locked || global.offline {
        let drift = seen.report.drift.iter().map(|d| d.to_diagnostic(files));
        let differ = format!("{} does not match {}", files.manifest, files.lakefile);
        return Err(if global.locked {
            drift.for_each(|d| out.warn_diagnostic(&d));
            Diagnostic::new(
                Code::ManifestOutOfDate,
                format!("{differ}, and --locked does not allow zan sync to change it"),
            )
            .hint("Run `zan sync` without --locked to write the new pins and check them out")
        } else {
            let error = Diagnostic::new(
                Code::OfflineMissing,
                format!("{differ}, and zan needs the network to choose the new pins"),
            );
            drift
                .fold(error, |error, d| error.detail(d.message()))
                .hint("Run the same command once without --offline")
        });
    }
    notes(&seen.report, files, seen.overrides, out);
    let written = update::with_session(global, out, |session| resolve(session, &seen, steps, out))?;
    Ok(Synced {
        manifest: seen.manifest,
        written,
    })
}

/// What the lock step of `zan sync` did.
#[derive(Debug)]
pub(crate) struct Synced {
    /// The manifest of the root, relative to it.
    pub(crate) manifest: String,
    /// The files that zan wrote. Empty if the manifest matched.
    pub(crate) written: Vec<String>,
}

/// Run the resolver for the packages that differ, keep each other pin,
/// and write the manifest. Gives the files that zan wrote.
fn resolve(
    session: &mut Session<'_>,
    seen: &Inspection,
    steps: &mut Finish<'_>,
    out: &Output,
) -> Result<Vec<String>, Diagnostic> {
    let differ = to_update(&seen.report.drift);
    // The resolver drops an entry whose `require` is in a condition that is
    // false now, as `lake update` does.
    let mut to_update = differ.clone();
    to_update.extend(seen.report.conditional.iter().cloned());
    let job = Job {
        to_update,
        update_toolchain: true,
        dry_run: false,
        hooks: HookMode::Skip,
        style: Style::Lock,
        // The manifest does not say which resolver wrote it.
        resolver: ResolverArg::Lake,
    };
    let mut written = Vec::new();
    let mut write_last = |last: &Last<'_>, git: &mut LazyGit<'_>| {
        steps(last, git)?;
        written = finish(last, &job, seen, out)?;
        Ok(())
    };
    match session.rounds(&job, None, &mut write_last, out)? {
        Rounds::Done => Ok(written),
        Rounds::Unknown { toolchain } => Err(Diagnostic::new(
            Code::NoDelegate,
            format!(
                "zan does not know the `lake update` of {toolchain}, so `zan lock` cannot choose the pins"
            ),
        )
        .hint(format!(
            "Run `{}`: it runs the real `lake update`, which also checks out the pins",
            command(&differ)
        ))),
    }
}

/// The packages that `zan lock` updates: each package that differs and
/// has an entry or a root `require`. The others keep their pins.
fn to_update(drift: &[Drift]) -> Vec<Name> {
    let mut names = Vec::new();
    for d in drift {
        let name = match d {
            Drift::NoEntry { name }
            | Drift::Url { name, .. }
            | Drift::Rev { name, .. }
            | Drift::Scope { name, .. }
            | Drift::Path { name, .. }
            | Drift::Copy { name, .. }
            | Drift::SubDir { name, .. }
            | Drift::Kind { name, .. }
            | Drift::Unreachable { name, .. } => name,
            // The manifest of the parent, or its `require`, gives a
            // missing entry of a dependency again. The other kinds name
            // no package.
            Drift::NoEntryOfDependency { .. }
            | Drift::NoManifest { .. }
            | Drift::PackagesDir { .. } => continue,
        };
        if !names.contains(name) {
            names.push(name.clone());
        }
    }
    names
}

/// The `zan update` command for `names`.
fn command(names: &[Name]) -> String {
    let mut command = "zan update".to_owned();
    for name in names {
        command.push(' ');
        command.push_str(&name.to_string_unescaped());
    }
    command
}

/// Write the manifest of the last round, and nothing else, and show the
/// changes. zan first checks that each entry that it had to keep is the
/// same. Gives the files that zan wrote.
fn finish(
    last: &Last<'_>,
    job: &Job,
    seen: &Inspection,
    out: &Output,
) -> Result<Vec<String>, Diagnostic> {
    let old = last
        .disk
        .start
        .manifest
        .bytes
        .as_deref()
        .and_then(|bytes| zan_manifest::parse(bytes).ok());
    let new = &last.resolution.manifest;
    if let Some(name) = moved(old.as_ref(), new, &job.to_update) {
        return Err(Diagnostic::new(
            Code::Invariant,
            format!(
                "zan lock: the resolver changed the entry of {}, which matches {}",
                name.to_string_unescaped(),
                seen.lakefile
            ),
        ));
    }
    let rows = update::changes(old.as_ref(), new, &last.resolution.origins);
    let written = update::write_files(last.disk.ws, &last.files(&[]))?;
    update::show_changes(&rows, out);
    Ok(written)
}

/// The first entry of the root that `zan lock` had to keep and whose pin
/// is not in `new`. An entry is kept if it is not inherited and not in
/// `to_update`.
fn moved<'m>(old: Option<&'m Manifest>, new: &Manifest, to_update: &[Name]) -> Option<&'m Name> {
    let updated: BTreeSet<&Name> = to_update.iter().collect();
    old?.packages
        .iter()
        .filter(|entry| !entry.inherited && !updated.contains(&entry.name))
        .find(|entry| {
            !new.packages
                .iter()
                .any(|e| e.name == entry.name && e.source == entry.source)
        })
        .map(|entry| &entry.name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(text: &str) -> Name {
        Name::from_strs([text])
    }

    #[test]
    fn only_the_packages_that_differ_are_updated() {
        let drift = [
            Drift::NoEntryOfDependency {
                name: name("c"),
                parent: name("a"),
            },
            Drift::Rev {
                name: name("a"),
                commit: "1".repeat(40),
                old: Some("v1".to_owned()),
                new: Some("v2".to_owned()),
            },
            Drift::SubDir {
                name: name("a"),
                old: None,
                new: Some("lib".to_owned()),
            },
            Drift::Unreachable {
                name: name("b"),
                inherited: false,
            },
            Drift::PackagesDir {
                old: None,
                new: "deps".to_owned(),
            },
        ];
        assert_eq!(to_update(&drift), [name("a"), name("b")]);
        assert_eq!(command(&to_update(&drift)), "zan update a b");
        assert_eq!(to_update(&drift[..1]), [] as [Name; 0]);
    }
}
