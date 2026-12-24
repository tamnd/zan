//! The `leantar` of tamnd/leantar for the unpack of `zan cache get`.
//!
//! tamnd/leantar is a changed fork of leangz, the source of the `leantar`
//! in each Lean toolchain. It writes the same files, with less work for
//! each file.
//!
//! zan pins one release of the fork: the tag, and the SHA-256 of the
//! archive for each target. On the first `get` that can use it, zan
//! downloads the archive, checks the SHA-256, runs the program once, and
//! keeps it in `tools-v1/leantar/<tag>/<target>/` in the store. Later gets
//! use that file.
//!
//! zan uses the fork for the toolchains in [`TOOLCHAINS`]. For each of
//! them, a bench unpacked the Mathlib cache of that release with both
//! programs and got the same files.
//!
//! The toolchains of Lean v4.25.0-rc2 to v4.29.x have no `leantar`.
//! Mathlib's own `get` downloads leantar 0.1.16 or 0.1.17 of leangz for
//! them. zan uses the fork in their place, on each system that the release
//! has a program for (see [`needs_fork`]): for these caches the fork
//! writes the same bytes as those programs. Older releases have caches in
//! an older format, for which the fork writes other trace files, so zan
//! does not unpack them.
//!
//! For all other toolchains zan uses the `leantar` of the toolchain, and
//! so it does when:
//! - `ZAN_LEANTAR=toolchain` is set, or zan is offline;
//! - the release has no program for this computer;
//! - the download fails or takes more than [`WAIT`];
//! - the archive does not have the pinned SHA-256 (zan keeps nothing of
//!   it and gives a warning);
//! - the program does not run, or prints another version;
//! - the computer does not run Linux.
//!
//! A toolchain of [`needs_fork`] has no `leantar` to fall back to, so there
//! the `get` waits up to [`WAIT_NEEDED`] for the download and fails when it
//! does not get the fork.
//!
//! When the fork does not start or fails on a batch, the `leantar` of the
//! toolchain unpacks that batch again with `-f`, and the rest of the
//! `get`. The JSON event `cache.got` counts these failures in
//! `leantar_failures`.
//!
//! On Linux zan takes the glibc program if the computer has the glibc
//! loader, and the static musl program if it has not or if the glibc
//! program does not run.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{fmt, fs, io, thread};

use zan_cli::args::GlobalArgs;
use zan_errors::{Code, Diagnostic};
use zan_fetch::Sha256;
use zan_store::Store;

/// The tag of the release.
pub(crate) const TAG: &str = "v0.1.21-zan.3";

/// The first line of `leantar --version` for [`TAG`].
const VERSION: &str = "leantar 0.1.21-zan.3";

/// The URL of the releases. `ZAN_LEANTAR_URL` replaces it, and the mirror
/// `leantar` covers it.
pub(crate) const BASE_URL: &str = "https://github.com/tamnd/leantar/releases/download";

/// The SHA-256 of the archive of each target, from `sha256.sum` of the
/// release. zan uses the fork only on Linux (see [`targets`]): on macOS
/// and Windows no bench showed that it is not slower.
const PINS: [(&str, &str); 7] = [
    (
        "aarch64-apple-darwin",
        "c3bac07229990f44c0f068477ab432180ef55f76646227b00478369ea9a79757",
    ),
    (
        "aarch64-unknown-linux-gnu",
        "9bf3df947a7152a0f54cb0e49bb5171dd7f6dcbe7ae34b31f638a876463cb157",
    ),
    (
        "aarch64-unknown-linux-musl",
        "2faca9b5b9fc5419d2506fc7c9be5e20cc44de33a599ac2eab266dae03cb953e",
    ),
    (
        "x86_64-apple-darwin",
        "ce4198c5a7d1928bf961ea7e0e7365b905eba53bdffe8135d435a8af5f8e766d",
    ),
    (
        "x86_64-pc-windows-msvc",
        "538b6e46eaa52cf10977e69dcbc8da80406436037525d60b7f0c0e950843135d",
    ),
    (
        "x86_64-unknown-linux-gnu",
        "afee10520b220480bc5c9076756f162abf56385e506d42f33997c40f7cb9c21c",
    ),
    (
        "x86_64-unknown-linux-musl",
        "3487cae918df2d67f56f392bf71bf930790232c706db1e8c944abba39df5263a",
    ),
];

/// The toolchains for which the fork writes the same files as the
/// `leantar` of the toolchain. Add a toolchain only after the `fork` mode
/// of the bench workflow gave the same tree for its Mathlib cache.
const TOOLCHAINS: [&str; 3] = [
    "leanprover/lean4:v4.36.0",
    "leanprover/lean4:v4.37.1",
    "leanprover/lean4:v4.38.0-rc2",
];

/// The longest time that a `get` waits for the download when it needs a
/// `leantar`. After it, the `get` uses the `leantar` of the toolchain.
const WAIT: Duration = Duration::from_secs(10);

/// The longest time that a `get` waits for the download for a toolchain
/// with no `leantar` (see [`needs_fork`]).
const WAIT_NEEDED: Duration = Duration::from_secs(120);

/// The first and the last Lean release with no `leantar` in the toolchain
/// for which zan unpacks the Mathlib cache with the fork. The Mathlib cache
/// of these releases is in the format `LTR3`, from leantar 0.1.16-pre4,
/// 0.1.16 and 0.1.17. For each release that
/// `.github/workflows/old-leantar.yml` checks, the fork gives the same
/// bytes as these programs.
pub(crate) const FIRST_NEEDED: &str = "v4.25.0-rc2";
const LAST_NEEDED_MINOR: u16 = 29;

/// The toolchain has no `leantar`, and the fork unpacks its Mathlib cache
/// with the same result as the `leantar` that Mathlib's own `get`
/// downloads: a release from [`FIRST_NEEDED`] to v4.29.x. Nightly and
/// other toolchains are not in it.
pub(crate) fn needs_fork(toolchain: &str) -> bool {
    use zan_version::{LeanRelease, Pre};
    let Some(tag) = toolchain.strip_prefix("leanprover/lean4:") else {
        return false;
    };
    let LeanRelease::Version {
        major: 4,
        minor,
        patch,
        pre,
    } = LeanRelease::parse(tag)
    else {
        return false;
    };
    let first = (25, 0, Pre::Rc(2));
    (first..=(LAST_NEEDED_MINOR, u16::MAX, Pre::Release)).contains(&(minor, patch, pre))
}

/// The connect and read timeouts of the download.
const TIMEOUT: Duration = Duration::from_secs(5);

/// The largest archive that zan downloads.
const MAX_ARCHIVE: u64 = 32 << 20;

/// The directory of the fork in the store.
const DIR: &str = "tools-v1/leantar";

/// The setting that turns the fork off.
const SETTING: &str = "ZAN_LEANTAR";

/// The setting that replaces [`BASE_URL`].
const URL_SETTING: &str = "ZAN_LEANTAR_URL";

/// The error of a `get` for a toolchain of [`needs_fork`] that did not get
/// the fork. `failure` says why, if the download failed.
pub(crate) fn not_got(toolchain: &str, failure: Option<&Failure>, offline: bool) -> Diagnostic {
    let off = turned_off(std::env::var(SETTING).ok().as_deref()).unwrap_or(false);
    let why = match failure {
        Some(failure) => failure.to_string(),
        None if off => format!("{SETTING}=toolchain is set"),
        None if offline => format!("zan is offline, and leantar {TAG} is not in the store"),
        None => format!(
            "leantar {TAG} is not in the store, and zan cannot download it for this computer"
        ),
    };
    Diagnostic::new(
        Code::ArtifactMissing,
        format!(
            "the toolchain `{toolchain}` has no `leantar`, and zan could not get leantar {TAG}"
        ),
    )
    .cause(why)
    .hint(format!(
        "zan unpacks the Mathlib cache of Lean {FIRST_NEEDED} to v4.29.x with leantar {TAG}, \
         which it downloads one time. Run the command again when zan can download it"
    ))
}

/// The targets that zan tries, in order, for this computer.
/// `glibc_loader` tells if the glibc loader of the architecture exists.
/// Only Linux has targets, except when `needed` (see [`needs_fork`]):
/// then macOS and Windows have the targets of the release.
fn targets(os: &str, arch: &str, glibc_loader: bool, needed: bool) -> Vec<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") if needed => vec!["aarch64-apple-darwin"],
        ("macos", "x86_64") if needed => vec!["x86_64-apple-darwin"],
        ("windows", "x86_64") if needed => vec!["x86_64-pc-windows-msvc"],
        ("linux", "x86_64") if glibc_loader => {
            vec!["x86_64-unknown-linux-gnu", "x86_64-unknown-linux-musl"]
        }
        ("linux", "x86_64") => vec!["x86_64-unknown-linux-musl"],
        ("linux", "aarch64") if glibc_loader => {
            vec!["aarch64-unknown-linux-gnu", "aarch64-unknown-linux-musl"]
        }
        ("linux", "aarch64") => vec!["aarch64-unknown-linux-musl"],
        _ => Vec::new(),
    }
}

/// The targets of this computer.
fn local_targets(needed: bool) -> Vec<&'static str> {
    let arch = std::env::consts::ARCH;
    let loader = match arch {
        "x86_64" => "/lib64/ld-linux-x86-64.so.2",
        _ => "/lib/ld-linux-aarch64.so.1",
    };
    let glibc_loader = std::env::consts::OS == "linux" && Path::new(loader).exists();
    targets(std::env::consts::OS, arch, glibc_loader, needed)
}

/// The pinned SHA-256 of the archive of `target`.
fn pin(target: &str) -> Option<Sha256> {
    PINS.iter()
        .find(|(t, _)| *t == target)
        .and_then(|(_, hash)| hash.parse().ok())
}

/// The name of the archive of `target`.
fn asset(target: &str) -> String {
    let ext = if target.contains("windows") {
        "zip"
    } else {
        "tar.gz"
    };
    format!("leantar-{TAG}-{target}.{ext}")
}

/// The name of the program.
fn program_name(target: &str) -> &'static str {
    if target.contains("windows") {
        "leantar.exe"
    } else {
        "leantar"
    }
}

/// `ZAN_LEANTAR`: `true` if it turns the fork off. Only `toolchain` and an
/// empty value are good.
fn turned_off(value: Option<&str>) -> Result<bool, Diagnostic> {
    match value.map(str::trim) {
        None | Some("") => Ok(false),
        Some("toolchain") => Ok(true),
        Some(other) => Err(Diagnostic::new(
            Code::SettingInvalid,
            format!("{SETTING} must be `toolchain` or empty, not `{other}`"),
        )
        .hint(format!(
            "Set {SETTING}=toolchain to unpack with the `leantar` of the toolchain"
        ))),
    }
}

/// What a `get` does about the fork, before it downloads anything.
#[derive(Debug)]
pub(crate) enum Plan {
    /// Use the `leantar` of the toolchain.
    Toolchain,
    /// The program is in the store.
    Installed(PathBuf),
    /// Download the program for one of `targets` into `dir`.
    Download {
        dir: PathBuf,
        tmp: PathBuf,
        targets: Vec<&'static str>,
        base: String,
        /// The toolchain has no `leantar` (see [`needs_fork`]).
        needed: bool,
    },
}

impl Plan {
    /// The plan for the toolchain `toolchain` and the store at
    /// `store_root`. This makes no request. It fails only for a bad value
    /// of `ZAN_LEANTAR`.
    pub(crate) fn new(
        toolchain: &str,
        store_root: &Path,
        global: &GlobalArgs,
    ) -> Result<Plan, Diagnostic> {
        let off = turned_off(std::env::var(SETTING).ok().as_deref())?;
        let needed = needs_fork(toolchain);
        if off || !(needed || TOOLCHAINS.contains(&toolchain)) {
            return Ok(Plan::Toolchain);
        }
        let targets = local_targets(needed);
        let dir = store_root.join(DIR).join(TAG);
        if let Some(path) = installed(&dir, &targets) {
            return Ok(Plan::Installed(path));
        }
        if global.offline || targets.is_empty() {
            return Ok(Plan::Toolchain);
        }
        let Ok(store) = Store::open(store_root) else {
            return Ok(Plan::Toolchain);
        };
        let base = std::env::var(URL_SETTING)
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| BASE_URL.to_owned());
        Ok(Plan::Download {
            dir,
            tmp: store.tmp().to_path_buf(),
            targets,
            base: base.trim_end_matches('/').to_owned(),
            needed,
        })
    }

    /// The program that a `get` uses if it starts now and the download
    /// is not needed. This is the path in the key of the record of the
    /// last `get`.
    pub(crate) fn installed(&self) -> Option<&Path> {
        match self {
            Plan::Installed(path) => Some(path),
            _ => None,
        }
    }

    /// Start the download, if the plan has one, on its own thread.
    pub(crate) fn start(self, global: &GlobalArgs) -> Fork {
        let state = match self {
            Plan::Toolchain => State::Toolchain,
            Plan::Installed(path) => State::Ready(path),
            Plan::Download {
                dir,
                tmp,
                targets,
                base,
                needed,
            } => match crate::net::config(global) {
                Err(_) => State::Toolchain,
                Ok(mut config) => {
                    // With no `leantar` to fall back to, the `get` takes the
                    // usual timeouts of zan.
                    if !needed {
                        config.connect_timeout = config.connect_timeout.min(TIMEOUT);
                        config.read_timeout = config.read_timeout.min(TIMEOUT);
                        config.stall_window = config.stall_window.min(TIMEOUT);
                        config.attempts = 2;
                    }
                    let wait = if needed { WAIT_NEEDED } else { WAIT };
                    let (sender, receiver) = mpsc::channel();
                    thread::spawn(move || {
                        let _ = sender.send(fetch(config, &base, &dir, &tmp, &targets, &pin));
                    });
                    State::Fetching {
                        receiver: Mutex::new(receiver),
                        deadline: Instant::now() + wait,
                        wait,
                        result: OnceLock::new(),
                    }
                }
            },
        };
        Fork {
            state,
            used: AtomicBool::new(false),
        }
    }
}

/// The program of the first target in `dir` that zan installed.
fn installed(dir: &Path, targets: &[&'static str]) -> Option<PathBuf> {
    targets
        .iter()
        .map(|target| dir.join(target).join(program_name(target)))
        .find(|path| path.is_file())
}

/// Why a `get` does not use the fork that it wanted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Failure {
    /// The download failed.
    Download(String),
    /// The archive does not have the pinned SHA-256.
    Hash {
        url: String,
        got: String,
        want: String,
    },
    /// The program does not run, or zan could not put it in the store.
    Install(String),
    /// The download took more than this time: [`WAIT`] or
    /// [`WAIT_NEEDED`].
    Slow(Duration),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failure::Download(why) => write!(f, "zan could not download leantar {TAG}: {why}"),
            Failure::Hash { url, got, want } => write!(
                f,
                "the archive from {url} has the SHA-256 {got}, not {want}. zan did not keep it"
            ),
            Failure::Install(why) => write!(f, "zan could not install leantar {TAG}: {why}"),
            Failure::Slow(wait) => write!(
                f,
                "the download of leantar {TAG} took more than {} s",
                wait.as_secs()
            ),
        }
    }
}

/// The fork for one `get`.
pub(crate) struct Fork {
    state: State,
    /// The `get` unpacked with the fork.
    used: AtomicBool,
}

enum State {
    Toolchain,
    Ready(PathBuf),
    Fetching {
        receiver: Mutex<Receiver<Result<PathBuf, Failure>>>,
        deadline: Instant,
        /// The time from the start to `deadline`.
        wait: Duration,
        result: OnceLock<Result<PathBuf, Failure>>,
    },
}

impl Fork {
    /// The `get` uses the `leantar` of the toolchain from the start.
    pub(crate) fn off(&self) -> bool {
        matches!(self.state, State::Toolchain)
    }

    /// The program, if zan has it now.
    pub(crate) fn ready(&self) -> Option<&Path> {
        match &self.state {
            State::Ready(path) => Some(path),
            _ => None,
        }
    }

    /// The download is still running.
    pub(crate) fn fetching(&self) -> bool {
        matches!(self.state, State::Fetching { .. }) && self.poll().is_none()
    }

    /// The result of the download, if it is over. This does not wait.
    fn poll(&self) -> Option<&Result<PathBuf, Failure>> {
        let State::Fetching {
            receiver, result, ..
        } = &self.state
        else {
            return None;
        };
        if let Some(done) = result.get() {
            return Some(done);
        }
        let got = receiver
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .try_recv();
        match got {
            Ok(done) => Some(result.get_or_init(|| done)),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(
                result.get_or_init(|| Err(Failure::Install("the download stopped".to_owned()))),
            ),
        }
    }

    /// zan will not use the fork. This does not wait.
    pub(crate) fn failed(&self) -> bool {
        match &self.state {
            State::Toolchain => true,
            State::Ready(_) => false,
            State::Fetching { .. } => matches!(self.poll(), Some(Err(_))),
        }
    }

    /// The program. This waits for the download until the deadline.
    pub(crate) fn wait(&self) -> Option<&Path> {
        let found = match &self.state {
            State::Toolchain => None,
            State::Ready(path) => Some(path.as_path()),
            State::Fetching {
                receiver,
                deadline,
                wait,
                result,
            } => result
                .get_or_init(|| {
                    let left = deadline.saturating_duration_since(Instant::now());
                    match receiver
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .recv_timeout(left)
                    {
                        Ok(done) => done,
                        Err(RecvTimeoutError::Timeout) => Err(Failure::Slow(*wait)),
                        Err(RecvTimeoutError::Disconnected) => {
                            Err(Failure::Install("the download stopped".to_owned()))
                        }
                    }
                })
                .as_deref()
                .ok(),
        };
        if found.is_some() {
            self.used.store(true, Ordering::Relaxed);
        }
        found
    }

    /// The `get` uses the fork: it was in the store, or the `get` waited
    /// for the download and got it.
    pub(crate) fn used(&self) -> bool {
        matches!(self.state, State::Ready(_)) || self.used.load(Ordering::Relaxed)
    }

    /// Why the `get` did not use the fork that it wanted, if it is known.
    /// This does not wait.
    pub(crate) fn failure(&self) -> Option<&Failure> {
        self.poll()?.as_ref().err()
    }

    /// Remove the program from the store, because it could not be
    /// started, so that the next `get` downloads it again. This gives
    /// the path that zan removed.
    pub(crate) fn forget(&self) -> Option<&Path> {
        let path = match &self.state {
            State::Toolchain => None,
            State::Ready(path) => Some(path.as_path()),
            State::Fetching { result, .. } => result.get().and_then(|r| r.as_deref().ok()),
        }?;
        zan_fs::remove_file(path).ok()?;
        Some(path)
    }
}

/// Download the program for the first target of `targets` that runs, and
/// put it in `dir`. `pin` gives the SHA-256 of the archive of a target.
fn fetch(
    config: zan_http::Config,
    base: &str,
    dir: &Path,
    tmp: &Path,
    targets: &[&'static str],
    pin: &dyn Fn(&str) -> Option<Sha256>,
) -> Result<PathBuf, Failure> {
    let client = zan_http::Client::new(config).map_err(|e| Failure::Download(e.to_string()))?;
    let mut last = Failure::Install("the release has no program for this computer".to_owned());
    for target in targets {
        let Some(want) = pin(target) else { continue };
        let asset = asset(target);
        let url = format!("{base}/{TAG}/{asset}");
        let data = client
            .get(&url)
            .limit(MAX_ARCHIVE)
            .bytes()
            .map_err(|e| Failure::Download(e.to_string()))?;
        let got = Sha256::of(&data);
        if got != want {
            return Err(Failure::Hash {
                url,
                got: got.to_string(),
                want: want.to_string(),
            });
        }
        let name = program_name(target);
        let member = format!("leantar-{TAG}-{target}/{name}");
        let program = zan_self::extract(&asset, &data, &member)
            .map_err(|e| Failure::Install(e.to_string()))?;
        match install(&program, &dir.join(target), name, tmp) {
            Ok(path) => return Ok(path),
            // The glibc program can need a newer glibc. The next target is
            // the static one.
            Err(why) => last = Failure::Install(format!("{target}: {why}")),
        }
    }
    Err(last)
}

/// Write `program` to a new directory in `tmp`, check that it runs, and
/// move it to `dir/name`.
fn install(program: &[u8], dir: &Path, name: &str, tmp: &Path) -> Result<PathBuf, String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let work = tmp.join(format!("leantar-{}-{nanos:09}", std::process::id()));
    let result = install_in(program, dir, name, &work);
    let _ = zan_fs::remove_dir_all(&work);
    result
}

fn install_in(program: &[u8], dir: &Path, name: &str, work: &Path) -> Result<PathBuf, String> {
    let io = |op: &str, path: &Path| {
        let path = path.display().to_string();
        let op = op.to_owned();
        move |e: io::Error| format!("failed to {op} `{path}`: {e}")
    };
    fs::create_dir_all(work).map_err(io("make", work))?;
    let file = work.join(name);
    {
        let mut out = fs::File::create(&file).map_err(io("make", &file))?;
        out.write_all(program).map_err(io("write", &file))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            out.set_permissions(fs::Permissions::from_mode(0o755))
                .map_err(io("make executable", &file))?;
        }
        // After a power loss, a file that zan renamed before the data was
        // on the disk can be there but empty. `installed` would then take
        // it for each `get`.
        out.sync_all().map_err(io("sync", &file))?;
    }
    check_version(&file)?;
    fs::create_dir_all(dir).map_err(io("make", dir))?;
    let dest = dir.join(name);
    match zan_fs::rename(&file, &dest) {
        Ok(()) => {}
        // Another zan put it there first. Windows does not replace a file.
        Err(_) if dest.is_file() => return Ok(dest),
        Err(e) => return Err(io("move", &dest)(e)),
    }
    zan_fs::sync_dir(dir).map_err(|e| e.to_string())?;
    Ok(dest)
}

/// Run `program --version`. It must print [`VERSION`].
fn check_version(program: &Path) -> Result<(), String> {
    let mut tries = 0;
    let output = loop {
        match Command::new(program).arg("--version").output() {
            // Another thread that starts a process at this moment can still
            // hold the file open in its child, until the child runs exec.
            Err(e) if e.kind() == io::ErrorKind::ExecutableFileBusy && tries < 5 => {
                tries += 1;
                thread::sleep(Duration::from_millis(50));
            }
            result => break result.map_err(|e| format!("it does not run: {e}"))?,
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let first = stdout.lines().next().unwrap_or("").trim();
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let why = stderr.lines().next().unwrap_or("").trim();
        return Err(format!(
            "`leantar --version` failed ({}): {why}",
            output.status
        ));
    }
    if first != VERSION {
        return Err(format!(
            "`leantar --version` printed `{first}`, not `{VERSION}`"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_takes_glibc_first_when_the_loader_is_there() {
        for needed in [false, true] {
            assert_eq!(
                targets("linux", "x86_64", true, needed),
                ["x86_64-unknown-linux-gnu", "x86_64-unknown-linux-musl"]
            );
            assert_eq!(
                targets("linux", "x86_64", false, needed),
                ["x86_64-unknown-linux-musl"]
            );
            assert_eq!(
                targets("linux", "aarch64", true, needed),
                ["aarch64-unknown-linux-gnu", "aarch64-unknown-linux-musl"]
            );
            assert_eq!(targets("freebsd", "x86_64", false, needed), [] as [&str; 0]);
            assert_eq!(
                targets("windows", "aarch64", false, needed),
                [] as [&str; 0]
            );
        }
        assert_eq!(targets("macos", "aarch64", false, false), [] as [&str; 0]);
        assert_eq!(targets("windows", "x86_64", false, false), [] as [&str; 0]);
    }

    #[test]
    fn a_toolchain_with_no_leantar_takes_the_fork_on_each_system() {
        assert_eq!(
            targets("macos", "aarch64", false, true),
            ["aarch64-apple-darwin"]
        );
        assert_eq!(
            targets("macos", "x86_64", false, true),
            ["x86_64-apple-darwin"]
        );
        assert_eq!(
            targets("windows", "x86_64", false, true),
            ["x86_64-pc-windows-msvc"]
        );
    }

    #[test]
    fn only_v4_25_0_rc2_to_v4_29_needs_the_fork() {
        for tag in [
            "v4.25.0-rc2",
            "v4.25.0",
            "v4.26.0-rc1",
            "v4.27.0",
            "v4.28.0-rc1",
            "v4.29.0-rc8",
            "v4.29.1",
            "v4.29.12",
        ] {
            assert!(needs_fork(&format!("leanprover/lean4:{tag}")), "{tag}");
        }
        for name in [
            "leanprover/lean4:v4.24.0",
            "leanprover/lean4:v4.25.0-rc1",
            "leanprover/lean4:v4.30.0-rc1",
            "leanprover/lean4:v4.36.0",
            "leanprover/lean4:nightly-2026-01-15",
            "leanprover/lean4:v5.27.0",
            "v4.27.0",
            "someone/lean4:v4.27.0",
        ] {
            assert!(!needs_fork(name), "{name}");
        }
        assert_eq!(FIRST_NEEDED, "v4.25.0-rc2");
    }

    #[test]
    fn the_error_says_why_and_which_releases() {
        let e = not_got(
            "leanprover/lean4:v4.29.1",
            Some(&Failure::Slow(WAIT_NEEDED)),
            false,
        );
        assert_eq!(e.code(), Code::ArtifactMissing);
        assert!(
            e.message()
                .contains("`leanprover/lean4:v4.29.1` has no `leantar`"),
            "{}",
            e.message()
        );
        let text = format!("{:?} {:?}", e.causes(), e.hints());
        assert!(text.contains("took more than 120 s"), "{text}");
        assert!(text.contains("v4.25.0-rc2 to v4.29.x"), "{text}");
    }

    #[test]
    fn each_target_has_a_pin() {
        for (os, arch, loader) in [
            ("linux", "x86_64", true),
            ("linux", "aarch64", true),
            ("macos", "aarch64", false),
            ("macos", "x86_64", false),
            ("windows", "x86_64", false),
        ] {
            for target in targets(os, arch, loader, true) {
                assert!(pin(target).is_some(), "{target}");
            }
        }
        // The release has 7 archives, and each pin is a SHA-256.
        assert_eq!(PINS.len(), 7);
        for (target, _) in PINS {
            assert!(pin(target).is_some(), "{target}");
        }
    }

    #[test]
    fn asset_names_follow_the_release() {
        assert_eq!(
            asset("x86_64-unknown-linux-gnu"),
            "leantar-v0.1.21-zan.3-x86_64-unknown-linux-gnu.tar.gz"
        );
        assert_eq!(
            asset("x86_64-pc-windows-msvc"),
            "leantar-v0.1.21-zan.3-x86_64-pc-windows-msvc.zip"
        );
        assert_eq!(program_name("x86_64-pc-windows-msvc"), "leantar.exe");
    }

    #[test]
    fn only_toolchain_turns_it_off() {
        assert!(!turned_off(None).unwrap());
        assert!(!turned_off(Some("")).unwrap());
        assert!(turned_off(Some("toolchain")).unwrap());
        let e = turned_off(Some("fork")).unwrap_err();
        assert_eq!(e.code(), Code::SettingInvalid);
        assert!(e.message().contains("`fork`"), "{}", e.message());
    }

    #[test]
    fn the_first_installed_target_wins() {
        let dir = tempfile::tempdir().unwrap();
        let targets = ["x86_64-unknown-linux-gnu", "x86_64-unknown-linux-musl"];
        assert_eq!(installed(dir.path(), &targets), None);
        let musl = dir.path().join(targets[1]);
        fs::create_dir_all(&musl).unwrap();
        fs::write(musl.join("leantar"), "").unwrap();
        assert_eq!(installed(dir.path(), &targets), Some(musl.join("leantar")));
    }

    #[test]
    fn a_fork_that_is_off_never_waits() {
        let fork = Plan::Toolchain.start(&GlobalArgs::default());
        assert!(fork.off());
        assert!(fork.failed());
        assert_eq!(fork.wait(), None);
        assert!(!fork.used());
        assert_eq!(fork.failure(), None);
    }

    /// A `.tar.gz` archive with the given files.
    #[cfg(unix)]
    fn tar_gz(files: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write as _;
        let mut tar = Vec::new();
        for (name, data) in files {
            let mut header = [0u8; 512];
            header[..name.len()].copy_from_slice(name.as_bytes());
            header[100..107].copy_from_slice(b"0000755");
            header[108..115].copy_from_slice(b"0000000");
            header[116..123].copy_from_slice(b"0000000");
            header[124..135].copy_from_slice(format!("{:011o}", data.len()).as_bytes());
            header[136..147].copy_from_slice(b"14700000000");
            header[156] = b'0';
            header[257..263].copy_from_slice(b"ustar\0");
            header[263..265].copy_from_slice(b"00");
            header[148..156].copy_from_slice(b"        ");
            let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
            header[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
            tar.extend_from_slice(&header);
            tar.extend_from_slice(data);
            tar.resize(tar.len().div_ceil(512) * 512, 0);
        }
        tar.resize(tar.len() + 1024, 0);
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&tar).unwrap();
        gz.finish().unwrap()
    }

    /// The archive of `target` with the program `script`.
    #[cfg(unix)]
    fn archive(target: &str, script: &str) -> (String, Vec<u8>) {
        let member = format!("leantar-{TAG}-{target}/leantar");
        let data = tar_gz(&[(&member, script.as_bytes())]);
        (format!("/{TAG}/{}", asset(target)), data)
    }

    /// A server on this computer that sends the body of a path, or 404.
    /// It gives the base URL.
    #[cfg(unix)]
    fn serve(files: Vec<(String, Vec<u8>)>) -> String {
        use std::io::{BufRead as _, BufReader, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                let mut line = String::new();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if first.is_empty() {
                        first = line.clone();
                    }
                }
                let path = first.split(' ').nth(1).unwrap_or("");
                let found = files.iter().find(|(p, _)| p == path);
                let (status, body) = found.map_or(("404 Not Found", &[][..]), |(_, b)| {
                    ("200 OK", b.as_slice())
                });
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body);
            }
        });
        url
    }

    #[cfg(unix)]
    fn config() -> zan_http::Config {
        zan_http::Config {
            connect_timeout: Duration::from_secs(2),
            read_timeout: Duration::from_secs(2),
            attempts: 1,
            ..zan_http::Config::default()
        }
    }

    #[cfg(unix)]
    const GNU: &str = "x86_64-unknown-linux-gnu";
    #[cfg(unix)]
    const MUSL: &str = "x86_64-unknown-linux-musl";

    #[cfg(unix)]
    #[test]
    fn fetch_takes_musl_when_the_glibc_program_does_not_run() {
        let gnu = archive(GNU, "#!/bin/sh\necho 'GLIBC_2.99 not found' >&2\nexit 1\n");
        let musl = archive(MUSL, &format!("#!/bin/sh\necho '{VERSION}'\n"));
        let pins = [(GNU, Sha256::of(&gnu.1)), (MUSL, Sha256::of(&musl.1))];
        let url = serve(vec![gnu, musl]);
        let dir = tempfile::tempdir().unwrap();
        let tools = dir.path().join("tools");
        let pin = |t: &str| pins.iter().find(|(p, _)| *p == t).map(|(_, h)| *h);
        let path = fetch(
            config(),
            &url,
            &tools,
            &dir.path().join("tmp"),
            &[GNU, MUSL],
            &pin,
        )
        .unwrap();
        assert_eq!(path, tools.join(MUSL).join("leantar"));
        assert!(!tools.join(GNU).join("leantar").exists());
        assert_eq!(installed(&tools, &[GNU, MUSL]), Some(path));
    }

    #[cfg(unix)]
    #[test]
    fn fetch_keeps_nothing_of_an_archive_with_another_hash() {
        let gnu = archive(GNU, &format!("#!/bin/sh\necho '{VERSION}'\n"));
        let url = serve(vec![gnu]);
        let dir = tempfile::tempdir().unwrap();
        let tools = dir.path().join("tools");
        let pin = |_: &str| Some(Sha256::of(b"another archive"));
        let e = fetch(
            config(),
            &url,
            &tools,
            &dir.path().join("tmp"),
            &[GNU, MUSL],
            &pin,
        )
        .unwrap_err();
        assert!(matches!(e, Failure::Hash { .. }), "{e}");
        assert!(e.to_string().contains(&asset(GNU)), "{e}");
        assert!(!tools.exists());
    }

    #[cfg(unix)]
    #[test]
    fn fetch_gives_the_http_error_when_the_server_does_not_have_it() {
        let url = serve(Vec::new());
        let dir = tempfile::tempdir().unwrap();
        let e = fetch(
            config(),
            &url,
            &dir.path().join("tools"),
            &dir.path().join("tmp"),
            &[GNU],
            &pin,
        )
        .unwrap_err();
        assert!(matches!(e, Failure::Download(_)), "{e}");
        assert!(
            e.to_string().starts_with("zan could not download leantar"),
            "{e}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn install_checks_the_version() {
        let dir = tempfile::tempdir().unwrap();
        let good = format!("#!/bin/sh\necho '{VERSION}'\n");
        let dest = dir.path().join("tools/x");
        let path = install(good.as_bytes(), &dest, "leantar", &dir.path().join("tmp")).unwrap();
        assert_eq!(path, dest.join("leantar"));
        assert!(path.is_file());
        // The work directory is gone.
        assert_eq!(fs::read_dir(dir.path().join("tmp")).unwrap().count(), 0);

        let old = "#!/bin/sh\necho 'leantar 0.1.16'\n";
        let other = dir.path().join("tools/y");
        let e = install(old.as_bytes(), &other, "leantar", &dir.path().join("tmp")).unwrap_err();
        assert!(e.contains("`leantar 0.1.16`"), "{e}");
        assert!(!other.join("leantar").exists());

        let broken = "#!/bin/sh\necho 'version GLIBC_2.99 not found' >&2\nexit 1\n";
        let e = install(
            broken.as_bytes(),
            &other,
            "leantar",
            &dir.path().join("tmp"),
        )
        .unwrap_err();
        assert!(e.contains("GLIBC_2.99"), "{e}");
    }
}
