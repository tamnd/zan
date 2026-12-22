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

use zan_cli::args::GlobalArgs;
use zan_errors::{Code, Diagnostic};
use zan_imports::Name;
use zan_manifest::Manifest;

use super::{Drift, Inspection, inspect, notes, verdict};
use crate::Output;
use crate::update::{self, HookMode, Job, Last, LazyGit, Rounds, Style};

/// `zan lock`.
pub(super) fn write(global: &GlobalArgs, out: &Output) -> Result<(), Diagnostic> {
    if global.locked {
        return Err(Diagnostic::new(
            Code::ManifestOutOfDate,
            "`zan lock` can change the manifest, and `--locked` does not allow a change",
        )
        .hint("Run `zan lock --check` to see the differences"));
    }
    update::with_session(global, |session| {
        let ws = session.ws().to_owned();
        let _lock = update::lock_workspace(&ws, out)?;
        update::recover(&ws, out)?;
        let seen = inspect(global, out)?;
        notes(&seen.report, seen.files(), seen.overrides, out);
        if seen.report.drift.is_empty() {
            out.summary(&format!(
                "{}, so zan lock changes nothing",
                verdict(&seen.report, seen.files())
            ));
            return Ok(());
        }
        let job = Job {
            to_update: to_update(&seen.report.drift),
            update_toolchain: true,
            dry_run: false,
            hooks: HookMode::Skip,
            style: Style::Lock,
        };
        let mut write_last = |last: &Last<'_>, _: &mut LazyGit<'_>| finish(last, &job, &seen, out);
        match session.rounds(&job, None, &mut write_last, out)? {
            Rounds::Done => Ok(()),
            Rounds::Unknown { toolchain } => Err(Diagnostic::new(
                Code::NoDelegate,
                format!(
                    "zan does not know the `lake update` of {toolchain}, so `zan lock` cannot choose the pins"
                ),
            )
            .hint(format!(
                "Run `{}`: it runs the real `lake update`, which also checks out the pins",
                command(&job.to_update)
            ))),
        }
    })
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

/// Write the manifest of the last round, and nothing else. zan first
/// checks that each entry that it had to keep is the same.
fn finish(last: &Last<'_>, job: &Job, seen: &Inspection, out: &Output) -> Result<(), Diagnostic> {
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
