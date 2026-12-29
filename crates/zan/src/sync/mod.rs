//! `zan sync`: make the workspace match its manifest.
//!
//! The steps come in this order:
//! 1. zan finishes the work of a zan that was killed: it ends the write
//!    of the files and puts back the clones that it moved aside.
//! 2. zan installs the toolchain, unless `--no-toolchain`.
//! 3. If the manifest does not match the lakefiles, zan chooses the pins
//!    as `zan lock` does, checks them out, and only then writes the
//!    manifest. `--locked` makes the difference an error, and `--frozen`
//!    skips this step.
//! 4. zan checks out the pin of each Git package. A path package stays as
//!    it is.
//! 5. zan gets the Mathlib cache, unless `--no-artifacts`.
//!
//! zan holds the lock of the workspace from the first step to the last.
//! A `lakefile.lean` runs in the check of step 3, so with such a lakefile
//! zan installs the toolchain first. With a `lakefile.toml`, step 3 comes
//! first, so `--locked` fails before zan uses the network.
//!
//! A clone that is not at its pin moves to it only if the new checkout
//! loses nothing: git shows no changed file, and a remote branch or the
//! Git store has each commit of the clone. A `HEAD` at another commit is
//! not work of the user by itself. Any other clone stays as it is, with a
//! warning (Z0311), and the last line names it. `zan sync` never moves a
//! clone to `.lake/zan/kept`. With `--locked`, a clone that stays at
//! another commit than its pin makes the exit code 1 (Z0308), because CI
//! runs `--locked` to be sure that the workspace matches.
//!
//! `zan sync --check` changes nothing and uses no network. See [`check`].
//! If zan cannot write the workspace, see [`read_only`].

pub(crate) mod check;
mod hashes;
mod read_only;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;

use zan_cli::args::{CacheGetArgs, GlobalArgs, SyncArgs};
use zan_errors::{Code, Diagnostic};
use zan_git::Rev;
use zan_manifest::{DEFAULT_MANIFEST_FILE, Manifest, Source};
use zan_output::{Event, Mode, format};
use zan_resolver::{ConfigLang, Step};
use zan_store::Store;
use zan_toolchain::Settings;
use zan_workspace::DEFAULT_PACKAGES_DIR;

use crate::Output;
use crate::active;
use crate::lock::read_manifest;
use crate::toolchain::Context;
use crate::update::{self, Last, LazyGit, Runner, TOOLCHAIN_FILE};

/// `zan sync`, or `zan sync --check`.
pub(crate) fn run(args: &SyncArgs, global: &GlobalArgs, out: &Output) -> ExitCode {
    if args.check {
        return match check::run(args, global, out) {
            Ok(code) => code,
            Err(diagnostic) => out.finish(Err(diagnostic)),
        };
    }
    out.finish(sync(args, global, out))
}

/// The context of the command in the workspace, and the workspace.
pub(crate) fn workspace(
    global: &GlobalArgs,
) -> Result<(Context, zan_workspace::Found), Diagnostic> {
    let mut cx = Context::new(global)?;
    let found = zan_workspace::find_root(&cx.cwd, global.project.as_deref())
        .map_err(|e| e.to_diagnostic())?;
    // The toolchain is the one of the workspace, also with `--project`.
    cx.cwd.clone_from(&found.dir);
    Ok((cx, found))
}

/// What the checkouts did.
#[derive(Debug, Default)]
struct Done {
    /// The number of clones that zan made or moved.
    changed: usize,
    /// The directories of the clones that zan left as they are.
    kept: Vec<String>,
    /// The part of `kept` that is not at its pin.
    away: Vec<String>,
}

impl Done {
    /// Take the result of `runner`, and show its warnings.
    fn add(&mut self, runner: &mut Runner<'_, '_>, out: &Output) {
        for warning in &runner.warnings {
            out.warn_diagnostic(warning);
        }
        self.changed += runner.changed;
        self.kept.append(&mut runner.kept);
        self.away.append(&mut runner.away);
    }
}

/// `zan sync`.
fn sync(args: &SyncArgs, global: &GlobalArgs, out: &Output) -> Result<(), Diagnostic> {
    let (cx, found) = workspace(global)?;
    let ws = found.dir.as_path();
    let _lock = match update::lock_workspace(ws, out) {
        Ok(lock) => lock,
        Err(refused) if read_only::is_cause(&refused) => {
            return read_only::sync(&cx, &found, refused, args, global, out);
        }
        Err(e) => return Err(e),
    };
    update::recover(ws, global, out)?;
    crate::shared::refresh(ws, out)?;
    let start = read_manifest(ws, DEFAULT_MANIFEST_FILE)?;
    for warning in update::tidy(ws, &packages_dir(start.as_ref().map(|(_, m)| m)))? {
        out.warn_diagnostic(&warning);
    }
    let early = if found.lang == ConfigLang::Lean {
        Some(toolchain(&cx, args, global)?)
    } else {
        None
    };
    let mut done = Done::default();
    let (manifest_file, written) = if global.frozen {
        (DEFAULT_MANIFEST_FILE.to_owned(), Vec::new())
    } else {
        let mut steps = |last: &Last<'_>, git: &mut LazyGit<'_>| {
            let dir = &last.disk.root.packages_dir;
            let known = update::known_revs(last.disk.start.manifest.bytes.as_deref(), dir);
            let mut runner =
                Runner::new(last.disk.ws, dir, git, last.disk.user_urls, &known).keep_in_place();
            let result = runner.run_all(&last.steps(out)?);
            done.add(&mut runner, out);
            result
        };
        let synced = crate::lock::sync_step(global, &mut steps, out)?;
        (synced.manifest, synced.written)
    };
    // The lock step can change `lean-toolchain`.
    let toolchain_dir = match early {
        Some(dir) if !written.iter().any(|f| f == TOOLCHAIN_FILE) => dir,
        _ => toolchain(&cx, args, global)?,
    };
    let Some((_, manifest)) = read_manifest(ws, &manifest_file)? else {
        // The check of the lock step says that a root with `require`s
        // needs a manifest, so this root has none.
        no_packages(found.config_file(), &written, out);
        return Ok(());
    };
    let store = Store::open(&cx.dirs.cache).map_err(|e| e.to_diagnostic())?;
    let start_bytes = start.as_ref().map(|(bytes, _)| bytes.as_slice());
    let built = crate::vendor::built(ws, &manifest)?;
    match &built {
        Some(built) => crate::vendor::warn_old(ws, &manifest, built, out),
        None => crate::vendor::note_unused(ws, out),
    }
    let built = built.as_ref().unwrap_or(&manifest);
    sources(ws, built, start_bytes, &store, &mut done, global, out)?;
    let artifacts = artifacts(ws, args, toolchain_dir.as_deref(), global, out)?;
    last_line(&manifest_file, &manifest, &written, &done, artifacts, out);
    if global.locked && !done.away.is_empty() {
        // CI runs `--locked` to be sure that the workspace matches.
        let away = names(&done.away, &packages_dir(Some(&manifest)));
        return Err(Diagnostic::new(
            Code::ManifestOutOfDate,
            format!(
                "{} {} in {manifest_file}, and --locked needs each clone at its pin",
                and_list(&away),
                if away.len() == 1 {
                    "is not at its pin"
                } else {
                    "are not at their pins"
                },
            ),
        )
        .hint("Save your work in another place and remove the directory, then run `zan sync --locked` again"));
    }
    Ok(())
}

/// Install the toolchain of the workspace if it is not installed, and
/// record the project, so that `zan gc` keeps the toolchain. Gives
/// its directory, or `None` if it is not installed and `--no-toolchain`
/// does not allow the install.
fn toolchain(
    cx: &Context,
    args: &SyncArgs,
    global: &GlobalArgs,
) -> Result<Option<PathBuf>, Diagnostic> {
    let settings = Settings::load(&cx.dirs).map_err(|e| e.to_diagnostic())?;
    let found = active::find(cx, global.toolchain.as_deref(), &settings)?;
    zan_workspace::lake_version(Some(&found.name.to_string()))?;
    crate::proxy::note_project(cx, &cx.cwd, &found.name.to_string());
    if let Some((dir, _)) = found.location {
        return Ok(Some(dir));
    }
    if args.no_toolchain {
        return Ok(None);
    }
    crate::proxy::install(cx, global, &found, &AtomicBool::new(false)).map(Some)
}

/// The packages directory of a manifest, normalized.
fn packages_dir(manifest: Option<&Manifest>) -> String {
    zan_resolver::path::normalize(
        manifest
            .and_then(|m| m.packages_dir.as_deref())
            .unwrap_or(DEFAULT_PACKAGES_DIR),
    )
}

/// A Git package of the manifest: its name, the directory of its clone,
/// the URL that Lake clones from, and its pin.
pub(crate) struct Pin {
    pub(crate) name: String,
    pub(crate) dir: String,
    pub(crate) url: String,
    /// The URL in the manifest. `LAKE_PKG_URL_MAP` can give another `url`.
    pub(crate) listed: String,
    pub(crate) rev: String,
}

/// The Git packages of `manifest`. As Lake does, zan clones from the URL
/// of `LAKE_PKG_URL_MAP` when the map has the package. Also gives the URLs
/// that the user wrote, which can be local paths.
pub(crate) fn pins(manifest: &Manifest) -> Result<(Vec<Pin>, BTreeSet<String>), Diagnostic> {
    let url_map = update::url_map()?;
    let dir = packages_dir(Some(manifest));
    let mut user_urls: BTreeSet<String> = url_map.values().cloned().collect();
    let mut pins = Vec::new();
    for entry in &manifest.packages {
        let Source::Git { url, rev, .. } = &entry.source else {
            continue;
        };
        // The entries that are not inherited come from the `require`s of
        // the root, so the user wrote their URLs.
        if !entry.inherited {
            user_urls.insert(url.clone());
        }
        let name = entry.name.to_string_unescaped();
        pins.push(Pin {
            dir: zan_resolver::path::join(&dir, &name),
            url: url_map.get(&entry.name).unwrap_or(url).clone(),
            listed: url.clone(),
            rev: rev.clone(),
            name,
        });
    }
    Ok((pins, user_urls))
}

/// Check out the pin of each Git package of `manifest`, except the clones
/// that zan already left as they are. `start` is the manifest before the
/// sync: a clone at its pin there has no commit of the user. Offline, zan
/// first checks that it has each commit.
fn sources(
    ws: &Path,
    manifest: &Manifest,
    start: Option<&[u8]>,
    store: &Store,
    done: &mut Done,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    let (pins, user_urls) = pins(manifest)?;
    let steps: Vec<Step> = pins
        .iter()
        .filter(|pin| !done.kept.contains(&pin.dir))
        .map(|pin| Step::Checkout {
            dir: pin.dir.clone(),
            url: pin.url.clone(),
            commit: pin.rev.clone(),
        })
        .collect();
    let mut git = LazyGit::for_command(store, global)?;
    if global.offline {
        let missing = not_here(ws, &pins, &user_urls, &mut git);
        if !missing.is_empty() {
            let names: Vec<&str> = missing.iter().map(|pin| pin.name.as_str()).collect();
            let diagnostic = Diagnostic::new(
                Code::OfflineMissing,
                format!(
                    "the Git store does not have the pin of {}, and --offline does not allow a fetch",
                    names.join(", ")
                ),
            );
            let lines = missing.iter().map(|pin| {
                let url = zan_git::redact(&pin.url);
                format!("{} needs the commit {} of {url}", pin.name, pin.rev)
            });
            return Err(lines
                .fold(diagnostic, Diagnostic::detail)
                .hint("Run the same command once without --offline"));
        }
    }
    let packages_dir = packages_dir(Some(manifest));
    let known = update::known_revs(start, &packages_dir);
    let mut runner = Runner::new(ws, &packages_dir, &git, &user_urls, &known).keep_in_place();
    let result = runner.run_all(&steps);
    done.add(&mut runner, out);
    result
}

/// Check out the pin of each Git package of `manifest` in the new project
/// `ws`, which zan made itself. The manifest does not change.
pub(crate) fn checkout_pins(
    ws: &Path,
    manifest: &Manifest,
    store: &Store,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    sources(ws, manifest, None, store, &mut Done::default(), global, out)
}

/// The packages whose pin is neither the `HEAD` of the clone
/// nor in the Git store. This starts no git.
fn not_here<'p>(
    ws: &Path,
    pins: &'p [Pin],
    user_urls: &BTreeSet<String>,
    git: &mut LazyGit<'_>,
) -> Vec<&'p Pin> {
    pins.iter()
        .filter(|pin| {
            let clone = pin
                .dir
                .split('/')
                .fold(ws.to_path_buf(), |p, part| p.join(part));
            if crate::lock::clone_head(&clone).as_deref() == Some(pin.rev.as_str()) {
                return false;
            }
            !in_store(ws, pin, user_urls, git)
        })
        .collect()
}

/// The Git store has the pin of `pin`.
fn in_store(ws: &Path, pin: &Pin, user_urls: &BTreeSet<String>, git: &mut LazyGit<'_>) -> bool {
    let (Ok(url), Ok(rev)) = (
        update::remote(ws, &pin.url, user_urls),
        Rev::parse(&pin.rev),
    ) else {
        return false;
    };
    git.repos()
        .and_then(|repos| repos.open(&url).map(|repo| repo.has(&rev)))
        .unwrap_or(false)
}

/// What the artifacts step did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Artifacts {
    /// The project uses no Mathlib or the one of the shared packages, or
    /// `--no-artifacts`.
    None,
    /// zan got the Mathlib cache.
    Got,
    /// The toolchain is not installed, so zan did not get the cache.
    NoToolchain,
}

/// Get the Mathlib cache, if the project uses Mathlib. With
/// `--no-toolchain` and no toolchain, zan does not, because the unpack
/// needs it.
fn artifacts(
    ws: &Path,
    args: &SyncArgs,
    toolchain: Option<&Path>,
    global: &GlobalArgs,
    out: &Output,
) -> Result<Artifacts, Diagnostic> {
    if args.no_artifacts || !crate::cache_get::depends_on_mathlib(ws) {
        return Ok(Artifacts::None);
    }
    if let Some(shared) = crate::shared::Mathlib::of(ws) {
        if let Some(diagnostic) = shared.not_built() {
            out.warn_diagnostic(&diagnostic);
        }
        return Ok(Artifacts::None);
    }
    if toolchain.is_none() {
        out.note(
            "zan did not get the Mathlib cache: the toolchain is not installed, and --no-toolchain does not allow the install",
        );
        return Ok(Artifacts::NoToolchain);
    }
    let get = CacheGetArgs {
        items: Vec::new(),
        service: None,
        rev: None,
        mathlib: true,
        lake: false,
        force: false,
        needed: false,
    };
    crate::cache_get::get_in(ws, &get, None, &[], global, out)?;
    Ok(Artifacts::Got)
}

/// Show the last line for a project with no manifest.
fn no_packages(config_file: &str, written: &[String], out: &Output) {
    out.done(&done_event(0, 0, &[], written, false, out));
    out.summary(&format!(
        "{config_file} has no dependencies, so zan sync has nothing to check out"
    ));
}

/// The event at the end of `zan sync`.
fn done_event(
    packages: usize,
    checked_out: usize,
    kept: &[String],
    written: &[String],
    mathlib_cache: bool,
    out: &Output,
) -> Event {
    Event::new("sync.done", out.elapsed_ms())
        .field("packages", packages)
        .field("checked_out", checked_out)
        .field("kept", kept.to_vec())
        .field("written", written.to_vec())
        .field("mathlib_cache", mathlib_cache)
}

/// Show the last line. If zan left a clone as it is, the line names it and
/// does not say that the workspace matches the manifest.
fn last_line(
    manifest_file: &str,
    manifest: &Manifest,
    written: &[String],
    done: &Done,
    artifacts: Artifacts,
    out: &Output,
) {
    let kept = names(&done.kept, &packages_dir(Some(manifest)));
    let total = manifest.packages.len();
    if out.mode() == Mode::Json {
        let got = artifacts == Artifacts::Got;
        out.done(&done_event(total, done.changed, &kept, written, got, out));
        return;
    }
    let packages = format::count(total as u64, "package", "packages");
    if !kept.is_empty() {
        out.summary(&format!(
            "Synced {} of {packages} with {manifest_file}. zan left {} as {}, with changes that {manifest_file} does not have",
            total.saturating_sub(kept.len()),
            and_list(&kept),
            if kept.len() == 1 { "it is" } else { "they are" },
        ));
        return;
    }
    let mut parts = Vec::new();
    if !written.is_empty() {
        parts.push(format!("wrote {}", written.join(" and ")));
    }
    if done.changed > 0 {
        parts.push(format!(
            "checked out {}",
            format::count(done.changed as u64, "package", "packages")
        ));
    }
    if parts.is_empty() {
        out.summary(&format!(
            "Synced {packages} with {manifest_file}: {} in place already",
            if total == 1 { "it was" } else { "all were" },
        ));
    } else {
        out.summary(&format!(
            "Synced {packages} with {manifest_file}: {}",
            parts.join(", ")
        ));
    }
}

/// The names of the clones in `dirs`: their paths in `packages_dir`.
fn names(dirs: &[String], packages_dir: &str) -> Vec<String> {
    dirs.iter()
        .map(|d| {
            d.strip_prefix(packages_dir)
                .and_then(|rest| rest.strip_prefix('/'))
                .unwrap_or(d)
                .to_owned()
        })
        .collect()
}

/// `a`, `a and b`, or `a, b and c`.
pub(crate) fn and_list(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_of_names_reads_as_text() {
        assert_eq!(and_list(&[]), "");
        assert_eq!(and_list(&["a".to_owned()]), "a");
        assert_eq!(
            and_list(&["a".to_owned(), "b".to_owned(), "c".to_owned()]),
            "a, b and c"
        );
    }
}
