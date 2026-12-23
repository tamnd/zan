//! `zan update --resolver pubgrub`: the solver of [`zan_resolver::solve`]
//! chooses the revisions, in place of the rules of `lake update`.
//!
//! The rest of the update is the same: zan writes the manifest that Lake
//! writes, and runs the same steps. When the solver finds no revisions
//! that fit, zan shows the conflict and stops before it writes a file. It
//! does not go on with the rules of Lake.

use zan_errors::Diagnostic;
use zan_imports::Name;
use zan_resolver::origin::Origin;
use zan_resolver::solve::{self, Notice, Options};
use zan_resolver::{Event, Input, Level, Location, Outcome, Resolution, Source, UpdateEpoch};
use zan_version::lake::ToolchainVer;

use super::{TOOLCHAIN_FILE, show_message};
use crate::Output;

/// Choose the dependencies with the solver. The result has a new toolchain
/// first, and zan then runs the solver again with it, as `lake update`
/// does. The lakefiles can need the new toolchain.
pub(super) fn choose(
    input: &Input,
    epoch: UpdateEpoch,
    source: &mut dyn Source,
    events: &mut Vec<Event>,
    out: &Output,
) -> Result<Outcome, Diagnostic> {
    let solution =
        solve::solve(input, epoch, Options::default(), source).map_err(|e| e.to_diagnostic())?;
    if input.update_toolchain
        && let Some(toolchain) = &solution.toolchain
        && toolchain_of(source)?.as_ref() != Some(toolchain)
    {
        return Ok(Outcome::Restart {
            toolchain: toolchain.clone(),
            steps: Vec::new(),
        });
    }
    let done =
        solve::complete(input, epoch, &solution, source, events).map_err(|e| e.to_diagnostic())?;
    // The solver checked the pins that count. But the cache of Mathlib only
    // fits the pins of Mathlib, so zan still warns about these.
    let mathlib = Origin::Manifest(Name::from_strs(["mathlib"]));
    events.retain(|e| !matches!(e, Event::PinConflict { ignored, .. } if ignored.by != mathlib));
    for notice in &solution.notices {
        if matches!(notice, Notice::NotLakesChoice { .. }) {
            show_message(Level::Note, &notice.to_string(), out);
        }
    }
    if let Some(warning) = done.unchecked() {
        out.warn_diagnostic(&warning);
    }
    Ok(Outcome::Done(done.resolution))
}

/// The toolchain in the `lean-toolchain` of the project.
fn toolchain_of(source: &mut dyn Source) -> Result<Option<ToolchainVer>, Diagnostic> {
    let file = Location::Workspace(TOOLCHAIN_FILE.to_owned());
    let bytes = source
        .read(&file)
        .map_err(|e| Diagnostic::new(e.code, e.message))?;
    Ok(bytes.map(|b| ToolchainVer::from_file(&String::from_utf8_lossy(&b))))
}

/// Whether `lake update` gives the result of the solver. zan runs the
/// `post_update` hooks with `lake update`, which else changes the manifest
/// back to the revisions of Lake.
pub(super) fn like_lake(
    input: &Input,
    epoch: UpdateEpoch,
    source: &mut dyn Source,
    ours: &Resolution,
) -> bool {
    matches!(
        zan_resolver::resolve(input, epoch, source, &mut Vec::new()),
        Ok(Outcome::Done(lake)) if lake.text == ours.text
    )
}
