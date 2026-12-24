//! The `post_update` hooks of packages (spec 8.5.7).
//!
//! A `lakefile.lean` can declare `post_update` hooks, and `lake update`
//! runs them for each package of the workspace. A hook is Lean code, so
//! zan does not run it itself. After `zan update`, `zan add` or
//! `zan remove` changed the manifest, zan runs `lake update` with the new
//! manifest in place. zan names packages that Lake resolves to the commits
//! that zan wrote, so Lake writes the same manifest and only runs the
//! hooks. zan runs no hook that `lake update` would not run.
//!
//! Lake updates the packages that it gets on the command line, and keeps
//! the commits of the others. zan gives it the packages that zan updated
//! and that the new manifest has. Else zan gives a root dependency that
//! Lake cannot move: a path dependency, or a Git dependency that asks for
//! its commit. After an update of all packages, any root dependency is
//! enough when there is no such dependency. After `zan remove`, the new
//! manifest does not have the packages, so with no such dependency, zan
//! does not run the hooks, and says so.
//!
//! The hook of Mathlib only gets the build cache. zan does not run it,
//! and Lake does not run it either (`MATHLIB_NO_CACHE_ON_UPDATE=1`). zan
//! says to run `zan cache get` in its place.
//!
//! With `--resolver pubgrub`, zan first finds out what `lake update`
//! chooses. If that is another manifest, zan does not run the hooks, and
//! says so.
//!
//! zan counts the hooks with the probe. When the probe cannot run, for
//! example on Windows, Lake's `translate-config` reads the lakefile, and
//! its answer has no hooks. zan then does not know if the package has
//! hooks, so it runs `lake update` as for a package with hooks, and Lake
//! runs the hooks if there are any. zan says this in a note. If zan
//! cannot count the hooks of Mathlib, it acts as if Mathlib has its hook.
//!
//! zan reads `LAKE_SANDBOX` with the rules of `zan_probe::SandboxAsk`.
//! When the user asks for a sandbox, `lake update` gets the variable too.
//! The Lake of v4.38 and later then runs the hooks in its sandbox, so zan
//! runs it. An older Lake ignores the variable and would run the hooks
//! outside a sandbox. Then zan stops with Z0318 from
//! `zan_probe::check_unsandboxed` before it writes anything.
//!
//! `lake update` also asks the remotes of the packages. So an offline zan
//! does not run the hooks. It names the packages with hooks and gives the
//! command that runs them later.
//!
//! If a branch moved while Lake ran, Lake can write another manifest. zan
//! keeps the files of Lake and names the packages that changed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::ExitStatus;

use zan_cli::args::GlobalArgs;
use zan_errors::Diagnostic;
use zan_imports::Name;
use zan_manifest::{Manifest, PackageEntry, Source};
use zan_probe::{SandboxAsk, Toolchain, Unsandboxed};
use zan_resolver::Resolution;
use zan_workspace::lake_name;

use super::{Ended, HookMode, Job, Last, TOOLCHAIN_FILE};
use crate::Output;

/// The name of Mathlib, whose hook only gets the build cache.
pub(super) const MATHLIB: &str = "mathlib";

/// The variable that stops the hook of Mathlib before it gets the build
/// cache. The first tag of Mathlib with the hook, v4.3.0-rc2, knows it.
pub(crate) const NO_CACHE: (&str, &str) = ("MATHLIB_NO_CACHE_ON_UPDATE", "1");

/// The packages of a new manifest that have `post_update` hooks.
#[derive(Debug, Default, PartialEq, Eq)]
struct Hooks {
    /// Whether Mathlib has a hook. zan does not run it.
    mathlib: bool,
    /// The other packages with hooks, and the number of hooks of each.
    /// `None` means that zan could not count them.
    others: Vec<(String, Option<u64>)>,
}

impl Hooks {
    /// The packages in `names` (the packages of the new manifest and the
    /// root) that have hooks, from the counts of the probe in `counts`.
    fn of(counts: &BTreeMap<String, Option<u64>>, names: &BTreeSet<String>) -> Hooks {
        let mut hooks = Hooks::default();
        for (name, &count) in counts {
            if count == Some(0) || !names.contains(name) {
                continue;
            }
            if name == MATHLIB {
                hooks.mathlib = true;
            } else {
                hooks.others.push((name.clone(), count));
            }
        }
        hooks
    }

    /// The hooks of the packages of the last round.
    fn of_last(last: &Last<'_>) -> Hooks {
        Hooks::of_manifest(last.hooks, &last.resolution.manifest)
    }

    /// The hooks of the packages of `manifest` and of its root.
    fn of_manifest(counts: &BTreeMap<String, Option<u64>>, manifest: &Manifest) -> Hooks {
        let packages = manifest.packages.iter().map(|p| &p.name);
        let names = packages.chain([&manifest.name]);
        Hooks::of(counts, &names.map(Name::to_string_unescaped).collect())
    }

    /// The packages with their counts, for example `proofwidgets (1)`.
    fn list(&self) -> String {
        let parts: Vec<String> = self
            .others
            .iter()
            .map(|(name, count)| match count {
                Some(count) => format!("{name} ({count})"),
                None => format!("{name} (unknown)"),
            })
            .collect();
        parts.join(", ")
    }

    /// The note about the packages whose hooks zan could not count, if
    /// there are any.
    fn unknown_note(&self) -> Option<String> {
        let unknown: Vec<String> = self
            .others
            .iter()
            .filter(|(_, count)| count.is_none())
            .map(|(name, _)| format!("`{name}`"))
            .collect();
        if unknown.is_empty() {
            return None;
        }
        Some(format!(
            "zan could not count the post_update hooks of {}, because Lake's `translate-config` read the lakefile in place of the probe; Lake runs the hooks if there are any",
            unknown.join(", ")
        ))
    }
}

/// Whether there are hooks that zan runs through Lake.
pub(crate) fn any(counts: &BTreeMap<String, Option<u64>>, resolution: &Resolution) -> bool {
    !Hooks::of_manifest(counts, &resolution.manifest)
        .others
        .is_empty()
}

/// Whether the last round changes the manifest.
fn changes_manifest(last: &Last<'_>) -> bool {
    last.disk.start.manifest.bytes.as_deref() != Some(last.resolution.text.as_bytes())
}

/// The arguments of the `lake update` that runs the hooks for `packages`.
fn update_args<'p>(packages: &'p [String], job: &Job) -> Vec<&'p str> {
    let mut args = vec!["update"];
    args.extend(packages.iter().map(String::as_str));
    if !job.update_toolchain {
        args.push("--keep-toolchain");
    }
    args
}

/// The warning of an offline zan, with the command that runs the hooks.
fn offline_warning(hooks: &Hooks, args: &[&str]) -> String {
    format!(
        "zan is offline, so it did not run the post_update hooks of {}. Run `lake {}` when you have a network",
        hooks.list(),
        args.join(" ")
    )
}

/// Stop before zan writes anything if Lake would run the hooks outside a
/// sandbox that the user asks for.
pub(crate) fn check(last: &Last<'_>, job: &Job, global: &GlobalArgs) -> Result<(), Diagnostic> {
    let hooks = Hooks::of_last(last);
    let Some((package, _)) = hooks.others.first() else {
        return Ok(());
    };
    if global.offline
        || job.hooks == HookMode::Skip
        || !changes_manifest(last)
        || lake_packages(last, job).is_none()
    {
        return Ok(());
    }
    sandbox_check(SandboxAsk::from_env(), package, last.disk.ws, || {
        let dir = crate::proxy::toolchain_dir(last.cx, global, last.active)?;
        Toolchain::open(dir).map_err(|e| e.to_diagnostic())
    })
}

/// [`check`] for the answer `ask`, the first package with hooks and the
/// workspace `ws`. zan opens the toolchain with `toolchain` only when the
/// user asks for a sandbox.
fn sandbox_check(
    ask: SandboxAsk,
    package: &str,
    ws: &Path,
    toolchain: impl FnOnce() -> Result<Toolchain, Diagnostic>,
) -> Result<(), Diagnostic> {
    if ask == SandboxAsk::Off {
        return Ok(());
    }
    let toolchain = toolchain()?;
    if zan_probe::lake_has_sandbox(&toolchain) {
        // Lake gets `LAKE_SANDBOX` and runs the hooks in its sandbox.
        return Ok(());
    }
    let run = Unsandboxed {
        package,
        dir: ws,
        command: "update",
    };
    zan_probe::check_unsandboxed(ask, &toolchain, &run).map_err(|e| e.to_diagnostic())
}

/// Show what a run without `--dry-run` would do with the hooks.
pub(crate) fn show_plan(last: &Last<'_>, job: &Job, global: &GlobalArgs, out: &Output) {
    let hooks = Hooks::of_last(last);
    if job.hooks == HookMode::Skip || hooks.others.is_empty() || !changes_manifest(last) {
        return;
    }
    if lake_packages(last, job).is_none() {
        out.summary(&format!(
            "would not run the post_update hooks of {}, because each `lake update` that runs them can also move a package",
            hooks.list()
        ));
        return;
    }
    if global.offline {
        out.summary(&format!(
            "would not run the post_update hooks of {}, because zan is offline",
            hooks.list()
        ));
        return;
    }
    out.summary(&format!(
        "would run post_update hooks via Lake: {}",
        hooks.list()
    ));
    if let Some(note) = hooks.unknown_note() {
        out.note(&note);
    }
}

/// Run the hooks after zan wrote the files `written`, if the manifest is
/// one of them. Lake runs with the toolchain of the last round.
pub(crate) fn run(
    last: &Last<'_>,
    job: &Job,
    written: &[String],
    global: &GlobalArgs,
    out: &Output,
) -> Result<Ended, Diagnostic> {
    let ws = last.disk.ws;
    let manifest_file = &last.disk.start.manifest.rel;
    if !written.contains(manifest_file) {
        return Ok(Ended::Done);
    }
    let hooks = Hooks::of_last(last);
    if hooks.mathlib && job.hooks != HookMode::CacheNext {
        out.warn(
            "zan did not run the `post_update` hook of `mathlib`; it only gets the build cache, so run `zan cache get`",
        );
    }
    if hooks.others.is_empty() {
        return Ok(Ended::Done);
    }
    if job.hooks == HookMode::Skip {
        out.warn(&format!(
            "zan did not run the post_update hooks of {} because of `--no-hooks`; `lake update` runs them",
            hooks.list()
        ));
        return Ok(Ended::Done);
    }
    let Some(packages) = lake_packages(last, job) else {
        out.warn(&format!(
            "zan did not run the post_update hooks of {}, because each `lake update` that runs them can also move a package; `lake update` runs them",
            hooks.list()
        ));
        return Ok(Ended::Done);
    };
    let args = update_args(&packages, job);
    if global.offline {
        out.warn(&offline_warning(&hooks, &args));
        return Ok(Ended::Done);
    }
    out.summary(&format!(
        "Running post_update hooks via Lake: {}",
        hooks.list()
    ));
    if let Some(note) = hooks.unknown_note() {
        out.note(&note);
    }
    let toolchain_file = ws.join(TOOLCHAIN_FILE);
    let toolchain_before = std::fs::read(&toolchain_file).ok();
    let status =
        crate::proxy::lake_with_vars_in(ws, Some(last.toolchain), &args, &[NO_CACHE], global)?;
    if !status.success() {
        return Ok(failed(status, out));
    }
    let manifest = last.resolution.text.as_bytes();
    let after = std::fs::read(ws.join(manifest_file)).unwrap_or_default();
    if after != manifest {
        let changed = changed_packages(manifest, &after);
        out.warn(&format!(
            "Lake wrote another {manifest_file} while it ran the hooks, maybe because a branch moved; zan keeps the file of Lake{}",
            if changed.is_empty() {
                String::new()
            } else {
                format!(" (changed: {})", changed.join(", "))
            }
        ));
    }
    if std::fs::read(&toolchain_file).ok() != toolchain_before {
        out.warn(&format!(
            "Lake changed {TOOLCHAIN_FILE} while it ran the hooks; zan keeps the file of Lake"
        ));
    }
    Ok(Ended::Done)
}

/// The end of a run whose hooks failed in Lake.
fn failed(status: ExitStatus, out: &Output) -> Ended {
    out.warn(
        "Lake failed while it ran the post_update hooks; zan wrote the files and changed the packages directory before it",
    );
    Ended::Lake(status)
}

/// The packages for `lake update`, so that Lake writes the manifest of
/// `last` again. `None` if each `lake update` could move a package that
/// zan did not move, or the solver chose other revisions than Lake.
fn lake_packages(last: &Last<'_>, job: &Job) -> Option<Vec<String>> {
    if !last.like_lake {
        return None;
    }
    let root_deps: Vec<&Name> = last.disk.root.requires.iter().map(|r| &r.name).collect();
    names_for_lake(&job.to_update, &last.resolution.manifest, &root_deps)
}

/// [`lake_packages`] for the packages that zan updated, `to_update` (all
/// if it is empty), the new manifest, and the root dependencies.
fn names_for_lake(
    to_update: &[Name],
    manifest: &Manifest,
    root_deps: &[&Name],
) -> Option<Vec<String>> {
    let entry = |name: &Name| manifest.packages.iter().find(|e| e.name == *name);
    let named: Vec<String> = to_update
        .iter()
        .filter(|name| entry(name).is_some())
        .filter_map(for_lake)
        .collect();
    if !named.is_empty() {
        return Some(named);
    }
    // A root dependency that Lake cannot move.
    let fixed = root_deps
        .iter()
        .filter(|name| entry(name).is_some_and(is_fixed))
        .find_map(|name| for_lake(name));
    if let Some(name) = fixed {
        return Some(vec![name]);
    }
    if to_update.is_empty() {
        // zan updated all packages, so a branch that Lake moves is one
        // that zan moved too. With no name that Lake reads back,
        // `lake update` updates all packages, and gives the same result.
        let one = root_deps
            .iter()
            .filter(|name| entry(name).is_some())
            .find_map(|name| for_lake(name));
        return Some(one.into_iter().collect());
    }
    None
}

/// Whether Lake keeps the commit of the entry in `lake update` with its
/// name: a path dependency, or a Git dependency that asks for its commit.
/// Lake derives an inherited entry again from its parent.
fn is_fixed(entry: &PackageEntry) -> bool {
    let fixed = match &entry.source {
        Source::Path { .. } => true,
        Source::Git { rev, input_rev, .. } => input_rev.as_deref() == Some(rev.as_str()),
    };
    fixed && !entry.inherited
}

/// The name as Lake reads it back from its command line, or `None` if
/// Lake would read another name or an option.
fn for_lake(name: &Name) -> Option<String> {
    let text = name.to_string();
    (!text.starts_with('-') && lake_name(&text) == *name).then_some(text)
}

/// The packages whose entry differs between two manifests, by name.
fn changed_packages(old: &[u8], new: &[u8]) -> Vec<String> {
    let (Ok(old), Ok(new)) = (zan_manifest::parse(old), zan_manifest::parse(new)) else {
        return Vec::new();
    };
    let entries = |m: Manifest| -> BTreeMap<String, Source> {
        m.packages
            .into_iter()
            .map(|p| (p.name.to_string_unescaped(), p.source))
            .collect()
    };
    let (old, new) = (entries(old), entries(new));
    old.keys()
        .chain(new.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|name| old.get(*name) != new.get(*name))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(pairs: &[(&str, Option<u64>)]) -> BTreeMap<String, Option<u64>> {
        pairs.iter().map(|(n, c)| ((*n).to_owned(), *c)).collect()
    }

    fn names(list: &[&str]) -> BTreeSet<String> {
        list.iter().map(|n| (*n).to_owned()).collect()
    }

    #[test]
    fn only_packages_of_the_manifest_with_hooks_count() {
        let hooks = Hooks::of(
            &counts(&[
                ("mathlib", Some(1)),
                ("proofwidgets", Some(2)),
                ("gone", Some(1)),
                ("none", Some(0)),
            ]),
            &names(&["app", "mathlib", "proofwidgets", "none"]),
        );
        assert_eq!(
            hooks,
            Hooks {
                mathlib: true,
                others: vec![("proofwidgets".to_owned(), Some(2))],
            }
        );
        assert_eq!(hooks.list(), "proofwidgets (2)");
        assert_eq!(hooks.unknown_note(), None);
    }

    #[test]
    fn hooks_that_zan_could_not_count_run_through_lake() {
        let hooks = Hooks::of(
            &counts(&[("mathlib", None), ("w", None), ("x", Some(1))]),
            &names(&["mathlib", "w", "x"]),
        );
        assert!(hooks.mathlib);
        assert_eq!(hooks.list(), "w (unknown), x (1)");
        let note = hooks.unknown_note().unwrap();
        assert!(note.starts_with("zan could not count the post_update hooks of `w`,"));
    }

    #[test]
    fn the_offline_warning_has_the_packages_and_the_command() {
        let hooks = Hooks::of(&counts(&[("w", Some(2))]), &names(&["w"]));
        let mut job = Job {
            to_update: Vec::new(),
            update_toolchain: true,
            dry_run: false,
            hooks: HookMode::Run,
            style: super::super::Style::Lake,
            resolver: zan_cli::args::ResolverArg::Lake,
        };
        assert_eq!(
            offline_warning(&hooks, &update_args(&["a".to_owned()], &job)),
            "zan is offline, so it did not run the post_update hooks of w (2). \
             Run `lake update a` when you have a network"
        );
        job.update_toolchain = false;
        assert_eq!(update_args(&[], &job), ["update", "--keep-toolchain"]);
    }

    #[test]
    fn with_a_sandbox_only_a_lake_with_a_sandbox_runs_the_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let old = Toolchain::with_githash(ws.join("old"), "a".repeat(40));
        let new = Toolchain::with_githash(ws.join("new"), "b".repeat(40));
        let sandbox = ws.join("new/lib/lean/Lake/CLI");
        std::fs::create_dir_all(&sandbox).unwrap();
        std::fs::write(sandbox.join("Sandbox.olean"), b"").unwrap();
        let unused = || -> Result<Toolchain, Diagnostic> { panic!("zan opened the toolchain") };
        assert!(sandbox_check(SandboxAsk::Off, "w", ws, unused).is_ok());
        assert!(sandbox_check(SandboxAsk::On, "w", ws, || Ok(new)).is_ok());
        let error = sandbox_check(SandboxAsk::On, "w", ws, || Ok(old)).unwrap_err();
        assert_eq!(error.code(), zan_errors::Code::LakefileSandbox);
        let text = error.message();
        assert!(text.contains("w: LAKE_SANDBOX is set"), "{text}");
    }

    /// A manifest with the entries `(name, inherited, rev, input_rev)`;
    /// `rev` "path" gives a path entry.
    fn manifest_of(entries: &[(&str, bool, &str, Option<&str>)]) -> Manifest {
        let packages: Vec<String> = entries
            .iter()
            .map(|(name, inherited, rev, input_rev)| {
                let source = if *rev == "path" {
                    r#""type": "path", "dir": "./dep""#.to_owned()
                } else {
                    let input = input_rev.map_or("null".to_owned(), |r| format!("\"{r}\""));
                    format!(
                        r#""type": "git", "url": "https://example.invalid/x", "subDir": null, "rev": "{rev}", "inputRev": {input}"#
                    )
                };
                // The manifest has the name with its escapes.
                let name = lake_name(name);
                format!(
                    r#"{{{source}, "scope": "", "name": "{name}", "manifestFile": "lake-manifest.json", "inherited": {inherited}, "configFile": "lakefile.toml"}}"#
                )
            })
            .collect();
        let text = format!(
            r#"{{"version": "1.1.0", "packagesDir": ".lake/packages", "name": "app", "lakeDir": ".lake", "packages": [{}]}}"#,
            packages.join(", ")
        );
        zan_manifest::parse(text.as_bytes()).unwrap()
    }

    fn name(text: &str) -> Name {
        lake_name(text)
    }

    #[test]
    fn lake_updates_the_packages_that_zan_updated() {
        let rev = "1".repeat(40);
        let manifest = manifest_of(&[
            ("batteries", false, &rev, Some("main")),
            ("doc-gen4", false, &rev, Some("main")),
        ]);
        let (batteries, doc) = (name("batteries"), name("doc-gen4"));
        let deps = [&doc, &batteries];
        // `zan update batteries` and `zan add`: the given packages.
        assert_eq!(
            names_for_lake(std::slice::from_ref(&batteries), &manifest, &deps),
            Some(vec!["batteries".to_owned()])
        );
        // A name with escapes goes to Lake with its escapes.
        assert_eq!(
            names_for_lake(std::slice::from_ref(&doc), &manifest, &deps),
            Some(vec!["«doc-gen4»".to_owned()])
        );
        // `zan update`: one root dependency of the manifest.
        assert_eq!(
            names_for_lake(&[], &manifest, &deps),
            Some(vec!["«doc-gen4»".to_owned()])
        );
        // With no root dependency, Lake updates all packages.
        assert_eq!(names_for_lake(&[], &manifest, &[]), Some(Vec::new()));
    }

    #[test]
    fn an_update_of_all_packages_prefers_a_dependency_that_lake_cannot_move() {
        let (one, two) = ("1".repeat(40), "2".repeat(40));
        let manifest = manifest_of(&[
            ("branch", false, &one, Some("main")),
            ("pinned", false, &two, Some(&two)),
        ]);
        let (branch, pinned) = (name("branch"), name("pinned"));
        assert_eq!(
            names_for_lake(&[], &manifest, &[&branch, &pinned]),
            Some(vec!["pinned".to_owned()])
        );
        assert_eq!(
            names_for_lake(&[], &manifest, &[&branch]),
            Some(vec!["branch".to_owned()])
        );
    }

    #[test]
    fn after_a_remove_lake_gets_a_dependency_that_it_cannot_move() {
        let (one, two) = ("1".repeat(40), "2".repeat(40));
        let gone = name("gone");
        let (branch, pinned, path, inherited) = (
            name("branch"),
            name("pinned"),
            name("local"),
            name("inherited"),
        );
        let manifest = manifest_of(&[
            ("branch", false, &one, Some("main")),
            ("pinned", false, &two, Some(&two)),
            ("local", false, "path", None),
            ("inherited", true, &one, Some(&one)),
        ]);
        assert_eq!(
            names_for_lake(
                std::slice::from_ref(&gone),
                &manifest,
                &[&branch, &pinned, &path]
            ),
            Some(vec!["pinned".to_owned()])
        );
        assert_eq!(
            names_for_lake(std::slice::from_ref(&gone), &manifest, &[&branch, &path]),
            Some(vec!["local".to_owned()])
        );
        // A branch can move, and Lake updates the dependencies of an
        // inherited entry again, so zan does not run Lake.
        assert_eq!(
            names_for_lake(&[gone], &manifest, &[&branch, &inherited]),
            None
        );
    }

    #[test]
    fn changed_packages_are_named() {
        let manifest = |rev: &str| {
            format!(
                r#"{{"version": "1.1.0", "packagesDir": ".lake/packages", "name": "app", "lakeDir": ".lake",
"packages": [{{"url": "https://example.invalid/a", "type": "git", "subDir": null, "scope": "",
"rev": "{rev}", "name": "a", "manifestFile": "lake-manifest.json", "inputRev": "main",
"inherited": false, "configFile": "lakefile.toml"}}]}}"#
            )
        };
        let one = manifest(&"1".repeat(40));
        let two = manifest(&"2".repeat(40));
        assert_eq!(changed_packages(one.as_bytes(), two.as_bytes()), ["a"]);
        assert_eq!(changed_packages(one.as_bytes(), one.as_bytes()).len(), 0);
    }
}
