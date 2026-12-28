//! `zan build` when there is nothing to build: the answer of zan with no
//! run of Lake.
//!
//! zan answers only if the plan says that Lake has nothing to do, and shows
//! what Lake shows:
//!
//! - The plan is exact, and each module, object file, static library and
//!   executable is up to date.
//! - Lake warns in each build about a file that has no `module` in its
//!   header and imports a package such as Mathlib. zan makes this warning
//!   from the sources and shows it.
//! - The last builds left no other messages. Lake shows the warnings of a
//!   module again in each build, so with another warning zan runs Lake.
//! - Lake has no work before the build: the manifest agrees with the
//!   lakefile, each Git package is at its commit, and no package that the
//!   build needs comes as a download. A package that writes to Lake's
//!   artifact cache puts files there also when they are up to date, so zan
//!   runs Lake if the build needs it.
//!
//! One difference is left: Lake warns in each build if the clone of a Git
//! package has local changes, and zan does not look for them here, because
//! that takes longer than all the rest. If such a change is in a file that
//! the build reads, the plan is not up to date.

use zan_imports::Name;
use zan_manifest::Source;
use zan_output::format;
use zan_resolver::RequireSource;
use zan_workspace::{Node, Workspace};

use crate::Output;
use crate::gate::{Planned, movers};

/// Show the warnings that Lake shows in each build, and with `summary` say
/// that the targets of the plan are up to date, if Lake has nothing to do.
/// Otherwise give `false`, and Lake must run.
pub(crate) fn answer(planned: &Planned, summary: bool, out: &Output) -> bool {
    if !is_quiet(planned) || !lake_only_loads(&planned.project.ws) {
        return false;
    }
    for warning in planned.reports.iter().flat_map(|r| &r.warnings) {
        out.warn(warning);
    }
    let modules = u64::try_from(planned.plan.up_to_date.len()).unwrap_or(u64::MAX);
    out.data(crate::build::data(Some((
        0,
        planned.plan.up_to_date.len(),
        0,
    ))));
    if !summary {
        return true;
    }
    out.summary(&format!(
        "Up to date ({}) in {}ms",
        format::count(modules, "module", "modules"),
        out.elapsed_ms()
    ));
    true
}

/// Whether Lake builds and copies nothing for the plan, and has no messages
/// of earlier builds to show.
fn is_quiet(planned: &Planned) -> bool {
    let Planned {
        project,
        plan,
        reports,
    } = planned;
    let loaded = &project.loaded;
    let packages = &loaded.workspace.packages;
    let files = || plan.objects.iter().chain(&plan.links);
    // Lake downloads a build of a package only when it needs a module or a
    // file of the package. A Mathlib project has packages that nothing
    // imports, such as `Cli`.
    let used = |name: &Name| {
        reports
            .iter()
            .any(|r| r.package.as_ref().is_none_or(|p| p == name))
            || files().any(|f| f.package == *name)
    };
    plan.is_up_to_date()
        && !reports.iter().any(|r| r.shows_log)
        && !packages
            .iter()
            .any(|p| (p.cache_write || loaded.download(&p.name).is_some()) && used(&p.name))
        && !files().any(|f| zan_trace::made_with_messages(&f.file))
}

/// Whether Lake only reads the workspace when it loads it: it writes no
/// manifest, changes no clone and has no warning on the manifest
/// (`validateManifest` and `Workspace.materializeDeps` in
/// `src/lake/Lake/Load/Resolve.lean`).
fn lake_only_loads(ws: &Workspace) -> bool {
    let Some(manifest) = &ws.manifest else {
        return false;
    };
    let same_dir = manifest.packages.is_empty()
        || manifest.packages_dir.as_deref() == Some(ws.packages_dir.as_str());
    let nodes = std::iter::once(Node::Root).chain((0..ws.packages.len()).map(Node::Package));
    let mut edges = nodes.flat_map(|node| ws.edges(node));
    // Lake compares the `require`s with the manifest, and then builds the
    // sources of the package overrides.
    let locked = |name: &Name| manifest.packages.iter().find(|p| p.name == *name);
    same_dir
        && edges.all(|edge| edge.to.is_some())
        && ws.edges(Node::Root).iter().all(|edge| {
            let entry = locked(&edge.require.name).map(|p| &p.source);
            agrees(edge.require.source.as_ref(), entry)
        })
        && ws
            .built_manifest()
            .is_some_and(|built| movers(&ws.dir, built).is_empty())
}

/// Whether the source of a `require` is the one of its entry in the
/// manifest. For a `require` with no source, Lake does not compare them.
fn agrees(require: Option<&RequireSource>, entry: Option<&Source>) -> bool {
    match (require, entry) {
        (None, _) | (Some(RequireSource::Path { .. }), Some(Source::Path { .. })) => true,
        (
            Some(RequireSource::Git { url, rev, .. }),
            Some(Source::Git {
                url: locked,
                input_rev,
                ..
            }),
        ) => url == locked && rev == input_rev,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_require_agrees_with_its_entry_only_with_the_same_url_and_revision() {
        let require = |url: &str, rev: Option<&str>| RequireSource::Git {
            url: url.to_owned(),
            rev: rev.map(str::to_owned),
            sub_dir: None,
        };
        let entry = Source::Git {
            url: "https://example.com/a".to_owned(),
            rev: "0".repeat(40),
            input_rev: Some("v1".to_owned()),
            sub_dir: None,
        };
        let path = RequireSource::Path {
            dir: "a".to_owned(),
            copy: false,
        };
        let same = |r: Option<&RequireSource>| agrees(r, Some(&entry));
        assert!(same(None));
        assert!(same(Some(&require("https://example.com/a", Some("v1")))));
        assert!(!same(Some(&require("https://example.com/a", Some("v2")))));
        assert!(!same(Some(&require("https://example.com/a", None))));
        assert!(!same(Some(&require("https://example.com/b", Some("v1")))));
        assert!(!same(Some(&path)));
    }
}
