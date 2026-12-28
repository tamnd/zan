//! `zan sync` in a project that zan cannot write, for example in a
//! container that mounts it read-only.
//!
//! Such a project can match its manifest already, and then `zan sync` has
//! nothing to write. zan makes sure of it: the manifest matches the
//! lakefiles, and each clone is at its pin. The step of the Mathlib cache
//! runs as always, because it writes nothing when all files are in place.
//! If zan would have to write, the error is the one of the lock, with what
//! is missing.

use std::path::Path;

use zan_cli::args::{GlobalArgs, SyncArgs};
use zan_errors::{Code, Diagnostic};
use zan_manifest::DEFAULT_MANIFEST_FILE;
use zan_output::format;
use zan_workspace::Found;

use super::{Done, artifacts, last_line, pins, toolchain};
use crate::Output;
use crate::lock::{clone_head, read_manifest};
use crate::toolchain::Context;

/// Whether the error of the lock of the workspace says that zan cannot
/// write the workspace.
pub(super) fn is_cause(refused: &Diagnostic) -> bool {
    refused.code() == Code::PermissionDenied
}

/// `zan sync` with no write into the workspace. `refused` is the error of
/// the lock of the workspace.
pub(super) fn sync(
    cx: &Context,
    found: &Found,
    refused: Diagnostic,
    args: &SyncArgs,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    let ws = found.dir.as_path();
    let toolchain_dir = toolchain(cx, args, global)?;
    let manifest_file = if global.frozen {
        DEFAULT_MANIFEST_FILE.to_owned()
    } else {
        let (file, list) = crate::lock::differences(global, out)?;
        if !list.is_empty() {
            for difference in &list {
                out.warn_diagnostic(difference);
            }
            let n = format::count(list.len() as u64, "difference", "differences");
            return Err(refused.detail(format!("{file} does not match the lakefile: {n}")));
        }
        file
    };
    let Some((_, manifest)) = read_manifest(ws, &manifest_file)? else {
        out.summary(&format!(
            "{} has no dependencies, so zan sync has nothing to check out",
            found.config_file()
        ));
        return Ok(());
    };
    let built = crate::vendor::built(ws, &manifest)?;
    let built = built.as_ref().unwrap_or(&manifest);
    if let Some(old) = crate::shared::check(ws, &manifest, built) {
        return Err(refused.detail(old.message()));
    }
    let away = away(ws, &pins(built)?.0);
    if !away.is_empty() {
        return Err(refused.detail(super::check::not_at_pin(&away)));
    }
    let artifacts = artifacts(ws, args, toolchain_dir.as_deref(), global, out)?;
    last_line(
        &manifest_file,
        &manifest,
        &[],
        &Done::default(),
        artifacts,
        out,
    );
    Ok(())
}

/// The names of the packages whose clone is missing or not at its pin.
fn away(ws: &Path, pins: &[super::Pin]) -> Vec<String> {
    pins.iter()
        .filter(|pin| {
            let clone = pin.dir.split('/').fold(ws.to_path_buf(), |p, d| p.join(d));
            clone_head(&clone).as_deref() != Some(pin.rev.as_str())
        })
        .map(|pin| pin.name.clone())
        .collect()
}
