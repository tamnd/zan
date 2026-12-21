//! `zan self update` and `zan self uninstall`.

use std::ffi::OsString;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use zan_cli::args::GlobalArgs;
use zan_errors::{Code, Diagnostic, Exit};
use zan_output::path::display_path;
use zan_output::{Event, Mode, Style, format};
use zan_self::{Receipt, Source, UpdateOptions, Version};

use crate::Output;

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
    let receipt_url = Receipt::load(&home.join(zan_self::RECEIPT))
        .ok()
        .flatten()
        .and_then(|receipt| receipt.download_url);
    let source = Source::from_lookup(env, receipt_url.as_deref());
    let mut config = zan_http::Config::from_lookup(env).map_err(|e| e.to_diagnostic())?;
    config.offline = global.offline;
    let client = zan_http::Client::new(config).map_err(|e| e.to_diagnostic())?;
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
    let removed = match zan_self::uninstall(&plan) {
        Ok(removed) => removed,
        Err(e) => return out.finish(Err(e.to_diagnostic())),
    };
    for warning in &removed.warnings {
        warn(out, warning);
    }
    out.event(
        &Event::new("self.uninstall", out.elapsed_ms())
            .field("version", plan.receipt.version.as_str())
            .field("files", removed.files.len())
            .field("path_edits", removed.path_edits.len())
            .field(
                "purged",
                removed
                    .purged
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect::<Vec<_>>(),
            )
            .field("bytes", plan.purge_bytes()),
    );
    out.summary(&format!(
        "Removed zan {} and {} from {}",
        plan.receipt.version,
        format::count(
            u64::try_from(removed.files.iter().filter(|f| **f != plan.binary).count())
                .unwrap_or(u64::MAX),
            "proxy",
            "proxies"
        ),
        show(&plan.receipt.install_dir)
    ));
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
    Exit::Success.into()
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
