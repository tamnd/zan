//! From a solution to the changes on the disk.

use zan_errors::{Code, Diagnostic};
use zan_imports::Name;

use super::{Notice, Origin, Solution, code};
use crate::error::{Error, Shown};
use crate::event::Event;
use crate::source::Source;
use crate::{Input, Resolution, UpdateEpoch, origin, resolve};

/// The result of [`complete`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completed {
    /// The manifest and the changes to the disk, as [`resolve`](crate::resolve)
    /// gives them. A package that the solver did not find comes after the
    /// packages of the solution.
    pub resolution: Resolution,
    /// The packages with `require`s that the solver could not see, and why.
    pub unknown: Vec<(String, String)>,
    /// The packages that are not in the solution. Lake's rules chose them.
    pub added: Vec<String>,
}

impl Completed {
    /// The warning about the requirements that the solver did not check, if
    /// there are any.
    pub fn unchecked(&self) -> Option<Diagnostic> {
        let mut details = Vec::new();
        for (name, reason) in &self.unknown {
            let reason = Shown(reason);
            details.push(format!(
                "zan did not check what {} needs: {reason}",
                code(name)
            ));
        }
        if !self.added.is_empty() {
            let names: Vec<String> = self.added.iter().map(|n| code(n)).collect();
            let them = if names.len() == 1 { "it" } else { "them" };
            details.push(format!(
                "zan chose {} as `lake update` does, because the solver did not find {them} in the manifests",
                names.join(", ")
            ));
        }
        if details.is_empty() {
            return None;
        }
        let diagnostic = Diagnostic::new(
            Code::RequirementsUnknown,
            "zan did not check all the requirements of the dependencies",
        );
        let diagnostic = details.into_iter().fold(diagnostic, Diagnostic::detail);
        Some(diagnostic.hint("Run `lake build` to see if the packages compile together"))
    }
}

/// Find the changes to the disk for a solution, and the packages that it
/// does not have.
///
/// The solver reads manifests, and Lake reads lakefiles. A `require` can be
/// in the lakefile of a dependency and in no manifest. Lake needs an entry
/// for it, so zan adds the entry that `lake update` adds. This reads the
/// lakefiles of all the packages.
///
/// The events are those of [`resolve`](crate::resolve). An
/// [`Event::PinConflict`] here only says that a manifest has another commit
/// than the solution.
///
/// # Errors
///
/// The errors are those of [`resolve`](crate::resolve).
pub fn complete(
    input: &Input,
    epoch: UpdateEpoch,
    solution: &Solution,
    source: &mut dyn Source,
    events: &mut Vec<Event>,
) -> Result<Completed, Error> {
    let input = Input {
        to_update: Vec::new(),
        update_toolchain: false,
        ..input.clone()
    };
    let named = |name: &str| {
        let entries = solution.picks.iter().map(|p| &p.entry.name);
        entries
            .into_iter()
            .find(|n| n.to_string_unescaped() == name)
    };
    let mut chosen = Vec::with_capacity(solution.picks.len());
    for pick in &solution.picks {
        let origin = match &pick.origin {
            _ if !pick.entry.inherited => Some(origin::Origin::Require(input.root.name.clone())),
            Origin::Pin { by } => named(by).cloned().map(origin::Origin::Manifest),
            _ => None,
        };
        chosen.push((pick.entry.clone(), origin));
    }
    let (resolution, with_requires) = resolve::complete(&input, epoch, &chosen, source, events)?;
    let has_requires = |name: &str| {
        with_requires
            .iter()
            .any(|n: &Name| n.to_string_unescaped() == name)
    };
    let unknown = solution.notices.iter().filter_map(|notice| match notice {
        Notice::RequirementsUnknown { name, reason } if has_requires(name) => {
            Some((name.clone(), reason.clone()))
        }
        _ => None,
    });
    let packages = resolution.manifest.packages.iter();
    let added = packages.filter(|e| solution.picks.iter().all(|p| p.entry.name != e.name));
    Ok(Completed {
        unknown: unknown.collect(),
        added: added.map(|e| e.name.to_string_unescaped()).collect(),
        resolution,
    })
}
