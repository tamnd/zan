//! The output of elan 4.5.0 that zan's `elan` proxy makes.
//!
//! Editors read two JSON documents from elan: `elan dump-state` and
//! `elan toolchain gc --json`. vscode-lean4 checks them with a schema. This
//! module makes the same documents from the toolchains and the settings of
//! zan and elan. The order of the fields and the names of the variants are
//! the names in elan's `json_dump.rs` and `gc.rs`. The [`show`] function
//! makes the text of `elan show`, and [`settings`] reads and writes elan's
//! `settings.toml`.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use zan_catalogue::Catalogue;
use zan_version::{Channel, DEFAULT_ORIGIN, ToolchainName};

use crate::active::command_line_base;
use crate::projects::Project;
use crate::{
    Dirs, Error, InstalledToolchain, Reason, Request, Settings, Source, active, follow, parse_in,
};

pub mod settings;
mod show;

pub use show::{lookup, resolve_name, show, toolchain_list};

/// The version of elan whose behaviour zan copies.
///
/// `elan --version` through the proxy and `elan_version` in `dump-state`
/// give this version. Change it only when zan copies the behaviour of a
/// newer elan.
pub const ELAN_COMPAT_VERSION: &str = "4.5.0";

/// The error text of elan for a channel under `--no-net`.
pub const NO_NET: &str = "Cannot fetch latest release tag under `--no-net`";

/// The file in elan's home with the directories of known projects.
pub const KNOWN_PROJECTS: &str = "known-projects";

/// A toolchain name resolved two times, as elan's `ToolchainResolution`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// The name with the channel resolved from the catalogue, or the error
    /// text.
    pub live: Result<String, String>,
    /// The newest installed toolchain of the channel, or the name itself if
    /// the name is not a channel.
    pub cached: Option<String>,
}

/// Why an override is active, as elan's `OverrideReason`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverrideReason {
    /// `ZAN_TOOLCHAIN` or `ELAN_TOOLCHAIN`.
    Environment,
    /// An override for the directory in the settings of zan or elan.
    OverrideDB(PathBuf),
    /// A `lean-toolchain` file.
    ToolchainFile(PathBuf),
    /// A `leanpkg.toml` file.
    LeanpkgFile(PathBuf),
    /// The directory is in a toolchain.
    InToolchainDirectory(PathBuf),
}

impl OverrideReason {
    /// The override reason of elan for a reason of zan. The argument and the
    /// default are not overrides, so they give `None`.
    pub fn from_reason(reason: &Reason) -> Option<Self> {
        match reason {
            Reason::Argument | Reason::Default(_) => None,
            Reason::Environment(_) => Some(Self::Environment),
            Reason::Override { dir, .. } => Some(Self::OverrideDB(dir.clone())),
            Reason::ToolchainFile(path) => Some(Self::ToolchainFile(path.clone())),
            Reason::LeanpkgFile(path) => Some(Self::LeanpkgFile(path.clone())),
            Reason::InToolchainDirectory(dir) => Some(Self::InToolchainDirectory(dir.clone())),
        }
    }

    fn to_json(&self) -> Value {
        let (variant, path) = match self {
            Self::Environment => return json!("Environment"),
            Self::OverrideDB(path) => ("OverrideDB", path),
            Self::ToolchainFile(path) => ("ToolchainFile", path),
            Self::LeanpkgFile(path) => ("LeanpkgFile", path),
            Self::InToolchainDirectory(path) => ("InToolchainDirectory", path),
        };
        tagged(variant, path_json(path))
    }
}

/// What zan asks for the release of a channel.
#[derive(Clone, Copy)]
pub struct Channels<'a> {
    /// The releases of `stable`, `beta` and `nightly`.
    pub catalogue: &'a Catalogue,
    /// Reads the `lean-toolchain` file of a repository. See [`follow`].
    pub read_file: &'a dyn Fn(&str) -> Result<String, Error>,
}

impl std::fmt::Debug for Channels<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Channels").finish_non_exhaustive()
    }
}

/// The state that `elan dump-state` writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateDump {
    /// The toolchains of zan and elan, in elan's order.
    pub installed: Vec<InstalledToolchain>,
    /// The default toolchain and its resolution.
    pub default: Option<(ToolchainName, Resolved)>,
    /// The override for the directory, and why.
    pub active_override: Option<(ToolchainName, OverrideReason)>,
    /// The resolution of the override, else of the default.
    pub resolved_active: Option<Resolved>,
}

impl StateDump {
    /// Find the state for `request.cwd`. `request.argument` must be `None`.
    ///
    /// With `net.no_net`, a channel does not resolve, as in elan. Without
    /// it, zan resolves a channel from the catalogue and does not use the
    /// network. Only `<origin>:lean-toolchain` always needs the network, as
    /// in elan. When zan is offline, a channel fails as it fails in elan
    /// with no network.
    ///
    /// As elan, the function adds the project of a `lean-toolchain` file
    /// to elan's `known-projects`.
    pub fn new(
        request: &Request<'_>,
        dirs: &Dirs,
        settings: &Settings,
        channels: Channels<'_>,
        net: Net,
    ) -> Result<Self, Error> {
        // The order of the steps is the order of elan, so that the first
        // error is the error of elan.
        let active_override = match active(request, dirs, settings) {
            Ok(resolution) => OverrideReason::from_reason(&resolution.active.reason)
                .map(|reason| (resolution.active.name, reason)),
            Err(Error::NoToolchain) => None,
            Err(e) => return Err(e),
        };
        if let Some((_, OverrideReason::ToolchainFile(file))) = &active_override
            && let Some(project) = file.parent()
        {
            add_known_project(dirs, project);
        }
        let default = match settings.default_toolchain() {
            Some((text, _)) => Some(parse_in(text, &command_line_base(request.cwd), dirs)?),
            None => None,
        };
        let installed = installed(dirs)?;
        let names: Vec<&str> = installed.iter().map(|t| t.name.as_str()).collect();
        let resolve = |name: &ToolchainName| resolve(name, &names, channels, net);
        let resolved_active = active_override
            .as_ref()
            .map(|(name, _)| name)
            .or(default.as_ref())
            .map(resolve);
        let default = default.map(|name| {
            let resolved = resolve(&name);
            (name, resolved)
        });
        Ok(Self {
            installed,
            default,
            active_override,
            resolved_active,
        })
    }

    /// The JSON value, with the fields in elan's order.
    pub fn to_json(&self) -> Value {
        let installed: Vec<Value> = self
            .installed
            .iter()
            .map(|t| json!({"resolved_name": t.name, "path": path_json(&t.path)}))
            .collect();
        let default = self.default.as_ref().map(|(name, resolved)| {
            json!({"unresolved": desc_json(name), "resolved": resolved_json(resolved)})
        });
        let active_override = self.active_override.as_ref().map(
            |(name, reason)| json!({"unresolved": desc_json(name), "reason": reason.to_json()}),
        );
        json!({
            "elan_version": {
                "current": ELAN_COMPAT_VERSION,
                "newest": {"Ok": ELAN_COMPAT_VERSION},
            },
            "toolchains": {
                "installed": installed,
                "default": default,
                "active_override": active_override,
                "resolved_active": self.resolved_active.as_ref().map(resolved_json),
            },
        })
    }

    /// The text that elan writes: pretty JSON with no newline at the end.
    pub fn to_text(&self) -> String {
        pretty(&self.to_json())
    }
}

/// The result of `elan toolchain gc`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Gc {
    /// The installed toolchains that no root uses, in elan's order.
    pub unused: Vec<String>,
    /// The roots and the toolchain that each one uses.
    pub used: Vec<(String, String)>,
}

impl Gc {
    /// Find the used and the unused toolchains.
    ///
    /// The roots are the projects in elan's `known-projects` and in the
    /// record of zan (`recorded`), the defaults of zan and elan,
    /// `ZAN_TOOLCHAIN` and `ELAN_TOOLCHAIN`, and the overrides of elan and
    /// zan. See [`crate::project_users`]. A linked toolchain is never unused,
    /// and neither is a toolchain of zan that a link points to.
    ///
    /// When zan is `offline`, a project with a channel uses the newest
    /// installed toolchain of the channel, as in elan with no network.
    ///
    /// VS Code writes "(unused)" next to each toolchain that has no user, so
    /// each toolchain that is in use must be in `used`.
    pub fn new(
        request: &Request<'_>,
        dirs: &Dirs,
        settings: &Settings,
        recorded: &[Project],
        channels: Channels<'_>,
        offline: bool,
    ) -> Result<Self, Error> {
        let installed = installed(dirs)?;
        let names: Vec<&str> = installed.iter().map(|t| t.name.as_str()).collect();
        let mut used = Vec::new();

        // A project uses the toolchain of its `lean-toolchain`. elan
        // resolves a channel with the network here, and zan uses the
        // catalogue.
        let net = Net {
            no_net: false,
            offline,
        };
        for project in crate::project_users(dirs, recorded, &names, channels, offline)? {
            if let Some(toolchain) = project.toolchain {
                used.push((project.user, toolchain));
            }
        }

        // The defaults and the environment use the installed toolchains
        // only, as `resolve_toolchain_desc_ext(.., true, true)` in elan.
        let base = command_line_base(request.cwd);
        let cached_net = Net {
            no_net: true,
            offline,
        };
        let mut cached = |user: &str, text: &str| -> Result<(), Error> {
            let name = parse_in(text, &base, dirs)?;
            let cached = resolve(&name, &names, channels, cached_net).cached;
            // zan runs the release of the catalogue, so that one is in use
            // too, if it is installed.
            let live = match &name {
                ToolchainName::Remote(r) if r.channel != Some(Channel::LeanToolchain) => {
                    resolve(&name, &names, channels, net).live.ok()
                }
                _ => None,
            }
            .filter(|live| Some(live) != cached.as_ref() && names.contains(&live.as_str()));
            for toolchain in cached.into_iter().chain(live) {
                used.push((user.to_owned(), toolchain));
            }
            Ok(())
        };
        for text in [&settings.zan_default, &settings.elan_default]
            .into_iter()
            .flatten()
        {
            cached("default toolchain", text)?;
        }
        for (var, value) in [
            ("ZAN_TOOLCHAIN", request.zan_toolchain),
            ("ELAN_TOOLCHAIN", request.elan_toolchain),
        ] {
            if let Some(text) = value.filter(|v| !v.is_empty()) {
                cached(var, text)?;
            }
        }

        // elan writes the override as it is in the settings, and reads it
        // with no lookup.
        for (dir, text) in &settings.elan_overrides {
            used.push((format!("{dir} (override)"), text.clone()));
        }
        // zan resolves its own overrides when it runs them.
        for (dir, text) in &settings.zan_overrides {
            let resolved = parse_in(text, Path::new(dir), dirs)
                .ok()
                .map(|name| resolve(&name, &names, channels, net))
                .and_then(|r| r.live.ok().or(r.cached));
            used.push((
                format!("{dir} (override)"),
                resolved.unwrap_or_else(|| text.clone()),
            ));
        }

        // A link of elan into the store of zan uses its target, so that
        // a gc never breaks the link.
        for link in crate::elan_links(dirs) {
            if let Some(dir) = crate::link::store_dir(dirs, &link) {
                used.push((
                    format!("{} (link)", link.path.display()),
                    zan_version::from_dir_name(&dir),
                ));
            }
        }

        let names_used: HashSet<&str> = used.iter().map(|(_, t)| t.as_str()).collect();
        let unused = installed
            .iter()
            .filter(|t| !is_linked(t) && !names_used.contains(t.name.as_str()))
            .map(|t| t.name.clone())
            .collect();
        Ok(Self { unused, used })
    }

    /// The JSON value, with the fields in elan's order.
    pub fn to_json(&self) -> Value {
        let used: Vec<Value> = self
            .used
            .iter()
            .map(|(user, toolchain)| json!({"user": user, "toolchain": toolchain}))
            .collect();
        json!({"unused_toolchains": self.unused, "used_toolchains": used})
    }

    /// The text that elan writes for `--json`: pretty JSON and a newline.
    pub fn to_text(&self) -> String {
        let mut text = pretty(&self.to_json());
        text.push('\n');
        text
    }

    /// The text of `elan toolchain gc` with no `--json`. The lines are the
    /// lines of elan, but the first one does not name `--delete`, because
    /// zan does not run it.
    pub fn to_list(&self) -> String {
        let mut text = String::new();
        if self.unused.is_empty() {
            text.push_str("No unused toolchains found\n");
        } else {
            text.push_str(
                "The following toolchains are not used by any known project; \
                 run `elan toolchain uninstall <toolchain>` to remove one:\n",
            );
        }
        for name in &self.unused {
            let _ = writeln!(text, "- {name}");
        }
        text.push_str("Known projects:\n");
        for (user, toolchain) in &self.used {
            let _ = writeln!(text, "- {user}: {toolchain}");
        }
        text
    }
}

/// The toolchains of zan and elan, sorted as elan sorts its toolchains.
///
/// As elan's `list_toolchains`, every entry of elan's `toolchains`
/// directory that is not a file is a toolchain: a directory with no
/// `bin/lean` and a symlink to nothing too. A name that elan cannot read is
/// an error, as in elan.
fn installed(dirs: &Dirs) -> Result<Vec<InstalledToolchain>, Error> {
    let mut list: Vec<InstalledToolchain> = crate::installed(dirs)?
        .into_iter()
        .filter(|t| t.source == Source::Zan)
        .collect();
    if let Some(dir) = dirs.elan_toolchains() {
        for (dir_name, path) in elan_entries(&dir)? {
            let name = zan_version::parse_resolved(&zan_version::from_dir_name(&dir_name))
                .map_err(Error::Name)?
                .to_string();
            if !list.iter().any(|t| t.name == name) {
                list.push(InstalledToolchain {
                    name,
                    path,
                    source: Source::Elan,
                    receipt: None,
                });
            }
        }
    }
    list.sort_by_cached_key(|t| sort_key(&t.name));
    Ok(list)
}

/// The entries of elan's `toolchains` directory that are not files. A
/// missing directory has no entries.
fn elan_entries(dir: &Path) -> Result<Vec<(String, PathBuf)>, Error> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Error::io("read directory", dir)(e)),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.map_err(Error::io("read directory", dir))?;
        let keep = entry.file_type().is_ok_and(|t| !t.is_file());
        if let (true, Ok(name)) = (keep, entry.file_name().into_string()) {
            out.push((name, entry.path()));
        }
    }
    Ok(out)
}

/// The newest installed toolchain of `channel`, as elan finds it when it
/// cannot reach the network. See [`latest_local`].
pub fn latest_installed(dirs: &Dirs, channel: Channel) -> Result<Option<String>, Error> {
    let list = installed(dirs)?;
    let names: Vec<&str> = list.iter().map(|t| t.name.as_str()).collect();
    Ok(latest_local(&names, channel))
}

/// The toolchain that `name` means with no network, as `cached` of
/// `elan dump-state`. This is `None` for a channel that has no installed
/// toolchain, for `<origin>:lean-toolchain`, and for a channel that the
/// origin does not have, such as `other/fork:beta`.
pub fn without_network(
    dirs: &Dirs,
    name: &ToolchainName,
    channels: Channels<'_>,
) -> Result<Option<String>, Error> {
    let list = installed(dirs)?;
    let names: Vec<&str> = list.iter().map(|t| t.name.as_str()).collect();
    let net = Net {
        no_net: true,
        offline: true,
    };
    Ok(resolve(name, &names, channels, net).cached)
}

/// A linked toolchain: a name with no origin whose directory is a symlink.
/// elan calls it a custom toolchain.
fn is_linked(toolchain: &InstalledToolchain) -> bool {
    !toolchain.name.contains(':')
        && fs::symlink_metadata(&toolchain.path).is_ok_and(|m| m.file_type().is_symlink())
}

/// Add a project directory to elan's `known-projects`, as elan's
/// `gc::add_root`: read the lines, add the directory if it is not there,
/// and write the file again. zan writes a temporary file and renames it.
/// As in elan, an error to read or write the file is ignored.
pub fn add_known_project(dirs: &Dirs, dir: &Path) {
    let (Some(home), Some(root)) = (&dirs.elan_home, dir.to_str()) else {
        return;
    };
    let path = home.join(KNOWN_PROJECTS);
    let mut roots: Vec<&str> = Vec::new();
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(_) => return,
    };
    if path.exists() {
        roots.extend(text.split('\n'));
    }
    if roots.contains(&root) {
        return;
    }
    roots.push(root);
    let _ = zan_fs::write_atomic(&path, roots.join("\n").as_bytes());
}

/// How a channel resolves.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Net {
    /// elan's `--no-net`: a channel does not resolve, and there is no
    /// warning.
    pub no_net: bool,
    /// zan is offline: a channel fails as in elan with no network.
    pub offline: bool,
}

/// The error text of elan when it cannot reach the network.
pub const NO_DOWNLOAD: &str = "error during download";

/// Resolve a name as elan's `mk_toolchain_resolution`. `installed` is in
/// elan's order.
pub(crate) fn resolve(
    name: &ToolchainName,
    installed: &[&str],
    channels: Channels<'_>,
    net: Net,
) -> Resolved {
    let itself = || Resolved {
        live: Ok(name.to_string()),
        cached: Some(name.to_string()),
    };
    let ToolchainName::Remote(remote) = name else {
        return itself();
    };
    let Some(channel) = remote.channel else {
        return itself();
    };
    let failed = |text: String| Resolved {
        live: Err(text),
        cached: None,
    };
    let elan_index = remote.origin == DEFAULT_ORIGIN
        || remote.origin.strip_suffix("-nightly") == Some(DEFAULT_ORIGIN);
    match channel {
        // elan reads this file from GitHub even with `--no-net`. The name in
        // the file is not `lean-toolchain`, so this calls itself once.
        Channel::LeanToolchain if net.offline => failed(NO_DOWNLOAD.to_owned()),
        Channel::LeanToolchain => match follow(remote.clone(), channels.read_file) {
            Ok(found) => resolve(&ToolchainName::Remote(found), installed, channels, net),
            Err(e) => failed(e.to_string()),
        },
        Channel::Beta if !elan_index => failed(format!(
            "channel 'beta' is not supported for custom origin '{}'",
            remote.origin
        )),
        Channel::Stable | Channel::Beta | Channel::Nightly => {
            let live = if net.no_net {
                Err(NO_NET.to_owned())
            } else if net.offline {
                Err(NO_DOWNLOAD.to_owned())
            } else {
                crate::resolve_channel(remote.clone(), channels.catalogue)
                    .map(|r| r.to_string())
                    .map_err(|e| e.to_string())
            };
            Resolved {
                live,
                cached: latest_local(installed, channel),
            }
        }
    }
}

/// The newest installed toolchain of a channel, as elan's
/// `find_latest_local_toolchain`. As in elan, the origin does not matter.
///
/// For `nightly`, the newest release that starts with `nightly-`, by the
/// text. For `stable` and `beta`, the newest semantic version release with no
/// pre-release part, or with one.
pub fn latest_local(installed: &[&str], channel: Channel) -> Option<String> {
    let releases = installed.iter().filter_map(|name| {
        let (origin, release) = zan_version::match_grammar(name)?;
        origin.map(|_| (*name, release))
    });
    if channel == Channel::Nightly {
        // `max_by` gives the last of equal elements, as a stable sort does.
        return releases
            .filter(|(_, release)| release.starts_with("nightly-"))
            .max_by(|a, b| a.1.cmp(b.1))
            .map(|(name, _)| name.to_owned());
    }
    let stable = channel == Channel::Stable;
    releases
        .filter_map(|(name, release)| {
            let version = SemVer::parse(release.trim_start_matches('v'))?;
            (stable == version.pre.is_empty()).then_some((name, version))
        })
        .max_by(|a, b| a.1.cmp(&b.1))
        .map(|(name, _)| name.to_owned())
}

/// Sort names as elan's `utils::toolchain_sort`.
///
/// Names that start with `stable`, `beta` or `nightly` come first, in this
/// order. A name that is a semantic version sorts as the version. Other names
/// sort as text, before the versions above `0.0.0`.
pub fn toolchain_sort(names: &mut [String]) {
    names.sort_by_cached_key(|n| sort_key(n));
}

fn sort_key(name: &str) -> SemVer {
    let special = |ord: u64| SemVer {
        core: [0, 0, 0],
        pre: vec![Ident::Num(ord), Ident::Alpha(name.to_owned())],
        build: String::new(),
    };
    if name.starts_with("stable") {
        special(0)
    } else if name.starts_with("beta") {
        special(1)
    } else if name.starts_with("nightly") {
        special(2)
    } else {
        SemVer::parse(&name.replace('_', "-")).unwrap_or_else(|| special(3))
    }
}

/// A semantic version with the order of the `semver` crate.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SemVer {
    core: [u64; 3],
    pre: Vec<Ident>,
    build: String,
}

/// A pre-release identifier. A number comes before a word.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Ident {
    Num(u64),
    Alpha(String),
}

impl SemVer {
    /// Parse `MAJOR.MINOR.PATCH[-PRE][+BUILD]`. Numbers have no leading
    /// zeros.
    fn parse(s: &str) -> Option<Self> {
        let (rest, build) = match s.split_once('+') {
            Some((rest, build)) => {
                let ok = build.split('.').all(is_ident);
                (rest, ok.then(|| build.to_owned())?)
            }
            None => (s, String::new()),
        };
        let (core, pre) = match rest.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (rest, None),
        };
        let mut parts = core.split('.').map(number);
        let core = [parts.next()??, parts.next()??, parts.next()??];
        if parts.next().is_some() {
            return None;
        }
        let pre = match pre {
            Some(pre) => pre
                .split('.')
                .map(|id| {
                    if !is_ident(id) {
                        None
                    } else if id.bytes().all(|b| b.is_ascii_digit()) {
                        number(id).map(Ident::Num)
                    } else {
                        Some(Ident::Alpha(id.to_owned()))
                    }
                })
                .collect::<Option<Vec<_>>>()?,
            None => Vec::new(),
        };
        Some(Self { core, pre, build })
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        self.core
            .cmp(&other.core)
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                // A release comes after its pre-releases.
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                _ => self.pre.cmp(&other.pre),
            })
            .then_with(|| self.build.cmp(&other.build))
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn is_ident(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn number(s: &str) -> Option<u64> {
    let digits = !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits || (s.len() > 1 && s.starts_with('0')) {
        return None;
    }
    s.parse().ok()
}

/// A name as elan's `ToolchainDesc`, in serde's form for enums.
fn desc_json(name: &ToolchainName) -> Value {
    match name {
        ToolchainName::Local(name) => tagged("Local", json!({"name": name})),
        ToolchainName::Remote(remote) => tagged(
            "Remote",
            json!({
                "origin": remote.origin,
                "release": remote.release,
                "from_channel": remote.channel.map(Channel::as_str),
            }),
        ),
        ToolchainName::Path(path) => tagged("Path", json!({"path": path_json(path)})),
    }
}

fn resolved_json(resolved: &Resolved) -> Value {
    let live = match &resolved.live {
        Ok(name) => tagged("Ok", json!(name)),
        Err(text) => tagged("Err", json!(text)),
    };
    json!({"live": live, "cached": resolved.cached})
}

/// `{"<variant>": value}`, the form of serde for a variant with data.
fn tagged(variant: &str, value: Value) -> Value {
    let mut map = Map::new();
    map.insert(variant.to_owned(), value);
    Value::Object(map)
}

fn path_json(path: &Path) -> Value {
    Value::String(path.to_string_lossy().into_owned())
}

/// Pretty JSON as `serde_json::to_writer_pretty` writes it.
fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).expect("a JSON value always serializes")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sort_is_elan_sort() {
        // The list of elan's own test of `toolchain_sort`.
        let mut names: Vec<String> = [
            "1.8.0-x86_64-unknown-linux-gnu",
            "1.0.0-x86_64-unknown-linux-gnu",
            "nightly-x86_64-unknown-linux-gnu",
            "stable-x86_64-unknown-linux-gnu",
            "1.10.0-x86_64-unknown-linux-gnu",
            "beta-x86_64-unknown-linux-gnu",
            "1.2.0-x86_64-unknown-linux-gnu",
        ]
        .map(str::to_owned)
        .to_vec();
        toolchain_sort(&mut names);
        assert_eq!(
            names,
            [
                "stable-x86_64-unknown-linux-gnu",
                "beta-x86_64-unknown-linux-gnu",
                "nightly-x86_64-unknown-linux-gnu",
                "1.0.0-x86_64-unknown-linux-gnu",
                "1.2.0-x86_64-unknown-linux-gnu",
                "1.8.0-x86_64-unknown-linux-gnu",
                "1.10.0-x86_64-unknown-linux-gnu",
            ]
        );

        // Full names sort as text, so v4.10.0 comes before v4.9.0.
        let mut names: Vec<String> = [
            "leanprover/lean4:v4.9.0",
            "mytc",
            "leanprover/lean4-nightly:nightly-2026-12-01",
            "leanprover/lean4:v4.10.0",
            "leanprover/lean4:v4.38.0-rc2",
        ]
        .map(str::to_owned)
        .to_vec();
        toolchain_sort(&mut names);
        assert_eq!(
            names,
            [
                "leanprover/lean4-nightly:nightly-2026-12-01",
                "leanprover/lean4:v4.10.0",
                "leanprover/lean4:v4.38.0-rc2",
                "leanprover/lean4:v4.9.0",
                "mytc",
            ]
        );
    }

    #[test]
    fn semver_order() {
        let v = |s: &str| SemVer::parse(s).unwrap();
        assert!(v("4.9.0") < v("4.10.0"));
        assert!(v("4.38.0-rc2") < v("4.38.0"));
        // As in the `semver` crate, `rc10` comes before `rc2`.
        assert!(v("4.38.0-rc10") < v("4.38.0-rc2"));
        assert!(v("1.0.0-1") < v("1.0.0-a"));
        assert!(v("1.0.0-a") < v("1.0.0-a.1"));
        for bad in [
            "4.9",
            "4.9.0.1",
            "04.9.0",
            "4.9.0-",
            "4.9.0-a..b",
            "v4.9.0",
            "4.9.0+",
        ] {
            assert_eq!(SemVer::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn latest_local_follows_elan() {
        let installed = [
            "leanprover/lean4-nightly:nightly-2026-12-01",
            "leanprover/lean4-nightly:nightly-2026-12-20",
            "leanprover/lean4:v4.37.1",
            "leanprover/lean4:v4.38.0-rc10",
            "leanprover/lean4:v4.38.0-rc2",
            "leanprover/lean4:v4.9.0",
            "mytc",
            "other/fork:v4.40.0",
        ];
        let latest = |channel| latest_local(&installed, channel);
        assert_eq!(
            latest(Channel::Stable).as_deref(),
            Some("other/fork:v4.40.0")
        );
        assert_eq!(
            latest(Channel::Beta).as_deref(),
            Some("leanprover/lean4:v4.38.0-rc2")
        );
        assert_eq!(
            latest(Channel::Nightly).as_deref(),
            Some("leanprover/lean4-nightly:nightly-2026-12-20")
        );
        assert_eq!(latest_local(&["mytc"], Channel::Stable), None);
    }

    #[test]
    fn json_forms() {
        let remote = |release: &str, channel| {
            ToolchainName::Remote(zan_version::Remote {
                origin: "leanprover/lean4".to_owned(),
                release: release.to_owned(),
                channel,
            })
        };
        assert_eq!(
            desc_json(&remote("stable", Some(Channel::Stable))).to_string(),
            r#"{"Remote":{"origin":"leanprover/lean4","release":"stable","from_channel":"stable"}}"#
        );
        assert_eq!(
            desc_json(&remote("v4.37.1", None)).to_string(),
            r#"{"Remote":{"origin":"leanprover/lean4","release":"v4.37.1","from_channel":null}}"#
        );
        assert_eq!(
            desc_json(&ToolchainName::Local("mytc".to_owned())).to_string(),
            r#"{"Local":{"name":"mytc"}}"#
        );
        assert_eq!(
            desc_json(&ToolchainName::Path("/tc".into())).to_string(),
            r#"{"Path":{"path":"/tc"}}"#
        );
        assert_eq!(
            OverrideReason::Environment.to_json().to_string(),
            r#""Environment""#
        );
        assert_eq!(
            OverrideReason::OverrideDB("/d".into())
                .to_json()
                .to_string(),
            r#"{"OverrideDB":"/d"}"#
        );
        let resolved = Resolved {
            live: Err(NO_NET.to_owned()),
            cached: None,
        };
        assert_eq!(
            resolved_json(&resolved).to_string(),
            r#"{"live":{"Err":"Cannot fetch latest release tag under `--no-net`"},"cached":null}"#
        );
    }

    fn dirs(root: &Path) -> Dirs {
        Dirs {
            cache: root.join("cache"),
            config: root.join("config"),
            elan_home: Some(root.join("elan")),
        }
    }

    #[test]
    fn known_projects_are_added_once() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs(tmp.path());
        let file = tmp.path().join("elan").join(KNOWN_PROJECTS);
        // With no elan home, there is nothing to write.
        add_known_project(&dirs, Path::new("/p"));
        assert!(!file.exists());

        fs::create_dir_all(tmp.path().join("elan")).unwrap();
        add_known_project(&dirs, Path::new("/p"));
        assert_eq!(fs::read_to_string(&file).unwrap(), "/p");
        add_known_project(&dirs, Path::new("/q"));
        add_known_project(&dirs, Path::new("/p"));
        assert_eq!(fs::read_to_string(&file).unwrap(), "/p\n/q");
        // As elan, an empty line stays, and the new root comes after it.
        fs::write(&file, "/p\n").unwrap();
        add_known_project(&dirs, Path::new("/q"));
        assert_eq!(fs::read_to_string(&file).unwrap(), "/p\n\n/q");
        assert_eq!(crate::known_projects(&dirs).unwrap(), ["/p", "/q"]);
    }

    #[cfg(unix)]
    #[test]
    fn every_entry_that_is_not_a_file_is_installed() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs(tmp.path());
        let toolchains = tmp.path().join("elan").join("toolchains");
        fs::create_dir_all(toolchains.join("leanprover--lean4---v4.9.0").join("bin")).unwrap();
        fs::write(toolchains.join("leanprover--lean4---v4.9.0/bin/lean"), "").unwrap();
        // A directory with no `bin/lean`, a link to nothing and a file.
        fs::create_dir(toolchains.join("other--fork---v4.40.0")).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("missing"), toolchains.join("mylink")).unwrap();
        fs::write(toolchains.join("notes"), "").unwrap();
        let names: Vec<String> = installed(&dirs)
            .unwrap()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(
            names,
            ["leanprover/lean4:v4.9.0", "mylink", "other/fork:v4.40.0"]
        );
        assert_eq!(
            latest_installed(&dirs, Channel::Stable).unwrap().as_deref(),
            Some("other/fork:v4.40.0")
        );
        assert_eq!(latest_installed(&dirs, Channel::Nightly).unwrap(), None);
    }

    #[test]
    fn an_offline_channel_fails_as_elan_with_no_network() {
        let stable = ToolchainName::Remote(zan_version::Remote {
            origin: DEFAULT_ORIGIN.to_owned(),
            release: "stable".to_owned(),
            channel: Some(Channel::Stable),
        });
        let installed = ["leanprover/lean4:v4.9.0"];
        let channels = Channels {
            catalogue: zan_catalogue::embedded(),
            read_file: &|origin| panic!("zan read the file of {origin}"),
        };
        let offline = Net {
            no_net: false,
            offline: true,
        };
        let resolved = resolve(&stable, &installed, channels, offline);
        assert_eq!(resolved.live, Err(NO_DOWNLOAD.to_owned()));
        assert_eq!(resolved.cached.as_deref(), Some("leanprover/lean4:v4.9.0"));
        // `--no-net` wins, as in elan.
        let resolved = resolve(
            &stable,
            &installed,
            channels,
            Net {
                no_net: true,
                offline: true,
            },
        );
        assert_eq!(resolved.live, Err(NO_NET.to_owned()));
        // A name that is not a channel resolves to itself.
        let local = ToolchainName::Local("mytc".to_owned());
        assert_eq!(
            resolve(&local, &installed, channels, offline).live,
            Ok("mytc".to_owned())
        );
    }

    #[test]
    fn empty_dump() {
        let dump = StateDump {
            installed: Vec::new(),
            default: None,
            active_override: None,
            resolved_active: None,
        };
        assert_eq!(
            dump.to_text(),
            "{\n  \"elan_version\": {\n    \"current\": \"4.5.0\",\n    \"newest\": {\n      \"Ok\": \"4.5.0\"\n    }\n  },\n  \"toolchains\": {\n    \"installed\": [],\n    \"default\": null,\n    \"active_override\": null,\n    \"resolved_active\": null\n  }\n}"
        );
        assert_eq!(
            Gc::default().to_text(),
            "{\n  \"unused_toolchains\": [],\n  \"used_toolchains\": []\n}\n"
        );
    }
}
