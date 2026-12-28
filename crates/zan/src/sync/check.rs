//! `zan sync --check`: does this machine have all that `zan sync
//! --offline` needs? It uses no network, writes nothing and takes no lock.
//!
//! It checks:
//! - the toolchain is installed, unless `--no-toolchain`;
//! - the manifest matches the lakefiles, unless `--frozen`, because a new
//!   pin needs the network;
//! - each Git package has its pin in its clone or in the Git store;
//! - with Mathlib, unless `--no-artifacts`, the store has each `.ltar`
//!   file that the sources need.
//!
//! With `--hashes`, it also hashes the files of the clones and the build
//! files from the Mathlib cache (see [`super::hashes`]). A file that
//! differs is an error line (Z0319).
//!
//! Each part that is missing is an error line (Z0101), and the exit code
//! is 1. The check says nothing of the build of the other packages: Lake
//! can still need the network for a cloud release of one of them.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::ExitCode;

use serde_json::json;
use zan_cache_mathlib::{Options, Project, hash, roots};
use zan_cli::args::{GlobalArgs, SyncArgs};
use zan_errors::{Code, Diagnostic, Exit};
use zan_git::{Git, GitStore};
use zan_manifest::{DEFAULT_MANIFEST_FILE, Manifest};
use zan_output::{Event, Mode, format};
use zan_store::Store;
use zan_toolchain::Settings;

use super::hashes::Hashed;
use super::{Pin, pins, workspace};
use crate::Output;
use crate::active;
use crate::lock::{clone_head, read_manifest};

/// `zan sync --check`.
pub(super) fn run(
    args: &SyncArgs,
    global: &GlobalArgs,
    out: &Output,
) -> Result<ExitCode, Diagnostic> {
    // The check uses no network, also without `--offline`.
    let global = GlobalArgs {
        offline: true,
        ..global.clone()
    };
    let (cx, found) = workspace(&global)?;
    let ws = found.dir.as_path();
    let mut missing = Vec::new();
    let settings = Settings::load(&cx.dirs).map_err(|e| e.to_diagnostic())?;
    let toolchain = active::find(&cx, global.toolchain.as_deref(), &settings)?;
    zan_workspace::lake_version(Some(&toolchain.name.to_string()))?;
    let toolchain_dir = toolchain.location.map(|(dir, _)| dir);
    if toolchain_dir.is_none() && !args.no_toolchain {
        missing.push(
            Diagnostic::new(
                Code::OfflineMissing,
                format!("the toolchain {} is not installed", toolchain.name),
            )
            .hint(format!("Run `zan toolchain install {}`", toolchain.name)),
        );
    }
    let manifest_file = if global.frozen {
        DEFAULT_MANIFEST_FILE.to_owned()
    } else {
        match crate::lock::differences(&global, out) {
            Ok((file, list)) => {
                if !list.is_empty() {
                    missing.push(new_pins(&file, list.len()));
                    for d in &list {
                        out.warn_diagnostic(d);
                    }
                }
                file
            }
            // A `lakefile.lean` needs the toolchain.
            Err(e) => {
                missing.push(e);
                DEFAULT_MANIFEST_FILE.to_owned()
            }
        }
    };
    let manifest = read_manifest(ws, &manifest_file)?.map(|(_, m)| m);
    let mut checked = Checked::default();
    if let Some(manifest) = &manifest {
        let built = crate::vendor::built(ws, manifest)?;
        if let Some(built) = &built {
            crate::vendor::warn_old(ws, manifest, built, out);
            missing.extend(crate::shared::check(ws, manifest, built));
        }
        let (pins, user_urls) = pins(built.as_ref().unwrap_or(manifest))?;
        let away = sources(ws, &cx.dirs.cache, &pins, &user_urls, &mut missing);
        checked.commits = pins.len();
        let mut builds = !args.no_artifacts && crate::cache_get::depends_on_mathlib(ws);
        if builds && let Some(shared) = crate::shared::Mathlib::of(ws) {
            missing.extend(shared.not_built());
            builds = false;
        }
        if builds {
            checked.archives = archives(
                ws,
                &cx.dirs.cache,
                toolchain_dir.as_deref(),
                &away,
                &mut missing,
            );
        }
        checked.unchecked = unchecked(ws, manifest);
        if args.hashes {
            let verbose = global.verbose > 0;
            let hashed = super::hashes::check(ws, &pins, &away, builds, verbose, &mut missing, out);
            checked.hashes = Some(hashed);
        }
    }
    Ok(show(&missing, &checked, toolchain_dir.is_some(), out))
}

/// The error for a manifest that needs new pins.
fn new_pins(manifest: &str, n: usize) -> Diagnostic {
    Diagnostic::new(
        Code::OfflineMissing,
        format!(
            "{manifest} needs new pins ({}), and zan needs the network to choose them",
            format::count(n as u64, "difference", "differences")
        ),
    )
    .hint("Run `zan sync` once without --offline")
}

/// What the check looked at.
#[derive(Debug, Default)]
struct Checked {
    /// The number of Git pins.
    commits: usize,
    /// The number of Mathlib archives, if zan checked them.
    archives: Option<usize>,
    /// The packages whose build zan did not check.
    unchecked: Vec<String>,
    /// What `--hashes` hashed.
    hashes: Option<Hashed>,
}

/// Check that each pin is the `HEAD` of its clone or in the Git store.
/// Gives the names of the packages whose clone is not at its pin.
fn sources(
    ws: &Path,
    store_root: &Path,
    pins: &[Pin],
    user_urls: &BTreeSet<String>,
    missing: &mut Vec<Diagnostic>,
) -> Vec<String> {
    // `Store::open` makes a store that is not there, so zan opens only one
    // that is.
    let store = store_root
        .join("VERSION")
        .is_file()
        .then(|| Store::open(store_root).ok())
        .flatten();
    let repos = store
        .as_ref()
        .and_then(|store| Some(GitStore::new(store, Git::find("git").ok()?)));
    let mut away = Vec::new();
    let mut absent = Vec::new();
    for pin in pins {
        let clone = pin
            .dir
            .split('/')
            .fold(ws.to_path_buf(), |p, part| p.join(part));
        if clone_head(&clone).as_deref() == Some(pin.rev.as_str()) {
            continue;
        }
        away.push(pin.name.clone());
        let stored = repos.as_ref().is_some_and(|repos| {
            let (Ok(url), Ok(rev)) = (
                crate::update::remote(ws, &pin.url, user_urls),
                zan_git::Rev::parse(&pin.rev),
            ) else {
                return false;
            };
            repos.open(&url).is_ok_and(|repo| repo.has(&rev))
        });
        if !stored {
            absent.push(format!("{} at {}", pin.name, pin.rev));
        }
    }
    if !absent.is_empty() {
        missing.push(
            Diagnostic::new(
                Code::OfflineMissing,
                format!(
                    "the Git store and the clones do not have {}",
                    absent.join(", ")
                ),
            )
            .hint("Run `zan sync` once without --offline"),
        );
    }
    away
}

/// `a is not at its pin`, or `a and b are not at their pin`.
pub(super) fn not_at_pin(away: &[String]) -> String {
    let (verb, pin) = if away.len() == 1 {
        ("is", "its")
    } else {
        ("are", "their")
    };
    format!("{} {verb} not at {pin} pin", super::and_list(away))
}

/// Check that the store has each Mathlib archive that the sources need.
/// The hashes come from the sources, so zan can check only when each
/// clone is at its pin. Gives the number of archives, if zan checked.
fn archives(
    ws: &Path,
    store_root: &Path,
    toolchain: Option<&Path>,
    away: &[String],
    missing: &mut Vec<Diagnostic>,
) -> Option<usize> {
    if !away.is_empty() {
        missing.push(
            Diagnostic::new(
                Code::OfflineMissing,
                format!(
                    "zan cannot check the Mathlib archives, because {}",
                    not_at_pin(away)
                ),
            )
            .hint("Run `zan sync --offline --no-artifacts`, then check again"),
        );
        return None;
    }
    let cache_dir = crate::cache_get::cache_dir(store_root);
    let result = Project::open(ws).and_then(|project| {
        let options = Options {
            items: Vec::new(),
            needed: false,
            force_download: false,
            force_unpack: false,
            unpack: true,
            repo: None,
            clean: Vec::new(),
        };
        // The record of the last `get` says if all is in place.
        if let Some(dir) = toolchain
            && let Some(summary) = zan_cache_mathlib::fresh(
                &project,
                &options,
                &cache_dir,
                &crate::cache_get::leantar_in(dir),
            )
        {
            return Ok((summary.modules, 0));
        }
        project.check()?;
        let roots = roots::resolve(&project, &[])?;
        let threads = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
        let hashes = hash::hash_modules(&project, &roots, threads)?;
        let absent = hashes
            .modules
            .iter()
            .filter(|m| !cache_dir.join(hash::ltar_name(m.hash)).is_file())
            .count();
        Ok((hashes.modules.len(), absent))
    });
    match result {
        Ok((total, 0)) => Some(total),
        Ok((total, absent)) => {
            missing.push(
                Diagnostic::new(
                    Code::OfflineMissing,
                    format!(
                        "the store does not have {absent} of the {} that the Mathlib sources need",
                        format::count(total as u64, "archive", "archives")
                    ),
                )
                .hint("Run `zan sync` once without --offline"),
            );
            Some(total)
        }
        Err(e) => {
            missing.push(e.to_diagnostic());
            None
        }
    }
}

/// The packages that the Mathlib cache does not build: the root, and each
/// package that the manifest of Mathlib does not have. With no Mathlib,
/// that is all of them.
pub(crate) fn unchecked(ws: &Path, manifest: &Manifest) -> Vec<String> {
    let covered: BTreeSet<String> = Project::open(ws)
        .ok()
        .filter(|_| crate::cache_get::depends_on_mathlib(ws))
        .map_or_else(BTreeSet::new, |project| {
            let mathlib = ws.join(project.mathlib_dir());
            let mut names: BTreeSet<String> = read_manifest(&mathlib, DEFAULT_MANIFEST_FILE)
                .ok()
                .flatten()
                .map_or_else(BTreeSet::new, |(_, m)| {
                    m.packages
                        .iter()
                        .map(|e| e.name.to_string_unescaped())
                        .collect()
                });
            names.insert("mathlib".to_owned());
            names
        });
    std::iter::once(manifest.name.to_string_unescaped())
        .chain(
            manifest
                .packages
                .iter()
                .map(|e| e.name.to_string_unescaped()),
        )
        .filter(|name| !covered.contains(name))
        .collect()
}

/// Show the result and give the exit code.
fn show(missing: &[Diagnostic], checked: &Checked, toolchain: bool, out: &Output) -> ExitCode {
    let exit = if missing.is_empty() {
        Exit::Success
    } else {
        Exit::Failure
    };
    if out.mode() == Mode::Json {
        let event = Event::new("result", out.elapsed_ms())
            .field("ok", missing.is_empty())
            .field("exit_code", exit.code())
            .field("elapsed_ms", out.elapsed_ms())
            .field(
                "data",
                json!({
                    "missing": missing.iter().map(ToString::to_string).collect::<Vec<_>>(),
                    "toolchain": toolchain,
                    "commits": checked.commits,
                    "archives": checked.archives,
                    "not_checked": checked.unchecked,
                    "hashes": checked.hashes.as_ref().map(Hashed::to_json),
                }),
            );
        out.event(&event);
        return exit.into();
    }
    for diagnostic in missing {
        out.warn_diagnostic(diagnostic);
    }
    if !checked.unchecked.is_empty() {
        out.note(&format!(
            "zan did not check the build of {}: `lake build` can need the network for a cloud release of {}",
            super::and_list(&checked.unchecked),
            if checked.unchecked.len() == 1 { "it" } else { "one of them" }
        ));
    }
    if let Some(hashed) = &checked.hashes {
        hashed.show(out);
    }
    if missing.is_empty() {
        let mut parts = Vec::new();
        if toolchain {
            parts.push("the toolchain".to_owned());
        }
        parts.push(format::count(
            checked.commits as u64,
            "pinned commit",
            "pinned commits",
        ));
        if let Some(n) = checked.archives {
            parts.push(format::count(
                n as u64,
                "Mathlib archive",
                "Mathlib archives",
            ));
        }
        out.summary(&format!(
            "This machine has what zan sync --offline needs: {}",
            super::and_list(&parts)
        ));
    } else {
        out.summary(&format!(
            "zan sync --offline cannot finish: {} missing on this machine",
            format::count(missing.len() as u64, "part is", "parts are")
        ));
    }
    exit.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_packages_away_from_their_pin_read_as_text() {
        let names = |list: &[&str]| list.iter().map(|&n| n.to_owned()).collect::<Vec<_>>();
        assert_eq!(
            not_at_pin(&names(&["mathlib"])),
            "mathlib is not at its pin"
        );
        assert_eq!(
            not_at_pin(&names(&["mathlib", "plausible", "Cli"])),
            "mathlib, plausible and Cli are not at their pin"
        );
    }
}
