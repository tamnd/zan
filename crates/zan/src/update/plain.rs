//! What plain `zan update` adds to the choices of `lake update`: checks
//! of the names, warnings about pins, and a table of the changes. The
//! choices and the files are the same as with `--lake-compat`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use zan_errors::{Code, Diagnostic};
use zan_imports::Name;
use zan_manifest::{Manifest, PackageEntry, Source};
use zan_output::Event as OutEvent;
use zan_resolver::origin::Origin;
use zan_resolver::{Event, PinOf, Require, pin_source};

use super::Error;
use crate::Output;

/// Check that each name is a dependency of the project: a `require` of
/// the root or an entry of the manifest. `requires` is `None` if zan
/// cannot read the `require`s of the root without running code. Then zan
/// accepts each name, because the root can require it.
pub(crate) fn check_names(
    names: &[Name],
    requires: Option<&[Name]>,
    manifest: Option<&Manifest>,
) -> Result<(), Error> {
    let mut known: BTreeSet<&Name> = manifest
        .iter()
        .flat_map(|m| &m.packages)
        .map(|e| &e.name)
        .collect();
    let Some(requires) = requires else {
        return Ok(());
    };
    known.extend(requires);
    let Some(unknown) = names.iter().find(|n| !known.contains(n)) else {
        return Ok(());
    };
    let shown: Vec<String> = known.iter().map(|n| n.to_string_unescaped()).collect();
    let shown: Vec<&str> = shown.iter().map(String::as_str).collect();
    let name = unknown.to_string_unescaped();
    Err(Error::UnknownPackage {
        near: zan_lakefile::nearest(&name, &shown),
        name,
    })
}

/// The commit of a pin, short.
fn short(rev: &str) -> &str {
    rev.get(..7).unwrap_or(rev)
}

/// ` (inputRev "main")`, or nothing.
fn input_rev_note(input_rev: Option<&str>) -> String {
    input_rev.map_or_else(String::new, |r| format!(" (inputRev \"{r}\")"))
}

/// Warnings for the named packages that only a dependency pins: the
/// update of the name alone has no effect, because the entry comes from
/// the manifest of the parent again.
pub(crate) fn inherited_warnings(
    names: &[Name],
    requires: &[Require],
    resolution: &zan_resolver::Resolution,
) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for name in names {
        if !seen.insert(name) || requires.iter().any(|r| r.name == *name) {
            continue;
        }
        let Some(Origin::Manifest(parent)) = resolution.origins.get(name) else {
            continue;
        };
        let Some(entry) = resolution
            .manifest
            .packages
            .iter()
            .find(|e| e.name == *name)
        else {
            continue;
        };
        let pkg = name.to_string_unescaped();
        let parent = parent.to_string_unescaped();
        let mut d = Diagnostic::new(
            Code::PinConflict,
            format!(
                "{pkg} is pinned by {parent}, not by your lakefile; updating it alone has no effect"
            ),
        );
        if let Source::Git { rev, input_rev, .. } = &entry.source {
            d = d.detail(format!(
                "the manifest of {parent} pins {pkg} at {}{}",
                short(rev),
                input_rev_note(input_rev.as_deref())
            ));
        }
        if mathlib_reaches(name, resolution) {
            d = d.detail(cache_note(&pkg));
        }
        out.push(d.hint(format!(
            "To override the pin, make it a direct dependency: `zan update {pkg} --promote`"
        )));
    }
    out
}

/// The name of Mathlib, whose cache fits only its own pins.
fn mathlib() -> Name {
    Name::from_strs(["mathlib"])
}

/// Whether Mathlib reaches `package`, so that the Mathlib cache fits
/// only the pin of `package` in the manifest of Mathlib.
fn mathlib_reaches(package: &Name, resolution: &zan_resolver::Resolution) -> bool {
    let mathlib = mathlib();
    resolution
        .pinned_by
        .get(package)
        .is_some_and(|by| by.contains_key(&mathlib))
        || resolution.origins.get(package) == Some(&Origin::Manifest(mathlib))
}

/// The warning for `package` if its new pin is not the one in the manifest
/// of Mathlib, or `None`.
pub(crate) fn not_the_pin_of_mathlib(
    package: &Name,
    resolution: &zan_resolver::Resolution,
) -> Option<Diagnostic> {
    let Source::Git { rev: pin, .. } = resolution.pinned_by.get(package)?.get(&mathlib())? else {
        return None;
    };
    let entry = resolution
        .manifest
        .packages
        .iter()
        .find(|e| e.name == *package)?;
    let new = match &entry.source {
        Source::Git { rev, .. } if rev == pin => return None,
        Source::Git { rev, .. } => short(rev),
        Source::Path { dir, .. } => dir,
    };
    Some(
        Diagnostic::new(
            Code::PinConflict,
            format!(
                "Your lakefile gives {} at {new}, but Mathlib pins it at {}",
                package.to_string_unescaped(),
                short(pin)
            ),
        )
        .detail(
            "With this pin, the Mathlib cache does not fit, and Lake builds Mathlib from source, which can take hours",
        ),
    )
}

/// The note for a package that Mathlib pins: another pin makes the
/// Mathlib cache useless. `packages` is a list of names.
pub(crate) fn cache_note(packages: &str) -> String {
    format!(
        "Mathlib pins {packages} too. With another pin, the Mathlib cache does not fit, and Lake builds Mathlib from source, which can take hours"
    )
}

/// Whether the clone of Mathlib in the workspace `ws` has a manifest
/// with an entry for `package`. `manifest` is the manifest of the root.
pub(crate) fn mathlib_clone_pins(ws: &Path, manifest: &Manifest, package: &Name) -> bool {
    let mathlib = mathlib();
    let Some(entry) = manifest.packages.iter().find(|e| e.name == mathlib) else {
        return false;
    };
    let packages_dir = manifest
        .packages_dir
        .as_deref()
        .unwrap_or(zan_workspace::DEFAULT_PACKAGES_DIR);
    let file = entry
        .manifest_file
        .as_deref()
        .unwrap_or(zan_manifest::DEFAULT_MANIFEST_FILE);
    let path = ws
        .join(packages_dir)
        .join(mathlib.to_string_unescaped())
        .join(file);
    std::fs::read(path)
        .ok()
        .and_then(|bytes| zan_manifest::parse(&bytes).ok())
        .is_some_and(|m| m.packages.iter().any(|e| e.name == *package))
}

/// Why a conflict of pins needs the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Matters {
    /// The user named the package, or the ignored pin is from Mathlib.
    Pin,
    /// A direct dependency needs another commit than the one that Lake
    /// keeps. The solver looks for a commit that fits both.
    Fit,
}

/// Whether a conflict of pins needs the user, so that plain `zan update`
/// shows it without `-v`. It does if the user named the package, because
/// the pin blocks the update. It does if Lake ignores a pin of Mathlib,
/// because then the Mathlib cache does not fit. Else it does if a direct
/// dependency needs the package itself (`inherited: false` in its
/// manifest), and the commit that Lake keeps does not fit the pin of that
/// dependency (see [`zan_resolver::pin_fits`]). Other events do not.
fn pin_matters(
    event: &Event,
    to_update: &[Name],
    requires: &[Require],
    source: &mut dyn zan_resolver::Source,
) -> Option<Matters> {
    let Event::PinConflict {
        package,
        kept,
        ignored,
        needed,
    } = event
    else {
        return None;
    };
    if to_update.contains(package) {
        return Some(Matters::Pin);
    }
    let Origin::Manifest(by) = &ignored.by else {
        return Some(Matters::Pin);
    };
    if *by == mathlib() {
        return Some(Matters::Pin);
    }
    let unfit = *needed
        && requires.iter().any(|r| r.name == *by)
        && !zan_resolver::pin_fits(source, kept, ignored);
    unfit.then_some(Matters::Fit)
}

/// A package with the pin that Lake keeps and the pin that it ignores.
type Conflict<'e> = (&'e Name, &'e PinOf, &'e PinOf);

/// The conflicts of pins of a run.
#[derive(Debug, Default)]
pub(crate) struct Conflicts {
    /// The [`Event::PinConflict`] events, in the order of the resolver.
    events: Vec<Event>,
    /// The packages with a conflict that is [`Matters::Fit`]. Empty if zan
    /// did not check the conflicts, as with `-v`.
    unfit: BTreeSet<Name>,
}

impl Conflicts {
    /// The conflicts in `events`, and the other events.
    pub(crate) fn split(events: Vec<Event>) -> (Conflicts, Vec<Event>) {
        let (events, others) = events
            .into_iter()
            .partition(|e| matches!(e, Event::PinConflict { .. }));
        let unfit = BTreeSet::new();
        (Conflicts { events, unfit }, others)
    }

    /// Keep only the conflicts that need the user, see [`pin_matters`].
    pub(crate) fn keep_important(
        &mut self,
        to_update: &[Name],
        requires: &[Require],
        source: &mut dyn zan_resolver::Source,
    ) {
        let unfit = &mut self.unfit;
        self.events.retain(|event| {
            let matters = pin_matters(event, to_update, requires, source);
            if let (Some(Matters::Fit), Event::PinConflict { package, .. }) = (matters, event) {
                unfit.insert(package.clone());
            }
            matters.is_some()
        });
    }

    /// The warnings about the conflicts, see [`pin_conflicts`].
    pub(crate) fn warnings(
        &self,
        resolution: &zan_resolver::Resolution,
        solves: bool,
    ) -> Vec<Diagnostic> {
        pin_conflicts(&self.events, &self.unfit, resolution, solves)
    }
}

/// The warnings for the [`Event::PinConflict`] events of a run: one for
/// each pair of pins, with a line for each package. Other events give
/// nothing. With `solves`, the solver chose the pins and not Lake. The
/// packages in `unfit` have a conflict that [`Matters::Fit`]: the warning
/// then names the solver.
fn pin_conflicts(
    events: &[Event],
    unfit: &BTreeSet<Name>,
    resolution: &zan_resolver::Resolution,
    solves: bool,
) -> Vec<Diagnostic> {
    let who = if solves { "zan" } else { "Lake" };
    // The pairs of pins in the order that the resolver met them.
    let mut pairs: Vec<(&Origin, &Origin, Vec<Conflict<'_>>)> = Vec::new();
    for event in events {
        let Event::PinConflict {
            package,
            kept,
            ignored,
            ..
        } = event
        else {
            continue;
        };
        match pairs
            .iter_mut()
            .find(|(k, i, _)| **k == kept.by && **i == ignored.by)
        {
            Some((_, _, packages)) => packages.push((package, &**kept, &**ignored)),
            None => pairs.push((&kept.by, &ignored.by, vec![(package, &**kept, &**ignored)])),
        }
    }
    // The packages whose Mathlib pin Lake does not use. Their own warning
    // already says that the cache does not fit, so other pairs do not say
    // it again.
    let mathlib_ignored: BTreeSet<&Name> = pairs
        .iter()
        .filter(|(_, ignored, _)| **ignored == Origin::Manifest(mathlib()))
        .flat_map(|(_, _, packages)| packages.iter().map(|(name, _, _)| *name))
        .collect();
    let pin = |p: &PinOf| {
        format!(
            "{}{}",
            short(&p.rev),
            input_rev_note(p.input_rev.as_deref())
        )
    };
    pairs
        .into_iter()
        .map(|(kept, ignored, packages)| {
            let (kept_by, ignored_by) = (pin_source(kept), pin_source(ignored));
            let names: Vec<String> = packages
                .iter()
                .map(|(n, _, _)| n.to_string_unescaped())
                .collect();
            let one = names.len() == 1;
            let (subject, pins, them) = if one {
                (format!("{} is", names[0]), "the pin", "it a direct dependency")
            } else {
                (
                    format!("{} packages are", names.len()),
                    "the pins",
                    "them direct dependencies",
                )
            };
            let mut d = Diagnostic::new(
                Code::PinConflict,
                format!(
                    "{subject} pinned differently by {kept_by} and {ignored_by}; {who} uses {pins} of {kept_by}"
                ),
            );
            for ((_, kept, ignored), name) in packages.iter().zip(&names) {
                d = d.detail(format!(
                    "{name}: {kept_by} pins {}, {ignored_by} pins {}",
                    pin(kept),
                    pin(ignored)
                ));
            }
            if *ignored == Origin::Manifest(mathlib()) {
                // The cache does not fit now.
                d = d.detail(format!(
                    "{who} does not use the pins of Mathlib for {}, so the Mathlib cache does not fit, and Lake builds Mathlib from source, which can take hours",
                    names.join(", ")
                ));
            } else {
                let cached: Vec<&str> = packages
                    .iter()
                    .zip(&names)
                    .filter(|((package, _, _), _)| {
                        !mathlib_ignored.contains(package) && mathlib_reaches(package, resolution)
                    })
                    .map(|(_, name)| name.as_str())
                    .collect();
                if !cached.is_empty() {
                    d = d.detail(cache_note(&cached.join(", ")));
                }
            }
            let d = d.hint(format!(
                "To choose {pins} yourself, make {them}: `zan update {} --promote`",
                names.join(" ")
            ));
            if solves {
                return d;
            }
            let d = d
                .hint("Or change the order of the `require`s: Lake uses the pin that it meets first");
            if *ignored == Origin::Manifest(mathlib())
                || packages.iter().all(|(name, _, _)| !unfit.contains(name))
            {
                return d;
            }
            d.hint("Or run `zan update --resolver pubgrub` (a preview): it searches for a commit that fits both, or explains the conflict")
        })
        .collect()
}

/// One row of the change table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Change {
    /// The package.
    pub(crate) package: String,
    /// The old source, or `None` for a new package.
    pub(crate) old: Option<Source>,
    /// The new source, or `None` for a removed package.
    pub(crate) new: Option<Source>,
    /// Why it changed.
    pub(crate) why: String,
}

/// The pin of a package: the commit, or the directory.
pub(crate) fn pin_of(source: &Source) -> &str {
    match source {
        Source::Git { rev, .. } => rev,
        Source::Path { dir, .. } => dir,
    }
}

/// How a pin shows in the table: a short commit, the directory, or `-` if
/// there is none.
fn shown(source: Option<&Source>) -> &str {
    match source {
        Some(Source::Git { rev, .. }) => short(rev),
        Some(Source::Path { dir, .. }) => dir,
        None => "-",
    }
}

/// Why `new` is in the table, or `None` if it did not change. `old` is
/// `None` for a new package.
fn why(old: Option<&PackageEntry>, new: &PackageEntry, origin: Option<&Origin>) -> Option<String> {
    let follows = |what: &str| match origin {
        Some(Origin::Manifest(p)) => {
            format!("{what}follows the manifest of {}", p.to_string_unescaped())
        }
        Some(Origin::Require(p)) => format!("{what}required by {}", p.to_string_unescaped()),
        None => what.trim_end_matches(", ").to_owned(),
    };
    let Some(old) = old else {
        return Some(follows("new, "));
    };
    match (&old.source, &new.source) {
        (
            Source::Git {
                url: old_url,
                rev: old_rev,
                input_rev: old_input,
                ..
            },
            Source::Git {
                url,
                rev,
                input_rev,
                ..
            },
        ) => {
            if old_rev == rev && old_url == url {
                None
            } else if old_url != url {
                Some("the URL changed".to_owned())
            } else if let Some(Origin::Manifest(p)) = origin {
                Some(format!(
                    "follows the manifest of {}",
                    p.to_string_unescaped()
                ))
            } else if old_input != input_rev {
                Some(format!(
                    "inputRev is now \"{}\"",
                    input_rev.as_deref().unwrap_or_default()
                ))
            } else {
                Some(input_rev.as_deref().map_or_else(
                    || "the default branch moved".to_owned(),
                    |r| format!("inputRev \"{r}\" moved"),
                ))
            }
        }
        (Source::Path { dir: old_dir, .. }, Source::Path { dir, .. }) => {
            (old_dir != dir).then(|| "the path changed".to_owned())
        }
        _ => Some("the source changed".to_owned()),
    }
}

/// The rows of the change table, from the old manifest to the new one.
/// The new packages come in the order of the new manifest, then the
/// removed packages.
pub(crate) fn changes(
    old: Option<&Manifest>,
    new: &Manifest,
    origins: &BTreeMap<Name, Origin>,
) -> Vec<Change> {
    let old_entries: &[PackageEntry] = old.map_or(&[], |m| &m.packages);
    let mut rows = Vec::new();
    for entry in &new.packages {
        let before = old_entries.iter().find(|e| e.name == entry.name);
        if let Some(why) = why(before, entry, origins.get(&entry.name)) {
            rows.push(Change {
                package: entry.name.to_string_unescaped(),
                old: before.map(|entry| entry.source.clone()),
                new: Some(entry.source.clone()),
                why,
            });
        }
    }
    for entry in old_entries {
        if !new.packages.iter().any(|e| e.name == entry.name) {
            rows.push(Change {
                package: entry.name.to_string_unescaped(),
                old: Some(entry.source.clone()),
                new: None,
                why: "removed".to_owned(),
            });
        }
    }
    rows
}

/// The lines of the change table, with a header. Empty if there are no
/// rows.
pub(crate) fn table(rows: &[Change]) -> Vec<String> {
    if rows.is_empty() {
        return Vec::new();
    }
    let rows = rows.iter().map(|row| {
        let (old, new) = (shown(row.old.as_ref()), shown(row.new.as_ref()));
        [&*row.package, old, new, &*row.why]
    });
    let header = ["Package", "Old", "New", "Why"];
    let all: Vec<[&str; 4]> = std::iter::once(header).chain(rows).collect();
    let width = |i: usize| all.iter().map(|c| c[i].chars().count()).max().unwrap_or(0);
    let (p, o, n) = (width(0), width(1), width(2));
    all.iter()
        .map(|[package, old, new, why]| format!("{package:p$}  {old:o$}  {new:n$}  {why}"))
        .collect()
}

/// Show the change table, or `update.change` events in JSON mode.
pub(crate) fn show_changes(rows: &[Change], out: &Output) {
    if out.mode() == zan_output::Mode::Json {
        for row in rows {
            out.event(
                &OutEvent::new("update.change", out.elapsed_ms())
                    .field("package", row.package.clone())
                    .field("old", row.old.as_ref().map(pin_of))
                    .field("new", row.new.as_ref().map(pin_of))
                    .field("why", row.why.clone()),
            );
        }
        return;
    }
    for line in table(rows) {
        out.summary(line.trim_end());
    }
}

/// The text of a new `lean-toolchain` in plain mode. zan keeps the
/// newline convention of the old file, and ends a new file with a
/// newline. Lake writes no newline.
pub(crate) fn toolchain_text(name: &str, old: Option<&[u8]>) -> String {
    match old {
        Some(bytes) if !bytes.ends_with(b"\n") => name.to_owned(),
        _ => format!("{name}\n"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(entries: &[(&str, &str, Option<&str>)]) -> Manifest {
        let packages: Vec<String> = entries
            .iter()
            .map(|(name, rev, input)| {
                let input = input.map_or_else(|| "null".to_owned(), |r| format!("\"{r}\""));
                format!(
                    r#"{{"type": "git", "url": "https://example.invalid/{name}", "rev": "{rev}",
                        "name": "{name}", "manifestFile": "lake-manifest.json", "inputRev": {input},
                        "inherited": false, "configFile": "lakefile.toml", "scope": ""}}"#
                )
            })
            .collect();
        let text = format!(
            r#"{{"version": "1.1.0", "packagesDir": ".lake/packages", "name": "app",
                "lakeDir": ".lake", "packages": [{}]}}"#,
            packages.join(",")
        );
        zan_manifest::parse(text.as_bytes()).expect("a manifest")
    }

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn unknown_names_get_a_hint() {
        let m = manifest(&[("mathlib", A, Some("main"))]);
        let names = [Name::parse("mathlb")];
        let err = check_names(&names, Some(&[]), Some(&m))
            .unwrap_err()
            .to_diagnostic();
        assert_eq!(err.code(), Code::UnknownPackage);
        assert_eq!(
            err.message(),
            "`mathlb` is not a dependency of this project"
        );
        assert_eq!(err.hints(), ["Did you mean `mathlib`?"]);
        assert!(check_names(&[Name::parse("mathlib")], Some(&[]), Some(&m)).is_ok());
        // With no `require`s, a name that the manifest lacks can be one.
        assert!(check_names(&names, None, Some(&m)).is_ok());
        let requires = [Name::parse("mathlb")];
        assert!(check_names(&names, Some(&requires), None).is_ok());
    }

    #[test]
    fn the_table_says_why() {
        let old = manifest(&[
            ("a", A, Some("main")),
            ("b", A, Some("main")),
            ("gone", A, None),
        ]);
        let new = manifest(&[
            ("a", B, Some("main")),
            ("b", B, Some("main")),
            ("c", A, None),
        ]);
        let mut origins = BTreeMap::new();
        origins.insert(Name::parse("a"), Origin::Require(Name::parse("app")));
        origins.insert(Name::parse("b"), Origin::Manifest(Name::parse("a")));
        origins.insert(Name::parse("c"), Origin::Manifest(Name::parse("a")));
        let rows = changes(Some(&old), &new, &origins);
        let whys: Vec<(&str, &str)> = rows
            .iter()
            .map(|r| (r.package.as_str(), r.why.as_str()))
            .collect();
        assert_eq!(
            whys,
            [
                ("a", "inputRev \"main\" moved"),
                ("b", "follows the manifest of a"),
                ("c", "new, follows the manifest of a"),
                ("gone", "removed"),
            ]
        );
        assert_eq!(shown(rows[0].old.as_ref()), "aaaaaaa");
        assert_eq!(shown(rows[0].new.as_ref()), "bbbbbbb");
        let lines = table(&rows);
        assert_eq!(lines.len(), 5);
        assert!(
            lines[0].starts_with("Package  Old      New      Why"),
            "{lines:?}"
        );
        assert_eq!(changes(Some(&new), &new, &origins), Vec::new());
    }

    #[test]
    fn toolchain_newline_follows_the_old_file() {
        assert_eq!(toolchain_text("v", None), "v\n");
        assert_eq!(toolchain_text("v", Some(b"old\n")), "v\n");
        assert_eq!(toolchain_text("v", Some(b"old")), "v");
    }
}
