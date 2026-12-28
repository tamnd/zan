//! `zan lock`, `zan lock --check` and `zan lock --normalize`.
//!
//! [`drift`] compares the manifest with the lakefiles, as Lake's
//! `validateManifest` does, and adds the checks of spec 8.9: each root
//! `require` has an entry with the same source kind, URL and input
//! revision; no entry is left that nothing requires, except one whose
//! `require` is in a condition of a `lakefile.lean`; and the packages
//! directory is the one of the workspace. A branch that moved upstream is
//! not drift, because the manifest pins a commit.
//!
//! For a `require` from Reservoir, the check compares the scope and the
//! revision. Lake does not check such a `require`, so a new revision in
//! the lakefile has no effect there until `lake update`. zan says so. A
//! version range needs the versions of Reservoir, so it is only a note.
//!
//! The URL that a `require` must have is the one of `LAKE_PKG_URL_MAP`, if
//! the map has the package, because `lake update` writes that URL into the
//! manifest. `.lake/package-overrides.json` has no part in the check, as in
//! Lake, and zan never writes its entries into the manifest.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::ExitCode;

use serde_json::json;
use zan_cli::args::{GlobalArgs, LockArgs};
use zan_errors::{Code, Diagnostic, Exit};
use zan_imports::Name;
use zan_lakefile::LakeVersion;
use zan_manifest::json::Value;
use zan_manifest::{DEFAULT_MANIFEST_FILE, Format, Manifest, OVERRIDES_FILE, PackageEntry, Source};
use zan_output::{Event, Mode};
use zan_resolver::{ConfigLang, InputVer, Require, RequireSource, UpdateEpoch};
use zan_version::lake::ToolchainVer;
use zan_workspace::{
    ConfigAt, ConfigReader, DEFAULT_PACKAGES_DIR, Found, Lakefiles, PackageConfig, ProbeReader,
};

use crate::Output;
use crate::graph::{NotRead, package_requires};
use crate::pinned::Hold;
use crate::screen::clean;
use crate::toolchain::Context;
use crate::update::{self, Prober, Snapshot, TOOLCHAIN_FILE, write_files};

mod write;

pub(crate) use write::sync_step;

/// `zan lock`, `zan lock --check` or `zan lock --normalize`.
pub(crate) fn run(args: &LockArgs, global: &GlobalArgs, out: &Output) -> ExitCode {
    if args.normalize {
        return out.finish(normalize(global, out));
    }
    if !args.check {
        return out.finish(write::write(global, out));
    }
    match check(global, out) {
        Ok(code) => code,
        Err(diagnostic) => out.finish(Err(diagnostic)),
    }
}

/// A difference between the manifest and the lakefiles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Drift {
    /// The workspace has no manifest, and the root requires packages.
    NoManifest {
        /// The number of `require`s of the root.
        requires: usize,
    },
    /// A root `require` has no entry.
    NoEntry {
        /// The package.
        name: Name,
    },
    /// A package requires a package that has no entry.
    NoEntryOfDependency {
        /// The package with no entry.
        name: Name,
        /// The package that requires it.
        parent: Name,
    },
    /// The Git URL of an entry is not the URL of its `require`.
    Url {
        /// The package.
        name: Name,
        /// The URL in the manifest.
        old: String,
        /// The URL of the `require`, or of `LAKE_PKG_URL_MAP`.
        new: String,
        /// The URL comes from `LAKE_PKG_URL_MAP`.
        mapped: bool,
    },
    /// The input revision of an entry is not the revision of its
    /// `require`.
    Rev {
        /// The package.
        name: Name,
        /// The commit in the manifest.
        commit: String,
        /// The input revision in the manifest.
        old: Option<String>,
        /// The revision of the `require`.
        new: Option<String>,
    },
    /// The Reservoir scope of an entry is not the one of its `require`.
    Scope {
        /// The package.
        name: Name,
        /// The scope in the manifest.
        old: String,
        /// The scope of the `require`.
        new: String,
    },
    /// The directory of a path `require` is not the one of its entry.
    Path {
        /// The package.
        name: Name,
        /// The directory in the manifest.
        old: String,
        /// The directory of the `require`.
        new: String,
    },
    /// A path `require` asks for a copy and its entry has none, or the
    /// other way.
    Copy {
        /// The package.
        name: Name,
        /// The `require` asks for a copy.
        copy: bool,
    },
    /// The `subDir` of a Git `require` is not the one of its entry.
    SubDir {
        /// The package.
        name: Name,
        /// The `subDir` in the manifest.
        old: Option<String>,
        /// The `subDir` of the `require`.
        new: Option<String>,
    },
    /// The entry is a Git package and the `require` a directory, or the
    /// other way.
    Kind {
        /// The package.
        name: Name,
        /// The entry is a Git package.
        git: bool,
    },
    /// An entry that nothing requires.
    Unreachable {
        /// The package.
        name: Name,
        /// The entry came from the manifest of another package.
        inherited: bool,
    },
    /// The manifest has another packages directory.
    PackagesDir {
        /// The directory in the manifest.
        old: Option<String>,
        /// The directory of the workspace.
        new: String,
    },
}

/// The files that the messages name.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Files<'a> {
    /// The lakefile of the root, such as `lakefile.toml`.
    pub(crate) lakefile: &'a str,
    /// The manifest, such as `lake-manifest.json`.
    pub(crate) manifest: &'a str,
}

/// A name as Lake prints it, with no control characters.
fn shown(name: &Name) -> String {
    clean(&name.to_string_unescaped())
}

/// The command that updates `names`. Empty means all.
fn update_command(names: &[&Name]) -> String {
    let mut command = "zan update".to_owned();
    for name in names {
        command.push(' ');
        command.push_str(&shown(name));
    }
    command
}

impl Drift {
    /// The error for the user, with the command that repairs it.
    pub(crate) fn to_diagnostic(&self, files: Files<'_>) -> Diagnostic {
        let Files { lakefile, manifest } = files;
        let error = |message: String| Diagnostic::new(Code::ManifestOutOfDate, message);
        // `zan lock` changes the packages that differ, and keeps each
        // other pin.
        let run = |what: &str| format!("Run `zan lock` to {what}");
        match self {
            Drift::NoManifest { requires } => error(format!(
                "The workspace has no {manifest}, and {lakefile} has {requires} `require`{}",
                if *requires == 1 { "" } else { "s" }
            ))
            .hint(run("make it")),
            Drift::NoEntry { name } => error(format!(
                "{manifest} has no entry for {}, which {lakefile} requires",
                shown(name)
            ))
            .hint(run("add it")),
            Drift::NoEntryOfDependency { name, parent } => error(format!(
                "{manifest} has no entry for {}, which {} requires",
                shown(name),
                shown(parent)
            ))
            .hint(run("add it")),
            Drift::Url {
                name,
                old,
                new,
                mapped,
            } => error(format!(
                "{manifest} gets {} from {}, but {} gives {}",
                shown(name),
                clean(old),
                if *mapped {
                    "LAKE_PKG_URL_MAP"
                } else {
                    lakefile
                },
                clean(new)
            ))
            .hint(run("use the new URL")),
            Drift::Rev {
                name,
                commit,
                old,
                new,
            } => rev_diagnostic(files, name, commit, old.as_deref(), new.as_deref()),
            Drift::Scope { name, old, new } => error(format!(
                "{manifest} has {} from the Reservoir scope {}, but {lakefile} gives {}",
                shown(name),
                clean(old),
                clean(new)
            ))
            .hint(run("use the new scope")),
            Drift::Path { name, old, new } => error(format!(
                "{manifest} gets {} from the directory {}, but {lakefile} gives {}",
                shown(name),
                clean(old),
                clean(new)
            ))
            .hint(run("use the new directory")),
            Drift::Copy { name, copy } => {
                error(copy_message(files, name, *copy)).hint(run("change it"))
            }
            Drift::SubDir { name, old, new } => {
                error(sub_dir_message(files, name, old.as_deref(), new.as_deref()))
                    .hint(run("change it"))
            }
            Drift::Kind { name, git } => {
                let (was, now) = if *git {
                    ("a Git package", "from a directory")
                } else {
                    ("a directory", "from Git")
                };
                error(format!(
                    "{manifest} has {} as {was}, but {lakefile} requires it {now}",
                    shown(name)
                ))
                .hint(run("change it"))
            }
            Drift::Unreachable { name, inherited } => error(format!(
                "{manifest} has an entry for {}, but {}",
                shown(name),
                if *inherited {
                    "no package of the workspace requires it".to_owned()
                } else {
                    format!("{lakefile} does not require it")
                }
            ))
            .hint(run("remove the entry, and the entries that only it needs")),
            Drift::PackagesDir { old, new } => error(match old {
                Some(old) => format!(
                    "{manifest} has the packages directory {}, but the workspace uses {}",
                    clean(old),
                    clean(new)
                ),
                None => format!(
                    "{manifest} has no packages directory, and the workspace uses {}",
                    clean(new)
                ),
            })
            .hint(run("write the manifest again with the same pins")),
        }
    }
}

/// The headline of [`Drift::Copy`].
fn copy_message(files: Files<'_>, name: &Name, copy: bool) -> String {
    let Files { lakefile, manifest } = files;
    if copy {
        format!(
            "{lakefile} asks for a copy of the directory of {}, but {manifest} has no copy",
            shown(name)
        )
    } else {
        format!(
            "{manifest} has a copy of the directory of {}, but {lakefile} does not ask for one",
            shown(name)
        )
    }
}

/// The headline of [`Drift::SubDir`].
fn sub_dir_message(files: Files<'_>, name: &Name, old: Option<&str>, new: Option<&str>) -> String {
    let place = |dir: Option<&str>| {
        dir.map_or_else(
            || "no subdirectory".to_owned(),
            |dir| format!("the subdirectory {}", clean(dir)),
        )
    };
    format!(
        "{} gets {} from {} of its repository, but {} gives {}",
        files.manifest,
        shown(name),
        place(old),
        files.lakefile,
        place(new)
    )
}

/// The error of [`Drift::Rev`].
fn rev_diagnostic(
    files: Files<'_>,
    name: &Name,
    commit: &str,
    old: Option<&str>,
    new: Option<&str>,
) -> Diagnostic {
    let Files { lakefile, manifest } = files;
    let short: String = clean(commit).chars().take(7).collect();
    let pinned = match old {
        Some(old) => format!("at {short} from {}", clean(old)),
        None => format!("at {short}"),
    };
    let asked = match new {
        Some(new) => format!("asks for {}", clean(new)),
        None => "gives no revision".to_owned(),
    };
    let to = new.map_or_else(String::new, |new| format!(" to {}", clean(new)));
    Diagnostic::new(
        Code::ManifestOutOfDate,
        format!(
            "{manifest} pins {} {pinned}, but {lakefile} {asked}",
            shown(name)
        ),
    )
    .hint(format!("Run `zan lock` to move {}{to}", shown(name)))
    .hint(format!(
        "Run `{} --dry-run` to see each pin that changes",
        update_command(&[name])
    ))
}

/// What zan knows of the `require`s of a package of the manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Deps {
    /// The `require`s of the lakefile at the pin of the manifest.
    Known {
        /// The names.
        names: Vec<Name>,
        /// zan read a `lakefile.lean` as text. Such a `require` can be in a
        /// condition, so a name with no entry is not sure drift.
        text: bool,
    },
    /// zan does not know them, for this reason.
    Unknown(String),
}

/// What the root wants: its `require`s, its packages directory and
/// `LAKE_PKG_URL_MAP`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Want<'a> {
    /// The `require`s of the root lakefile.
    pub(crate) requires: &'a [Require],
    /// The packages directory of the workspace, normalized.
    pub(crate) packages_dir: &'a str,
    /// The names of all `require`s in the text of the root
    /// `lakefile.lean`. One that is not in `requires` is in a condition
    /// that is false now, such as `meta if get_config? env = some "dev"`.
    pub(crate) in_text: &'a BTreeSet<String>,
    /// `LAKE_PKG_URL_MAP`.
    pub(crate) url_map: &'a BTreeMap<Name, String>,
    /// Lake of the toolchain copies the directory of a path `require`
    /// that asks for it.
    pub(crate) copies: bool,
}

/// The result of [`drift`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Report {
    /// The differences, in the order of the checks.
    pub(crate) drift: Vec<Drift>,
    /// The root `require`s that zan did not check in full, with the
    /// reason.
    pub(crate) unchecked: Vec<(Name, String)>,
    /// The packages whose `require`s zan does not know, with the reason.
    /// zan then cannot tell if an inherited entry is still needed.
    pub(crate) unknown: Vec<(Name, String)>,
    /// The entries of root `require`s in a condition that is false now.
    /// Lake ignores such an entry, so it is no difference. zan then does
    /// not say which inherited entries are still needed.
    pub(crate) conditional: Vec<Name>,
}

/// Compare `manifest` with what the root wants. `deps` gives what zan
/// knows of the `require`s of each package of the manifest.
pub(crate) fn drift(
    want: &Want<'_>,
    manifest: Option<&Manifest>,
    deps: &dyn Fn(&PackageEntry) -> Deps,
) -> Report {
    let mut report = Report::default();
    let Some(manifest) = manifest else {
        // Lake needs no manifest for a root with no `require`.
        if !want.requires.is_empty() {
            report.drift.push(Drift::NoManifest {
                requires: want.requires.len(),
            });
        }
        return report;
    };
    let entries: BTreeMap<&Name, &PackageEntry> =
        manifest.packages.iter().map(|e| (&e.name, e)).collect();
    // Check 1: `validateManifest`, and an entry for each root `require`.
    for require in want.requires {
        let Some(entry) = entries.get(&require.name) else {
            report.drift.push(Drift::NoEntry {
                name: require.name.clone(),
            });
            continue;
        };
        let checked = require_drift(require, entry, want);
        report.drift.extend(checked.drift);
        if let Some(why) = checked.unsure {
            report.unchecked.push((require.name.clone(), why));
        }
    }
    // Check 2: entries that nothing requires. Lake marks each entry of a
    // root `require` as not inherited, so such an entry with no root
    // `require` is left from a removed `require`, or from a `require` in a
    // condition.
    let root: BTreeSet<&Name> = want.requires.iter().map(|r| &r.name).collect();
    for entry in &manifest.packages {
        if entry.inherited || root.contains(&entry.name) {
            continue;
        }
        if want.in_text.contains(&entry.name.to_string_unescaped()) {
            report.conditional.push(entry.name.clone());
        } else {
            report.drift.push(Drift::Unreachable {
                name: entry.name.clone(),
                inherited: false,
            });
        }
    }
    // The other entries must be reached through the `require`s of the
    // packages, read at their pins.
    let mut reached: BTreeSet<&Name> = BTreeSet::new();
    let mut todo: Vec<&Name> = want
        .requires
        .iter()
        .map(|r| &r.name)
        .filter(|n| entries.contains_key(n))
        .collect();
    let mut unsure: Vec<(Name, String)> = Vec::new();
    while let Some(name) = todo.pop() {
        if !reached.insert(name) {
            continue;
        }
        let Some(entry) = entries.get(name) else {
            continue;
        };
        match deps(entry) {
            Deps::Known { names, text } => {
                for child in names {
                    match entries.get_key_value(&child) {
                        Some((key, _)) => todo.push(key),
                        None if text => unsure.push((
                            name.clone(),
                            format!(
                                "its lakefile.lean requires {}, which has no entry, and zan cannot tell if that `require` is in a condition",
                                shown(&child)
                            ),
                        )),
                        None => report.drift.push(Drift::NoEntryOfDependency {
                            name: child,
                            parent: name.clone(),
                        }),
                    }
                }
            }
            Deps::Unknown(why) => report.unknown.push((name.clone(), why)),
        }
    }
    if report.unknown.is_empty() && unsure.is_empty() && report.conditional.is_empty() {
        for entry in &manifest.packages {
            if entry.inherited && !reached.contains(&entry.name) {
                report.drift.push(Drift::Unreachable {
                    name: entry.name.clone(),
                    inherited: true,
                });
            }
        }
    }
    report.unknown.extend(unsure);
    // Check 3: the packages directory, as in Lake's `materializeDeps`.
    if !manifest.packages.is_empty() && manifest.packages_dir.as_deref() != Some(want.packages_dir)
    {
        report.drift.push(Drift::PackagesDir {
            old: manifest.packages_dir.clone(),
            new: want.packages_dir.to_owned(),
        });
    }
    report
}

/// The result of the check of one root `require`. A part that zan
/// cannot compare does not hide the differences that it found in the
/// other parts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Checked {
    /// The differences.
    drift: Vec<Drift>,
    /// The part that zan cannot compare, and why.
    unsure: Option<String>,
}

/// The differences between a root `require` and its entry. Lake's
/// `validateManifest` compares the source kind, the URL and the input
/// revision. zan also compares the directory of a path `require` and the
/// `subDir` of a Git `require`, because Lake builds from the place in the
/// manifest. Lake does not check a `require` from Reservoir, but zan does:
/// see [`reservoir_drift`].
fn require_drift(require: &Require, entry: &PackageEntry, want: &Want<'_>) -> Checked {
    let Some(source) = require.source.as_ref() else {
        return reservoir_drift(require, entry);
    };
    let name = require.name.clone();
    let mut drift = Vec::new();
    let mut unsure = None;
    match (source, &entry.source) {
        (
            RequireSource::Git { url, rev, sub_dir },
            Source::Git {
                url: old_url,
                rev: commit,
                input_rev,
                sub_dir: old_sub_dir,
            },
        ) => {
            let mapped = want.url_map.get(&require.name);
            let new_url = mapped.unwrap_or(url);
            if new_url != old_url {
                drift.push(Drift::Url {
                    name: name.clone(),
                    old: old_url.clone(),
                    new: new_url.clone(),
                    mapped: mapped.is_some(),
                });
            }
            if rev != input_rev {
                drift.push(Drift::Rev {
                    name: name.clone(),
                    commit: commit.clone(),
                    old: input_rev.clone(),
                    new: rev.clone(),
                });
            }
            // No `subDir` is the root of the repository.
            let dir = |d: &Option<String>| d.as_deref().unwrap_or(".").to_owned();
            match same_dir(&dir(old_sub_dir), &dir(sub_dir)) {
                Some(true) => {}
                Some(false) => drift.push(Drift::SubDir {
                    name,
                    old: old_sub_dir.clone(),
                    new: sub_dir.clone(),
                }),
                None => unsure = Some(unsure_dir(&dir(old_sub_dir), &dir(sub_dir))),
            }
        }
        (
            RequireSource::Path { dir, copy },
            Source::Path {
                dir: old_dir,
                copy: old_copy,
            },
        ) => {
            // `lake update` writes the directory of a root `require` as
            // the lakefile has it, so another way to write the same
            // directory is no difference.
            match same_dir(old_dir, dir) {
                Some(true) => {}
                Some(false) => drift.push(Drift::Path {
                    name: name.clone(),
                    old: old_dir.clone(),
                    new: dir.clone(),
                }),
                None => unsure = Some(unsure_dir(old_dir, dir)),
            }
            // Lake before the copy of path packages writes no copy.
            let copy = *copy && want.copies;
            if copy != *old_copy {
                drift.push(Drift::Copy { name, copy });
            }
        }
        (_, Source::Git { .. }) => drift.push(Drift::Kind { name, git: true }),
        (_, Source::Path { .. }) => drift.push(Drift::Kind { name, git: false }),
    }
    Checked { drift, unsure }
}

/// The two paths, relative to the root, name the same directory. `None`
/// if zan cannot tell, because a path has a backslash.
fn same_dir(old: &str, new: &str) -> Option<bool> {
    if old == new {
        return Some(true);
    }
    if old.contains('\\') || new.contains('\\') {
        return None;
    }
    Some(zan_resolver::path::normalize(old) == zan_resolver::path::normalize(new))
}

fn unsure_dir(old: &str, new: &str) -> String {
    format!(
        "zan cannot compare the directory {} of the manifest with {}",
        clean(old),
        clean(new)
    )
}

/// The differences between a root `require` from Reservoir and its entry,
/// with no network. `lake update` writes the scope and the revision of the
/// `require` into the entry, so another scope or revision there is drift.
///
/// A `require` with no version uses the default branch, which is not
/// drift. zan cannot compare a version range, because it needs the
/// versions of Reservoir. An entry with no scope or no input revision, or
/// a directory, does not say what the `require` was.
fn reservoir_drift(require: &Require, entry: &PackageEntry) -> Checked {
    let Source::Git {
        rev: commit,
        input_rev,
        ..
    } = &entry.source
    else {
        return Checked {
            drift: Vec::new(),
            unsure: Some("it comes from Reservoir, but its entry is a directory".to_owned()),
        };
    };
    let name = &require.name;
    let mut checked = Checked::default();
    if !entry.scope.is_empty() && !require.scope.is_empty() && entry.scope != require.scope {
        checked.drift.push(Drift::Scope {
            name: name.clone(),
            old: entry.scope.clone(),
            new: require.scope.clone(),
        });
    }
    match (&require.version, input_rev) {
        (InputVer::None | InputVer::Unsupported(_), _) => {}
        (InputVer::Git(rev), Some(old)) if rev == old => {}
        (InputVer::Git(rev), Some(old)) => checked.drift.push(Drift::Rev {
            name: name.clone(),
            commit: commit.clone(),
            old: Some(old.clone()),
            new: Some(rev.clone()),
        }),
        (InputVer::Git(rev), None) => {
            checked.unsure = Some(format!(
                "it asks Reservoir for the revision {}, and the manifest has no input revision",
                clean(rev)
            ));
        }
        (InputVer::Ver(range), _) => {
            checked.unsure = Some(format!(
                "it asks Reservoir for the version {}, and zan needs the network to find its revision",
                clean(&range.to_string())
            ));
        }
    }
    checked
}

/// The commit of the `HEAD` of the clone in `dir`, read from the files of
/// `.git` with no `git` process. `None` if zan cannot tell, for example
/// for a worktree.
pub(crate) fn clone_head(dir: &Path) -> Option<String> {
    let git = dir.join(".git");
    let head = fs::read_to_string(git.join("HEAD")).ok()?;
    let head = head.trim();
    let Some(reference) = head.strip_prefix("ref:") else {
        return is_commit(head).then(|| head.to_owned());
    };
    let reference = reference.trim();
    if reference
        .split('/')
        .any(|part| part.is_empty() || part == "..")
    {
        return None;
    }
    if let Ok(text) = fs::read_to_string(git.join(reference)) {
        let commit = text.trim();
        return is_commit(commit).then(|| commit.to_owned());
    }
    let packed = fs::read_to_string(git.join("packed-refs")).ok()?;
    packed.lines().find_map(|line| {
        let (commit, name) = line.split_once(' ')?;
        (name == reference && is_commit(commit)).then(|| commit.to_owned())
    })
}

/// A full commit name: 40 or 64 hex digits.
fn is_commit(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The first line of `lean-toolchain` in `dir`, trimmed.
pub(crate) fn read_toolchain(dir: &Path) -> Option<String> {
    let text = fs::read_to_string(dir.join(TOOLCHAIN_FILE)).ok()?;
    let line = text.lines().next()?.trim();
    (!line.is_empty()).then(|| line.to_owned())
}

/// What zan knows of the `require`s of the package of `entry` in the
/// workspace `ws`. A Git package counts only if its clone is at the pin.
fn deps_on_disk(
    ws: &Path,
    entry: &PackageEntry,
    packages_dir: &str,
    copies: bool,
    lake: LakeVersion,
) -> Deps {
    if let Source::Git { rev, .. } = &entry.source {
        let Ok(dir) = zan_resolver::entry_dir(entry, packages_dir, copies) else {
            return Deps::Unknown(NotRead::BadPath.why());
        };
        if !ws.join(&dir).is_dir() {
            return Deps::Unknown(NotRead::Missing { dir }.why());
        }
        // The clone is the directory of the package without the `subDir`.
        let clone = zan_resolver::path::join(packages_dir, &entry.name.to_string_unescaped());
        if clone_head(&ws.join(&clone)).as_deref() != Some(rev.as_str()) {
            return Deps::Unknown(format!(
                "{} is not at the commit of the manifest",
                clean(&clone)
            ));
        }
    }
    match package_requires(ws, entry, packages_dir, copies, lake) {
        Ok(requires) if requires.complete => Deps::Known {
            text: Path::new(&requires.file)
                .extension()
                .is_some_and(|e| e == "lean"),
            names: requires.list.into_iter().map(|r| r.name).collect(),
        },
        Ok(requires) => Deps::Unknown(format!(
            "zan cannot read all requires of its {}",
            clean(&requires.file)
        )),
        Err(e) => Deps::Unknown(e.why()),
    }
}

/// The configuration of the root lakefile. A `lakefile.lean` needs the
/// probe, and so the toolchain. zan does not install it here, because
/// the check uses no network.
fn root_config(
    cx: &Context,
    global: &GlobalArgs,
    found: &Found,
    toolchain: Option<&str>,
    out: &Output,
) -> Result<PackageConfig, Diagnostic> {
    let ws = found.dir.as_path();
    let at = ConfigAt {
        ws_dir: ws,
        rel_dir: ".",
        file: found.config_file(),
        lang: found.lang,
        name: None,
        idx: 0,
    };
    if found.lang == ConfigLang::Toml {
        let mut reader = Lakefiles::new(toolchain);
        let config = reader.read(&at);
        for warning in reader.warnings() {
            out.warn_diagnostic(warning);
        }
        return config.map_err(|e| e.to_diagnostic());
    }
    let settings = zan_toolchain::Settings::load(&cx.dirs).map_err(|e| e.to_diagnostic())?;
    let active = crate::active::find(cx, global.toolchain.as_deref(), &settings)?;
    zan_workspace::lake_version(Some(&active.name.to_string()))?;
    if active.location.is_none() && !matches!(active.name, zan_version::ToolchainName::Local(_)) {
        return Err(Diagnostic::new(
            Code::LakefileEval,
            format!(
                "zan needs the toolchain {} to read {}, and it is not installed",
                active.name,
                found.config_file()
            ),
        )
        .hint("Run `zan toolchain install`, then run the check again"));
    }
    let store = zan_store::Store::open(&cx.dirs.cache).map_err(|e| e.to_diagnostic())?;
    let mut prober = Prober::new(&store, ws, || {
        crate::proxy::toolchain_dir(cx, global, &active)
    });
    let (probe, lean) = prober
        .project()
        .map_err(|e| Diagnostic::new(e.code, e.message.clone()))?;
    let mut reader = ProbeReader::new(probe, lean);
    let config = reader.read(&at);
    for (_, messages) in reader.messages() {
        out.summary(messages.trim_end());
    }
    config.map_err(|e| e.to_diagnostic())
}

/// The manifest file of the root: `manifestFile` of a `lakefile.toml`, or
/// the default.
fn manifest_file(config: &PackageConfig) -> String {
    config
        .manifest_file
        .clone()
        .unwrap_or_else(|| DEFAULT_MANIFEST_FILE.to_owned())
}

/// Read the manifest `file` of `ws`. `None` if there is no file.
pub(crate) fn read_manifest(
    ws: &Path,
    file: &str,
) -> Result<Option<(Vec<u8>, Manifest)>, Diagnostic> {
    let bytes = match fs::read(ws.join(file)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(Diagnostic::new(
                Code::ManifestUnreadable,
                format!("zan cannot read {file}"),
            )
            .cause(e.to_string()));
        }
    };
    let manifest = zan_manifest::parse(&bytes).map_err(|e| e.to_diagnostic(file))?;
    Ok(Some((bytes, manifest)))
}

/// `zan lock --check`: show each difference, and give exit code 1 if there
/// is one. It uses no network and writes nothing.
fn check(global: &GlobalArgs, out: &Output) -> Result<ExitCode, Diagnostic> {
    let seen = inspect(global, out)?;
    Ok(show(&seen.report, seen.files(), seen.overrides, out))
}

/// The differences between the manifest and the lakefiles, each as a
/// diagnostic, and the manifest of the root, relative to it. `zan sync
/// --check` uses it. It uses no network and writes nothing.
pub(crate) fn differences(
    global: &GlobalArgs,
    out: &Output,
) -> Result<(String, Vec<Diagnostic>), Diagnostic> {
    let seen = inspect(global, out)?;
    let files = seen.files();
    let list = seen
        .report
        .drift
        .iter()
        .map(|d| d.to_diagnostic(files))
        .collect();
    Ok((seen.manifest, list))
}

/// What [`inspect`] found in the workspace.
#[derive(Debug)]
struct Inspection {
    /// The differences, and what zan did not check.
    report: Report,
    /// The lakefile of the root, relative to it.
    lakefile: String,
    /// The manifest of the root, relative to it.
    manifest: String,
    /// The workspace has [`OVERRIDES_FILE`].
    overrides: bool,
}

impl Inspection {
    fn files(&self) -> Files<'_> {
        Files {
            lakefile: &self.lakefile,
            manifest: &self.manifest,
        }
    }
}

/// Compare the manifest of the workspace with the lakefiles. It uses no
/// network and writes nothing.
fn inspect(global: &GlobalArgs, out: &Output) -> Result<Inspection, Diagnostic> {
    let cx = Context::new(global)?;
    let found = zan_workspace::find_root(&cx.cwd, global.project.as_deref())
        .map_err(|e| e.to_diagnostic())?;
    let ws = found.dir.as_path();
    let url_map = update::url_map()?;
    let toolchain = read_toolchain(ws);
    let lake = zan_workspace::lake_version(toolchain.as_deref())?;
    let config = root_config(&cx, global, &found, toolchain.as_deref(), out)?;
    let file = manifest_file(&config);
    let manifest = read_manifest(ws, &file)?.map(|(_, m)| m);
    let packages_dir = zan_resolver::path::normalize(
        config
            .packages_dir
            .as_deref()
            .unwrap_or(DEFAULT_PACKAGES_DIR),
    );
    let copies = toolchain
        .as_deref()
        .and_then(|t| UpdateEpoch::of_toolchain(&ToolchainVer::parse(t)))
        .is_none_or(UpdateEpoch::copies_paths);
    // The clones are where the manifest says, as Lake reads them.
    let clones_dir = manifest
        .as_ref()
        .and_then(|m| m.packages_dir.clone())
        .map_or_else(
            || packages_dir.clone(),
            |d| zan_resolver::path::normalize(&d),
        );
    let in_text = names_in_text(&found);
    let want = Want {
        requires: &config.requires,
        in_text: &in_text,
        packages_dir: &packages_dir,
        url_map: &url_map,
        copies,
    };
    // A copy of `zan vendor` has the lakefile of the commit.
    let vendored = match &manifest {
        Some(manifest) => crate::vendor::built(ws, manifest)?
            .map(|built| crate::vendor::copies(ws, manifest, &built).current),
        None => None,
    }
    .unwrap_or_default();
    let deps = |entry: &PackageEntry| {
        let copy = vendored.iter().find(|copy| copy.name == entry.name);
        deps_on_disk(ws, copy.unwrap_or(entry), &clones_dir, copies, lake)
    };
    Ok(Inspection {
        report: drift(&want, manifest.as_ref(), &deps),
        lakefile: found.config_file().to_owned(),
        manifest: file,
        overrides: ws.join(OVERRIDES_FILE).is_file(),
    })
}

/// The names of all `require`s in the text of a root `lakefile.lean`. A
/// `lakefile.toml` has no conditions.
fn names_in_text(found: &Found) -> BTreeSet<String> {
    if found.lang == ConfigLang::Toml {
        return BTreeSet::new();
    }
    fs::read_to_string(found.dir.join(found.config_file()))
        .ok()
        .and_then(|text| zan_lakefile::lean_require_names(&text))
        .unwrap_or_default()
        .iter()
        .map(zan_lakefile::LeanName::plain)
        .collect()
}

/// The lines of a list of packages and reasons.
fn reasons(list: &[(Name, String)]) -> Vec<String> {
    list.iter()
        .map(|(name, why)| format!("{}: {why}", shown(name)))
        .collect()
}

/// Show the report of [`check`] and give the exit code. `overrides` tells
/// that the workspace has [`OVERRIDES_FILE`].
fn show(report: &Report, files: Files<'_>, overrides: bool, out: &Output) -> ExitCode {
    for d in &report.drift {
        out.warn_diagnostic(&d.to_diagnostic(files));
    }
    let exit = if report.drift.is_empty() {
        Exit::Success
    } else {
        Exit::Failure
    };
    if out.mode() == Mode::Json {
        let ignored: Vec<&str> = if overrides {
            vec![OVERRIDES_FILE]
        } else {
            vec![]
        };
        let event = Event::new("result", out.elapsed_ms())
            .field("ok", report.drift.is_empty())
            .field("exit_code", exit.code())
            .field("elapsed_ms", out.elapsed_ms())
            .field(
                "data",
                json!({
                    "differences": report.drift.len(),
                    "not_checked": reasons(&report.unchecked)
                        .into_iter()
                        .chain(reasons(&report.unknown))
                        .collect::<Vec<_>>(),
                    "ignored": ignored,
                }),
            );
        out.event(&event);
        return exit.into();
    }
    notes(report, files, overrides, out);
    out.summary(&verdict(report, files));
    exit.into()
}

/// The notes of the parts that zan did not check, and of
/// [`OVERRIDES_FILE`].
fn notes(report: &Report, files: Files<'_>, overrides: bool, out: &Output) {
    let unchecked = reasons(&report.unchecked);
    let unknown = reasons(&report.unknown);
    if !unchecked.is_empty() {
        out.note(&format!(
            "zan did not check all of these `require`s of {}:",
            files.lakefile
        ));
        for line in &unchecked {
            out.summary(&format!("  {line}"));
        }
    }
    if !unknown.is_empty() {
        out.note(&format!(
            "zan did not check that each inherited entry of {} is still needed, because of {}:",
            files.manifest,
            if unknown.len() == 1 {
                "1 package".to_owned()
            } else {
                format!("{} packages", unknown.len())
            }
        ));
        for line in &unknown {
            out.summary(&format!("  {line}"));
        }
    }
    if !report.conditional.is_empty() {
        let names: Vec<String> = report.conditional.iter().map(shown).collect();
        out.note(&format!(
            "{} has an entry for {}. Its `require` in {} is in a condition that is false now, so Lake ignores the entry and zan keeps it",
            files.manifest,
            names.join(", "),
            files.lakefile
        ));
    }
    if overrides {
        out.note(&format!(
            "The check ignores {OVERRIDES_FILE}, as Lake does when it reads the manifest. The build uses it"
        ));
    }
}

/// The last line of the check.
fn verdict(report: &Report, files: Files<'_>) -> String {
    let n = report.drift.len();
    if n > 0 {
        format!(
            "{} does not match {}: {n} difference{}",
            files.manifest,
            files.lakefile,
            if n == 1 { "" } else { "s" }
        )
    } else if report.unchecked.is_empty()
        && report.unknown.is_empty()
        && report.conditional.is_empty()
    {
        format!(
            "{} matches {} and the lakefiles of the packages",
            files.manifest, files.lakefile
        )
    } else {
        format!(
            "{} matches {} in each part that zan checked",
            files.manifest, files.lakefile
        )
    }
}

/// The paths of the fields of `old` that are missing in `new`, or that
/// have another value there. A field that only `new` has is not in the
/// list.
pub(crate) fn lost_fields(old: &Value, new: &Value) -> Vec<String> {
    let mut lost = Vec::new();
    lost_at(old, new, "", &mut lost);
    lost
}

fn lost_at(old: &Value, new: &Value, path: &str, lost: &mut Vec<String>) {
    match (old, new) {
        (Value::Object(old), Value::Object(new)) => {
            for (key, value) in old {
                let at = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                match new.get(key) {
                    Some(new_value) => lost_at(value, new_value, &at, lost),
                    None => lost.push(at),
                }
            }
        }
        (Value::Array(old), Value::Array(new)) if old.len() == new.len() => {
            for (i, (a, b)) in old.iter().zip(new).enumerate() {
                lost_at(a, b, &format!("{path}[{i}]"), lost);
            }
        }
        _ if old == new => {}
        _ => lost.push(if path.is_empty() {
            "(the whole file)".to_owned()
        } else {
            path.to_owned()
        }),
    }
}

/// Why zan does not rewrite a manifest.
fn refuse(file: &str, why: &str) -> Diagnostic {
    Diagnostic::new(
        Code::ManifestUnreadable,
        format!("zan did not write {file} again, because {why}"),
    )
    .hint(format!(
        "Correct {file} by hand, or make it again with `{}`",
        update_command(&[])
    ))
}

/// The text of the manifest in the format of Lake, in the version of the
/// file. An error if zan does not know a field or the version, or if the
/// new text loses a field or changes a value.
pub(crate) fn normalized(file: &str, bytes: &[u8]) -> Result<String, Diagnostic> {
    let text = std::str::from_utf8(bytes).map_err(|_| refuse(file, "it is not UTF-8"))?;
    let value = zan_manifest::json::parse(text).map_err(|e| e_to_diagnostic(file, &e))?;
    let unknown = zan_manifest::unknown_fields(&value);
    if !unknown.is_empty() {
        return Err(refuse(
            file,
            &format!(
                "zan does not know {} {}",
                if unknown.len() == 1 {
                    "the field"
                } else {
                    "the fields"
                },
                unknown
                    .iter()
                    .map(|f| clean(f))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
    }
    let manifest = zan_manifest::parse(bytes).map_err(|e| e.to_diagnostic(file))?;
    let Some(format) = Format::of(&manifest.version) else {
        return Err(refuse(
            file,
            &format!(
                "zan does not write the version {} of the manifest",
                clean(&manifest.version.to_string())
            ),
        ));
    };
    let new = manifest.to_text(format);
    let new_value = zan_manifest::json::parse(&new)
        .map_err(|e| Diagnostic::new(Code::Invariant, format!("zan wrote bad JSON: {e}")))?;
    let lost = lost_fields(&value, &new_value);
    if !lost.is_empty() {
        return Err(refuse(
            file,
            &format!(
                "the version {} of the manifest does not keep {}",
                clean(&manifest.version.to_string()),
                lost.join(", ")
            ),
        ));
    }
    Ok(new)
}

/// A JSON error of the manifest.
fn e_to_diagnostic(file: &str, e: &zan_manifest::json::SyntaxError) -> Diagnostic {
    Diagnostic::new(Code::ManifestUnreadable, format!("zan cannot read {file}"))
        .cause(e.to_string())
}

/// Record the project in the workspace `ws`, so that `zan gc` keeps its
/// toolchain. The resolver does this too, so it is for the runs of
/// `zan lock` with no resolver. It uses no network, so a channel in
/// `lean-toolchain` stays a channel.
fn note_project(cx: &Context, ws: &Path) {
    let name =
        read_toolchain(ws).and_then(|text| zan_toolchain::parse_in(&text, ws, &cx.dirs).ok());
    if let Some(name) = name {
        crate::proxy::note_project(cx, ws, &name.to_string());
    }
}

/// `zan lock --normalize`: write the manifest again in the format of Lake.
/// It does not resolve, and changes no value.
fn normalize(global: &GlobalArgs, out: &Output) -> Result<(), Diagnostic> {
    let cx = Context::new(global)?;
    let found = zan_workspace::find_root(&cx.cwd, global.project.as_deref())
        .map_err(|e| e.to_diagnostic())?;
    let ws = found.dir.as_path();
    let toolchain = read_toolchain(ws);
    zan_workspace::lake_version(toolchain.as_deref())?;
    // Only a `lakefile.toml` can name another manifest without the probe.
    let file = match found.lang {
        ConfigLang::Toml => manifest_file(&root_config(
            &cx,
            global,
            &found,
            toolchain.as_deref(),
            out,
        )?),
        ConfigLang::Lean => DEFAULT_MANIFEST_FILE.to_owned(),
    };
    let _lock = update::lock_workspace(ws, out)?;
    update::recover(ws, global, out)?;
    let start = Snapshot::take(ws, &file)?;
    let Some(bytes) = start.bytes.as_deref() else {
        return Err(Diagnostic::new(
            Code::ManifestUnreadable,
            format!("The workspace has no {file}"),
        )
        .hint(format!("Run `{}` to make it", update_command(&[]))));
    };
    let new = normalized(&file, bytes)?;
    if new.as_bytes() == bytes {
        out.data(json!({ "file": file, "changed": false }));
        out.summary(&format!("{file} is already in the format of Lake"));
        note_project(&cx, ws);
        return Ok(());
    }
    if let Some(hold) = Hold::of(global) {
        return Err(hold
            .diagnostic(&format!(
                "{file} is not in the format of Lake, so `zan lock --normalize` changes it"
            ))
            .hint(hold.run_without("`zan lock --normalize`")));
    }
    write_files(ws, &[start.with(new.as_bytes())])?;
    note_project(&cx, ws);
    out.data(json!({ "file": file, "changed": true }));
    out.summary(&format!("Wrote {file} in the format of Lake"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(text: &str) -> Name {
        zan_workspace::lake_name(text)
    }

    fn git_require(n: &str, url: &str, rev: Option<&str>) -> Require {
        Require {
            name: name(n),
            scope: String::new(),
            version: InputVer::None,
            source: Some(RequireSource::Git {
                url: url.to_owned(),
                rev: rev.map(str::to_owned),
                sub_dir: None,
            }),
        }
    }

    fn git_entry(n: &str, url: &str, input_rev: &str, inherited: bool) -> PackageEntry {
        PackageEntry {
            name: name(n),
            scope: String::new(),
            inherited,
            config_file: "lakefile".to_owned(),
            manifest_file: Some(DEFAULT_MANIFEST_FILE.to_owned()),
            source: Source::Git {
                url: url.to_owned(),
                rev: "1111111111111111111111111111111111111111".to_owned(),
                input_rev: Some(input_rev.to_owned()),
                sub_dir: None,
            },
        }
    }

    fn manifest(packages: Vec<PackageEntry>) -> Manifest {
        Manifest {
            version: zan_manifest::Version::new(1, 1, 0),
            name: name("app"),
            lake_dir: ".lake".to_owned(),
            packages_dir: Some(".lake/packages".to_owned()),
            fixed_toolchain: false,
            packages,
        }
    }

    const A: &str = "https://example.invalid/a";

    fn run(
        requires: &[Require],
        m: &Manifest,
        map: &[(&str, &str)],
        deps: &[(&str, &[&str])],
    ) -> Report {
        run_with(&[], requires, m, map, deps)
    }

    fn run_with(
        in_text: &[&str],
        requires: &[Require],
        m: &Manifest,
        map: &[(&str, &str)],
        deps: &[(&str, &[&str])],
    ) -> Report {
        let url_map: BTreeMap<Name, String> = map
            .iter()
            .map(|(n, u)| (name(n), (*u).to_owned()))
            .collect();
        let in_text = in_text.iter().map(|n| (*n).to_owned()).collect();
        let want = Want {
            in_text: &in_text,
            requires,
            packages_dir: ".lake/packages",
            url_map: &url_map,
            copies: true,
        };
        let deps: BTreeMap<Name, Vec<Name>> = deps
            .iter()
            .map(|(n, list)| (name(n), list.iter().map(|c| name(c)).collect()))
            .collect();
        let known = |e: &PackageEntry| match deps.get(&e.name) {
            Some(names) => Deps::Known {
                names: names.clone(),
                text: false,
            },
            None => Deps::Unknown("missing".to_owned()),
        };
        drift(&want, Some(m), &known)
    }

    #[test]
    fn a_manifest_that_matches_has_no_drift() {
        let m = manifest(vec![git_entry("a", A, "main", false)]);
        let report = run(&[git_require("a", A, Some("main"))], &m, &[], &[("a", &[])]);
        assert_eq!(report, Report::default());
    }

    #[test]
    fn a_new_revision_is_drift() {
        let m = manifest(vec![git_entry("a", A, "main", false)]);
        let report = run(&[git_require("a", A, Some("v1"))], &m, &[], &[("a", &[])]);
        assert!(
            matches!(report.drift[..], [Drift::Rev { .. }]),
            "{report:?}"
        );
    }

    #[test]
    fn the_url_of_the_map_is_the_one_to_compare() {
        let mirror = "https://mirror.invalid/a";
        let m = manifest(vec![git_entry("a", mirror, "main", false)]);
        let report = run(
            &[git_require("a", A, Some("main"))],
            &m,
            &[("a", mirror)],
            &[("a", &[])],
        );
        assert_eq!(report, Report::default());
        let report = run(&[git_require("a", A, Some("main"))], &m, &[], &[("a", &[])]);
        assert!(matches!(
            report.drift[..],
            [Drift::Url { mapped: false, .. }]
        ));
    }

    #[test]
    fn an_entry_of_a_removed_require_is_drift() {
        let m = manifest(vec![
            git_entry("a", A, "main", false),
            git_entry("b", A, "main", false),
        ]);
        let report = run(&[git_require("a", A, Some("main"))], &m, &[], &[("a", &[])]);
        assert_eq!(
            report.drift,
            [Drift::Unreachable {
                name: name("b"),
                inherited: false
            }]
        );
    }

    /// The `require` of `b` is after `meta if get_config? env = some "dev"
    /// then`, and `c` is a package that only `b` needs.
    #[test]
    fn an_entry_of_a_require_in_a_false_condition_is_no_drift() {
        let m = manifest(vec![
            git_entry("a", A, "main", false),
            git_entry("b", A, "main", false),
            git_entry("c", A, "main", true),
        ]);
        let req = [git_require("a", A, Some("main"))];
        let report = run_with(&["a", "b"], &req, &m, &[], &[("a", &[])]);
        assert_eq!(report.drift, []);
        assert_eq!(report.conditional, [name("b")]);
        // A real difference stays one.
        let req = [git_require("a", A, Some("v1"))];
        let report = run_with(&["a", "b"], &req, &m, &[], &[("a", &[])]);
        assert!(
            matches!(report.drift[..], [Drift::Rev { .. }]),
            "{report:?}"
        );
    }

    #[test]
    fn an_inherited_entry_needs_a_package_that_requires_it() {
        let m = manifest(vec![
            git_entry("a", A, "main", false),
            git_entry("b", A, "main", true),
            git_entry("c", A, "main", true),
        ]);
        let req = [git_require("a", A, Some("main"))];
        let report = run(&req, &m, &[], &[("a", &["b"]), ("b", &[]), ("c", &[])]);
        assert_eq!(
            report.drift,
            [Drift::Unreachable {
                name: name("c"),
                inherited: true
            }]
        );
        // With a package that zan does not know, it does not say so.
        let report = run(&req, &m, &[], &[("a", &["b"]), ("c", &[])]);
        assert_eq!(report.drift, []);
        assert_eq!(report.unknown, [(name("b"), "missing".to_owned())]);
    }

    #[test]
    fn a_reservoir_require_needs_only_an_entry() {
        let m = manifest(vec![git_entry("a", A, "main", false)]);
        let mut require = git_require("a", A, None);
        require.source = None;
        let report = run(&[require.clone()], &m, &[], &[("a", &[])]);
        assert_eq!(report, Report::default());
        let report = run(&[require], &manifest(vec![]), &[], &[]);
        assert_eq!(report.drift, [Drift::NoEntry { name: name("a") }]);
    }

    #[test]
    fn a_reservoir_require_with_another_revision_or_scope_is_drift() {
        let mut entry = git_entry("a", A, "main", false);
        "org".clone_into(&mut entry.scope);
        let mut require = git_require("a", A, None);
        require.source = None;
        "org".clone_into(&mut require.scope);
        let check = |require: &Require, entry: &PackageEntry| {
            let deps: &[(&str, &[&str])] = &[("a", &[])];
            run(
                std::slice::from_ref(require),
                &manifest(vec![entry.clone()]),
                &[],
                deps,
            )
        };
        require.version = InputVer::Git("main".to_owned());
        assert_eq!(check(&require, &entry), Report::default());
        require.version = InputVer::Git("v2".to_owned());
        let report = check(&require, &entry);
        assert!(
            matches!(report.drift[..], [Drift::Rev { .. }]),
            "{report:?}"
        );
        assert_eq!(report.unchecked, []);
        "fork".clone_into(&mut require.scope);
        let report = check(&require, &entry);
        assert!(
            matches!(report.drift[..], [Drift::Scope { .. }, Drift::Rev { .. }]),
            "{report:?}"
        );
        // Another part that zan cannot compare does not hide the scope.
        require.version = InputVer::parse("^1.0").unwrap();
        let report = check(&require, &entry);
        assert!(
            matches!(report.drift[..], [Drift::Scope { .. }]),
            "{report:?}"
        );
        assert_eq!(report.unchecked.len(), 1);
        // An entry of an old manifest can have no scope.
        entry.scope.clear();
        assert_eq!(check(&require, &entry).drift, []);
    }

    fn path_require(n: &str, dir: &str, copy: bool) -> Require {
        Require {
            name: name(n),
            scope: String::new(),
            version: InputVer::None,
            source: Some(RequireSource::Path {
                dir: dir.to_owned(),
                copy,
            }),
        }
    }

    fn path_entry(n: &str, dir: &str, copy: bool) -> PackageEntry {
        PackageEntry {
            name: name(n),
            scope: String::new(),
            inherited: false,
            config_file: "lakefile".to_owned(),
            manifest_file: Some(DEFAULT_MANIFEST_FILE.to_owned()),
            source: Source::Path {
                dir: dir.to_owned(),
                copy,
            },
        }
    }

    #[test]
    fn a_path_require_is_compared_by_its_directory() {
        let m = manifest(vec![path_entry("a", "../a", false)]);
        let deps: &[(&str, &[&str])] = &[("a", &[])];
        let same = run(&[path_require("a", "../a", false)], &m, &[], deps);
        assert_eq!(same, Report::default());
        let other_form = run(&[path_require("a", "./../a/", false)], &m, &[], deps);
        assert_eq!(other_form, Report::default());
        let moved = run(&[path_require("a", "../b", false)], &m, &[], deps);
        assert_eq!(
            moved.drift,
            [Drift::Path {
                name: name("a"),
                old: "../a".to_owned(),
                new: "../b".to_owned()
            }]
        );
        let copy = run(&[path_require("a", "../a", true)], &m, &[], deps);
        assert_eq!(
            copy.drift,
            [Drift::Copy {
                name: name("a"),
                copy: true
            }]
        );
        let unsure = run(&[path_require("a", "..\\a", false)], &m, &[], deps);
        assert_eq!(unsure.drift, []);
        assert_eq!(unsure.unchecked.len(), 1);
    }

    #[test]
    fn a_copy_needs_a_lake_that_copies() {
        let m = manifest(vec![path_entry("a", "../a", false)]);
        let url_map = BTreeMap::new();
        let requires = [path_require("a", "../a", true)];
        let want = Want {
            in_text: &BTreeSet::new(),
            requires: &requires,
            packages_dir: ".lake/packages",
            url_map: &url_map,
            copies: false,
        };
        let deps = |_: &PackageEntry| Deps::Known {
            names: vec![],
            text: false,
        };
        assert_eq!(drift(&want, Some(&m), &deps), Report::default());
    }

    #[test]
    fn a_git_require_is_compared_by_its_subdirectory() {
        let mut entry = git_entry("a", A, "main", false);
        if let Source::Git { sub_dir, .. } = &mut entry.source {
            *sub_dir = Some("lib".to_owned());
        }
        let m = manifest(vec![entry]);
        let deps: &[(&str, &[&str])] = &[("a", &[])];
        let with = |dir: Option<&str>| {
            let mut require = git_require("a", A, Some("main"));
            if let Some(RequireSource::Git { sub_dir, .. }) = &mut require.source {
                *sub_dir = dir.map(str::to_owned);
            }
            require
        };
        assert_eq!(run(&[with(Some("lib"))], &m, &[], deps), Report::default());
        assert_eq!(
            run(&[with(Some("./lib/"))], &m, &[], deps),
            Report::default()
        );
        assert_eq!(
            run(&[with(Some("src"))], &m, &[], deps).drift,
            [Drift::SubDir {
                name: name("a"),
                old: Some("lib".to_owned()),
                new: Some("src".to_owned())
            }]
        );
        assert_eq!(
            run(&[with(None)], &m, &[], deps).drift,
            [Drift::SubDir {
                name: name("a"),
                old: Some("lib".to_owned()),
                new: None
            }]
        );
    }

    #[test]
    fn a_directory_that_zan_cannot_compare_keeps_the_other_differences() {
        let mut entry = git_entry("a", A, "main", false);
        if let Source::Git { sub_dir, .. } = &mut entry.source {
            *sub_dir = Some("lib".to_owned());
        }
        let m = manifest(vec![entry]);
        let mut require = git_require("a", A, Some("v2"));
        if let Some(RequireSource::Git { sub_dir, .. }) = &mut require.source {
            *sub_dir = Some("a\\b".to_owned());
        }
        let report = run(&[require], &m, &[], &[("a", &[])]);
        assert!(
            matches!(report.drift[..], [Drift::Rev { .. }]),
            "{report:?}"
        );
        assert_eq!(report.unchecked.len(), 1, "{report:?}");
    }

    #[test]
    fn another_packages_directory_is_drift() {
        let mut m = manifest(vec![git_entry("a", A, "main", false)]);
        m.packages_dir = Some("deps".to_owned());
        let report = run(&[git_require("a", A, Some("main"))], &m, &[], &[("a", &[])]);
        assert!(matches!(report.drift[..], [Drift::PackagesDir { .. }]));
    }

    #[test]
    fn the_head_of_a_clone_comes_from_the_files_of_git() {
        let tmp = tempfile::tempdir().unwrap();
        let git = tmp.path().join(".git");
        fs::create_dir_all(git.join("refs/heads")).unwrap();
        let commit = "2222222222222222222222222222222222222222";
        fs::write(git.join("HEAD"), format!("{commit}\n")).unwrap();
        assert_eq!(clone_head(tmp.path()).as_deref(), Some(commit));
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        assert_eq!(clone_head(tmp.path()), None);
        fs::write(
            git.join("packed-refs"),
            format!("# pack-refs\n{commit} refs/heads/main\n"),
        )
        .unwrap();
        assert_eq!(clone_head(tmp.path()).as_deref(), Some(commit));
        fs::write(
            git.join("refs/heads/main"),
            "3333333333333333333333333333333333333333\n",
        )
        .unwrap();
        assert_eq!(
            clone_head(tmp.path()).as_deref(),
            Some("3333333333333333333333333333333333333333")
        );
    }

    #[test]
    fn a_field_that_the_new_text_drops_is_lost() {
        let old = zan_manifest::json::parse(r#"{"a": 1, "b": [1, {"c": 2}]}"#).unwrap();
        let new = zan_manifest::json::parse(r#"{"a": 1, "b": [1, {"d": 2}], "e": 3}"#).unwrap();
        assert_eq!(lost_fields(&old, &new), ["b[1].c"]);
        assert_eq!(lost_fields(&old, &old), [] as [&str; 0]);
    }

    #[test]
    fn a_copy_in_an_old_version_is_not_dropped() {
        let text = r#"{"version": "1.2.0", "packages": [{"type": "path", "name": "dep", "dir": "dep", "inherited": false, "copy": true}]}"#;
        let e = normalized("lake-manifest.json", text.as_bytes()).unwrap_err();
        assert!(e.message().contains("copy"), "{}", e.message());
    }

    #[test]
    fn a_version_before_lean_4_30_is_not_written() {
        let text = r#"{"version": "1.1.0", "packages": []}"#;
        let e = normalized("lake-manifest.json", text.as_bytes()).unwrap_err();
        assert!(
            e.message().contains("zan does not write the version 1.1.0"),
            "{}",
            e.message()
        );
    }
}
