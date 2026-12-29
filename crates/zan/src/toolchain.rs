//! `zan toolchain install`, `list` and `uninstall`, and the helpers of the
//! other toolchain commands.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use zan_catalogue::{Catalogue, Platform};
use zan_cli::args::GlobalArgs;
use zan_cli::value::is_on;
use zan_errors::{Code, Diagnostic};
use zan_output::{Event, Mode, format};
use zan_store::Store;
use zan_toolchain::elan::Channels;
use zan_toolchain::{ChannelFileError, Dirs, Error, GitHub, Outcome, Source};
use zan_version::{Channel, Remote, ToolchainName};

use crate::{Output, active};

/// The shortest time between two progress updates.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

/// The origins and channels that `Available:` shows in `zan toolchain list`.
const AVAILABLE: [(&str, &str, Channel); 3] = [
    ("stable", "leanprover/lean4", Channel::Stable),
    ("beta", "leanprover/lean4", Channel::Beta),
    ("nightly", "leanprover/lean4-nightly", Channel::Nightly),
];

/// The directories and the working directory of a command.
#[derive(Debug)]
pub(crate) struct Context {
    pub(crate) dirs: Dirs,
    pub(crate) cwd: PathBuf,
    /// True if zan must not use the network: `--offline` or `ZAN_OFFLINE`.
    pub(crate) offline: bool,
    /// The data directory of zan (`$ZAN_HOME`), if zan can find it.
    pub(crate) home: Option<PathBuf>,
    /// The options for the HTTP client of [`Context::channel_file`].
    global: GlobalArgs,
    /// The `lean-toolchain` files of other repositories that this command
    /// read, by origin.
    channel_files: Mutex<HashMap<String, String>>,
}

impl Context {
    pub(crate) fn new(global: &GlobalArgs) -> Result<Self, Diagnostic> {
        let dirs = Dirs::from_lookup(global.cache_dir.clone(), |name| std::env::var_os(name))
            .map_err(|e| e.to_diagnostic())?;
        let cwd = current_dir()?;
        let cwd = match &global.directory {
            Some(dir) => cwd.join(dir),
            None => cwd,
        };
        let home = zan_self::zan_home(|name| std::env::var_os(name)).ok();
        Ok(Self {
            dirs,
            cwd,
            offline: global.offline,
            home,
            global: global.clone(),
            channel_files: Mutex::default(),
        })
    }

    /// The catalogue in the binary. zan decodes it the first time a command
    /// needs it, so a proxy for a release does not pay for it.
    #[allow(
        clippy::unused_self,
        reason = "the catalogue of a command will come from the release index too"
    )]
    pub(crate) fn catalogue(&self) -> &'static Catalogue {
        #[cfg(debug_assertions)]
        if let Some(catalogue) = crate::pack::test_catalogue() {
            return catalogue;
        }
        zan_catalogue::embedded()
    }

    /// Replace a channel with the release that it names now. For
    /// `<origin>:lean-toolchain`, zan downloads that file. The other
    /// channels come from the catalogue.
    pub(crate) fn resolve_channel(&self, remote: Remote) -> Result<Remote, Error> {
        let remote = zan_toolchain::follow(remote, &|origin| self.channel_file(origin))?;
        zan_toolchain::resolve_channel(remote, self.catalogue())
    }

    /// The sources of the channels, for the `elan` proxy. `read_file` is
    /// [`Context::channel_file`].
    pub(crate) fn channels<'a>(
        &self,
        read_file: &'a dyn Fn(&str) -> Result<String, Error>,
    ) -> Channels<'a> {
        Channels {
            catalogue: self.catalogue(),
            read_file,
        }
    }

    /// The name of a toolchain to install or to remove, with
    /// `<origin>:lean-toolchain` replaced by the name in that file. Other
    /// text does not change, also if it is not a name.
    fn follow<'a>(&self, name: &'a str) -> Result<Cow<'a, str>, Error> {
        match zan_toolchain::parse(name, &self.cwd) {
            Ok(ToolchainName::Remote(remote)) if remote.channel == Some(Channel::LeanToolchain) => {
                let remote = zan_toolchain::follow(remote, &|origin| self.channel_file(origin))?;
                Ok(Cow::Owned(remote.to_string()))
            }
            _ => Ok(Cow::Borrowed(name)),
        }
    }

    /// The text of the `lean-toolchain` file on the default branch of
    /// `origin`. One command downloads each file once.
    pub(crate) fn channel_file(&self, origin: &str) -> Result<String, Error> {
        if self.offline {
            return Err(self.no_channel_file(origin));
        }
        let mut files = self
            .channel_files
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(text) = files.get(origin) {
            return Ok(text.clone());
        }
        let client = crate::net::client(&self.global)
            .map_err(|e| Error::ChannelFile(ChannelFileError::Client(Box::new(e))))?;
        let github = GitHub::from_lookup(|name| std::env::var_os(name));
        let text = zan_toolchain::channel_file(&client, origin, &github)?;
        files.insert(origin.to_owned(), text.clone());
        Ok(text)
    }

    /// The error for the `lean-toolchain` file of `origin` when zan does not
    /// use the network.
    pub(crate) fn no_channel_file(&self, origin: &str) -> Error {
        let remote = Remote {
            origin: origin.to_owned(),
            release: Channel::LeanToolchain.to_string(),
            channel: Some(Channel::LeanToolchain),
        };
        active::offline_error(self, &remote)
    }
}

/// The store, the HTTP client and the platform for installs.
pub(crate) struct Installer {
    store: Store,
    client: zan_http::Client,
    platform: Platform,
}

impl Installer {
    pub(crate) fn new(cx: &Context, global: &GlobalArgs) -> Result<Self, Diagnostic> {
        let store = open_store(&cx.dirs)?;
        let client = crate::net::client(global)?;
        let platform = Platform::host().ok_or_else(|| {
            Diagnostic::new(
                Code::NoPlatformBuild,
                "Lean has no release build for this platform",
            )
            .hint("Build Lean from source, then write the path of its directory, the one with `bin/lean`, in `lean-toolchain`")
        })?;
        Ok(Self {
            store,
            client,
            platform,
        })
    }

    /// Install a toolchain, and give its directory.
    pub(crate) fn install(
        &self,
        cx: &Context,
        name: &str,
        out: &Output,
    ) -> Result<PathBuf, Diagnostic> {
        self.install_until(cx, name, &AtomicBool::new(false), out)
    }

    /// Install a toolchain as [`install`](Self::install) does, but stop
    /// when `stop` becomes true (see [`zan_toolchain::install_until`]).
    pub(crate) fn install_until(
        &self,
        cx: &Context,
        name: &str,
        stop: &AtomicBool,
        out: &Output,
    ) -> Result<PathBuf, Diagnostic> {
        install_one(
            &self.store,
            &self.client,
            cx,
            self.platform,
            name,
            stop,
            out,
        )
    }
}

/// `zan toolchain install`: install each toolchain.
pub(crate) fn install(
    toolchains: &[String],
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    let cx = Context::new(global)?;
    let installer = Installer::new(&cx, global)?;
    let mut paths = Vec::new();
    for name in toolchains {
        let path = installer.install(&cx, name, out)?;
        paths.push(path.display().to_string());
    }
    out.data(json!({ "paths": paths }));
    crate::selfcmd::hint_proxies(out);
    Ok(())
}

/// `zan toolchain uninstall`: remove each toolchain from the store.
pub(crate) fn uninstall(
    toolchains: &[String],
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    let cx = Context::new(global)?;
    let store = open_store(&cx.dirs)?;
    for name in toolchains {
        uninstall_one(&store, &cx, name, out).map_err(|e| e.to_diagnostic())?;
    }
    out.data(json!({ "removed": toolchains }));
    Ok(())
}

/// Remove one toolchain from the store, and say so.
pub(crate) fn uninstall_one(
    store: &Store,
    cx: &Context,
    name: &str,
    out: &Output,
) -> Result<(), Error> {
    let name = cx.follow(name)?;
    let remote = zan_toolchain::canonical(&name, &cx.cwd, cx.catalogue())?;
    let removed = zan_toolchain::uninstall(store, &cx.dirs, &remote)?;
    out.event(
        &Event::new("toolchain.removed", out.elapsed_ms())
            .field("name", remote.to_string())
            .field("path", removed.path.display().to_string()),
    );
    out.summary(&format!("Removed {remote}"));
    Ok(())
}

fn current_dir() -> Result<PathBuf, Diagnostic> {
    std::env::current_dir().map_err(|e| {
        Diagnostic::new(Code::Internal, "Cannot read the current directory").cause(e.to_string())
    })
}

/// The setting that turns off the syncs of a toolchain install.
const NO_SYNC: &str = "ZAN_NO_SYNC";

/// The store for installs. With `ZAN_NO_SYNC` set (see [`syncs`]), an
/// install does not wait for the disk (see [`Store::sync`]). This is only
/// for a machine that nobody uses after the job: after a power loss the
/// store can have damaged files, and `zan doctor --deep` finds them.
pub(crate) fn open_store(dirs: &Dirs) -> Result<Store, Diagnostic> {
    let sync = syncs(std::env::var_os(NO_SYNC).as_deref());
    Store::open(&dirs.cache)
        .map(|store| store.sync(sync))
        .map_err(|e| e.to_diagnostic())
}

/// Whether an install syncs, for the value of `ZAN_NO_SYNC`. [`is_on`]
/// reads the value, as for `ZAN_OFFLINE` and the other flags.
fn syncs(value: Option<&std::ffi::OsStr>) -> bool {
    !value.is_some_and(is_on)
}

/// Say that a toolchain was installed before.
fn show_present(name: &str, path: &Path, out: &Output) {
    out.event(
        &Event::new("toolchain.present", out.elapsed_ms())
            .field("name", name)
            .field("path", path.display().to_string()),
    );
    out.summary(&format!("{name} is already installed"));
}

/// The name and the directory of an installed toolchain, for an offline
/// zan. A channel is its newest installed toolchain, and a note says so.
/// A toolchain of elan counts too, because zan uses it.
fn installed_offline(
    cx: &Context,
    name: &str,
    out: &Output,
) -> Result<(String, PathBuf), Diagnostic> {
    let remote = match zan_toolchain::parse(name, &cx.cwd).map_err(|e| e.to_diagnostic())? {
        ToolchainName::Remote(remote) => remote,
        other => return Err(Error::NotRelease(other.to_string()).to_diagnostic()),
    };
    let name = match remote.channel {
        Some(channel) => {
            let name =
                active::offline_channel(cx, &remote, channel).map_err(|e| e.to_diagnostic())?;
            out.note(&active::offline_note(&name));
            name
        }
        None => ToolchainName::Remote(remote.clone()),
    };
    let found = zan_toolchain::locate(&cx.dirs, &name).map(|(path, _)| path);
    let name = name.to_string();
    // As online, a toolchain directory with no `lean` counts too.
    let found = found.or_else(|| {
        let mut all = zan_toolchain::installed(&cx.dirs).ok()?.into_iter();
        all.find(|t| t.name == name).map(|t| t.path)
    });
    match found {
        Some(path) => Ok((name, path)),
        None => Err(active::offline_error(cx, &remote).to_diagnostic()),
    }
}

fn install_one(
    store: &Store,
    client: &zan_http::Client,
    cx: &Context,
    platform: Platform,
    name: &str,
    stop: &AtomicBool,
    out: &Output,
) -> Result<PathBuf, Diagnostic> {
    if cx.offline {
        let (name, path) = installed_offline(cx, name, out)?;
        show_present(&name, &path, out);
        return Ok(path);
    }
    let name = cx.follow(name).map_err(|e| e.to_diagnostic())?;
    let target = zan_toolchain::resolve(&name, &cx.cwd, cx.catalogue(), platform)
        .map_err(|e| e.to_diagnostic())?;
    let canonical = target.name.to_string();
    let mut bar = Bar::new(out, &canonical, target.asset.size);
    let outcome = zan_toolchain::install_until(store, client, &target, stop, &mut |event| {
        bar.event(event);
    });
    bar.clear();
    let outcome = outcome.map_err(|e| e.to_diagnostic())?;
    Ok(show_outcome(outcome, &canonical, out))
}

/// Tell what an install of the toolchain `name` did, and give its
/// directory.
pub(crate) fn show_outcome(outcome: Outcome, name: &str, out: &Output) -> PathBuf {
    match outcome {
        Outcome::Present(path) => {
            show_present(name, &path, out);
            path
        }
        Outcome::Repaired { path, files } => {
            out.event(
                &Event::new("toolchain.repaired", out.elapsed_ms())
                    .field("name", name)
                    .field("path", path.display().to_string())
                    .field("files", files.len() as u64),
            );
            out.summary(&format!(
                "Put back {} of {name}",
                format::count(
                    files.len() as u64,
                    "changed source file",
                    "changed source files"
                )
            ));
            path
        }
        Outcome::Installed(done) => {
            out.event(
                &Event::new("toolchain.installed", out.elapsed_ms())
                    .field("name", name)
                    .field("path", done.path.display().to_string())
                    .field("bytes", done.receipt.bytes)
                    .field("shared_bytes", done.shared_bytes)
                    .field("seconds", done.elapsed.as_secs_f64())
                    .field("sha256", zan_fetch::Sha256(done.sha256).to_string())
                    .field("tree", done.receipt.tree.to_hex()),
            );
            // Shared bytes were in the store before: in another toolchain, or
            // in an identical file of this one.
            let shared = if done.shared_bytes > 0 {
                format!("; {} shared", format::bytes(done.shared_bytes))
            } else {
                String::new()
            };
            out.summary(&format!(
                "Installed {name} in {} ({}{shared})",
                format::duration(done.elapsed),
                format::bytes(done.receipt.bytes)
            ));
            done.path
        }
    }
}

/// The download progress of one toolchain.
///
/// On a terminal it is one line on stderr. In JSON mode it is
/// `toolchain.download.progress` events on stdout. Both update at most
/// every 100 ms.
pub(crate) struct Bar<'a> {
    out: &'a Output,
    name: &'a str,
    size: u64,
    started: Instant,
    last: Option<Instant>,
    drawn: bool,
}

impl<'a> Bar<'a> {
    pub(crate) fn new(out: &'a Output, name: &'a str, size: u64) -> Self {
        Self {
            out,
            name,
            size,
            started: Instant::now(),
            last: None,
            drawn: false,
        }
    }

    pub(crate) fn event(&mut self, event: zan_toolchain::Event) {
        match event {
            zan_toolchain::Event::Waiting { pid } => {
                let who =
                    pid.map_or_else(|| "another process".to_owned(), |p| format!("process {p}"));
                self.out
                    .summary(&format!("Waiting for {who} to install {}", self.name));
            }
            zan_toolchain::Event::Downloading => {
                self.started = Instant::now();
                self.out.summary(&format!(
                    "Downloading {} ({})",
                    self.name,
                    format::bytes(self.size)
                ));
            }
            zan_toolchain::Event::SecondServer => {
                self.clear();
                self.started = Instant::now();
                self.out.note(
                    "releases.lean-lang.org does not answer, so zan gets the archive from GitHub",
                );
            }
            zan_toolchain::Event::Progress(progress) => self.progress(progress),
            zan_toolchain::Event::Storing => {
                self.clear();
                if self.out.progress {
                    let _ = write!(io::stderr().lock(), "Adding {} to the store", self.name);
                    self.drawn = true;
                }
            }
        }
    }

    fn progress(&mut self, progress: zan_http::Progress) {
        let now = Instant::now();
        if !progress.done && self.last.is_some_and(|t| now - t < PROGRESS_INTERVAL) {
            return;
        }
        self.last = Some(now);
        let total = progress.total.unwrap_or(self.size);
        if self.out.mode() == Mode::Json {
            self.out.event(
                &Event::new("toolchain.download.progress", self.out.elapsed_ms())
                    .field("name", self.name)
                    .field("received", progress.received)
                    .field("total", total),
            );
        } else if self.out.progress {
            let seconds = (now - self.started).as_secs_f64();
            #[allow(
                clippy::cast_precision_loss,
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "the rate is for display only"
            )]
            let rate = if seconds > 0.0 {
                (progress.received as f64 / seconds) as u64
            } else {
                0
            };
            let _ = write!(
                io::stderr().lock(),
                "\r\x1b[2K{} {} / {} ({})",
                self.name,
                format::bytes(progress.received),
                format::bytes(total),
                format::rate(rate)
            );
            self.drawn = true;
        }
    }

    pub(crate) fn clear(&mut self) {
        if self.drawn {
            let _ = write!(io::stderr().lock(), "\r\x1b[2K");
            self.drawn = false;
        }
    }
}

/// `zan toolchain list`: the installed toolchains, then the newest release
/// of each channel.
pub(crate) fn list(global: &GlobalArgs, out: &Output) -> Result<(), Diagnostic> {
    let cx = Context::new(global)?;
    let toolchains = zan_toolchain::installed(&cx.dirs).map_err(|e| e.to_diagnostic())?;
    let mut stdout = io::stdout().lock();
    let width = toolchains.iter().map(|t| t.name.len()).max().unwrap_or(0);
    let mut listed = Vec::new();
    for toolchain in &toolchains {
        let bytes = toolchain.receipt.as_ref().map(|r| r.bytes);
        if out.mode() == Mode::Json {
            let mut event = Event::new("toolchain", out.elapsed_ms())
                .field("name", toolchain.name.as_str())
                .field("path", toolchain.path.display().to_string())
                .field("source", source_name(toolchain.source));
            if let Some(bytes) = bytes {
                event = event.field("bytes", bytes);
            }
            out.event(&event);
            listed.push(Value::Object(event.data()));
            continue;
        }
        let size = bytes.map_or_else(String::new, format::bytes);
        let mut line = format!("  {:width$}  {size:>9}", toolchain.name);
        if toolchain.source == Source::Elan {
            line.push_str("  (elan)");
        }
        let _ = writeln!(stdout, "{}", line.trim_end());
    }

    let available = available(cx.catalogue());
    if out.mode() == Mode::Json {
        let mut event = Event::new("toolchain.available", out.elapsed_ms());
        for (channel, tag) in &available {
            event = event.field(channel, *tag);
        }
        out.event(&event);
        out.data(json!({ "toolchains": listed, "available": event.data() }));
    } else if !available.is_empty() {
        let parts: Vec<String> = available
            .iter()
            .map(|(channel, tag)| format!("{channel} {tag}"))
            .collect();
        let _ = writeln!(stdout, "Available: {}", parts.join(" \u{b7} "));
    }
    Ok(())
}

pub(crate) fn source_name(source: Source) -> &'static str {
    match source {
        Source::Zan => "zan",
        Source::Elan => "elan",
        Source::Path => "path",
    }
}

/// The newest stable, beta and nightly release in the catalogue.
fn available(catalogue: &Catalogue) -> Vec<(&'static str, &str)> {
    AVAILABLE
        .into_iter()
        .filter_map(|(label, origin, channel)| {
            let release = catalogue.origin(origin)?.latest(channel)?;
            Some((label, release.tag.as_str()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::syncs;

    #[test]
    fn no_sync_values() {
        for value in [
            None,
            Some(""),
            Some("0"),
            Some("false"),
            Some("FALSE"),
            Some("no"),
            Some("Off"),
        ] {
            assert!(syncs(value.map(OsStr::new)), "{value:?}");
        }
        for value in ["1", "true", "yes", "on", "2"] {
            assert!(!syncs(Some(OsStr::new(value))), "{value}");
        }
    }
}
