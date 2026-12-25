//! The checks of the install: the version, the install method, `PATH`,
//! elan and the shell completions.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use zan_errors::Code;
use zan_self::{DEFAULT_PROXIES, ELAN_PROXY, Manager, Source, Version};

use super::{Check, Doctor, env};

/// The version, the install method and the copies of zan on `PATH`.
pub(super) fn install(d: &mut Doctor<'_>) {
    let check = match (&d.receipt, d.exe.as_deref()) {
        (Some(receipt), Some(exe)) if !zan_self::same_file(&receipt.binary_path(), exe) => {
            Check::warn(
                "install",
                "method",
                format!(
                    "the install receipt names {}, but this zan is {}",
                    d.show(&receipt.binary_path()),
                    d.show(exe)
                ),
            )
            .fix(format!(
                "run {}, or install this zan with the installer",
                d.show(&receipt.binary_path())
            ))
        }
        (Some(receipt), _) => Check::ok(
            "install",
            "method",
            format!("installed by {} {}", receipt.installer, receipt.version),
        ),
        (None, exe) => match exe.and_then(Manager::detect) {
            Some(manager) => Check::ok(
                "install",
                "method",
                format!("installed by {}, which also updates it", manager.name()),
            ),
            // A container image or a downloaded binary has no receipt
            // either. That is normal, so the check does not warn.
            None if in_container() => Check::ok(
                "install",
                "method",
                "in a container image, which also updates it",
            ),
            None => Check::ok(
                "install",
                "method",
                "no install receipt. Update zan with the tool that installed it",
            ),
        },
    };
    d.push(check);

    let copies = copies_on_path(d);
    if copies.len() > 1 {
        let list: Vec<String> = copies.iter().map(|p| d.show(p)).collect();
        d.push(
            Check::warn(
                "install",
                "copies",
                format!(
                    "{} copies of zan are on PATH: {}",
                    copies.len(),
                    list.join(", ")
                ),
            )
            .fix(format!("remove the copies that are not {}", list[0])),
        );
    }
    if d.args.network {
        latest(d);
    }
}

/// The different zan executables in `PATH`, in order.
fn copies_on_path(d: &Doctor<'_>) -> Vec<PathBuf> {
    let file = format!("zan{}", std::env::consts::EXE_SUFFIX);
    let mut copies: Vec<PathBuf> = Vec::new();
    for path in d.path.iter().map(|dir| dir.join(&file)) {
        if path.is_file() && !copies.iter().any(|c| zan_self::same_file(c, &path)) {
            copies.push(path);
        }
    }
    copies
}

/// Ask GitHub for the newest release of zan. See [`Source::latest`]. With
/// a mirror for the releases, ask nothing and give a note.
fn latest(d: &mut Doctor<'_>) {
    if d.global.offline {
        d.push(Check::warn(
            "install",
            "latest",
            "--offline is set, so zan made no network checks",
        ));
        return;
    }
    let url = d.receipt.as_ref().and_then(|r| r.download_url.clone());
    let source = Source::from_lookup(env, url.as_deref());
    let config = crate::net::config(d.global);
    // With a mirror for the releases, `zan self update` stops, so zan asks
    // no host. This is a note, not a problem.
    if let Some(e) = config.as_ref().ok().and_then(|config| {
        crate::selfcmd::mirror_error(crate::selfcmd::UPDATE, &config.mirrors, &source)
    }) {
        let mut check = Check::warn(
            "install",
            "latest",
            format!("{}, so zan did not ask for a new release", e.message()),
        )
        .code(e.code());
        if let Some(hint) = e.hints().first() {
            check = check.fix(hint.clone());
        }
        d.push(check);
        return;
    }
    let Some(target) = zan_self::TARGET else {
        return;
    };
    let current = Version::current();
    let result = config
        .map_err(|e| e.message().to_owned())
        .and_then(|config| {
            zan_http::Client::new(super::hosts::quick(config)).map_err(|e| e.to_string())
        })
        .map_err(|e| (format!("cannot read the releases of zan: {e}"), None))
        .and_then(|client| {
            source.latest(&client, target, &current).map_err(|e| {
                let message = match &e {
                    zan_self::Error::Latest { .. } => e.to_string(),
                    _ => format!("cannot read the releases of zan: {e}"),
                };
                (message, e.rate_limit_hint())
            })
        });
    d.push(match result {
        Ok(latest) if latest > current => {
            Check::warn("install", "latest", format!("zan {latest} is out"))
                .fix("`zan self update`")
        }
        Ok(_) => Check::ok("install", "latest", format!("zan {current} is the newest")),
        Err((message, Some(hint))) => Check::fail("network", "releases", message).fix(hint),
        Err((message, None)) => Check::fail("network", "releases", message)
            .fix("check the network, the proxy variables and the CA bundle"),
    });
}

/// The directory of zan on `PATH`, and the proxies that come first.
pub(super) fn path(d: &mut Doctor<'_>) {
    let Some(bin) = d.bin.clone() else {
        return;
    };
    let on_path = d.bin_on_path();
    if on_path.is_none() {
        d.push(
            Check::fail("PATH", "bin", format!("{} is not on PATH", d.show(&bin))).fix(format!(
                "add {} to PATH in your shell profile",
                d.show(&bin)
            )),
        );
    }
    let names: Vec<String> = if let Some(receipt) = &d.receipt {
        receipt.proxies.clone()
    } else {
        // zan makes `elan` only if there is no elan.
        let zan = bin.join(format!("zan{}", std::env::consts::EXE_SUFFIX));
        let elan = !zan_self::find_proxies(&zan, &[ELAN_PROXY]).is_empty();
        DEFAULT_PROXIES
            .into_iter()
            .chain(elan.then_some(ELAN_PROXY))
            .map(str::to_owned)
            .collect()
    };
    let mut good = Vec::new();
    let mut missing = Vec::new();
    for name in names.iter().filter(|n| *n != "zanx") {
        match d.which(name) {
            Some(found) if d.is_zan(&found) => good.push(name.as_str()),
            Some(found) => {
                let check = shadowed(d, name, &found, &bin, on_path.is_some());
                d.push(check);
            }
            None => missing.push(name.as_str()),
        }
    }
    if !good.is_empty() {
        d.push(Check::ok(
            "PATH",
            "proxies",
            match good.as_slice() {
                [one] => format!("{one} resolves to zan"),
                many => format!("{} resolve to zan", many.join(", ")),
            },
        ));
    }
    if !missing.is_empty() {
        d.push(
            Check::warn(
                "PATH",
                "proxies",
                format!("{} not on PATH", list_is(&missing)),
            )
            .fix(format!(
                "run `zan self install`, which puts the proxies in {}",
                d.show(&bin)
            )),
        );
    }
}

/// Tell if zan runs in a Docker or Podman container.
fn in_container() -> bool {
    cfg!(target_os = "linux")
        && (Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists())
}

/// `a is` or `a, b are`.
fn list_is(names: &[&str]) -> String {
    match names {
        [one] => format!("{one} is"),
        many => format!("{} are", many.join(", ")),
    }
}

/// The problem of a proxy that another program shadows.
fn shadowed(d: &Doctor<'_>, name: &str, found: &Path, bin: &Path, on_path: bool) -> Check {
    let elan =
        d.cx.as_ref()
            .and_then(|cx| cx.dirs.elan_home.as_deref())
            .is_some_and(|home| found.starts_with(home))
            || found.canonicalize().is_ok_and(|p| {
                p.file_stem()
                    .is_some_and(|s| s.to_string_lossy().starts_with("elan"))
            });
    let owner = if elan { "elan" } else { "not zan" };
    let detail = if on_path {
        format!("{} ({owner}) comes before {}", d.show(found), d.show(bin))
    } else {
        format!("{name} on PATH is {} ({owner})", d.show(found))
    };
    let mut fix = format!("move {} earlier in PATH in your shell profile", d.show(bin));
    if elan {
        fix.push_str(", or run `elan self uninstall`");
    }
    Check::fail("PATH", "shadowed", detail)
        .fix(fix)
        .code(Code::PathShadowed)
}

/// elan's home, its toolchains and the settings of elan that zan reads.
pub(super) fn elan(d: &mut Doctor<'_>) {
    let Some(cx) = &d.cx else {
        return;
    };
    let Some(home) = cx.dirs.elan_home.clone().filter(|h| h.is_dir()) else {
        d.push(Check::ok("elan", "home", "elan is not installed"));
        return;
    };
    let toolchains = cx
        .dirs
        .elan_toolchains()
        .and_then(|dir| std::fs::read_dir(dir).ok())
        .map_or(0, |dir| dir.filter_map(Result::ok).count());
    let mut detail = format!(
        "{} has {}",
        d.show(&home),
        zan_output::format::count(
            u64::try_from(toolchains).unwrap_or(u64::MAX),
            "toolchain",
            "toolchains"
        )
    );
    if let Some(settings) = &d.settings {
        if let Some(default) = &settings.elan_default {
            let _ = write!(detail, ", default {default}");
        }
        if !settings.elan_overrides.is_empty() {
            let _ = write!(
                detail,
                ", {}",
                zan_output::format::count(
                    u64::try_from(settings.elan_overrides.len()).unwrap_or(u64::MAX),
                    "override",
                    "overrides"
                )
            );
        }
    }
    detail.push_str("; zan uses them and does not change them");
    let elan = home
        .join("bin")
        .join(format!("elan{}", std::env::consts::EXE_SUFFIX));
    let taken = match &d.exe {
        Some(exe) => zan_self::takeover_status(&home, exe, &Version::current()),
        None => Ok(None),
    };
    let elan_bin = home.join("bin");
    let mixed = mixed(d, &elan_bin);
    if mixed.is_none()
        && matches!(taken, Ok(None))
        && elan.is_file()
        && !zan_self::is_zan_binary(&elan)
    {
        detail.push_str("; VS Code uses elan, not zan. `zan self install --as-elan` changes it");
    }
    let active = d
        .path
        .iter()
        .position(|dir| super::same_dir(dir, &elan_bin));
    if active.is_some() && (d.bin_on_path().is_none() || active < d.bin_on_path()) {
        let _ = write!(detail, "; {} comes first on PATH", d.show(&elan_bin));
    }
    d.push(Check::ok("elan", "home", detail));
    if let Some(check) = mixed {
        d.push(check);
    }
    if let Some(check) = takeover(d, &elan_bin, taken) {
        d.push(check);
    }
}

/// The programs, if `elan` on `PATH` is not zan but `lean` or `lake` is. This
/// is the normal state after an install of zan next to elan, so it is not a
/// warning. `bin` is the directory of elan that `--as-elan` changes.
fn mixed(d: &Doctor<'_>, bin: &Path) -> Option<Check> {
    let elan = d
        .which(ELAN_PROXY)
        .filter(|path| !d.is_zan(path) && !zan_self::is_zan_binary(path))?;
    let ours: Vec<&str> = ["lean", "lake"]
        .into_iter()
        .filter(|name| d.which(name).is_some_and(|path| d.is_zan(&path)))
        .collect();
    if ours.is_empty() {
        return None;
    }
    let mut detail = format!(
        "elan on PATH is {}, but {} zan, so VS Code uses both",
        d.show(&elan),
        list_is(&ours)
    );
    if elan.parent().is_some_and(|dir| super::same_dir(dir, bin)) {
        detail.push_str(". `zan self install --as-elan` makes all of them zan");
    }
    Some(Check::ok("elan", "programs", detail))
}

/// The names of elan that `zan self install --as-elan` took. An installer of
/// elan can write its files again, and a package manager can update zan
/// but not these names.
fn takeover(
    d: &Doctor<'_>,
    bin: &Path,
    status: Result<Option<zan_self::Status>, zan_self::Error>,
) -> Option<Check> {
    const AGAIN: &str = "`zan self install --as-elan`, or `zan elan restore` to give them to elan";
    let status = match status {
        Ok(status) => status?,
        Err(e) => {
            let e = e.to_diagnostic();
            let mut check = Check::warn("elan", "names", e.message().to_owned()).code(e.code());
            if let Some(hint) = e.hints().first() {
                check = check.fix(hint.clone());
            }
            return Some(check);
        }
    };
    if status.changed.is_empty() && !status.outdated.is_empty() {
        let current = Version::current().to_string();
        let detail = if status.version == current {
            format!(
                "the programs in {} are another build of zan {current} than this zan, and VS Code uses them",
                d.show(bin)
            )
        } else {
            format!(
                "the programs in {} are zan {}, but this zan is {current}, so VS Code uses another version",
                d.show(bin),
                status.version
            )
        };
        return Some(Check::warn("elan", "names", detail).fix(AGAIN));
    }
    if status.changed.is_empty() {
        return Some(Check::ok(
            "elan",
            "names",
            format!(
                "the programs in {} are zan, so VS Code uses zan. `zan elan restore` undoes it",
                d.show(bin)
            ),
        ));
    }
    let names: Vec<_> = status
        .changed
        .iter()
        .filter_map(|p| p.file_stem())
        .map(|n| n.to_string_lossy())
        .collect();
    let detail = format!(
        "zan took over the names in {}, but {} not zan now",
        d.show(bin),
        list_is(&names.iter().map(AsRef::as_ref).collect::<Vec<_>>())
    );
    Some(Check::warn("elan", "names", detail).fix(AGAIN))
}

/// A shell and the files where its completions for zan can be.
struct Shell {
    name: &'static str,
    files: Vec<PathBuf>,
    /// Profiles that can load the completions with a line.
    profiles: Vec<PathBuf>,
    fix: String,
}

/// The completions for the shell in `SHELL`.
pub(super) fn completions(d: &mut Doctor<'_>) {
    let Some(shell) = shell(d) else {
        return;
    };
    let found = shell.files.iter().find(|f| f.is_file()).or_else(|| {
        shell.profiles.iter().find(|p| {
            std::fs::read_to_string(p).is_ok_and(|t| t.contains("generate-shell-completion"))
        })
    });
    d.push(match found {
        Some(file) => Check::ok(
            "completions",
            "shell",
            format!("{} completions in {}", shell.name, d.show(file)),
        ),
        None => Check::warn(
            "completions",
            "shell",
            format!("no {} completions for zan", shell.name),
        )
        .fix(shell.fix),
    });
}

fn shell(d: &Doctor<'_>) -> Option<Shell> {
    let home = d.home.clone()?;
    let name = match env("SHELL") {
        Some(shell) => Path::new(&shell)
            .file_stem()?
            .to_string_lossy()
            .into_owned(),
        None if cfg!(windows) => "pwsh".to_owned(),
        None => return None,
    };
    let config = env("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    let data = env("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".local").join("share"));
    let shell = match name.as_str() {
        "bash" => Shell {
            name: "bash",
            files: vec![
                data.join("bash-completion/completions/zan"),
                PathBuf::from("/usr/share/bash-completion/completions/zan"),
                PathBuf::from("/etc/bash_completion.d/zan"),
            ],
            profiles: vec![home.join(".bashrc"), home.join(".bash_profile")],
            fix: "`zan generate-shell-completion bash > ~/.local/share/bash-completion/completions/zan`".to_owned(),
        },
        "zsh" => Shell {
            name: "zsh",
            files: vec![
                home.join(".zfunc/_zan"),
                PathBuf::from("/usr/local/share/zsh/site-functions/_zan"),
                PathBuf::from("/opt/homebrew/share/zsh/site-functions/_zan"),
                PathBuf::from("/usr/share/zsh/site-functions/_zan"),
            ],
            profiles: vec![home.join(".zshrc")],
            fix: "`zan generate-shell-completion zsh > ~/.zfunc/_zan`, and add `fpath+=~/.zfunc` before `compinit` in ~/.zshrc".to_owned(),
        },
        "fish" => Shell {
            name: "fish",
            files: vec![
                config.join("fish/completions/zan.fish"),
                PathBuf::from("/usr/share/fish/vendor_completions.d/zan.fish"),
            ],
            profiles: vec![config.join("fish/config.fish")],
            fix: "`zan generate-shell-completion fish > ~/.config/fish/completions/zan.fish`".to_owned(),
        },
        "elvish" => Shell {
            name: "elvish",
            files: Vec::new(),
            profiles: vec![config.join("elvish/rc.elv")],
            fix: "add `eval (zan generate-shell-completion elvish | slurp)` to ~/.config/elvish/rc.elv".to_owned(),
        },
        "nu" => Shell {
            name: "nushell",
            files: vec![config.join("nushell/zan.nu")],
            profiles: vec![config.join("nushell/config.nu")],
            fix: "`zan generate-shell-completion nushell | save -f ~/.config/nushell/zan.nu`, and add `use ~/.config/nushell/zan.nu *` to config.nu".to_owned(),
        },
        "pwsh" | "powershell" => Shell {
            name: "PowerShell",
            files: Vec::new(),
            profiles: vec![
                home.join("Documents/PowerShell/Microsoft.PowerShell_profile.ps1"),
                config.join("powershell/Microsoft.PowerShell_profile.ps1"),
            ],
            fix: "add `zan generate-shell-completion powershell | Out-String | Invoke-Expression` to $PROFILE".to_owned(),
        },
        _ => return None,
    };
    Some(shell)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_read_as_sentences() {
        assert_eq!(list_is(&["lean"]), "lean is");
        assert_eq!(list_is(&["lean", "lake"]), "lean, lake are");
    }
}
