//! `zan toolchain show`, `which`, `pin` and `default`.

use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde_json::json;
use zan_cli::args::GlobalArgs;
use zan_errors::Diagnostic;
use zan_output::{Event, Mode, format};
use zan_toolchain::{Owner, Reason, Receipt, Request, Resolution, Settings, Source};
use zan_version::{Channel, Remote, ToolchainName};

use crate::Output;
use crate::pinned::Hold;
use crate::toolchain::{Context, Installer, source_name};

/// The active toolchain after channels are resolved.
#[derive(Debug)]
pub(crate) struct Found {
    pub(crate) resolution: Resolution,
    /// The name with the channel resolved.
    pub(crate) name: ToolchainName,
    /// The channel, if the name was a channel.
    pub(crate) channel: Option<String>,
    /// The directory, if the toolchain is installed.
    pub(crate) location: Option<(PathBuf, Source)>,
    /// True if zan is offline and took the newest installed toolchain of
    /// the channel.
    pub(crate) from_installed: bool,
}

/// Find the active toolchain for `cx.cwd`. `argument` is the `+toolchain`
/// argument.
pub(crate) fn find(
    cx: &Context,
    argument: Option<&str>,
    settings: &Settings,
) -> Result<Found, Diagnostic> {
    let zan_toolchain = std::env::var("ZAN_TOOLCHAIN").ok();
    let elan_toolchain = std::env::var("ELAN_TOOLCHAIN").ok();
    find_with(
        cx,
        argument,
        zan_toolchain.as_deref(),
        elan_toolchain.as_deref(),
        settings,
    )
}

/// [`find`] with the values of `ZAN_TOOLCHAIN` and `ELAN_TOOLCHAIN`.
///
/// When zan is offline, a channel is the newest installed toolchain of the
/// channel, as in elan when the network fails. elan's order of the
/// installed toolchains decides, and the origin does not matter, as in
/// elan.
pub(crate) fn find_with(
    cx: &Context,
    argument: Option<&str>,
    zan_toolchain: Option<&str>,
    elan_toolchain: Option<&str>,
    settings: &Settings,
) -> Result<Found, Diagnostic> {
    let request = Request {
        argument,
        zan_toolchain,
        elan_toolchain,
        cwd: &cx.cwd,
    };
    let resolution =
        zan_toolchain::active(&request, &cx.dirs, settings).map_err(|e| e.to_diagnostic())?;
    let mut from_installed = false;
    let (name, channel) = match &resolution.active.name {
        ToolchainName::Remote(remote) => {
            let channel = remote.channel.map(|c| c.to_string());
            let name = match remote.channel {
                Some(c) if cx.offline => {
                    from_installed = true;
                    offline_channel(cx, remote, c).map_err(|e| e.to_diagnostic())?
                }
                _ => ToolchainName::Remote(
                    cx.resolve_channel(remote.clone())
                        .map_err(|e| e.to_diagnostic())?,
                ),
            };
            (name, channel)
        }
        other => (other.clone(), None),
    };
    let location = zan_toolchain::locate(&cx.dirs, &name);
    Ok(Found {
        resolution,
        name,
        channel,
        location,
        from_installed,
    })
}

/// The newest installed toolchain of a channel, for an offline zan.
pub(crate) fn offline_channel(
    cx: &Context,
    remote: &Remote,
    channel: Channel,
) -> Result<ToolchainName, zan_toolchain::Error> {
    let custom = remote.origin != zan_version::DEFAULT_ORIGIN
        && remote.origin.strip_suffix("-nightly") != Some(zan_version::DEFAULT_ORIGIN);
    if channel == Channel::Beta && custom {
        return Err(zan_toolchain::Error::Channel {
            origin: remote.origin.clone(),
            channel,
        });
    }
    if channel == Channel::LeanToolchain {
        return Err(offline_error(cx, remote));
    }
    match zan_toolchain::elan::latest_installed(&cx.dirs, channel)? {
        Some(text) => zan_version::parse_resolved(&text).map_err(zan_toolchain::Error::Name),
        None => Err(offline_error(cx, remote)),
    }
}

/// The note for a channel that an offline zan resolved to `name`, the
/// newest installed toolchain.
pub(crate) fn offline_note(name: &ToolchainName) -> String {
    format!("zan is offline, so it uses '{name}', the newest installed toolchain of the channel")
}

/// The error of an offline zan for a toolchain or a channel that is not
/// installed. It names the archive that zan would download, and the
/// installed toolchains of the same origin.
pub(crate) fn offline_error(cx: &Context, remote: &Remote) -> zan_toolchain::Error {
    let name = remote.to_string();
    // A release that the catalogue does not know has no URL.
    let url = zan_catalogue::Platform::host()
        .and_then(|platform| zan_toolchain::resolve(&name, &cx.cwd, cx.catalogue(), platform).ok())
        .map(|target| target.url);
    // The list only helps the user. If zan cannot read a directory, the
    // error stays about the toolchain.
    let installed = zan_toolchain::installed(&cx.dirs)
        .unwrap_or_default()
        .into_iter()
        .map(|toolchain| toolchain.name)
        .filter(|name| {
            name.split_once(':')
                .is_some_and(|(origin, _)| origin == remote.origin)
        })
        .collect();
    zan_toolchain::Error::Offline {
        name,
        url,
        installed,
    }
}

/// `zan toolchain show`: the active toolchain and why. With `-v`, every
/// check of the resolution.
pub(crate) fn show(global: &GlobalArgs, out: &Output) -> Result<(), Diagnostic> {
    let cx = Context::new(global)?;
    let settings = Settings::load(&cx.dirs).map_err(|e| e.to_diagnostic())?;
    let found = find(&cx, global.toolchain.as_deref(), &settings)?;
    let reason = &found.resolution.active.reason;
    if out.mode() == Mode::Json {
        let path = found
            .location
            .as_ref()
            .map(|(p, _)| p.display().to_string());
        out.done(
            &Event::new("toolchain.active", out.elapsed_ms())
                .field("name", found.name.to_string())
                .field("channel", found.channel.clone())
                .field(
                    "reason",
                    json!({
                        "kind": reason.kind(),
                        "path": reason.path().map(|p| p.display().to_string()),
                    }),
                )
                .field("installed", found.location.is_some())
                .field("path", path)
                .field(
                    "source",
                    found.location.as_ref().map(|(_, s)| source_name(*s)),
                ),
        );
        return Ok(());
    }

    let verbose = global.verbose > 0;
    let mut text = format!("{} ({})\n", found.name, status(&found, verbose));
    if let Some(channel) = &found.channel {
        let _ = writeln!(text, "  from channel {channel}");
    }
    let _ = writeln!(text, "  {}", why(reason, &cx));
    if verbose {
        text.push_str(&trace(&found, global, &settings));
    }
    let _ = io::stdout().lock().write_all(text.as_bytes());
    Ok(())
}

fn status(found: &Found, verbose: bool) -> String {
    let Some((path, source)) = &found.location else {
        return "not installed".to_owned();
    };
    let mut status = match source {
        Source::Zan => "installed".to_owned(),
        Source::Elan => "installed by elan".to_owned(),
        Source::Path => "a directory".to_owned(),
    };
    if verbose && let Ok(Some(receipt)) = Receipt::read(path) {
        let _ = write!(status, ", {}", format::bytes(receipt.bytes));
    }
    status
}

/// One line that says why the toolchain is active.
pub(crate) fn why(reason: &Reason, cx: &Context) -> String {
    match reason {
        Reason::Argument => "set by the +toolchain argument".to_owned(),
        Reason::Environment(var) => format!("set by {var} in the environment"),
        Reason::Override { dir, owner } => format!(
            "set by {} override on {}",
            owner_name(*owner),
            dir.display()
        ),
        Reason::ToolchainFile(path) | Reason::LeanpkgFile(path) => {
            format!("from {}", path.display())
        }
        Reason::InToolchainDirectory(dir) => {
            format!("from the toolchain directory {}", dir.display())
        }
        Reason::Default(Owner::Zan) => format!(
            "the default toolchain in {}",
            cx.dirs.config.join(zan_toolchain::ZAN_TOML).display()
        ),
        Reason::Default(Owner::Elan) => {
            let file = cx.dirs.elan_settings().unwrap_or_default();
            format!("the default toolchain of elan in {}", file.display())
        }
    }
}

fn owner_name(owner: Owner) -> &'static str {
    match owner {
        Owner::Zan => "the",
        Owner::Elan => "elan's",
    }
}

/// The checks of the resolution, one line for each, for `show -v`.
fn trace(found: &Found, global: &GlobalArgs, settings: &Settings) -> String {
    const CHOSEN: &str = "  \u{2190} chosen";
    let reason = &found.resolution.active.reason;
    let quoted = |v: &str| format!("\"{v}\"");
    let mut rows: Vec<(String, String)> = Vec::new();

    let mark = |chosen: bool| if chosen { CHOSEN } else { "" };
    let argument = global.toolchain.as_deref();
    rows.push((
        "+toolchain argument".to_owned(),
        argument.map_or_else(|| "not given".to_owned(), quoted) + mark(*reason == Reason::Argument),
    ));
    for var in ["ZAN_TOOLCHAIN", "ELAN_TOOLCHAIN"] {
        let value = std::env::var(var).ok().filter(|v| !v.is_empty());
        rows.push((
            var.to_owned(),
            value.as_deref().map_or_else(|| "unset".to_owned(), quoted)
                + mark(*reason == Reason::Environment(var)),
        ));
    }

    let last = found.resolution.walk.len().saturating_sub(1);
    for (i, check) in found.resolution.walk.iter().enumerate() {
        let decided = i == last
            && matches!(
                reason,
                Reason::Override { .. }
                    | Reason::ToolchainFile(_)
                    | Reason::LeanpkgFile(_)
                    | Reason::InToolchainDirectory(_)
            );
        let mut parts = Vec::new();
        match &check.override_name {
            Some((name, owner)) => parts.push(format!(
                "override: {}{}",
                quoted(name),
                if *owner == Owner::Elan { " (elan)" } else { "" }
            )),
            None => parts.push("override: none".to_owned()),
        }
        if check.override_name.is_none() {
            parts.push(format!(
                "lean-toolchain: {}",
                check
                    .toolchain_file
                    .as_deref()
                    .map_or_else(|| "none".to_owned(), quoted)
            ));
        }
        if check.override_name.is_none() && check.toolchain_file.is_none() {
            parts.push(format!(
                "leanpkg.toml: {}",
                check
                    .leanpkg_file
                    .as_deref()
                    .map_or_else(|| "none".to_owned(), quoted)
            ));
        }
        if check.toolchain_dir {
            parts.push("in a toolchain directory".to_owned());
        }
        rows.push((
            check.dir.display().to_string(),
            parts.join(" \u{b7} ") + mark(decided),
        ));
    }

    let default = match settings.default_toolchain() {
        Some((name, Owner::Zan)) => name.to_owned(),
        Some((name, Owner::Elan)) => format!("{name} (elan)"),
        None => "none".to_owned(),
    };
    let consulted = matches!(reason, Reason::Default(_));
    rows.push((
        "default".to_owned(),
        default
            + if consulted {
                CHOSEN
            } else {
                " (not consulted)"
            },
    ));

    let width = rows
        .iter()
        .map(|(k, _)| k.chars().count())
        .max()
        .unwrap_or(0);
    let mut text = String::new();
    for (key, value) in rows {
        let _ = writeln!(text, "  {key:width$}  {value}");
    }
    text
}

/// `zan toolchain which <tool>`: the path of a program in the active
/// toolchain. A release that is not installed is installed first.
pub(crate) fn which(tool: &str, global: &GlobalArgs, out: &Output) -> Result<(), Diagnostic> {
    let cx = Context::new(global)?;
    let settings = Settings::load(&cx.dirs).map_err(|e| e.to_diagnostic())?;
    let found = find(&cx, global.toolchain.as_deref(), &settings)?;
    let dir = match found.location {
        Some((dir, _)) => dir,
        None => match &found.name {
            ToolchainName::Remote(remote) => {
                Installer::new(&cx, global)?.install(&cx, &remote.to_string(), out)?
            }
            other => return Err(zan_toolchain::not_found(&cx.dirs, other).to_diagnostic()),
        },
    };
    let bin = dir.join("bin");
    let exe = format!("{tool}{}", std::env::consts::EXE_SUFFIX);
    let path = bin.join(exe);
    if !path.is_file() {
        return Err(zan_toolchain::Error::NoProgram {
            name: found.name.to_string(),
            program: tool.to_owned(),
            dir: bin,
        }
        .to_diagnostic());
    }
    if out.mode() == Mode::Json {
        out.done(
            &Event::new("toolchain.which", out.elapsed_ms())
                .field("name", found.name.to_string())
                .field("program", tool)
                .field("path", path.display().to_string()),
        );
    } else {
        let _ = writeln!(io::stdout().lock(), "{}", path.display());
    }
    Ok(())
}

/// The arguments of `zan toolchain pin`.
#[derive(Debug)]
pub(crate) struct PinArgs<'a> {
    pub(crate) toolchain: Option<&'a str>,
    pub(crate) set_override: bool,
    pub(crate) path: Option<&'a Path>,
    pub(crate) unset: bool,
    pub(crate) channel: bool,
}

/// `zan toolchain pin`: write `lean-toolchain`, or an override with
/// `--override`.
pub(crate) fn pin(args: &PinArgs<'_>, global: &GlobalArgs, out: &Output) -> Result<(), Diagnostic> {
    let cx = Context::new(global)?;
    if args.set_override {
        return set_override(args, &cx, global, out);
    }
    let root = zan_toolchain::project_root(&cx.cwd).map_err(|e| e.to_diagnostic())?;
    let given = args.toolchain.unwrap_or_default();
    let write = release(given, args.channel, &cx)?;
    if let Some(hold) = Hold::of(global) {
        let pinned = zan_toolchain::check_pin(&root, &write.text).map_err(|e| e.to_diagnostic())?;
        if pinned.changed {
            return Err(hold
                .diagnostic(&format!(
                    "`zan toolchain pin` writes {} in {}",
                    write.text,
                    pinned.path.display()
                ))
                .hint(hold.run_without("`zan toolchain pin`")));
        }
    }
    install_if_missing(&write.resolved, &cx, global, out)?;
    let pinned = zan_toolchain::pin(&root, &write.text).map_err(|e| e.to_diagnostic())?;
    crate::proxy::note_project(&cx, &root, &write.resolved.to_string());
    out.done(
        &Event::new("toolchain.pinned", out.elapsed_ms())
            .field("name", write.text.as_str())
            .field("resolved", write.resolved.to_string())
            .field("path", pinned.path.display().to_string())
            .field("old", pinned.old.clone())
            .field("changed", pinned.changed),
    );
    let label = write.label();
    if pinned.changed {
        out.summary(&format!("Pinned {label} in {}", pinned.path.display()));
    } else {
        out.summary(&format!("{} names {label} already", pinned.path.display()));
    }
    Ok(())
}

fn set_override(
    args: &PinArgs<'_>,
    cx: &Context,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    let dir = args.path.map_or_else(|| cx.cwd.clone(), |p| cx.cwd.join(p));
    // elan's `path_to_key`: canonical if the directory exists.
    let key = if dir.exists() {
        zan_toolchain::canonical_dir(&dir)
    } else {
        dir
    };
    let key = key.display().to_string();
    if args.unset {
        let old =
            zan_toolchain::set_override(&cx.dirs, &key, None).map_err(|e| e.to_diagnostic())?;
        out.done(
            &Event::new("toolchain.override.removed", out.elapsed_ms())
                .field("path", key.as_str())
                .field("old", old.clone()),
        );
        match old {
            Some(old) => out.summary(&format!("Removed the override {old} for {key}")),
            None => out.summary(&format!("{key} has no override of zan")),
        }
        let settings = Settings::load(&cx.dirs).map_err(|e| e.to_diagnostic())?;
        if let Some(elan) = settings.elan_overrides.get(&key) {
            out.summary(&format!(
                "elan has the override {elan} for {key}. Run `elan override unset --path '{key}'` to remove it"
            ));
        }
        return Ok(());
    }
    let given = args.toolchain.unwrap_or_default();
    let write = release(given, args.channel, cx)?;
    install_if_missing(&write.resolved, cx, global, out)?;
    zan_toolchain::set_override(&cx.dirs, &key, Some(&write.text))
        .map_err(|e| e.to_diagnostic())?;
    out.done(
        &Event::new("toolchain.override", out.elapsed_ms())
            .field("path", key.as_str())
            .field("name", write.text.as_str())
            .field("resolved", write.resolved.to_string()),
    );
    out.summary(&format!("Set the override for {key} to {}", write.label()));
    Ok(())
}

/// `zan toolchain default`: set the default toolchain in zan's `zan.toml`.
/// `none` removes it.
pub(crate) fn default(
    toolchain: &str,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    let cx = Context::new(global)?;
    if toolchain.trim() == "none" {
        zan_toolchain::set_default(&cx.dirs, None).map_err(|e| e.to_diagnostic())?;
        out.done(
            &Event::new("toolchain.default", out.elapsed_ms())
                .field("name", None::<String>)
                .field("resolved", None::<String>),
        );
        out.summary("Removed the default toolchain of zan");
        return Ok(());
    }
    // As elan does, the default keeps a channel, and zan installs the
    // release that the channel names today.
    let name =
        zan_toolchain::parse_in(toolchain, &cx.cwd, &cx.dirs).map_err(|e| e.to_diagnostic())?;
    let text = name.to_string();
    let (resolved, label) = match name {
        ToolchainName::Remote(remote) => {
            let resolved = cx
                .resolve_channel(remote.clone())
                .map_err(|e| e.to_diagnostic())?;
            install_if_missing(&resolved, &cx, global, out)?;
            let label = label(&remote, &resolved);
            (Some(resolved.to_string()), label)
        }
        _ => (None, text.clone()),
    };
    zan_toolchain::set_default(&cx.dirs, Some(&text)).map_err(|e| e.to_diagnostic())?;
    out.done(
        &Event::new("toolchain.default", out.elapsed_ms())
            .field("name", text.as_str())
            .field("resolved", resolved),
    );
    out.summary(&format!("The default toolchain is {label}"));
    Ok(())
}

/// A name to write: the text, the name that the user gave, and the release
/// that it names today.
struct ToWrite {
    text: String,
    given: Remote,
    resolved: Remote,
}

impl ToWrite {
    /// `stable (v4.37.1)` for a channel, else the release.
    fn label(&self) -> String {
        label(&self.given, &self.resolved)
    }
}

/// The name to write and the release that it names. Without `--channel`, a
/// channel is written as the release.
fn release(given: &str, keep_channel: bool, cx: &Context) -> Result<ToWrite, Diagnostic> {
    let remote =
        match zan_toolchain::parse_in(given, &cx.cwd, &cx.dirs).map_err(|e| e.to_diagnostic())? {
            ToolchainName::Remote(remote) => remote,
            other => {
                return Err(zan_toolchain::Error::NotRelease(other.to_string()).to_diagnostic());
            }
        };
    let resolved = cx
        .resolve_channel(remote.clone())
        .map_err(|e| e.to_diagnostic())?;
    let text = if keep_channel {
        remote.to_string()
    } else {
        resolved.to_string()
    };
    Ok(ToWrite {
        text,
        given: remote,
        resolved,
    })
}

/// `stable (v4.37.1)` for a channel, else the release.
fn label(given: &Remote, resolved: &Remote) -> String {
    match given.channel {
        Some(Channel::LeanToolchain) => format!("{given} ({resolved})"),
        Some(channel) => format!("{channel} ({})", resolved.release),
        None => resolved.to_string(),
    }
}

fn install_if_missing(
    resolved: &Remote,
    cx: &Context,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    let name = ToolchainName::Remote(resolved.clone());
    if zan_toolchain::locate(&cx.dirs, &name).is_none() {
        Installer::new(cx, global)?.install(cx, &resolved.to_string(), out)?;
    }
    Ok(())
}
