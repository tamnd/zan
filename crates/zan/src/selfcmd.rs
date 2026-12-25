//! `zan self update`, `zan self install` and `zan self uninstall`.

use std::ffi::OsString;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use zan_cli::args::GlobalArgs;
use zan_errors::{Code, Diagnostic, Exit};
use zan_output::path::display_path;
use zan_output::{Event, Mode, Style, format};
use zan_self::{
    DEFAULT_PROXIES, ELAN_PROXY, Linked, Manager, Receipt, Source, UpdateOptions, Version,
};

use crate::Output;

/// The command that [`mirror_error`] names for an update.
pub(crate) const UPDATE: &str = "`zan self update`";

fn env(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

fn current_exe() -> Result<PathBuf, Diagnostic> {
    std::env::current_exe().map_err(|e| {
        Diagnostic::new(Code::Internal, "cannot find the path of the running zan")
            .cause(e.to_string())
    })
}

fn home_dir() -> Option<PathBuf> {
    env(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
}

fn show(path: &Path) -> String {
    display_path(path, None, home_dir().as_deref())
}

/// Write a warning. Silent mode writes nothing, and JSON mode writes an event.
fn warn(out: &Output, message: &str) {
    match out.mode() {
        Mode::Silent => {}
        Mode::Json => out.event(&Event::new("warning", out.elapsed_ms()).field("message", message)),
        _ => {
            let label = out.painter.paint(Style::Warning, "warning");
            let text = out.painter.paint_code_spans(message);
            let _ = writeln!(io::stderr().lock(), "{label}: {text}");
        }
    }
}

/// The error of `command` if a mirror stands in for the download URL of the
/// releases. Then the SHA-256 of a release would also come from the mirror,
/// so zan cannot check the release. `zan doctor` uses this too.
pub(crate) fn mirror_error(
    command: &str,
    mirrors: &zan_http::Mirrors,
    source: &Source,
) -> Option<Diagnostic> {
    let found = mirrors.find(&source.download)?;
    Some(
        Diagnostic::new(
            Code::SettingInvalid,
            format!("{command} cannot use the mirror of {}", found.upstream),
        )
        .cause("the SHA-256 of a release would also come from the mirror, so zan cannot check the release")
        .hint("Set `ZAN_INSTALLER_DOWNLOAD_URL` to the URL of the releases on a server that you trust"),
    )
}

/// Where zan finds its releases. `home` is the data directory of zan.
pub(crate) fn release_source(home: &Path) -> Source {
    let receipt_url = Receipt::load(&home.join(zan_self::RECEIPT))
        .ok()
        .flatten()
        .and_then(|receipt| receipt.download_url);
    Source::from_lookup(env, receipt_url.as_deref())
}

/// `zan self update`.
pub(crate) fn update(
    version: Option<&str>,
    dry_run: bool,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    let version = version
        .map(|text| {
            text.parse::<Version>()
                .map_err(|_| zan_self::Error::BadVersion(text.to_owned()).to_diagnostic())
        })
        .transpose()?;
    let home = zan_self::zan_home(env).map_err(|e| e.to_diagnostic())?;
    let exe = current_exe()?;
    let source = release_source(&home);
    let client = crate::net::client(global)?;
    if let Some(e) = mirror_error(UPDATE, &client.config().mirrors, &source) {
        return Err(e);
    }
    let current = Version::current();
    let options = UpdateOptions { version, dry_run };
    let result = zan_self::update(&client, &source, &home, &exe, &current, &options)
        .map_err(|e| e.to_diagnostic())?;

    out.event(
        &Event::new("self.update", out.elapsed_ms())
            .field("from", result.from.to_string())
            .field("to", result.to.to_string())
            .field("binary", result.binary.to_string_lossy().into_owned())
            .field("relinked", result.relinked.len())
            .field("asset", result.asset.as_str())
            .field("sha256", result.sha256.as_str())
            .field("dry_run", result.dry_run)
            .field("changed", !result.dry_run && !result.is_up_to_date()),
    );
    if result.is_up_to_date() {
        out.summary(&format!("zan {} is up to date", result.from));
        return Ok(());
    }
    if result.is_downgrade() {
        warn(
            out,
            &format!(
                "zan {} is older than the running zan {}",
                result.to, result.from
            ),
        );
    }
    if result.dry_run {
        out.summary(&format!(
            "Would update zan from {} to {} in {}",
            result.from,
            result.to,
            show(&result.binary)
        ));
        return Ok(());
    }
    out.summary(&format!(
        "Updated zan from {} to {} in {}",
        result.from,
        result.to,
        format::duration(std::time::Duration::from_millis(out.elapsed_ms()))
    ));
    // The names that zan took from elan are links to the old zan. They still
    // work, so a problem here does not make the update fail.
    for elan in zan_self::own_takeovers(&home, &result.binary, env) {
        if let Err(e) = zan_self::take_over(&home, &result.binary, &result.to, &elan) {
            warn(
                out,
                &format!(
                    "the programs in {} are still zan {}: {e}. Run `zan self install --as-elan`",
                    show(&elan.join("bin")),
                    result.from
                ),
            );
        }
    }
    Ok(())
}

/// `zan self uninstall`.
pub(crate) fn uninstall(purge: bool, yes: bool, global: &GlobalArgs, out: &Output) -> ExitCode {
    let plan = match plan(purge, global) {
        Ok(plan) => plan,
        Err(diagnostic) => return out.finish(Err(diagnostic)),
    };
    if !plan.purge.is_empty() && !yes {
        let interactive =
            io::stdin().is_terminal() && io::stderr().is_terminal() && out.mode() != Mode::Json;
        if !interactive {
            return out.error(
                "`--purge` removes the store and the settings. Add `--yes` to confirm it",
                Exit::Usage,
            );
        }
        if !confirm(&plan) {
            out.summary("zan removed nothing");
            return Exit::Failure.into();
        }
    }
    for kept in &plan.kept {
        warn(
            out,
            &format!(
                "zan keeps `{}`, because it is not a link to zan",
                show(kept)
            ),
        );
    }
    // Look before the removal: the canonical path of a directory that
    // `--purge` removes is gone after it.
    let lake_cache = lake_cache_in_zan(global, &plan);
    let removed = match zan_self::uninstall(&plan) {
        Ok(removed) => removed,
        Err(e) => return out.finish(Err(e.to_diagnostic())),
    };
    for warning in &removed.warnings {
        warn(out, warning);
    }
    if let Some(dir) = lake_cache {
        warn(
            out,
            &format!(
                "`LAKE_CACHE_DIR` still points to `{}`, in the data of zan. \
                 Unset it, or Lake keeps using that directory",
                show(&dir)
            ),
        );
    }
    report(&plan, &removed, out);
    Exit::Success.into()
}

/// Tell what `zan self uninstall` removed, and what the user does next.
fn report(plan: &zan_self::Plan, removed: &zan_self::Removed, out: &Output) {
    let proxies = removed.files.iter().filter(|f| **f != plan.binary).count();
    let proxies = format::count(
        u64::try_from(proxies).unwrap_or(u64::MAX),
        "proxy",
        "proxies",
    );
    // The command that removes the binary, if another program owns it.
    let next = match (&plan.receipt, plan.manager) {
        (Some(_), _) => None,
        (None, Some(manager)) => Some(format!("Now run `{}`", manager.uninstall_command())),
        (None, None) => Some(format!("Now remove `{}`", show(&plan.binary))),
    };
    out.event(
        &Event::new("self.uninstall", out.elapsed_ms())
            .field(
                "version",
                plan.receipt
                    .as_ref()
                    .map_or(crate::VERSION, |r| r.version.as_str()),
            )
            .field("manager", plan.manager.map(|m| m.name().replace('`', "")))
            .field("binary_removed", plan.receipt.is_some())
            .field("files", removed.files.len())
            .field("path_edits", removed.path_edits.len())
            .field(
                "elan_restored",
                removed
                    .restored
                    .iter()
                    .map(|r| r.elan_home.to_string_lossy().into_owned())
                    .collect::<Vec<_>>(),
            )
            .field(
                "purged",
                removed
                    .purged
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect::<Vec<_>>(),
            )
            .field("bytes", plan.purge_bytes())
            .field("next", next.as_deref()),
    );
    for restored in &removed.restored {
        report_restored(restored, out);
    }
    match &plan.receipt {
        Some(receipt) => out.summary(&format!(
            "Removed zan {} and {proxies} from {}",
            receipt.version,
            show(&receipt.install_dir)
        )),
        None if !removed.files.is_empty() => out.summary(&format!(
            "Removed {proxies} from {}",
            show(plan.binary.parent().unwrap_or(&plan.binary))
        )),
        None => {}
    }
    if !removed.path_edits.is_empty() {
        out.summary(&format!(
            "Removed the PATH changes from {}. A new shell has the new PATH",
            format::count(
                u64::try_from(removed.path_edits.len()).unwrap_or(u64::MAX),
                "file",
                "files"
            )
        ));
    }
    if !removed.purged.is_empty() {
        out.summary(&format!(
            "Removed {} of data in {}",
            format::bytes(plan.purge_bytes()),
            format::count(
                u64::try_from(removed.purged.len()).unwrap_or(u64::MAX),
                "directory",
                "directories"
            )
        ));
    }
    if let Some(next) = next {
        out.summary(&next);
    }
}

/// The `LAKE_CACHE_DIR` of the user, if it is in a directory of zan.
///
/// The `lake` proxy sets `LAKE_CACHE_DIR` to the Lake cache in the store of
/// zan only for the `lake` that it starts. A value in the environment of zan
/// comes from the user, for example from a shell profile. After the
/// uninstall Lake keeps using that directory, also when `--purge` removed
/// it. `LAKE_ARTIFACT_CACHE` only turns the artifact cache on or off, and
/// that cache is in `LAKE_CACHE_DIR`.
fn lake_cache_in_zan(global: &GlobalArgs, plan: &zan_self::Plan) -> Option<PathBuf> {
    let value = env("LAKE_CACHE_DIR").filter(|v| !v.is_empty())?;
    let mut dirs = vec![plan.home.clone()];
    if let Ok(found) = zan_toolchain::Dirs::from_lookup(global.cache_dir.clone(), env) {
        dirs.push(found.cache);
    }
    let path = std::env::current_dir().ok()?.join(value);
    is_in_any(&path, &dirs).then_some(path)
}

/// True if `path` is in one of `dirs`, by the paths as they are or by their
/// canonical paths. A canonical path needs the directory to exist.
fn is_in_any(path: &Path, dirs: &[PathBuf]) -> bool {
    let real = |p: &Path| std::fs::canonicalize(p).ok();
    let real_path = real(path);
    dirs.iter().any(|dir| {
        path.starts_with(dir)
            || real_path
                .as_deref()
                .zip(real(dir))
                .is_some_and(|(p, d)| p.starts_with(d))
    })
}

fn plan(purge: bool, global: &GlobalArgs) -> Result<zan_self::Plan, Diagnostic> {
    let home = zan_self::zan_home(env).map_err(|e| e.to_diagnostic())?;
    let exe = current_exe()?;
    let dirs = if purge {
        let dirs = zan_toolchain::Dirs::from_lookup(global.cache_dir.clone(), env)
            .map_err(|e| e.to_diagnostic())?;
        vec![dirs.cache, dirs.config, home.clone()]
    } else {
        Vec::new()
    };
    zan_self::plan_uninstall(&home, &exe, &dirs, env).map_err(|e| e.to_diagnostic())
}

/// `zan self install`: make the proxies next to the running zan. With
/// `--as-elan`, or if zan did that before, also put zan at the names of elan.
pub(crate) fn install(as_elan: bool, out: &Output) -> Result<(), Diagnostic> {
    let exe = current_exe()?;
    let home = zan_self::zan_home(env).map_err(|e| e.to_diagnostic())?;
    let mut homes = zan_self::own_takeovers(&home, &exe, env);
    let elan = install_proxies(as_elan || !homes.is_empty(), out)?;
    if as_elan && let Some(own) = elan_home() {
        // With no elan, zan has its own `elan`. A package manager has its own
        // proxies and no `elan`, so there zan still needs the home of elan.
        let own_elan = !zan_self::find_proxies(&exe, &[ELAN_PROXY]).is_empty();
        if elan.is_none() && own_elan && homes.is_empty() {
            out.summary("elan is not installed, so the `elan` next to zan is enough");
        } else if !homes.iter().any(|h| zan_self::same_file(h, &own)) {
            homes.push(own);
        }
    }
    let mut taken = false;
    for elan in homes {
        let done = zan_self::take_over(&home, &exe, &Version::current(), &elan)
            .map_err(|e| e.to_diagnostic())?;
        let bin = elan.join("bin");
        out.event(
            &Event::new("elan.take_over", out.elapsed_ms())
                .field("dir", bin.to_string_lossy().into_owned())
                .field("replaced", names(&done.replaced))
                .field("linked", names(&done.linked))
                .field("unchanged", names(&done.unchanged)),
        );
        if done.replaced.is_empty() && done.linked.is_empty() {
            out.summary(&format!("The programs in {} are this zan", show(&bin)));
        } else {
            out.summary(&format!(
                "Put zan at {} in {}, so VS Code uses zan. To undo it, run `zan elan restore`",
                count_names(done.replaced.len() + done.linked.len()),
                show(&bin)
            ));
        }
        taken = true;
    }
    // A package manager removes only its own files, and then there is no zan
    // to give the names back.
    if taken && let Some(manager) = package_manager(&exe, &home) {
        out.summary(&format!(
            "{} does not know the names of elan. After it updates zan, run `zan self install --as-elan`. \
             Before it removes zan, run `zan elan restore`",
            manager.name()
        ));
    }
    check_path(&exe, out);
    Ok(())
}

/// The receipt of the installer, if it installed the zan `exe`.
fn own_receipt(exe: &Path, home: &Path) -> Option<Receipt> {
    Receipt::load(&home.join(zan_self::RECEIPT))
        .ok()
        .flatten()
        .filter(|r| zan_self::same_file(&r.binary_path(), exe))
}

/// The package manager that installed the zan `exe`.
fn package_manager(exe: &Path, home: &Path) -> Option<Manager> {
    match own_receipt(exe, home) {
        Some(_) => None,
        None => Manager::detect(exe),
    }
}

fn count_names(count: usize) -> String {
    format::count(u64::try_from(count).unwrap_or(u64::MAX), "name", "names")
}

/// `zan elan restore`: give the names of elan back.
pub(crate) fn restore_elan(out: &Output) -> Result<(), Diagnostic> {
    let home = zan_self::zan_home(env).map_err(|e| e.to_diagnostic())?;
    let mut changed = false;
    for elan in zan_self::takeovers(&home, env) {
        let restored = zan_self::restore(&home, &elan).map_err(|e| e.to_diagnostic())?;
        if let Some(restored) = restored {
            report_restored(&restored, out);
            changed = true;
        }
    }
    if !changed {
        out.event(&Event::new("elan.restore", out.elapsed_ms()).field("changed", false));
        out.summary("zan has no name of elan. zan changed nothing");
    }
    Ok(())
}

/// Tell what zan gave back to elan.
fn report_restored(restored: &zan_self::Restored, out: &Output) {
    let bin = restored.elan_home.join("bin");
    out.event(
        &Event::new("elan.restore", out.elapsed_ms())
            .field("dir", bin.to_string_lossy().into_owned())
            .field("restored", names(&restored.restored))
            .field("removed", names(&restored.removed))
            .field("kept", names(&restored.kept))
            .field("lost", names(&restored.lost))
            .field("changed", true),
    );
    if !restored.lost.is_empty() {
        warn(
            out,
            &format!(
                "zan cannot find the files of elan for {}. Install elan again with its installer",
                names(&restored.lost).join(", ")
            ),
        );
    }
    out.summary(&format!(
        "Gave {} in {} back to elan",
        count_names(restored.restored.len() + restored.kept.len()),
        show(&bin)
    ));
}

/// The names of programs, with no `.exe`.
fn names(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .filter_map(|p| p.file_stem())
        .map(|n| n.to_string_lossy().into_owned())
        .collect()
}

/// Make the proxies next to zan, and give the directory of elan if there is
/// one. If `taken`, zan has or gets the names of elan.
fn install_proxies(taken: bool, out: &Output) -> Result<Option<PathBuf>, Diagnostic> {
    let exe = current_exe()?;
    let dir = exe.parent().unwrap_or(&exe).to_owned();
    let home = zan_self::zan_home(env).map_err(|e| e.to_diagnostic())?;
    let receipt_path = home.join(zan_self::RECEIPT);
    let receipt = own_receipt(&exe, &home);
    let manager = package_manager(&exe, &home);
    if let Some(manager) = manager.filter(|m| m.owns_bin_dir()) {
        out.event(
            &Event::new("self.install", out.elapsed_ms())
                .field("dir", dir.to_string_lossy().into_owned())
                .field("manager", manager.name().replace('`', ""))
                .field("changed", false),
        );
        out.summary(&format!(
            "{} installed this zan, and its package makes the proxies. zan changed nothing",
            manager.name()
        ));
        return Ok(zan_self::find_elan(&exe, env));
    }

    // zan gives the `elan` command only if there is no elan. An `elan` that
    // zan made before stays a proxy of zan.
    let elan = zan_self::find_elan(&exe, env)
        .filter(|_| zan_self::find_proxies(&exe, &[ELAN_PROXY]).is_empty());
    let mut proxies = DEFAULT_PROXIES.to_vec();
    if elan.is_none() {
        proxies.push(ELAN_PROXY);
    }
    let linked = zan_self::link_proxies(&exe, &proxies, env).map_err(|e| e.to_diagnostic())?;
    if let Some(mut receipt) = receipt {
        // The installer made the proxies. A proxy that zan made now goes in
        // the receipt, so that `zan self update` and `zan self uninstall`
        // know it.
        let mut changed = false;
        for name in proxies {
            if linked.made.contains(&zan_self::proxy_path(&exe, name))
                && !receipt.proxies.iter().any(|p| p == name)
            {
                receipt.proxies.push(name.to_owned());
                changed = true;
            }
        }
        if changed {
            receipt.save(&receipt_path).map_err(|e| e.to_diagnostic())?;
        }
    }
    for kept in &linked.kept {
        warn(
            out,
            &format!(
                "zan keeps `{}`, because it is not a link to zan",
                show(kept)
            ),
        );
    }
    out.event(
        &Event::new("self.install", out.elapsed_ms())
            .field("dir", dir.to_string_lossy().into_owned())
            .field("manager", manager.map(|m| m.name().replace('`', "")))
            .field("made", names(&linked.made))
            .field("relinked", names(&linked.relinked))
            .field("unchanged", names(&linked.unchanged))
            .field("kept", names(&linked.kept))
            .field(
                "elan",
                elan.as_ref().map(|dir| dir.to_string_lossy().into_owned()),
            )
            .field("changed", !linked.is_unchanged()),
    );
    summarize(&linked, &dir, out);
    if !taken && let Some(elan) = &elan {
        out.summary(&format!(
            "elan is installed in {}, and VS Code keeps using elan. To use zan in VS Code, run `zan self install --as-elan`",
            show(elan)
        ));
    }
    Ok(elan)
}

fn summarize(linked: &Linked, dir: &Path, out: &Output) {
    let count = |paths: &[PathBuf]| {
        format::count(
            u64::try_from(paths.len()).unwrap_or(u64::MAX),
            "proxy",
            "proxies",
        )
    };
    if !linked.made.is_empty() {
        out.summary(&format!(
            "Made {} in {}: {}",
            count(&linked.made),
            show(dir),
            names(&linked.made).join(", ")
        ));
    }
    if !linked.relinked.is_empty() {
        out.summary(&format!(
            "Linked {} of an older zan to this zan: {}",
            count(&linked.relinked),
            names(&linked.relinked).join(", ")
        ));
    }
    if linked.is_unchanged() {
        if linked.unchanged.is_empty() {
            out.summary(&format!(
                "zan made no proxies, because other programs have their names in {}",
                show(dir)
            ));
        } else {
            out.summary(&format!(
                "The {} in {} are up to date",
                count(&linked.unchanged),
                show(dir)
            ));
        }
    }
}

/// The directories of `PATH`, in order.
fn path_dirs() -> Vec<PathBuf> {
    env("PATH").map_or_else(Vec::new, |path| {
        std::env::split_paths(&path)
            .filter(|dir| !dir.as_os_str().is_empty())
            .collect()
    })
}

/// The first program `name` on `PATH`.
pub(crate) fn which(name: &str) -> Option<PathBuf> {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    path_dirs()
        .into_iter()
        .map(|dir| dir.join(&file))
        .find(|path| path.is_file())
}

/// Write a note that tells the user to run `zan self install` if no `lake`
/// is on `PATH`. `zan new`, `zan init` and `zan toolchain install` call it.
pub(crate) fn hint_proxies(out: &Output) {
    if which("lake").is_none() {
        out.note(
            "no `lake` is on PATH. Run `zan self install` to make the `lean` and `lake` proxies",
        );
    }
}

/// Tell the user if the directory of zan is not on `PATH`, or if another
/// `lean` comes first, and give the line that changes it.
fn check_path(exe: &Path, out: &Output) {
    let dir = exe.parent().unwrap_or(exe);
    let file = exe.file_name().unwrap_or_default();
    let on_path = path_dirs()
        .iter()
        .any(|d| zan_self::same_file(&d.join(file), exe));
    if !on_path {
        out.summary(&format!(
            "{} is not on PATH. To add it, {}",
            show(dir),
            path_fix(dir)
        ));
        return;
    }
    let Some(lean) = which("lean") else {
        return;
    };
    if zan_self::same_file(&lean, exe)
        || lean.parent().is_some_and(|d| d == dir)
        || zan_self::is_zan_binary(&lean)
    {
        return;
    }
    let elan = elan_home().is_some_and(|home| lean.starts_with(home));
    let owner = if elan { " of elan" } else { "" };
    warn(
        out,
        &format!(
            "`lean` on PATH is `{}`{owner}, so the shell does not run zan. To put zan first, {}",
            show(&lean),
            path_fix(dir)
        ),
    );
}

fn elan_home() -> Option<PathBuf> {
    env("ELAN_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|h| h.join(".elan")))
}

/// What the user does to put `dir` first on `PATH` in the shell of the
/// user, for example ``add this line to ~/.bashrc and open a new shell:
/// `export PATH="/home/me/.cargo/bin:$PATH"` ``.
fn path_fix(dir: &Path) -> String {
    let text = dir.to_string_lossy();
    if cfg!(windows) {
        let dir = text.replace('\'', "''");
        return format!(
            "run this in PowerShell and open a new terminal: `[Environment]::SetEnvironmentVariable('Path', '{dir};' + [Environment]::GetEnvironmentVariable('Path', 'User'), 'User')`"
        );
    }
    let shell = env("SHELL")
        .map(PathBuf::from)
        .and_then(|s| s.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default();
    // A path with a quote, `$`, a backquote or a backslash goes in single
    // quotes.
    let plain = !text.contains(['"', '\'', '$', '`', '\\']);
    let single = format!("'{}'", text.replace('\'', "'\\''"));
    if shell == "fish" {
        let arg = if plain { format!("\"{text}\"") } else { single };
        return format!("run `fish_add_path --move {arg}`");
    }
    let line = if plain {
        format!("export PATH=\"{text}:$PATH\"")
    } else {
        format!("export PATH={single}:\"$PATH\"")
    };
    let profile = match shell.as_str() {
        "zsh" => env("ZDOTDIR").filter(|v| !v.is_empty()).map_or_else(
            || "~/.zshrc".to_owned(),
            |d| show(&PathBuf::from(d).join(".zshrc")),
        ),
        "bash" => "~/.bashrc".to_owned(),
        _ => "~/.profile".to_owned(),
    };
    format!("add this line to {profile} and open a new shell: `{line}`")
}

/// Show the directories that `--purge` removes and ask the user.
fn confirm(plan: &zan_self::Plan) -> bool {
    let mut err = io::stderr().lock();
    let _ = writeln!(err, "`--purge` removes these directories:");
    for (dir, size) in &plan.purge {
        let _ = writeln!(err, "  {:>10}  {}", format::bytes(*size), show(dir));
    }
    let _ = write!(err, "Remove them? [y/N] ");
    let _ = err.flush();
    let mut answer = String::new();
    if io::stdin().lock().read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim(), "y" | "Y" | "yes" | "Yes" | "YES")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lake_cache_in_the_store_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("cache");
        let lake = store.join(zan_store::LAKE);
        std::fs::create_dir_all(&lake).unwrap();
        let dirs = [tmp.path().join("home"), store.clone()];
        assert!(is_in_any(&lake, &dirs));
        assert!(is_in_any(&store, &dirs));
        assert!(!is_in_any(&tmp.path().join("other"), &dirs));
        assert!(!is_in_any(&tmp.path().join("cache2"), &dirs));
        // A path with `..` that leads into the store, found by its
        // canonical path.
        let other = tmp.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        assert!(is_in_any(
            &other.join("..").join("cache").join(zan_store::LAKE),
            &dirs
        ));
    }
}
