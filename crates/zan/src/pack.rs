//! `zan pack`: write one file with all that a computer with no network
//! needs to open the project. See `zan_pack` for the format.
//!
//! The bundle has:
//! - the zan binary of this version for each platform, from its release;
//! - each Git package at its pin, as a pack;
//! - the toolchain archive for each platform;
//! - with Mathlib, the build files of all of it.
//!
//! It has no file of the project. So the project must be complete: the
//! manifest matches the lakefiles, and each clone is at its pin and has no
//! changed file. A bundle can only have what the import can check, so zan
//! stops at a toolchain that is not in its catalogue, at a package from a
//! local directory, and at a package with files in Git LFS.
//!
//! zan checks each part before it goes into the bundle, as the import does:
//! a pack with `Quarantine`, and an archive with the SHA-256 of the
//! catalogue. The receiver has no network to replace a damaged build file,
//! so zan also unpacks each `.ltar` file once, into the staging directory
//! (see `zan_cache_mathlib::trial`). zan downloads the archives again,
//! because the store has only the unpacked files.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, BufWriter, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use zan_cache_mathlib::{Project, hash, is_ltar, roots, trial};
use zan_catalogue::Platform;
use zan_cli::args::{GlobalArgs, PackArgs, PackCommand, PlatformArg};
use zan_errors::{Code, Diagnostic};
use zan_fetch::{Expected, Sha256, download_file};
use zan_fs::{AtomicOptions, LockFile};
use zan_git::{Quarantine, RemoteUrl, Rev, Scheme};
use zan_output::{Event, format};
use zan_pack::{
    Archive, Commit, Index, Kind, Writer, git_path, ltar_path, platform_name, toolchain_path,
    zan_path, zan_target,
};
use zan_self::Version;
use zan_store::Staging;
use zan_toolchain::{Settings, Target};

use crate::Output;
use crate::active;
use crate::cache_get::{archives_lock, cache_dir, depends_on_mathlib, leantar_in, user_cache_dir};
use crate::disk;
use crate::sync::{self, Pin};
use crate::toolchain::{Bar, Context, open_store};
use crate::update::{self, LazyGit};

/// The free space that the check of the build files needs, for each byte of
/// the `.ltar` files. The files of Mathlib unpack to about 17 times their
/// size.
const TRIAL_SPACE: u64 = 20;

/// The most free space that this check needs: it removes each batch of
/// files before it takes the next one.
const MAX_TRIAL_SPACE: u64 = 4 << 30;

/// The catalogue in the file `ZAN_TEST_CATALOGUE`. A test cannot make an
/// archive with the SHA-256 of a real release, so it needs its own
/// catalogue. A release build does not have this function.
#[cfg(debug_assertions)]
pub(crate) fn test_catalogue() -> Option<&'static zan_catalogue::Catalogue> {
    static CATALOGUE: std::sync::OnceLock<Option<zan_catalogue::Catalogue>> =
        std::sync::OnceLock::new();
    CATALOGUE
        .get_or_init(|| {
            let bytes = fs::read(std::env::var_os("ZAN_TEST_CATALOGUE")?).ok()?;
            zan_catalogue::decode(&bytes).ok()
        })
        .as_ref()
}

/// `zan pack <file>` and `zan pack import <file>`.
pub(crate) fn run(args: &PackArgs, global: &GlobalArgs, out: &Output) -> Result<(), Diagnostic> {
    if let Some(PackCommand::Import { file }) = &args.command {
        return crate::pack_import::run(file, global, out);
    }
    let Some(file) = &args.file else {
        return Err(Diagnostic::new(
            Code::Internal,
            "the bundle file has no name",
        ));
    };
    // The file is relative to the directory of the command, and not to the
    // root of the workspace.
    let output = Context::new(global)?.cwd.join(file);
    check_output(&output)?;
    if global.offline {
        return Err(Diagnostic::new(
            Code::OfflineMissing,
            "zan pack downloads the toolchain archives, and --offline does not allow it",
        )
        .hint("Run the same command without --offline"));
    }
    let platforms = platforms(&args.platform)?;
    let (cx, found) = sync::workspace(global)?;
    let ws = found.dir.as_path();

    let project = Input::read(&cx, ws, &platforms, global, out)?;
    let store = open_store(&cx.dirs)?;
    let staging = store.staging("pack").map_err(|e| e.to_diagnostic())?;
    let git = LazyGit::for_command(&store, global)?;
    let commits = packs(ws, &project, &git, &staging, out)?;
    let mathlib = match &project.leantar {
        Some(leantar) => Some(Mathlib::read(
            ws,
            &cx.dirs.cache,
            leantar,
            staging.path(),
            out,
        )?),
        None => None,
    };
    let client = crate::net::client(global)?;
    let binaries = binaries(&cx, &client, &platforms, out)?;

    let index = plan(&project, &commits, mathlib.as_ref(), &binaries)?;
    check_disk(&output, staging.path(), &project, &index)?;
    let parts = Parts {
        project: &project,
        commits: &commits,
        mathlib: mathlib.as_ref(),
        binaries: &binaries,
        client: &client,
        dir: staging.path(),
        out,
    };
    let (index, size) = parts.write(index, &output)?;
    let check_ms = mathlib.as_ref().map(|m| m.check_ms);
    report(&output, &index, size, &project.not_in_bundle, check_ms, out);
    Ok(())
}

/// The file must be new. A user could give the name of another file by
/// mistake, for example of `lakefile.toml`.
fn check_output(output: &Path) -> Result<(), Diagnostic> {
    if fs::symlink_metadata(output).is_err() {
        return Ok(());
    }
    Err(Diagnostic::new(
        Code::SettingInvalid,
        format!("`{}` exists already", output.display()),
    )
    .hint("Remove it, or give another name for the bundle"))
}

/// The platforms of `--platform`, each one once. The default is the
/// platform of this computer.
fn platforms(args: &[PlatformArg]) -> Result<Vec<Platform>, Diagnostic> {
    if args.is_empty() {
        let host = Platform::host().ok_or_else(|| {
            Diagnostic::new(
                Code::NoPlatformBuild,
                "Lean has no release build for this platform",
            )
            .hint("Name the platforms of the other computers with `--platform`")
        })?;
        return Ok(vec![host]);
    }
    let mut platforms: Vec<Platform> = args.iter().map(|arg| platform(*arg)).collect();
    platforms.sort_by_key(|p| platform_name(*p));
    platforms.dedup();
    Ok(platforms)
}

fn platform(arg: PlatformArg) -> Platform {
    match arg {
        PlatformArg::LinuxX8664 => Platform::Linux,
        PlatformArg::LinuxAarch64 => Platform::LinuxAarch64,
        PlatformArg::MacosX8664 => Platform::Darwin,
        PlatformArg::MacosAarch64 => Platform::DarwinAarch64,
        PlatformArg::WindowsX8664 => Platform::Windows,
    }
}

/// What the project needs.
struct Input {
    /// The archive of the toolchain for each platform.
    targets: Vec<(Platform, Target<'static>)>,
    pins: Vec<Pin>,
    user_urls: BTreeSet<String>,
    /// The packages whose build files are not in the bundle.
    not_in_bundle: Vec<String>,
    /// The `leantar` of the toolchain, if the project depends on Mathlib.
    leantar: Option<PathBuf>,
}

impl Input {
    /// Read the project and check all that needs no Git and no network.
    fn read(
        cx: &Context,
        ws: &Path,
        platforms: &[Platform],
        global: &GlobalArgs,
        out: &Output,
    ) -> Result<Self, Diagnostic> {
        let settings = Settings::load(&cx.dirs).map_err(|e| e.to_diagnostic())?;
        let toolchain = active::find(cx, global.toolchain.as_deref(), &settings)?;
        let name = toolchain.name.to_string();
        zan_workspace::lake_version(Some(&name))?;
        let mut targets = Vec::new();
        for &platform in platforms {
            let target =
                zan_toolchain::resolve(&name, &cx.cwd, cx.catalogue(), platform).map_err(|e| {
                    e.to_diagnostic().detail(
                        "a bundle can only have a toolchain that is in the catalogue of zan",
                    )
                })?;
            targets.push((platform, target));
        }
        let leantar = if depends_on_mathlib(ws) {
            let dir = toolchain.location.as_ref().map(|(dir, _)| dir.as_path());
            Some(find_leantar(&name, dir)?)
        } else {
            None
        };
        if let Some(dir) = crate::shared::in_use(ws) {
            return Err(Diagnostic::new(
                Code::SettingInvalid,
                format!(
                    "the project uses the packages in {dir}, and a bundle needs its own clones"
                ),
            )
            .hint(format!(
                "Set {} to the empty value and run `zan sync`, then run the same command again",
                crate::shared::VAR
            )));
        }
        let (file, differences) = crate::lock::differences(global, out)?;
        if let Some(first) = differences.first() {
            return Err(Diagnostic::new(
                Code::ManifestOutOfDate,
                format!("{file} does not match the lakefiles, so zan cannot make a bundle"),
            )
            .detail(first.message())
            .hint("Run `zan sync`, then run the same command again"));
        }
        let manifest = crate::lock::read_manifest(ws, &file)?.map(|(_, m)| m);
        let (pins, user_urls, not_in_bundle) = match &manifest {
            Some(manifest) => {
                let built = crate::vendor::built(ws, manifest)?;
                let (pins, user_urls) = sync::pins(built.as_ref().unwrap_or(manifest))?;
                (pins, user_urls, sync::check::unchecked(ws, manifest))
            }
            None => (Vec::new(), BTreeSet::new(), Vec::new()),
        };
        Ok(Self {
            targets,
            pins,
            user_urls,
            not_in_bundle,
            leantar,
        })
    }
}

/// The import unpacks the build files of Mathlib with the `leantar` of the
/// toolchain, because it cannot download one. The nightly toolchains before
/// March 2026 have none.
fn find_leantar(name: &str, dir: Option<&Path>) -> Result<PathBuf, Diagnostic> {
    let Some(dir) = dir else {
        return Err(Diagnostic::new(
            Code::ArtifactMissing,
            format!("the toolchain {name} is not installed, so the project is not complete"),
        )
        .hint("Run `zan sync`, then run the same command again"));
    };
    let leantar = leantar_in(dir);
    if leantar.is_file() {
        return Ok(leantar);
    }
    Err(Diagnostic::new(
        Code::ArtifactMissing,
        format!(
            "{name} has no `leantar`, so a computer with no network cannot unpack the Mathlib cache with it"
        ),
    )
    .hint("Use a Mathlib with Lean v4.30.0 or newer"))
}

/// A commit for the bundle, with its pack in the staging directory.
struct Packed {
    commit: Commit,
    pack: PathBuf,
    size: u64,
}

/// Check each clone and make the pack of each pin.
fn packs(
    ws: &Path,
    project: &Input,
    git: &LazyGit<'_>,
    staging: &Staging,
    out: &Output,
) -> Result<Vec<Packed>, Diagnostic> {
    if project.pins.is_empty() {
        return Ok(Vec::new());
    }
    // The first thing that this does is to look for git.
    let repos = git.repos().map_err(|e| e.to_diagnostic())?;
    let mut wanted = BTreeMap::new();
    for pin in &project.pins {
        let rev = Rev::parse(&pin.rev).map_err(|e| e.to_diagnostic())?;
        check_clone(ws, pin, &rev, repos.git())?;
        let remote =
            |url: &str| update::remote(ws, url, &project.user_urls).map_err(|e| e.to_diagnostic());
        let listed = remote(&pin.listed)?;
        if listed.scheme() == Scheme::File {
            return Err(Diagnostic::new(
                Code::SettingInvalid,
                format!(
                    "{} comes from a repository on this computer, so zan cannot put it into a bundle",
                    pin.name
                ),
            )
            .detail(format!("its URL is {}", zan_git::redact(&pin.listed)))
            .hint("Use the URL of a server for the package, or a path in the project"));
        }
        let commit = Commit {
            url: listed.normalized().to_owned(),
            rev: rev.to_string(),
        };
        wanted
            .entry(commit)
            .or_insert((pin.name.as_str(), remote(&pin.url)?, rev));
    }
    out.summary(&format!(
        "Checking {}",
        format::count(wanted.len() as u64, "Git package", "Git packages")
    ));
    let mut packed = Vec::with_capacity(wanted.len());
    for (n, (commit, (name, url, rev))) in wanted.into_iter().enumerate() {
        let dir = staging.path().join(format!("git-{n}"));
        let (pack, size) = pack(repos, &url, &rev, name, &dir)?;
        packed.push(Packed { commit, pack, size });
    }
    Ok(packed)
}

/// The clone of `pin` must have the commit `rev` and nothing else: the
/// receiver gets the commit, and not the changes.
fn check_clone(ws: &Path, pin: &Pin, rev: &Rev, git: &zan_git::Git) -> Result<(), Diagnostic> {
    let dir = pin
        .dir
        .split('/')
        .fold(ws.to_path_buf(), |dir, part| dir.join(part));
    if crate::lock::clone_head(&dir).as_deref() != Some(pin.rev.as_str()) {
        return Err(Diagnostic::new(
            Code::ManifestOutOfDate,
            format!("{} is not at its pin", pin.name),
        )
        .hint("Run `zan sync`, then run the same command again"));
    }
    let files = git.clone_files(&dir, rev).map_err(|e| e.to_diagnostic())?;
    let Some(first) = files.changed.first() else {
        return Ok(());
    };
    Err(Diagnostic::new(
        Code::HashMismatch,
        format!(
            "{} has {}, and a bundle has only the commit",
            pin.name,
            format::count(files.changed.len() as u64, "changed file", "changed files")
        ),
    )
    .detail(format!("one of them is `{}/{first}`", pin.dir))
    .hint(format!(
        "Undo the change, or save it in another place, remove `{}` and run `zan sync`",
        pin.dir
    )))
}

/// Make the pack of `rev` in the new directory `dir`, and check it as the
/// import does.
fn pack(
    repos: &zan_git::GitStore,
    url: &RemoteUrl,
    rev: &Rev,
    name: &str,
    dir: &Path,
) -> Result<(PathBuf, u64), Diagnostic> {
    let error = |e: zan_git::Error| e.to_diagnostic();
    let quarantine = Quarantine::new(repos.git(), dir, rev).map_err(error)?;
    let pack = quarantine.pack();
    repos
        .open(url)
        .and_then(|repo| repo.export_pack(rev, url, &pack))
        .map_err(error)?;
    quarantine.check().map_err(error)?;
    if let Some(file) = quarantine.lfs_pointers().map_err(error)?.first() {
        return Err(Diagnostic::new(
            Code::SettingInvalid,
            format!("{name} has files in Git LFS, and zan cannot put them into a bundle"),
        )
        .detail(format!("one of them is `{file}`")));
    }
    let size = fs::metadata(&pack)
        .map_err(|e| read_error(&pack, &e))?
        .len();
    Ok((pack, size))
}

fn read_error(path: &Path, e: &io::Error) -> Diagnostic {
    Diagnostic::new(Code::of_io(e), format!("cannot read `{}`", path.display()))
        .cause(e.to_string())
}

/// The build files of Mathlib in the store.
struct Mathlib {
    dir: PathBuf,
    /// The size of each file, by the hash in its name.
    files: BTreeMap<u64, u64>,
    /// The time of the check, in milliseconds.
    check_ms: u64,
    /// Keeps `zan gc` from the files.
    _lock: Option<LockFile>,
}

impl Mathlib {
    /// Find the file of each module that the sources need, and check it with
    /// an unpack into `staging`.
    fn read(
        ws: &Path,
        store_root: &Path,
        leantar: &Path,
        staging: &Path,
        out: &Output,
    ) -> Result<Self, Diagnostic> {
        let Archives {
            dir,
            files,
            project,
            modules,
            lock,
        } = Archives::find(ws, store_root, out)?;
        let size: u64 = files.values().sum();
        let space = size.saturating_mul(TRIAL_SPACE).min(MAX_TRIAL_SPACE);
        disk::check(staging, space, "the check of the build files")?;
        let count = Count::new(modules.len(), out);
        let start = out.elapsed_ms();
        let result = trial(&project, &modules, &dir, leantar, staging, &|n| {
            count.add(n);
        });
        count.clear();
        result.map_err(|e| e.to_diagnostic())?;
        Ok(Self {
            dir,
            files,
            check_ms: out.elapsed_ms().saturating_sub(start),
            _lock: lock,
        })
    }
}

/// The `.ltar` files that the sources need.
pub(crate) struct Archives {
    pub(crate) dir: PathBuf,
    /// The size of each file, by the hash in its name.
    pub(crate) files: BTreeMap<u64, u64>,
    project: Project,
    modules: Vec<hash::Module>,
    /// Keeps `zan gc` from the files.
    lock: Option<LockFile>,
}

impl Archives {
    /// Find the file of each module in the store.
    pub(crate) fn find(ws: &Path, store_root: &Path, out: &Output) -> Result<Self, Diagnostic> {
        let dir = cache_dir(store_root);
        // As in a get, only the directory of the store has the lock.
        let lock = if user_cache_dir().is_none() && dir.is_dir() {
            Some(archives_lock(&dir, out)?)
        } else {
            None
        };
        let (project, hashes) = Project::open(ws)
            .and_then(|project| {
                project.check()?;
                let roots = roots::resolve(&project, &[])?;
                let threads =
                    std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
                let hashes = hash::hash_modules(&project, &roots, threads)?;
                Ok((project, hashes))
            })
            .map_err(|e| e.to_diagnostic())?;
        let wanted: BTreeSet<u64> = hashes.modules.iter().map(|m| m.hash).collect();
        let files: BTreeMap<u64, u64> = wanted
            .iter()
            .filter_map(|&hash| Some((hash, ltar_size(&dir.join(hash::ltar_name(hash)))?)))
            .collect();
        let missing = wanted.len() - files.len();
        if missing > 0 {
            return Err(Diagnostic::new(
                Code::ArtifactMissing,
                format!(
                    "the store does not have {} of the {} that the Mathlib sources need",
                    format::thousands(missing as u64),
                    format::count(wanted.len() as u64, "build file", "build files")
                ),
            )
            .hint("Run `zan cache get --force`, then run the same command again"));
        }
        Ok(Self {
            dir,
            files,
            project,
            modules: hashes.modules,
            lock,
        })
    }
}

/// The number of build files that the trial has unpacked, on a terminal.
struct Count<'a> {
    done: Mutex<usize>,
    total: usize,
    out: &'a Output,
}

impl<'a> Count<'a> {
    fn new(total: usize, out: &'a Output) -> Self {
        out.summary(&format!(
            "Checking {} of Mathlib",
            format::count(total as u64, "build file", "build files")
        ));
        Self {
            done: Mutex::new(0),
            total,
            out,
        }
    }

    fn add(&self, n: usize) {
        let mut done = self.done.lock().unwrap_or_else(PoisonError::into_inner);
        *done += n;
        if self.out.progress {
            let _ = write!(
                io::stderr().lock(),
                "\r\x1b[2KChecked {} / {} files",
                format::thousands(*done as u64),
                format::thousands(self.total as u64)
            );
        }
    }

    fn clear(&self) {
        if self.out.progress {
            let _ = write!(io::stderr().lock(), "\r\x1b[2K");
        }
    }
}

/// The size of an `.ltar` file. `None` if it is not there, or if it does
/// not start as such a file does.
fn ltar_size(path: &Path) -> Option<u64> {
    let mut file = File::open(path).ok()?;
    let mut start = [0; 4];
    file.read_exact(&mut start).ok()?;
    is_ltar(&start).then_some(())?;
    Some(file.metadata().ok()?.len())
}

/// Download the zan of this version for each platform.
fn binaries(
    cx: &Context,
    client: &zan_http::Client,
    platforms: &[Platform],
    out: &Output,
) -> Result<BTreeMap<&'static str, Vec<u8>>, Diagnostic> {
    let home = match &cx.home {
        Some(home) => home.clone(),
        None => zan_self::zan_home(|name| std::env::var_os(name)).map_err(|e| e.to_diagnostic())?,
    };
    let source = crate::selfcmd::release_source(&home);
    let version = Version::current();
    let mut binaries = BTreeMap::new();
    for &platform in platforms {
        let name = platform_name(platform);
        out.summary(&format!("Downloading zan {version} for {name}"));
        let release = source
            .download(client, &version, zan_target(platform))
            .map_err(|e| e.to_diagnostic())?;
        binaries.insert(name, release.binary);
    }
    Ok(binaries)
}

/// The list of all parts with their sizes.
fn plan(
    project: &Input,
    commits: &[Packed],
    mathlib: Option<&Mathlib>,
    binaries: &BTreeMap<&'static str, Vec<u8>>,
) -> Result<Index, Diagnostic> {
    let mut archives = Vec::new();
    let mut sizes = Vec::new();
    let mut toolchain = String::new();
    for (platform, target) in &project.targets {
        let asset = target.release.asset_name(*platform);
        sizes.push((toolchain_path(&asset), target.asset.size));
        if let Some(binary) = binaries.get(platform_name(*platform)) {
            sizes.push((zan_path(*platform), binary.len() as u64));
        }
        archives.push(Archive {
            platform: *platform,
            asset,
            sha256: Sha256(target.sha256),
        });
        toolchain = target.name.to_string();
    }
    sizes.extend(commits.iter().map(|c| (git_path(&c.commit), c.size)));
    if let Some(mathlib) = mathlib {
        sizes.extend(mathlib.files.iter().map(|(&h, &size)| (ltar_path(h), size)));
    }
    Index::plan(
        Version::current().to_string(),
        toolchain,
        archives,
        commits.iter().map(|c| c.commit.clone()).collect(),
        sizes,
    )
    .map_err(|e| e.to_diagnostic())
}

/// The bundle and the store can be on one disk, so each of the two checks
/// has room for the archive that zan keeps in the store for a while.
fn check_disk(
    output: &Path,
    staging: &Path,
    project: &Input,
    index: &Index,
) -> Result<(), Diagnostic> {
    let archive = project.targets.iter().map(|(_, t)| t.asset.size).max();
    let archive = archive.unwrap_or(0);
    disk::check(staging, archive, "the toolchain archive")?;
    let dir = output.parent().unwrap_or(output);
    disk::check(dir, index.file_size() + archive, "the bundle")
}

/// Where the parts come from.
struct Parts<'a> {
    project: &'a Input,
    commits: &'a [Packed],
    mathlib: Option<&'a Mathlib>,
    binaries: &'a BTreeMap<&'static str, Vec<u8>>,
    client: &'a zan_http::Client,
    dir: &'a Path,
    out: &'a Output,
}

impl Parts<'_> {
    /// Write the bundle. The file `output` appears when it is complete.
    /// Gives the index with all hashes, and the size.
    fn write(&self, index: Index, output: &Path) -> Result<(Index, u64), Diagnostic> {
        let error = |e: zan_pack::Error| e.to_diagnostic();
        let file_error = |e: zan_fs::Error| {
            Diagnostic::new(
                Code::of_io(e.io()),
                format!("cannot write `{}`", output.display()),
            )
            .cause(e.to_string())
        };
        let size = index.file_size();
        let file = AtomicOptions::new().create(output).map_err(file_error)?;
        let mut writer = Writer::new(BufWriter::new(file.file()), index).map_err(error)?;
        while let Some(i) = writer.next() {
            let kind = writer.index().kind(i);
            match kind {
                Kind::Zan(platform) => {
                    let binary = &self.binaries[platform_name(platform)];
                    writer.add(binary.as_slice()).map_err(error)?;
                }
                Kind::Git(n) => {
                    let wanted = &writer.index().commits()[n];
                    let pack = self
                        .commits
                        .iter()
                        .find(|c| c.commit == *wanted)
                        .map(|c| c.pack.as_path());
                    add_file(&mut writer, pack)?;
                }
                Kind::Toolchain(n) => {
                    let platform = writer.index().archives()[n].platform;
                    let archive = self.download(platform)?;
                    let result = add_file(&mut writer, archive.as_deref());
                    if let Some(archive) = &archive {
                        zan_fs::clean_file(archive);
                    }
                    result?;
                }
                Kind::Mathlib(hash) => {
                    let path = self.mathlib.map(|m| m.dir.join(hash::ltar_name(hash)));
                    add_file(&mut writer, path.as_deref())?;
                }
            }
        }
        let (buffer, index) = writer.finish().map_err(error)?;
        drop(buffer);
        file.commit().map_err(file_error)?;
        Ok((index, size))
    }

    /// Download the toolchain archive for `platform` and check it against
    /// the catalogue.
    fn download(&self, platform: Platform) -> Result<Option<PathBuf>, Diagnostic> {
        let Some((_, target)) = self.project.targets.iter().find(|(p, _)| *p == platform) else {
            return Ok(None);
        };
        let path = self.dir.join(target.release.asset_name(platform));
        let name = format!("{} for {}", target.name, platform_name(platform));
        let mut bar = Bar::new(self.out, &name, target.asset.size);
        bar.event(zan_toolchain::Event::Downloading);
        let expected = Expected {
            sha256: Some(Sha256(target.sha256)),
            size: Some(target.asset.size),
        };
        let result = target.on_a_server(self.client, |url| {
            if url != target.url {
                bar.event(zan_toolchain::Event::SecondServer);
            }
            download_file(self.client, url, &path, &expected, &mut |p| {
                bar.event(zan_toolchain::Event::Progress(p));
            })
        });
        bar.clear();
        result.map_err(|e| e.to_diagnostic())?;
        Ok(Some(path))
    }
}

/// Add the next part from the file `path`. The index comes from the same
/// data as the files, so there is always a path.
fn add_file<W: io::Write + io::Seek>(
    writer: &mut Writer<W>,
    path: Option<&Path>,
) -> Result<(), Diagnostic> {
    let path = path.ok_or_else(|| Diagnostic::new(Code::Internal, "a part has no file"))?;
    let file = File::open(path).map_err(|e| read_error(path, &e))?;
    writer.add(file).map_err(|e| e.to_diagnostic())
}

/// Tell what is in the bundle, its id, and what the id means.
fn report(
    output: &Path,
    index: &Index,
    size: u64,
    not_in_bundle: &[String],
    check_ms: Option<u64>,
    out: &Output,
) {
    let platforms: Vec<String> = index
        .archives()
        .iter()
        .map(|a| platform_name(a.platform).to_owned())
        .collect();
    let id = index.id().to_string();
    out.done(
        &Event::new("pack", out.elapsed_ms())
            .field("file", output.to_string_lossy().into_owned())
            .field("bytes", size)
            .field("id", id.as_str())
            .field("toolchain", index.toolchain())
            .field("platforms", platforms.clone())
            .field("not_in_bundle", not_in_bundle.to_vec())
            .field("mathlib_check_ms", check_ms),
    );
    out.summary(&format!(
        "Packed {} for {} into {} ({})",
        index.toolchain(),
        sync::and_list(&platforms),
        output.display(),
        format::bytes(size)
    ));
    out.summary(&format!("Bundle id: {id}"));
    if let (Some(name), Some(archive)) = (output.file_name(), index.archives().first()) {
        out.summary(&format!(
            "A computer with no zan can take it out of the file: `tar -xf {} {}`",
            name.to_string_lossy(),
            zan_path(archive.platform)
        ));
    }
    out.note("the build files in the bundle are only as trustworthy as this computer and you. Give the bundle id to the other person in another way than the bundle");
    if !not_in_bundle.is_empty() {
        out.note(&format!(
            "the bundle has no build files of {}, so Lake builds {} from source",
            sync::and_list(not_in_bundle),
            if not_in_bundle.len() == 1 {
                "it"
            } else {
                "them"
            }
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_option_has_the_names_of_the_bundle() {
        for known in Platform::ALL {
            let name = platform_name(known);
            let line = ["zan", "pack", "a.zanpack", "--platform", name];
            let zan_cli::Command::Pack(args) = zan_cli::parse(line).unwrap().command else {
                panic!("not `pack`");
            };
            assert_eq!(platforms(&args.platform).unwrap(), [known]);
        }
    }

    #[test]
    fn each_platform_comes_once() {
        let args = [
            PlatformArg::WindowsX8664,
            PlatformArg::LinuxX8664,
            PlatformArg::WindowsX8664,
        ];
        assert_eq!(
            platforms(&args).unwrap(),
            [Platform::Linux, Platform::Windows]
        );
        assert_eq!(platforms(&[]).unwrap().len(), 1);
    }
}
