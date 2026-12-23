//! The text of `elan show` and `elan toolchain list`, as elan 4.5.0 writes
//! it (`show` and `list_toolchains` in `elan_mode.rs`).

use std::fmt::Write as _;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use zan_version::ToolchainName;

use super::{Channels, Net, add_known_project, installed, is_linked, resolve};
use crate::active::command_line_base;
use crate::{Dirs, Error, Reason, Request, Settings, active, follow, parse, parse_in};

/// elan stops `lean --version` after this time.
const LEAN_VERSION_TIMEOUT: Duration = Duration::from_secs(10);

/// The text of `elan toolchain list`: one toolchain on each line, in elan's
/// order.
pub fn toolchain_list(dirs: &Dirs) -> Result<String, Error> {
    let list = installed(dirs)?;
    if list.is_empty() {
        return Ok("no installed toolchains\n".to_owned());
    }
    let mut text = String::new();
    for toolchain in &list {
        let _ = writeln!(text, "{}", toolchain.name);
    }
    Ok(text)
}

/// The text of `elan show` for `request.cwd`. `request.argument` must be
/// `None`.
///
/// elan installs an override that is not installed. zan does not install
/// here: the line under the name says that the toolchain is not installed.
pub fn show(
    request: &Request<'_>,
    dirs: &Dirs,
    settings: &Settings,
    channels: Channels<'_>,
) -> Result<String, Error> {
    let list = installed(dirs)?;
    let names: Vec<&str> = list.iter().map(|t| t.name.as_str()).collect();

    let default = settings.default_toolchain().map(|(text, _)| text);
    let resolved_default = match default {
        Some(text) => {
            let name = parse_in(text, &command_line_base(request.cwd), dirs)?;
            Some(resolve_name(&name, &names, channels)?.to_string())
        }
        None => None,
    };
    let label = |name: &str| -> String {
        match (&resolved_default, default) {
            (Some(resolved), Some(default)) if resolved == name => {
                if resolved == default {
                    format!("{name} (default)")
                } else {
                    format!("{name} (resolved from default '{default}')")
                }
            }
            _ => name.to_owned(),
        }
    };

    let show_installed = list.len() > 1;
    // The active toolchain is always in the text, so the headers are there
    // when the list is there.
    let headers = show_installed;
    let mut text = String::new();
    if show_installed {
        if headers {
            header(&mut text, "installed toolchains");
        }
        for toolchain in &list {
            if is_linked(toolchain) {
                let target = fs::read_link(&toolchain.path)
                    .map_err(Error::io("read link", &toolchain.path))?;
                let _ = writeln!(
                    text,
                    "{} (linked to local path {})",
                    toolchain.name,
                    target.display()
                );
            } else {
                let _ = writeln!(text, "{}", label(&toolchain.name));
            }
        }
        if headers {
            text.push('\n');
        }
    }

    if headers {
        header(&mut text, "active toolchain");
    }
    match active(request, dirs, settings) {
        Ok(resolution) => {
            if let Reason::ToolchainFile(file) = &resolution.active.reason
                && let Some(project) = file.parent()
            {
                add_known_project(dirs, project);
            }
            let resolved = resolve_name(&resolution.active.name, &names, channels);
            if let Some(why) = override_text(&resolution.active.reason) {
                match resolved {
                    Ok(name) => {
                        let _ = writeln!(text, "{name} ({why})");
                        let _ = writeln!(text, "{}", lean_version(dir(dirs, &name).as_deref()));
                    }
                    Err(e) => {
                        let _ = writeln!(text, "(error: {e})");
                    }
                }
            } else {
                // The default: elan resolves it as above.
                let name = resolved?;
                let _ = writeln!(text, "{}", label(&name.to_string()));
                let _ = writeln!(text, "{}", lean_version(dir(dirs, &name).as_deref()));
            }
        }
        Err(Error::NoToolchain) => text.push_str("no active toolchain\n"),
        Err(e) => {
            let _ = writeln!(text, "(error: {e})");
        }
    }
    if headers {
        text.push('\n');
    }
    Ok(text)
}

/// Parse a name and resolve a channel, as elan's `lookup_toolchain_desc`.
/// elan asks the network for the newest release of a channel. zan uses the
/// catalogue, then the installed toolchains.
pub fn lookup(
    text: &str,
    cwd: &Path,
    dirs: &Dirs,
    channels: Channels<'_>,
) -> Result<ToolchainName, Error> {
    let name = parse_in(text, cwd, dirs)?;
    let list = installed(dirs)?;
    let names: Vec<&str> = list.iter().map(|t| t.name.as_str()).collect();
    resolve_name(&name, &names, channels)
}

/// Resolve a channel as elan's `lookup_toolchain_desc` does: the newest
/// release in the catalogue, else the newest installed toolchain of the
/// channel. `<origin>:lean-toolchain` is the toolchain in that file. Other
/// names do not change.
pub fn resolve_name(
    name: &ToolchainName,
    installed: &[&str],
    channels: Channels<'_>,
) -> Result<ToolchainName, Error> {
    let ToolchainName::Remote(remote) = name else {
        return Ok(name.clone());
    };
    let remote = follow(remote.clone(), channels.read_file)?;
    let name = &ToolchainName::Remote(remote.clone());
    let Some(channel) = remote.channel else {
        return Ok(name.clone());
    };
    let resolved = resolve(name, installed, channels, Net::default());
    match resolved.live.ok().or(resolved.cached) {
        // The text is a release name with an origin, so it parses as a
        // release.
        Some(text) => parse(&text, Path::new("/")),
        None => Err(Error::Channel {
            origin: remote.origin,
            channel,
        }),
    }
}

/// The text of elan's `OverrideReason`, or `None` for the default.
fn override_text(reason: &Reason) -> Option<String> {
    let text = match reason {
        Reason::Argument | Reason::Default(_) => return None,
        Reason::Environment(var) => format!("environment override by {var}"),
        Reason::Override { dir, .. } => format!("directory override for '{}'", dir.display()),
        Reason::ToolchainFile(path) | Reason::LeanpkgFile(path) => {
            format!("overridden by '{}'", path.display())
        }
        Reason::InToolchainDirectory(dir) => format!(
            "override because inside toolchain directory '{}'",
            dir.display()
        ),
    };
    Some(text)
}

/// A header as elan's `print_header`. elan writes it in bold on a terminal.
fn header(text: &mut String, title: &str) {
    let _ = write!(text, "{title}\n{}\n\n", "-".repeat(title.len()));
}

/// The directory of a toolchain, if it exists: zan's store, then elan's
/// toolchains. elan's `Toolchain::exists` takes a directory or a symbolic
/// link.
fn dir(dirs: &Dirs, name: &ToolchainName) -> Option<PathBuf> {
    let exists = |path: &Path| {
        path.is_dir() || fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
    };
    let elan = |dir_name: &str| dirs.elan_toolchains().map(|d| d.join(dir_name));
    let candidates = match name {
        ToolchainName::Remote(remote) if remote.channel.is_none() => {
            let dir_name = remote.dir_name();
            vec![Some(dirs.toolchains().join(&dir_name)), elan(&dir_name)]
        }
        ToolchainName::Remote(_) => Vec::new(),
        ToolchainName::Local(local) => vec![elan(local)],
        ToolchainName::Path(path) => vec![Some(path.clone())],
    };
    candidates.into_iter().flatten().find(|p| exists(p))
}

/// The line under the active toolchain, as elan's `lean_version`: the
/// first line of `lean --version`.
fn lean_version(dir: Option<&Path>) -> String {
    const ERROR: &str = "(error reading lean version)";
    let Some(dir) = dir else {
        return "(toolchain will be installed on first use)".to_owned();
    };
    let lean = dir
        .join("bin")
        .join(if cfg!(windows) { "lean.exe" } else { "lean" });
    if !lean.is_file() {
        return "(lean does not exist)".to_owned();
    }
    let Ok(mut child) = Command::new(&lean)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return ERROR.to_owned();
    };
    // Some old toolchains start and never stop, so elan has a time limit.
    let deadline = Instant::now() + LEAN_VERSION_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return "(timeout reading lean version)".to_owned();
            }
            Err(_) => return ERROR.to_owned(),
        }
    };
    let Some(stdout) = child.stdout.take().filter(|_| status.success()) else {
        return ERROR.to_owned();
    };
    let mut line = String::new();
    match BufReader::new(stdout).read_line(&mut line) {
        Ok(_) => line.trim_end_matches(['\r', '\n']).to_owned(),
        Err(_) => ERROR.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_have_the_text_of_elan() {
        let p = || PathBuf::from("/p/lean-toolchain");
        assert_eq!(override_text(&Reason::Argument), None);
        assert_eq!(
            override_text(&Reason::Environment("ELAN_TOOLCHAIN")).unwrap(),
            "environment override by ELAN_TOOLCHAIN"
        );
        assert_eq!(
            override_text(&Reason::ToolchainFile(p())).unwrap(),
            "overridden by '/p/lean-toolchain'"
        );
        assert_eq!(
            override_text(&Reason::InToolchainDirectory(PathBuf::from("/t"))).unwrap(),
            "override because inside toolchain directory '/t'"
        );
    }

    #[test]
    fn a_missing_toolchain_has_no_version() {
        assert_eq!(
            lean_version(None),
            "(toolchain will be installed on first use)"
        );
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(lean_version(Some(tmp.path())), "(lean does not exist)");
    }

    #[test]
    fn a_channel_resolves_from_the_installed_toolchains() {
        let channels = Channels {
            catalogue: zan_catalogue::embedded(),
            read_file: &|origin| Ok(format!("{origin}:v4.3.0\n")),
        };
        let name = parse("leanprover/lean4:v4.1.0", Path::new("/")).unwrap();
        assert_eq!(resolve_name(&name, &[], channels).unwrap(), name);
        let custom = parse("me/lean4:stable", Path::new("/")).unwrap();
        assert!(resolve_name(&custom, &[], channels).is_err());
        let resolved = resolve_name(&custom, &["me/lean4:v4.2.0"], channels).unwrap();
        assert_eq!(resolved.to_string(), "me/lean4:v4.2.0");
        let file = parse("me/lean4:lean-toolchain", Path::new("/")).unwrap();
        let resolved = resolve_name(&file, &[], channels).unwrap();
        assert_eq!(resolved.to_string(), "me/lean4:v4.3.0");
    }
}
